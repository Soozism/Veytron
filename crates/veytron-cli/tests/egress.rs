//! Egress proxy tests: allowlisted CONNECT tunneling works end to end,
//! everything else is refused before any upstream connection.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use veytron_cli::egress::EgressProxy;
use veytron_cli::host::{GrantSet, NetworkGrant};

async fn start_upstream() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let body = format!("upstream-saw: {}", request.lines().next().unwrap_or(""));
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

async fn connect_via_proxy(proxy: &EgressProxy, authority: &str) -> (String, TcpStream) {
    let mut stream = TcpStream::connect(proxy.addr()).await.unwrap();
    stream
        .write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0, "proxy closed during CONNECT response");
        head.push(byte[0]);
    }
    (String::from_utf8_lossy(&head).into_owned(), stream)
}

fn grants(domain: &str, port: u16, allow_localhost: bool) -> GrantSet {
    GrantSet {
        paths: Vec::new(),
        network: vec![NetworkGrant {
            domain: domain.to_owned(),
            port,
            allow_localhost,
        }],
    }
}

#[tokio::test]
async fn allowlisted_localhost_tunnels_end_to_end() {
    let upstream_port = start_upstream().await;
    let proxy = EgressProxy::start(grants("localhost", upstream_port, true))
        .await
        .unwrap();
    let (head, mut tunnel) = connect_via_proxy(&proxy, &format!("localhost:{upstream_port}")).await;
    assert!(head.contains("200"), "CONNECT refused: {head}");
    tunnel
        .write_all(b"GET /hello HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), tunnel.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.contains("upstream-saw: GET /hello"), "{response}");
    proxy.shutdown();
}

#[tokio::test]
async fn non_allowlisted_domain_denied() {
    let upstream_port = start_upstream().await;
    let proxy = EgressProxy::start(grants("localhost", upstream_port, true))
        .await
        .unwrap();
    let (head, _stream) = connect_via_proxy(&proxy, "example.com:443").await;
    assert!(head.contains("403"), "expected 403, got: {head}");
    // Right domain, wrong port is also denied.
    let (head, _stream) =
        connect_via_proxy(&proxy, &format!("localhost:{}", upstream_port + 1)).await;
    assert!(head.contains("403"), "expected 403, got: {head}");
    proxy.shutdown();
}

#[tokio::test]
async fn private_resolution_blocked_without_localhost_grant() {
    let upstream_port = start_upstream().await;
    // Domain is allowlisted, but it resolves to loopback and the grant
    // does not allow localhost: the resolved address must be blocked.
    let proxy = EgressProxy::start(grants("localhost", upstream_port, false))
        .await
        .unwrap();
    let (head, _stream) = connect_via_proxy(&proxy, &format!("localhost:{upstream_port}")).await;
    assert!(head.contains("403"), "expected 403, got: {head}");
    proxy.shutdown();

    // A raw private IP as the authority is blocked the same way.
    let proxy = EgressProxy::start(grants("127.0.0.1", upstream_port, false))
        .await
        .unwrap();
    let (head, _stream) = connect_via_proxy(&proxy, &format!("127.0.0.1:{upstream_port}")).await;
    assert!(head.contains("403"), "expected 403, got: {head}");
    proxy.shutdown();
}
