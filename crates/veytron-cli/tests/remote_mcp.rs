#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Remote MCP streamable HTTP + OAuth PKCE (#109) against a local
//! mock server: initialize, tools/list, tools/call, token exchange,
//! and URL validation.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn mock_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0_u8; 8192];
                loop {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&buffer).into_owned();
                    if let Some(split) = text.find("\r\n\r\n") {
                        let length: usize = text[..split]
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse().ok())
                            })
                            .unwrap_or(0);
                        if buffer.len() >= split + 4 + length {
                            break;
                        }
                    }
                }
                let request = String::from_utf8_lossy(&buffer).into_owned();
                let (body, extra) = if request.contains("/token") {
                    assert!(request.contains("code_verifier="));
                    assert!(request.contains("grant_type=authorization_code"));
                    (
                        r#"{"access_token":"at-1","refresh_token":"rt-1","expires_in":3600}"#
                            .to_owned(),
                        String::new(),
                    )
                } else if request.contains("notifications/initialized") {
                    ("{}".to_owned(), String::new())
                } else if request.contains("tools/list") {
                    assert!(
                        request.contains("authorization: bearer at-1")
                            || request.contains("Authorization: Bearer at-1")
                    );
                    (
                        r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo"}]}}"#
                            .to_owned(),
                        String::new(),
                    )
                } else if request.contains("tools/call") {
                    (
                        "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}}\n\n"
                            .to_owned(),
                        String::new(),
                    )
                } else {
                    (
                        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","serverInfo":{"name":"mock"}}}"#
                            .to_owned(),
                        "Mcp-Session-Id: sess-1\r\n".to_owned(),
                    )
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn remote_mcp_oauth_and_tools_roundtrip() {
    let base = mock_server().await;
    let pkce = veytron_cli::remote_mcp::pkce();
    assert!(!pkce.verifier.is_empty() && !pkce.challenge.is_empty());
    let auth_url = veytron_cli::remote_mcp::authorization_url(
        "https://auth.example/authorize",
        "veytron",
        "http://127.0.0.1:9/callback",
        "state1",
        &pkce.challenge,
        "https://mcp.example",
    );
    assert!(auth_url.contains("code_challenge_method=S256"));

    let tokens = veytron_cli::remote_mcp::exchange_code(
        &format!("{base}/token"),
        "veytron",
        "code1",
        "http://127.0.0.1:9/callback",
        &pkce.verifier,
        &base,
    )
    .await
    .unwrap();
    assert_eq!(tokens.access_token, "at-1");
    assert_eq!(tokens.refresh_token.as_deref(), Some("rt-1"));

    let mut client = veytron_cli::remote_mcp::RemoteMcpClient::new(
        format!("{base}/mcp"),
        Some(tokens.access_token),
    );
    let server = client.initialize().await.unwrap();
    assert_eq!(server["serverInfo"]["name"], "mock");
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools["tools"][0]["name"], "echo");
    let called = client
        .call_tool("echo", serde_json::json!({"text": "hi"}))
        .await
        .unwrap();
    assert_eq!(called["content"][0]["text"], "hi");

    assert!(veytron_cli::remote_mcp::validate_remote_url("http://example.com/mcp").is_err());
    assert!(veytron_cli::remote_mcp::validate_remote_url("https://example.com/mcp").is_ok());
}
