//! Remote MCP over streamable HTTP with OAuth 2.1 (#109).
//!
//! Outbound only (ADR 0010): the single listening socket is the
//! loopback OAuth callback, bound for the duration of one
//! authorization. Tokens live in the OS keychain, never the
//! database. Local policy is never bypassed: remote tools are
//! discovered and called through the same executor path as local
//! MCP; this module is transport + authorization only.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Remote MCP failures, normalized at the boundary.
#[derive(Debug, thiserror::Error)]
pub enum RemoteMcpError {
    /// Bad URL or configuration.
    #[error("invalid_input: {0}")]
    Invalid(String),
    /// Authorization failed or was refused.
    #[error("permission_denied: {0}")]
    Auth(String),
    /// Transport/protocol failure; body never echoed.
    #[error("provider_unavailable: {0}")]
    Transport(String),
}

/// PKCE pair (RFC 7636, S256).
#[derive(Debug, Clone)]
pub struct Pkce {
    /// Secret verifier, sent only to the token endpoint.
    pub verifier: String,
    /// S256 challenge sent to the authorization endpoint.
    pub challenge: String,
}

/// Generates a PKCE pair from OS randomness.
#[must_use]
pub fn pkce() -> Pkce {
    let mut bytes = [0_u8; 32];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    Pkce {
        verifier,
        challenge,
    }
}

/// Random OAuth `state` value.
#[must_use]
pub fn oauth_state() -> String {
    let mut bytes = [0_u8; 16];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn url_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// Authorization URL for the authorization-code + PKCE flow.
#[must_use]
pub fn authorization_url(
    authorization_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
    resource: &str,
) -> String {
    format!(
        "{authorization_endpoint}?response_type=code&client_id={}&redirect_uri={}\
         &state={}&code_challenge={}&code_challenge_method=S256&resource={}",
        url_encode(client_id),
        url_encode(redirect_uri),
        url_encode(state),
        url_encode(challenge),
        url_encode(resource),
    )
}

/// Validates a remote MCP URL: https, or http on loopback only.
///
/// # Errors
/// [`RemoteMcpError::Invalid`] for non-https non-loopback URLs.
pub fn validate_remote_url(url: &str) -> Result<(), RemoteMcpError> {
    if url.starts_with("https://") {
        return Ok(());
    }
    if url.starts_with("http://127.0.0.1") || url.starts_with("http://localhost") {
        return Ok(());
    }
    Err(RemoteMcpError::Invalid(
        "remote MCP URL must be https (http only on loopback)".into(),
    ))
}

struct Endpoint {
    https: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<Endpoint, RemoteMcpError> {
    validate_remote_url(url)?;
    let (https, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else {
        (false, url.strip_prefix("http://").unwrap_or(url))
    };
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".to_owned()),
    };
    if authority.contains('@') {
        return Err(RemoteMcpError::Invalid(
            "URL must not contain credentials".into(),
        ));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => (
            host.to_owned(),
            port.parse()
                .map_err(|_| RemoteMcpError::Invalid("bad port".into()))?,
        ),
        _ => (authority.to_owned(), if https { 443 } else { 80 }),
    };
    Ok(Endpoint {
        https,
        host,
        port,
        path,
    })
}

/// One HTTP POST; returns (status, headers, body). No redirects:
/// a redirect from a registered endpoint is a refusal, not a hop.
#[allow(clippy::type_complexity)]
async fn http_post(
    url: &str,
    content_type: &str,
    body: &[u8],
    bearer: Option<&str>,
    session_id: Option<&str>,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), RemoteMcpError> {
    let endpoint = parse_url(url)?;
    let mut request = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: {content_type}\r\n\
         Accept: application/json, text/event-stream\r\nAccept-Encoding: identity\r\n\
         Connection: close\r\nContent-Length: {}\r\n",
        endpoint.path,
        endpoint.host,
        body.len()
    );
    if let Some(token) = bearer {
        use std::fmt::Write as _;
        let _ = write!(request, "Authorization: Bearer {token}\r\n");
    }
    if let Some(session) = session_id {
        use std::fmt::Write as _;
        let _ = write!(request, "Mcp-Session-Id: {session}\r\n");
    }
    request.push_str("\r\n");
    let mut bytes = request.into_bytes();
    bytes.extend_from_slice(body);
    let tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .map_err(|_| RemoteMcpError::Transport(format!("{} unreachable", endpoint.host)))?;
    let raw = if endpoint.https {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[allow(deprecated)]
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| RemoteMcpError::Transport("TLS versions unavailable".into()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let server_name = rustls::pki_types::ServerName::try_from(endpoint.host.clone())
            .map_err(|_| RemoteMcpError::Invalid("invalid TLS server name".into()))?;
        let mut stream = connector
            .connect(server_name, tcp)
            .await
            .map_err(|_| RemoteMcpError::Transport("TLS handshake failed".into()))?;
        stream
            .write_all(&bytes)
            .await
            .map_err(|_| RemoteMcpError::Transport("write failed".into()))?;
        Box::pin(read_all(&mut stream)).await?
    } else {
        let mut stream = tcp;
        stream
            .write_all(&bytes)
            .await
            .map_err(|_| RemoteMcpError::Transport("write failed".into()))?;
        Box::pin(read_all(&mut stream)).await?
    };
    parse_response(&raw)
}

async fn read_all<S: AsyncReadExt + Unpin>(stream: &mut S) -> Result<Vec<u8>, RemoteMcpError> {
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 16_384];
    loop {
        let read = stream
            .read(&mut buffer)
            .await
            .map_err(|_| RemoteMcpError::Transport("read failed".into()))?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buffer[..read]);
        if raw.len() > 8 * 1024 * 1024 {
            return Err(RemoteMcpError::Transport(
                "response exceeds size cap".into(),
            ));
        }
    }
    Ok(raw)
}

#[allow(clippy::type_complexity)]
fn parse_response(raw: &[u8]) -> Result<(u16, Vec<(String, String)>, Vec<u8>), RemoteMcpError> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| RemoteMcpError::Transport("malformed HTTP response".into()))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| RemoteMcpError::Transport("malformed HTTP status".into()))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let body = &raw[split + 4..];
    let chunked = headers
        .iter()
        .any(|(name, value)| name == "transfer-encoding" && value.contains("chunked"));
    let body = if chunked {
        decode_chunked(body)?
    } else {
        body.to_vec()
    };
    Ok((status, headers, body))
}

fn decode_chunked(body: &[u8]) -> Result<Vec<u8>, RemoteMcpError> {
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let line_end = rest
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| RemoteMcpError::Transport("malformed chunk".into()))?;
        let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..line_end]).trim(), 16)
            .map_err(|_| RemoteMcpError::Transport("malformed chunk size".into()))?;
        if size == 0 {
            break;
        }
        let start = line_end + 2;
        let end = start + size;
        if end > rest.len() {
            return Err(RemoteMcpError::Transport("truncated chunk".into()));
        }
        out.extend_from_slice(&rest[start..end]);
        rest = &rest[end + 2..];
    }
    Ok(out)
}

/// OAuth tokens from the token endpoint. Stored in the keychain
/// by the caller; never serialized into the database.
#[derive(Debug, Clone)]
pub struct OAuthTokens {
    /// Bearer access token.
    pub access_token: String,
    /// Refresh token, when issued.
    pub refresh_token: Option<String>,
    /// Lifetime in seconds, when reported.
    pub expires_in: Option<u64>,
}

/// Exchanges an authorization code for tokens (PKCE verifier).
///
/// # Errors
/// [`RemoteMcpError::Auth`] on refusal; body never echoed.
pub async fn exchange_code(
    token_endpoint: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
    resource: &str,
) -> Result<OAuthTokens, RemoteMcpError> {
    let body = format!(
        "grant_type=authorization_code&client_id={}&code={}&redirect_uri={}\
         &code_verifier={}&resource={}",
        url_encode(client_id),
        url_encode(code),
        url_encode(redirect_uri),
        url_encode(verifier),
        url_encode(resource),
    );
    token_request(token_endpoint, &body).await
}

/// Refreshes tokens with a refresh token.
///
/// # Errors
/// [`RemoteMcpError::Auth`] on refusal.
pub async fn refresh_tokens(
    token_endpoint: &str,
    client_id: &str,
    refresh_token: &str,
    resource: &str,
) -> Result<OAuthTokens, RemoteMcpError> {
    let body = format!(
        "grant_type=refresh_token&client_id={}&refresh_token={}&resource={}",
        url_encode(client_id),
        url_encode(refresh_token),
        url_encode(resource),
    );
    token_request(token_endpoint, &body).await
}

async fn token_request(token_endpoint: &str, body: &str) -> Result<OAuthTokens, RemoteMcpError> {
    let (status, _, response) = http_post(
        token_endpoint,
        "application/x-www-form-urlencoded",
        body.as_bytes(),
        None,
        None,
    )
    .await?;
    if !(200..300).contains(&status) {
        return Err(RemoteMcpError::Auth(format!(
            "token endpoint returned HTTP {status}"
        )));
    }
    let value: Value = serde_json::from_slice(&response)
        .map_err(|_| RemoteMcpError::Auth("token endpoint returned invalid JSON".into()))?;
    let access_token = value["access_token"]
        .as_str()
        .ok_or_else(|| RemoteMcpError::Auth("no access_token in response".into()))?
        .to_owned();
    Ok(OAuthTokens {
        access_token,
        refresh_token: value["refresh_token"].as_str().map(str::to_owned),
        expires_in: value["expires_in"].as_u64(),
    })
}

/// Waits for the loopback OAuth callback and returns the code.
/// Binds 127.0.0.1 on an ephemeral port; the caller builds the
/// redirect URI from the returned listener address first via
/// [`bind_callback`].
///
/// # Errors
/// [`RemoteMcpError::Auth`] on state mismatch, error parameter,
/// or timeout.
pub async fn wait_callback(
    listener: TcpListener,
    expected_state: &str,
) -> Result<String, RemoteMcpError> {
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(300), listener.accept())
        .await
        .map_err(|_| RemoteMcpError::Auth("authorization timed out".into()))?
        .map_err(|_| RemoteMcpError::Auth("callback accept failed".into()))?;
    let mut buffer = [0_u8; 8192];
    let read = stream
        .read(&mut buffer)
        .await
        .map_err(|_| RemoteMcpError::Auth("callback read failed".into()))?;
    let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
    let _ = stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 34\r\n\r\n\
              Veytron authorization received.",
        )
        .await;
    parse_callback(&request, expected_state)
}

/// Binds the loopback callback listener.
///
/// # Errors
/// [`RemoteMcpError::Auth`] when the bind fails.
pub async fn bind_callback() -> Result<(TcpListener, String), RemoteMcpError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| RemoteMcpError::Auth("could not bind loopback callback".into()))?;
    let port = listener
        .local_addr()
        .map_err(|_| RemoteMcpError::Auth("callback address unavailable".into()))?
        .port();
    Ok((listener, format!("http://127.0.0.1:{port}/callback")))
}

fn parse_callback(request: &str, expected_state: &str) -> Result<String, RemoteMcpError> {
    let target = request
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| RemoteMcpError::Auth("malformed callback".into()))?;
    let query = target.split_once('?').map_or("", |(_, q)| q);
    let mut code = None;
    let mut state = None;
    for pair in query.split('&') {
        if let Some((name, value)) = pair.split_once('=') {
            match name {
                "code" => code = Some(value.to_owned()),
                "state" => state = Some(value.to_owned()),
                "error" => {
                    return Err(RemoteMcpError::Auth(
                        "authorization server returned an error".into(),
                    ));
                }
                _ => {}
            }
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Err(RemoteMcpError::Auth("state mismatch; refusing".into()));
    }
    code.ok_or_else(|| RemoteMcpError::Auth("no code in callback".into()))
}

/// Streamable-HTTP MCP client: initialize, tools/list, tools/call.
pub struct RemoteMcpClient {
    url: String,
    bearer: Option<String>,
    session_id: Option<String>,
    next_id: u64,
}

impl RemoteMcpClient {
    /// New client for a registered remote server URL.
    #[must_use]
    pub fn new(url: String, bearer: Option<String>) -> Self {
        Self {
            url,
            bearer,
            session_id: None,
            next_id: 1,
        }
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value, RemoteMcpError> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let body = serde_json::to_vec(&payload).unwrap_or_default();
        let (status, headers, response) = http_post(
            &self.url,
            "application/json",
            &body,
            self.bearer.as_deref(),
            self.session_id.as_deref(),
        )
        .await?;
        if let Some((_, session)) = headers.iter().find(|(name, _)| name == "mcp-session-id") {
            self.session_id = Some(session.clone());
        }
        if status == 401 || status == 403 {
            return Err(RemoteMcpError::Auth(format!(
                "remote MCP returned HTTP {status}; re-authorize"
            )));
        }
        if !(200..300).contains(&status) {
            return Err(RemoteMcpError::Transport(format!(
                "remote MCP returned HTTP {status}"
            )));
        }
        parse_rpc(&response)
    }

    /// MCP initialize handshake + initialized notification.
    ///
    /// # Errors
    /// Transport/auth failures normalized.
    pub async fn initialize(&mut self) -> Result<Value, RemoteMcpError> {
        let result = self
            .rpc(
                "initialize",
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "veytron", "version": "0.1.0"},
                }),
            )
            .await?;
        let payload = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let body = serde_json::to_vec(&payload).unwrap_or_default();
        let _ = http_post(
            &self.url,
            "application/json",
            &body,
            self.bearer.as_deref(),
            self.session_id.as_deref(),
        )
        .await;
        Ok(result)
    }

    /// Lists remote tools.
    ///
    /// # Errors
    /// Transport/auth failures normalized.
    pub async fn list_tools(&mut self) -> Result<Value, RemoteMcpError> {
        self.rpc("tools/list", json!({})).await
    }

    /// Calls one remote tool.
    ///
    /// # Errors
    /// Transport/auth failures normalized.
    pub async fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> Result<Value, RemoteMcpError> {
        self.rpc("tools/call", json!({"name": name, "arguments": arguments}))
            .await
    }
}

fn parse_rpc(response: &[u8]) -> Result<Value, RemoteMcpError> {
    let text = String::from_utf8_lossy(response).into_owned();
    // Streamable HTTP may answer JSON or SSE; take the last data frame.
    let json_text = if text.trim_start().starts_with('{') {
        text.clone()
    } else {
        text.lines()
            .rev()
            .find_map(|line| line.strip_prefix("data:").map(str::trim))
            .unwrap_or_default()
            .to_owned()
    };
    let value: Value = serde_json::from_str(&json_text)
        .map_err(|_| RemoteMcpError::Transport("remote MCP returned invalid JSON".into()))?;
    if let Some(error) = value.get("error") {
        return Err(RemoteMcpError::Transport(format!(
            "remote MCP error {}",
            error["code"]
        )));
    }
    Ok(value["result"].clone())
}

/// Executor provider for one remote MCP server (#134): discovered
/// tools become `mcp.<server>.<tool>` offers at trust tier T3 and
/// run through the same executor/policy/journal path as local MCP.
pub struct RemoteMcpProvider {
    server_id: String,
    client: tokio::sync::Mutex<RemoteMcpClient>,
}

impl RemoteMcpProvider {
    /// New provider; call [`Self::discover`] before registering.
    #[must_use]
    pub fn new(server_id: String, url: String, bearer: Option<String>) -> Self {
        Self {
            server_id,
            client: tokio::sync::Mutex::new(RemoteMcpClient::new(url, bearer)),
        }
    }

    /// Initializes and builds offers from tools/list. Annotations
    /// are never security input: every remote tool is destructive
    /// side-effect, T3, ask-by-default through policy.
    ///
    /// # Errors
    /// Transport/auth failures normalized.
    pub async fn discover(&self) -> Result<Vec<veytron_runtime::ProviderOffer>, RemoteMcpError> {
        use veytron_core::{
            CapabilityDescriptor, CapabilityId, DataClassification, ErrorKind, Health, Idempotency,
            Lifecycle, ProviderId, SideEffect, Streaming, TrustTier,
        };
        let mut client = self.client.lock().await;
        client.initialize().await?;
        let tools = client.list_tools().await?;
        let mut offers = Vec::new();
        for tool in tools["tools"].as_array().cloned().unwrap_or_default() {
            let name = tool["name"].as_str().unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let capability_id = CapabilityId::parse(&format!("mcp.{}.{}", self.server_id, name))
                .map_err(|e| RemoteMcpError::Invalid(e.to_string()))?;
            offers.push(veytron_runtime::ProviderOffer {
                provider_id: ProviderId::new(format!("mcp-remote-{}", self.server_id))
                    .map_err(|e| RemoteMcpError::Invalid(e.to_string()))?,
                descriptor: CapabilityDescriptor {
                    id: capability_id,
                    version: semver::Version::new(1, 0, 0),
                    title: tool["title"]
                        .as_str()
                        .unwrap_or(name)
                        .chars()
                        .take(200)
                        .collect(),
                    description: format!(
                        "[untrusted remote MCP tool description] {}",
                        tool["description"].as_str().unwrap_or_default()
                    )
                    .chars()
                    .take(2000)
                    .collect(),
                    input_schema: tool["inputSchema"].clone(),
                    output_schema: json!({"type": "object"}),
                    side_effect: SideEffect::Destructive,
                    idempotency: Idempotency::NonIdempotent,
                    streaming: Streaming::None,
                    errors: vec![
                        ErrorKind::ToolError,
                        ErrorKind::ProviderUnavailable,
                        ErrorKind::PermissionDenied,
                        ErrorKind::Cancelled,
                    ],
                    timeout_ms: 120_000,
                    data_classification: DataClassification::Personal,
                    deprecated: false,
                    replaced_by: None,
                },
                trust_tier: TrustTier::T3,
                lifecycle: Lifecycle::Ready,
                health: Health::Healthy,
            });
        }
        Ok(offers)
    }
}

impl veytron_runtime::ProviderHandler for RemoteMcpProvider {
    fn invoke<'a>(
        &'a self,
        offer: &'a veytron_runtime::ProviderOffer,
        input: Value,
        _context: veytron_runtime::InvokeContext,
        _cancel: veytron_runtime::CancellationToken,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Value, veytron_runtime::ProviderError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let tool = offer
                .descriptor
                .id
                .as_str()
                .strip_prefix(&format!("mcp.{}.", self.server_id))
                .unwrap_or_default()
                .to_owned();
            let mut client = self.client.lock().await;
            let result = client.call_tool(&tool, input).await.map_err(|error| {
                veytron_runtime::ProviderError {
                    retry_after_ms: None,
                    kind: match error {
                        RemoteMcpError::Auth(_) => veytron_core::ErrorKind::PermissionDenied,
                        RemoteMcpError::Invalid(_) => veytron_core::ErrorKind::InvalidInput,
                        RemoteMcpError::Transport(_) => {
                            veytron_core::ErrorKind::ProviderUnavailable
                        }
                    },
                    message: error.to_string(),
                }
            })?;
            Ok(json!({"content": result["content"], "untrusted": true}))
        })
    }
}
