//! Egress proxy: the only network exit for sandboxed providers
//! (docs/06-security/sandbox-and-permissions.md §3).
//!
//! The provider receives only the proxy address; the daemon resolves
//! the hostname, validates *every* resolved address against the grant,
//! and connects to the validated IP literal. Connecting to the literal
//! (never re-resolving the name) is what closes DNS-rebinding and
//! check/connect races. Private, loopback, link-local and reserved
//! destinations are blocked unless the matching grant explicitly allows
//! localhost, and that allowance covers loopback addresses only — never
//! the LAN.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::host::GrantSet;

/// Cap on the CONNECT request head; anything larger is refused.
const MAX_REQUEST_HEAD_BYTES: usize = 16 * 1024;
/// Deadline for reading the request head and for the upstream connect.
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// A running egress proxy bound to an ephemeral loopback port.
pub struct EgressProxy {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl EgressProxy {
    /// Starts a proxy enforcing `grants` on `127.0.0.1` with an
    /// ephemeral port.
    ///
    /// # Errors
    /// [`std::io::Error`] when the loopback listener cannot be bound.
    pub async fn start(grants: GrantSet) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(serve(listener, grants));
        Ok(Self { addr, task })
    }

    /// Address providers should use as their HTTP(S) proxy.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Proxy URL for `HTTP_PROXY`/`HTTPS_PROXY` environment values.
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Stops accepting new tunnels. Established tunnels keep running
    /// until either side closes them.
    pub fn shutdown(self) {
        self.task.abort();
    }
}

async fn serve(listener: TcpListener, grants: GrantSet) {
    loop {
        match listener.accept().await {
            Ok((stream, _peer)) => {
                let grants = grants.clone();
                tokio::spawn(async move {
                    // A failed tunnel is the client's problem; the proxy
                    // itself keeps serving.
                    let _ = handle_connection(stream, &grants).await;
                });
            }
            Err(_) => {
                // Transient accept failure (e.g. fd exhaustion): back
                // off briefly instead of spinning.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn respond(stream: &mut TcpStream, status: &str) -> std::io::Result<()> {
    stream
        .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes())
        .await
}

async fn handle_connection(stream: TcpStream, grants: &GrantSet) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut head = Vec::new();
    // Read the request head line by line under a total byte cap.
    loop {
        let mut line = Vec::new();
        let read = tokio::time::timeout(IO_TIMEOUT, reader.read_until(b'\n', &mut line)).await;
        let Ok(Ok(n)) = read else {
            return Ok(());
        };
        if n == 0 {
            return Ok(());
        }
        head.extend_from_slice(&line);
        if head.len() > MAX_REQUEST_HEAD_BYTES {
            return respond(reader.get_mut(), "431 Request Header Fields Too Large").await;
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    let head_text = String::from_utf8_lossy(&head);
    let mut parts = head_text.split_whitespace();
    let (Some(method), Some(authority)) = (parts.next(), parts.next()) else {
        return respond(reader.get_mut(), "400 Bad Request").await;
    };
    if method != "CONNECT" {
        return respond(reader.get_mut(), "405 Method Not Allowed").await;
    }
    let Some((host, port)) = parse_authority(authority) else {
        return respond(reader.get_mut(), "400 Bad Request").await;
    };
    let Some(grant) = grants.network_grant_for(&host, port) else {
        return respond(reader.get_mut(), "403 Forbidden").await;
    };
    let allow_localhost = grant.allow_localhost;
    // Resolve here, validate every answer, then connect to the literal:
    // the name is never resolved twice.
    let resolved: Vec<SocketAddr> = match tokio::net::lookup_host((host.as_str(), port)).await {
        Ok(addrs) => addrs.collect(),
        Err(_) => return respond(reader.get_mut(), "502 Bad Gateway").await,
    };
    if resolved.is_empty() {
        return respond(reader.get_mut(), "502 Bad Gateway").await;
    }
    if resolved
        .iter()
        .any(|addr| !ip_allowed(addr.ip(), allow_localhost))
    {
        // One bad answer poisons the name: a rebinding resolver must not
        // get to pick which answer the connect uses.
        return respond(reader.get_mut(), "403 Forbidden").await;
    }
    let mut upstream = None;
    for candidate in &resolved {
        if let Ok(Ok(stream)) =
            tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(candidate)).await
        {
            upstream = Some(stream);
            break;
        }
    }
    let Some(mut upstream) = upstream else {
        return respond(reader.get_mut(), "502 Bad Gateway").await;
    };
    respond(reader.get_mut(), "200 Connection Established").await?;
    // Bytes pipelined after the request head may already sit in the
    // reader's buffer; forward them before tunnelling the rest.
    let pipelined = reader.buffer().to_vec();
    let mut client = reader.into_inner();
    if !pipelined.is_empty() {
        upstream.write_all(&pipelined).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

/// Parses a CONNECT authority `host:port` (bracketed IPv6 supported).
fn parse_authority(authority: &str) -> Option<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, port) = rest.split_once("]:")?;
        return Some((host.to_owned(), port.parse().ok()?));
    }
    let (host, port) = authority.rsplit_once(':')?;
    if host.is_empty() {
        return None;
    }
    Some((host.to_owned(), port.parse().ok()?))
}

/// Whether connecting to `ip` is allowed. Public addresses always are;
/// loopback only under an explicit localhost grant; everything
/// non-public (private, link-local, CGNAT, documentation, benchmarking,
/// multicast, reserved, unspecified) never is.
#[must_use]
pub fn ip_allowed(ip: IpAddr, allow_localhost: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_allowed(v4, allow_localhost),
        IpAddr::V6(v6) => ipv6_allowed(v6, allow_localhost),
    }
}

fn ipv4_allowed(ip: Ipv4Addr, allow_localhost: bool) -> bool {
    if ip.is_loopback() {
        return allow_localhost;
    }
    let [a, b, _, _] = ip.octets();
    let cgnat = a == 100 && (64..=127).contains(&b);
    let benchmarking = a == 198 && (18..=19).contains(&b);
    let reserved = a >= 240;
    !(ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || cgnat
        || benchmarking
        || reserved)
}

fn ipv6_allowed(ip: Ipv6Addr, allow_localhost: bool) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        // ::ffff:a.b.c.d must not smuggle a private IPv4 past the check.
        return ipv4_allowed(v4, allow_localhost);
    }
    if ip.is_loopback() {
        return allow_localhost;
    }
    let segments = ip.segments();
    let unique_local = segments[0] & 0xfe00 == 0xfc00;
    let link_local = segments[0] & 0xffc0 == 0xfe80;
    let documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
    !(ip.is_multicast() || ip.is_unspecified() || unique_local || link_local || documentation)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_policy_table() {
        let public: IpAddr = "93.184.216.34".parse().unwrap();
        assert!(ip_allowed(public, false));
        for raw in [
            "10.0.0.5",
            "172.16.0.5",
            "192.168.1.5",
            "169.254.1.5",
            "100.64.1.5",
            "192.0.2.5",
            "198.18.0.5",
            "240.0.0.5",
            "224.0.0.5",
            "0.0.0.0",
            "255.255.255.255",
        ] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!ip_allowed(ip, false), "{raw} must be blocked");
            assert!(!ip_allowed(ip, true), "{raw} blocked even with localhost");
        }
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(!ip_allowed(loopback, false));
        assert!(ip_allowed(loopback, true));
        for raw in [
            "::1",
            "fe80::1",
            "fd00::1",
            "2001:db8::1",
            "::ffff:192.168.1.5",
        ] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!ip_allowed(ip, false), "{raw} must be blocked");
        }
        assert!(ip_allowed("::1".parse().unwrap(), true));
        assert!(!ip_allowed("::ffff:127.0.0.1".parse().unwrap(), false));
        assert!(ip_allowed("2606:4700:4700::1111".parse().unwrap(), false));
    }

    #[test]
    fn authority_parsing() {
        assert_eq!(
            parse_authority("example.com:443"),
            Some(("example.com".to_owned(), 443))
        );
        assert_eq!(
            parse_authority("[::1]:8443"),
            Some(("::1".to_owned(), 8443))
        );
        assert_eq!(parse_authority("example.com"), None);
        assert_eq!(parse_authority(":443"), None);
    }
}
