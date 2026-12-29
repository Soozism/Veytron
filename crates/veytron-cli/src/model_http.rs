//! Minimal HTTP/1.1 + TLS client for model providers and the
//! OpenAI-compatible / Ollama wire formats (issues #22/#23).
//!
//! Deliberately narrow: one JSON POST, no redirects, no compression,
//! response size capped, errors normalized and masked. TLS uses
//! rustls with `WebPKI` roots; plain HTTP is only possible to loopback
//! endpoints (enforced by provider config validation), so an API key
//! never crosses the network unencrypted. Streaming responses (SSE
//! for OpenAI-compatible, NDJSON for Ollama) are assembled into the
//! same final result with a chunk count.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use veytron_core::ErrorKind;
use veytron_runtime::{
    CancellationToken, ChatMessage, ChatRequest, ModelError, ModelProviderConfig,
    ModelProviderKind, ModelTrait, SecretValue, TokenUsage, ToolCall,
};

/// Response body cap; a provider streaming more is cut off.
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Parsed provider endpoint.
#[derive(Debug, Clone)]
struct Endpoint {
    https: bool,
    host: String,
    port: u16,
    path_prefix: String,
}

fn parse_endpoint(base_url: &str) -> Result<Endpoint, ModelError> {
    let (https, rest) = if let Some(rest) = base_url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = base_url.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err(ModelError::InvalidConfig(format!(
            "base_url {base_url:?} must start with http:// or https://"
        )));
    };
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, String::new()),
    };
    if authority.contains('@') {
        return Err(ModelError::InvalidConfig(
            "base_url must not contain credentials".into(),
        ));
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (host, rest) = stripped
            .split_once(']')
            .ok_or_else(|| ModelError::InvalidConfig("base_url IPv6 host is malformed".into()))?;
        let port = rest
            .strip_prefix(':')
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(if https { 443 } else { 80 });
        (host.to_owned(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) if port.parse::<u16>().is_ok() => {
                (host.to_owned(), port.parse().unwrap_or(443))
            }
            _ => (authority.to_owned(), if https { 443 } else { 80 }),
        }
    };
    if host.is_empty() {
        return Err(ModelError::InvalidConfig("base_url host is empty".into()));
    }
    Ok(Endpoint {
        https,
        host,
        port,
        path_prefix: path.trim_end_matches('/').to_owned(),
    })
}

/// Encodes a capability id as a provider function name. `OpenAI`
/// function names allow only `[A-Za-z0-9_-]`, so `.` and `_` are
/// escaped reversibly.
#[must_use]
pub fn encode_tool_name(capability_id: &str) -> String {
    capability_id.replace('_', "_u").replace('.', "_d")
}

/// Decodes a provider function name back to a capability id.
#[must_use]
pub fn decode_tool_name(name: &str) -> String {
    let mut decoded = String::with_capacity(name.len());
    let mut chars = name.chars();
    while let Some(ch) = chars.next() {
        if ch == '_' {
            match chars.next() {
                Some('d') => decoded.push('.'),
                Some('u') | None => decoded.push('_'),
                Some(other) => {
                    decoded.push('_');
                    decoded.push(other);
                }
            }
        } else {
            decoded.push(ch);
        }
    }
    decoded
}

fn openai_messages(messages: &[ChatMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let mut value = json!({
                "role": message.role,
                "content": message.content,
            });
            if !message.tool_calls.is_empty() {
                value["tool_calls"] = Value::Array(
                    message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": encode_tool_name(&call.name),
                                    "arguments": call.arguments.to_string(),
                                },
                            })
                        })
                        .collect(),
                );
            }
            if let Some(tool_call_id) = &message.tool_call_id {
                value["tool_call_id"] = Value::String(tool_call_id.clone());
            }
            value
        })
        .collect()
}

fn ollama_messages(messages: &[ChatMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            // Ollama has no tool_call_id; tool results use role tool.
            let mut value = json!({
                "role": message.role,
                "content": message.content,
            });
            if !message.tool_calls.is_empty() {
                value["tool_calls"] = Value::Array(
                    message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "function": {
                                    "name": encode_tool_name(&call.name),
                                    "arguments": call.arguments,
                                },
                            })
                        })
                        .collect(),
                );
            }
            value
        })
        .collect()
}

fn tools_json(request: &ChatRequest) -> Vec<Value> {
    request
        .tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": encode_tool_name(&tool.name),
                    "description": tool.description,
                    "parameters": tool.input_schema,
                },
            })
        })
        .collect()
}

/// Assembled provider reply before routing/accounting is attached.
#[derive(Debug, Clone)]
pub struct ProviderReply {
    /// Assistant text.
    pub text: String,
    /// Structured tool calls (names decoded to capability ids).
    pub tool_calls: Vec<ToolCall>,
    /// Token usage reported by the provider.
    pub usage: TokenUsage,
    /// Finish reason, when reported.
    pub finish_reason: Option<String>,
    /// Streamed chunks assembled.
    pub streamed_chunks: u64,
}

/// Executes one chat call against the routed provider. The secret, when
/// present, is used only for the Authorization header and is scrubbed
/// from any error text.
///
/// # Errors
/// Normalized [`ModelError`]; raw provider bodies are never returned.
#[allow(clippy::too_many_lines)]
pub async fn chat(
    provider: &ModelProviderConfig,
    model: &ModelTrait,
    request: &ChatRequest,
    secret: Option<&SecretValue>,
    deadline: Duration,
    cancel: CancellationToken,
) -> Result<ProviderReply, ModelError> {
    let endpoint = parse_endpoint(&provider.base_url)?;
    let (path, payload) = match provider.kind {
        ModelProviderKind::OpenAiCompatible => {
            let mut payload = json!({
                "model": model.model,
                "messages": openai_messages(&request.messages),
                "max_tokens": request.max_output_tokens,
                "stream": request.stream,
            });
            if !request.tools.is_empty() {
                payload["tools"] = Value::Array(tools_json(request));
            }
            if request.stream {
                payload["stream_options"] = json!({"include_usage": true});
            }
            (
                format!("{}/chat/completions", endpoint.path_prefix),
                payload,
            )
        }
        ModelProviderKind::Anthropic => (
            format!("{}/v1/messages", endpoint.path_prefix),
            anthropic_payload(request, &model.model),
        ),
        ModelProviderKind::Cohere => (
            format!("{}/v2/chat", endpoint.path_prefix),
            cohere_payload(request, &model.model),
        ),
        ModelProviderKind::Gemini => (
            format!(
                "{}/v1beta/models/{}:generateContent",
                endpoint.path_prefix, model.model
            ),
            gemini_payload(request),
        ),
        ModelProviderKind::Bedrock => (
            format!("{}/model/{}/converse", endpoint.path_prefix, model.model),
            bedrock_payload(request),
        ),
        // Vertex base_url carries project/location/publisher prefix:
        // https://{region}-aiplatform.googleapis.com/v1/projects/{p}/
        // locations/{region}/publishers/google/models
        ModelProviderKind::Vertex => (
            format!("{}/{}:generateContent", endpoint.path_prefix, model.model),
            gemini_payload(request),
        ),
        ModelProviderKind::Ollama => {
            let mut payload = json!({
                "model": model.model,
                "messages": ollama_messages(&request.messages),
                "stream": request.stream,
                "options": {"num_predict": request.max_output_tokens},
            });
            if !request.tools.is_empty() {
                payload["tools"] = Value::Array(tools_json(request));
            }
            (format!("{}/api/chat", endpoint.path_prefix), payload)
        }
    };
    let body = serde_json::to_vec(&payload).unwrap_or_default();
    let extra_headers: Vec<(String, String)> = match (provider.kind, secret) {
        (ModelProviderKind::Bedrock, Some(secret)) => {
            bedrock_headers(&endpoint.host, &path, &body, secret)?
        }
        (ModelProviderKind::Vertex, Some(secret)) => {
            let token = vertex_access_token(secret, deadline, cancel.clone()).await?;
            vec![("Authorization".to_owned(), format!("Bearer {token}"))]
        }
        _ => Vec::new(),
    };
    let raw = tokio::select! {
        result = tokio::time::timeout(deadline, http_post(&endpoint, &path, &body, secret, provider.kind, &extra_headers)) => {
            result.map_err(|_| ModelError::Provider {
                kind: ErrorKind::Timeout,
                message: "model provider call timed out".into(),
            })?
        }
        () = cancel.cancelled() => {
            return Err(ModelError::Provider {
                kind: ErrorKind::Cancelled,
                message: "model provider call cancelled".into(),
            });
        }
    }?;
    let (status, response_body) = raw;
    if !(200..300).contains(&status) {
        let kind = match status {
            401 | 403 => ErrorKind::PermissionDenied,
            404 => ErrorKind::ModelUnavailable,
            429 => ErrorKind::RateLimited,
            408 => ErrorKind::Timeout,
            _ => ErrorKind::ProviderUnavailable,
        };
        // Status only: the body may echo request data or credentials.
        return Err(ModelError::Provider {
            kind,
            message: format!("model provider {} returned HTTP {status}", provider.id),
        });
    }
    let text = String::from_utf8_lossy(&response_body).into_owned();
    let text = match secret {
        Some(secret) => secret.scrub(&text),
        None => text,
    };
    match provider.kind {
        ModelProviderKind::OpenAiCompatible => {
            if request.stream {
                parse_openai_stream(&text)
            } else {
                parse_openai_reply(&text)
            }
        }
        ModelProviderKind::Gemini => parse_gemini_reply(&text),
        ModelProviderKind::Anthropic => parse_anthropic_reply(&text),
        ModelProviderKind::Cohere => parse_cohere_reply(&text),
        ModelProviderKind::Bedrock => parse_bedrock_reply(&text),
        ModelProviderKind::Vertex => parse_gemini_reply(&text),
        ModelProviderKind::Ollama => {
            if request.stream {
                parse_ollama_stream(&text)
            } else {
                parse_ollama_reply(&text)
            }
        }
    }
}

async fn http_post(
    endpoint: &Endpoint,
    path: &str,
    body: &[u8],
    secret: Option<&SecretValue>,
    kind: ModelProviderKind,
    extra_headers: &[(String, String)],
) -> Result<(u16, Vec<u8>), ModelError> {
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nAccept-Encoding: identity\r\n\
         Connection: close\r\nContent-Length: {}\r\n",
        endpoint.host,
        body.len()
    );
    {
        use std::fmt::Write as _;
        for (name, value) in extra_headers {
            let _ = write!(request, "{name}: {value}\r\n");
        }
    }
    if let Some(secret) = secret
        && !matches!(kind, ModelProviderKind::Bedrock | ModelProviderKind::Vertex)
    {
        use std::fmt::Write as _;
        if kind == ModelProviderKind::Gemini {
            let _ = write!(request, "x-goog-api-key: {}\r\n", secret.expose());
        } else if kind == ModelProviderKind::Anthropic {
            let _ = write!(
                request,
                "x-api-key: {}\r\nanthropic-version: 2023-06-01\r\n",
                secret.expose()
            );
        } else {
            let _ = write!(request, "Authorization: Bearer {}\r\n", secret.expose());
        }
    }
    request.push_str("\r\n");
    let mut bytes = request.into_bytes();
    bytes.extend_from_slice(body);

    let tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .map_err(|_| ModelError::Provider {
            kind: ErrorKind::ProviderUnavailable,
            message: format!(
                "model provider {}:{} is unreachable",
                endpoint.host, endpoint.port
            ),
        })?;
    let raw = if endpoint.https {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        // ring provider: no post-quantum requirement for model
        // endpoints, and it avoids a native build toolchain.
        #[allow(deprecated)]
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| ModelError::InvalidConfig("TLS protocol versions unavailable".into()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let server_name = rustls::pki_types::ServerName::try_from(endpoint.host.clone())
            .map_err(|_| ModelError::InvalidConfig("invalid TLS server name".into()))?;
        let mut stream =
            connector
                .connect(server_name, tcp)
                .await
                .map_err(|_| ModelError::Provider {
                    kind: ErrorKind::ProviderUnavailable,
                    message: "model provider TLS handshake failed".into(),
                })?;
        stream.write_all(&bytes).await.map_err(io_error)?;
        Box::pin(read_response(&mut stream)).await?
    } else {
        let mut stream = tcp;
        stream.write_all(&bytes).await.map_err(io_error)?;
        Box::pin(read_response(&mut stream)).await?
    };
    parse_http_response(&raw)
}

fn io_error(_error: std::io::Error) -> ModelError {
    ModelError::Provider {
        kind: ErrorKind::ProviderUnavailable,
        message: "model provider connection failed".into(),
    }
}

async fn read_response<S: AsyncReadExt + Unpin>(stream: &mut S) -> Result<Vec<u8>, ModelError> {
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 16_384];
    loop {
        let read = stream.read(&mut buffer).await.map_err(io_error)?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buffer[..read]);
        if raw.len() > MAX_RESPONSE_BYTES {
            return Err(ModelError::Provider {
                kind: ErrorKind::InvalidOutput,
                message: "model provider response exceeds size cap".into(),
            });
        }
    }
    Ok(raw)
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>), ModelError> {
    let split = find_subslice(raw, b"\r\n\r\n").ok_or_else(|| ModelError::Provider {
        kind: ErrorKind::InvalidOutput,
        message: "model provider returned a malformed HTTP response".into(),
    })?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| ModelError::Provider {
            kind: ErrorKind::InvalidOutput,
            message: "model provider returned a malformed HTTP status".into(),
        })?;
    let body = &raw[split + 4..];
    let chunked = head.lines().any(|line| {
        line.to_ascii_lowercase().starts_with("transfer-encoding:")
            && line.to_ascii_lowercase().contains("chunked")
    });
    if chunked {
        Ok((status, decode_chunked(body)?))
    } else {
        Ok((status, body.to_vec()))
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn decode_chunked(body: &[u8]) -> Result<Vec<u8>, ModelError> {
    let mut decoded = Vec::new();
    let mut rest = body;
    loop {
        let line_end = find_subslice(rest, b"\r\n").ok_or_else(|| ModelError::Provider {
            kind: ErrorKind::InvalidOutput,
            message: "malformed chunked response".into(),
        })?;
        let size_text = String::from_utf8_lossy(&rest[..line_end]).into_owned();
        let size = usize::from_str_radix(size_text.trim().split(';').next().unwrap_or("0"), 16)
            .map_err(|_| ModelError::Provider {
                kind: ErrorKind::InvalidOutput,
                message: "malformed chunk size".into(),
            })?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        if rest.len() < size {
            return Err(ModelError::Provider {
                kind: ErrorKind::InvalidOutput,
                message: "truncated chunked response".into(),
            });
        }
        decoded.extend_from_slice(&rest[..size]);
        rest = &rest[size..];
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        }
    }
    Ok(decoded)
}

fn invalid_output(message: &str) -> ModelError {
    ModelError::Provider {
        kind: ErrorKind::InvalidOutput,
        message: message.into(),
    }
}

fn parse_tool_calls(value: Option<&Value>) -> Result<Vec<ToolCall>, ModelError> {
    let Some(calls) = value.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut parsed = Vec::new();
    for (index, call) in calls.iter().enumerate() {
        let function = call.get("function").unwrap_or(call);
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_output("tool call without a name"))?;
        let arguments = match function.get("arguments") {
            Some(Value::String(text)) => serde_json::from_str(text)
                .map_err(|_| invalid_output("tool call arguments are not valid JSON"))?,
            Some(other) => other.clone(),
            None => json!({}),
        };
        parsed.push(ToolCall {
            id: call
                .get("id")
                .and_then(Value::as_str)
                .map_or_else(|| format!("call-{index}"), str::to_owned),
            name: decode_tool_name(name),
            arguments,
        });
    }
    Ok(parsed)
}

fn parse_openai_reply(text: &str) -> Result<ProviderReply, ModelError> {
    let value: Value =
        serde_json::from_str(text).map_err(|_| invalid_output("provider reply is not JSON"))?;
    let choice = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| invalid_output("provider reply has no choices"))?;
    let message = choice
        .get("message")
        .ok_or_else(|| invalid_output("provider reply has no message"))?;
    Ok(ProviderReply {
        text: message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        tool_calls: parse_tool_calls(message.get("tool_calls"))?,
        usage: TokenUsage {
            input_tokens: value
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            output_tokens: value
                .pointer("/usage/completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        },
        finish_reason: choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_owned),
        streamed_chunks: 0,
    })
}

fn parse_openai_stream(text: &str) -> Result<ProviderReply, ModelError> {
    let mut content = String::new();
    let mut calls: std::collections::BTreeMap<usize, (String, String, String)> =
        std::collections::BTreeMap::new();
    let mut usage = TokenUsage::default();
    let mut finish_reason = None;
    let mut chunks: u64 = 0;
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" || data.is_empty() {
            continue;
        }
        let value: Value =
            serde_json::from_str(data).map_err(|_| invalid_output("streamed chunk is not JSON"))?;
        chunks += 1;
        if let Some(prompt) = value
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_u64)
        {
            usage.input_tokens = prompt;
        }
        if let Some(completion) = value
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_u64)
        {
            usage.output_tokens = completion;
        }
        let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            continue;
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            finish_reason = Some(reason.to_owned());
        }
        let Some(delta) = choice.get("delta") else {
            continue;
        };
        if let Some(part) = delta.get("content").and_then(Value::as_str) {
            content.push_str(part);
        }
        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in tool_calls {
                let index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|value| usize::try_from(value).ok())
                    .unwrap_or(0);
                let entry = calls.entry(index).or_default();
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    id.clone_into(&mut entry.0);
                }
                if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                    entry.1.push_str(name);
                }
                if let Some(arguments) = call.pointer("/function/arguments").and_then(Value::as_str)
                {
                    entry.2.push_str(arguments);
                }
            }
        }
    }
    let mut tool_calls = Vec::new();
    for (index, (id, name, arguments)) in calls {
        tool_calls.push(ToolCall {
            id: if id.is_empty() {
                format!("call-{index}")
            } else {
                id
            },
            name: decode_tool_name(&name),
            arguments: if arguments.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&arguments)
                    .map_err(|_| invalid_output("streamed tool arguments are not valid JSON"))?
            },
        });
    }
    Ok(ProviderReply {
        text: content,
        tool_calls,
        usage,
        finish_reason,
        streamed_chunks: chunks,
    })
}

fn parse_ollama_reply(text: &str) -> Result<ProviderReply, ModelError> {
    let value: Value =
        serde_json::from_str(text).map_err(|_| invalid_output("ollama reply is not JSON"))?;
    ollama_reply_from(&value, 0)
}

fn ollama_reply_from(value: &Value, chunks: u64) -> Result<ProviderReply, ModelError> {
    let message = value
        .get("message")
        .ok_or_else(|| invalid_output("ollama reply has no message"))?;
    Ok(ProviderReply {
        text: message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        tool_calls: parse_tool_calls(message.get("tool_calls"))?,
        usage: TokenUsage {
            input_tokens: value
                .get("prompt_eval_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            output_tokens: value.get("eval_count").and_then(Value::as_u64).unwrap_or(0),
        },
        finish_reason: value
            .get("done_reason")
            .and_then(Value::as_str)
            .map(str::to_owned),
        streamed_chunks: chunks,
    })
}

fn parse_ollama_stream(text: &str) -> Result<ProviderReply, ModelError> {
    let mut content = String::new();
    let mut last: Option<Value> = None;
    let mut chunks: u64 = 0;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let value: Value = serde_json::from_str(line)
            .map_err(|_| invalid_output("ollama stream line is not JSON"))?;
        chunks += 1;
        if let Some(part) = value.pointer("/message/content").and_then(Value::as_str) {
            content.push_str(part);
        }
        last = Some(value);
    }
    let last = last.ok_or_else(|| invalid_output("ollama stream was empty"))?;
    let mut reply = ollama_reply_from(&last, chunks)?;
    reply.text = content;
    Ok(reply)
}

/// One JSON POST to a provider path with the same error masking as
/// chat. Returns the parsed JSON body.
///
/// # Errors
/// Normalized [`ModelError`]; raw provider bodies are never returned.
async fn post_json(
    provider: &ModelProviderConfig,
    path_suffix: &str,
    payload: &Value,
    secret: Option<&SecretValue>,
    deadline: Duration,
    cancel: CancellationToken,
) -> Result<Value, ModelError> {
    let endpoint = parse_endpoint(&provider.base_url)?;
    let path = format!("{}{path_suffix}", endpoint.path_prefix);
    let body = serde_json::to_vec(payload).unwrap_or_default();
    let raw = tokio::select! {
        result = tokio::time::timeout(deadline, http_post(&endpoint, &path, &body, secret, provider.kind, &[])) => {
            result.map_err(|_| ModelError::Provider {
                kind: ErrorKind::Timeout,
                message: "model provider call timed out".into(),
            })?
        }
        () = cancel.cancelled() => {
            return Err(ModelError::Provider {
                kind: ErrorKind::Cancelled,
                message: "model provider call cancelled".into(),
            });
        }
    }?;
    let (status, response_body) = raw;
    if !(200..300).contains(&status) {
        let kind = match status {
            401 | 403 => ErrorKind::PermissionDenied,
            404 => ErrorKind::ModelUnavailable,
            429 => ErrorKind::RateLimited,
            408 => ErrorKind::Timeout,
            _ => ErrorKind::ProviderUnavailable,
        };
        return Err(ModelError::Provider {
            kind,
            message: format!("model provider {} returned HTTP {status}", provider.id),
        });
    }
    let text = String::from_utf8_lossy(&response_body).into_owned();
    let text = match secret {
        Some(secret) => secret.scrub(&text),
        None => text,
    };
    serde_json::from_str(&text).map_err(|_| ModelError::Provider {
        kind: ErrorKind::InvalidOutput,
        message: "model provider returned invalid JSON".into(),
    })
}

/// `llm.embed`: embeddings for one or more texts. OpenAI-compatible
/// `/embeddings`, Ollama `/api/embed`.
///
/// # Errors
/// Normalized [`ModelError`].
pub async fn embed(
    provider: &ModelProviderConfig,
    model: &ModelTrait,
    texts: &[String],
    secret: Option<&SecretValue>,
    deadline: Duration,
    cancel: CancellationToken,
) -> Result<Value, ModelError> {
    let (path, payload) = match provider.kind {
        ModelProviderKind::OpenAiCompatible => {
            ("/embeddings", json!({"model": model.model, "input": texts}))
        }
        ModelProviderKind::Ollama => ("/api/embed", json!({"model": model.model, "input": texts})),
        ModelProviderKind::Anthropic
        | ModelProviderKind::Cohere
        | ModelProviderKind::Bedrock
        | ModelProviderKind::Vertex => ("/embed", json!({"model": model.model, "input": texts})),
        ModelProviderKind::Gemini => (
            // Path is rebuilt below; batchEmbedContents is model-scoped.
            "/v1beta/models",
            json!({"requests": texts.iter().map(|text| json!({
                "model": format!("models/{}", model.model),
                "content": {"parts": [{"text": text}]},
            })).collect::<Vec<_>>()}),
        ),
    };
    let path_owned;
    let path = if provider.kind == ModelProviderKind::Gemini {
        path_owned = format!("/v1beta/models/{}:batchEmbedContents", model.model);
        path_owned.as_str()
    } else {
        path
    };
    let reply = post_json(provider, path, &payload, secret, deadline, cancel).await?;
    let embeddings: Vec<Value> = match provider.kind {
        ModelProviderKind::OpenAiCompatible => reply["data"]
            .as_array()
            .map(|rows| rows.iter().map(|row| row["embedding"].clone()).collect())
            .unwrap_or_default(),
        ModelProviderKind::Ollama => reply["embeddings"].as_array().cloned().unwrap_or_default(),
        ModelProviderKind::Anthropic
        | ModelProviderKind::Cohere
        | ModelProviderKind::Bedrock
        | ModelProviderKind::Vertex => Vec::new(),
        ModelProviderKind::Gemini => reply["embeddings"]
            .as_array()
            .map(|rows| rows.iter().map(|row| row["values"].clone()).collect())
            .unwrap_or_default(),
    };
    if embeddings.len() != texts.len() || embeddings.iter().any(|e| !e.is_array()) {
        return Err(ModelError::Provider {
            kind: ErrorKind::InvalidOutput,
            message: "embedding provider returned a malformed result".into(),
        });
    }
    let dimensions = embeddings
        .first()
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    Ok(json!({
        "embeddings": embeddings,
        "dimensions": dimensions,
        "model": model.model,
        "provider_id": provider.id,
        "usage": reply.get("usage").cloned().unwrap_or_else(|| json!({})),
    }))
}

/// `llm.vision`: one image (data URL or https URL) plus a prompt,
/// through chat completions with an image part (OpenAI-compatible)
/// or Ollama `images` (base64 without the data-URL prefix).
///
/// # Errors
/// Normalized [`ModelError`].
pub async fn vision(
    provider: &ModelProviderConfig,
    model: &ModelTrait,
    prompt: &str,
    image: &str,
    secret: Option<&SecretValue>,
    deadline: Duration,
    cancel: CancellationToken,
) -> Result<Value, ModelError> {
    let (path, payload) = match provider.kind {
        ModelProviderKind::OpenAiCompatible => (
            "/chat/completions",
            json!({
                "model": model.model,
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "text", "text": prompt},
                        {"type": "image_url", "image_url": {"url": image}},
                    ],
                }],
            }),
        ),
        ModelProviderKind::Anthropic
        | ModelProviderKind::Cohere
        | ModelProviderKind::Bedrock
        | ModelProviderKind::Vertex => (
            "/chat/completions",
            json!({"model": model.model, "messages": []}),
        ),
        ModelProviderKind::Gemini => {
            let (mime, base64) = image
                .strip_prefix("data:")
                .and_then(|rest| rest.split_once(";base64,"))
                .unwrap_or(("image/png", image));
            (
                // Model-scoped path rebuilt by caller convention below.
                "/v1beta/models",
                json!({"contents": [{"role": "user", "parts": [
                    {"text": prompt},
                    {"inlineData": {"mimeType": mime, "data": base64}},
                ]}]}),
            )
        }
        ModelProviderKind::Ollama => {
            let base64 = image.split_once("base64,").map_or(image, |(_, rest)| rest);
            (
                "/api/chat",
                json!({
                    "model": model.model,
                    "stream": false,
                    "messages": [{
                        "role": "user",
                        "content": prompt,
                        "images": [base64],
                    }],
                }),
            )
        }
    };
    let path_owned;
    let path = if provider.kind == ModelProviderKind::Gemini {
        path_owned = format!("/v1beta/models/{}:generateContent", model.model);
        path_owned.as_str()
    } else {
        path
    };
    let reply = post_json(provider, path, &payload, secret, deadline, cancel).await?;
    let gemini_text;
    let text = match provider.kind {
        ModelProviderKind::OpenAiCompatible => reply["choices"][0]["message"]["content"].as_str(),
        ModelProviderKind::Ollama => reply["message"]["content"].as_str(),
        ModelProviderKind::Anthropic
        | ModelProviderKind::Cohere
        | ModelProviderKind::Bedrock
        | ModelProviderKind::Vertex => None,
        ModelProviderKind::Gemini => {
            gemini_text = reply["candidates"][0]["content"]["parts"]
                .as_array()
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| part["text"].as_str())
                        .collect::<String>()
                })
                .unwrap_or_default();
            if gemini_text.is_empty() {
                None
            } else {
                Some(gemini_text.as_str())
            }
        }
    }
    .ok_or_else(|| ModelError::Provider {
        kind: ErrorKind::InvalidOutput,
        message: "vision provider returned no text".into(),
    })?;
    Ok(json!({
        "text": text,
        "model": model.model,
        "provider_id": provider.id,
        "usage": reply.get("usage").cloned().unwrap_or_else(|| json!({})),
    }))
}

/// `llm.transcribe`: base64 audio to text. OpenAI-compatible
/// providers take a multipart upload; the body is built here with a
/// fixed boundary. Ollama has no transcription endpoint, so it is
/// refused as unavailable instead of faked.
///
/// # Errors
/// Normalized [`ModelError`].
pub async fn transcribe(
    provider: &ModelProviderConfig,
    model: &ModelTrait,
    audio_base64: &str,
    filename: &str,
    secret: Option<&SecretValue>,
    deadline: Duration,
    cancel: CancellationToken,
) -> Result<Value, ModelError> {
    if provider.kind != ModelProviderKind::OpenAiCompatible {
        return Err(ModelError::Provider {
            kind: ErrorKind::ModelUnavailable,
            message: "Ollama has no transcription endpoint".into(),
        });
    }
    let audio = base64::engine::general_purpose::STANDARD
        .decode(audio_base64)
        .map_err(|_| ModelError::InvalidConfig("audio_base64 is not valid base64".into()))?;
    if audio.len() > 25 * 1024 * 1024 {
        return Err(ModelError::InvalidConfig(
            "audio exceeds the 25 MiB transcription cap".into(),
        ));
    }
    let safe_name: String = filename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let safe_name = if safe_name.is_empty() {
        "audio.wav".to_owned()
    } else {
        safe_name
    };
    let boundary = "veytron-transcribe-boundary";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{}\r\n",
            model.model
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"{safe_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&audio);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let endpoint = parse_endpoint(&provider.base_url)?;
    let path = format!("{}/audio/transcriptions", endpoint.path_prefix);
    let raw = tokio::select! {
        result = tokio::time::timeout(
            deadline,
            http_post_multipart(&endpoint, &path, &body, boundary, secret),
        ) => {
            result.map_err(|_| ModelError::Provider {
                kind: ErrorKind::Timeout,
                message: "model provider call timed out".into(),
            })?
        }
        () = cancel.cancelled() => {
            return Err(ModelError::Provider {
                kind: ErrorKind::Cancelled,
                message: "model provider call cancelled".into(),
            });
        }
    }?;
    let (status, response_body) = raw;
    if !(200..300).contains(&status) {
        return Err(ModelError::Provider {
            kind: ErrorKind::ProviderUnavailable,
            message: format!("model provider {} returned HTTP {status}", provider.id),
        });
    }
    let text = String::from_utf8_lossy(&response_body).into_owned();
    let text = match secret {
        Some(secret) => secret.scrub(&text),
        None => text,
    };
    let reply: Value = serde_json::from_str(&text).map_err(|_| ModelError::Provider {
        kind: ErrorKind::InvalidOutput,
        message: "transcription provider returned invalid JSON".into(),
    })?;
    let transcript = reply["text"].as_str().ok_or_else(|| ModelError::Provider {
        kind: ErrorKind::InvalidOutput,
        message: "transcription provider returned no text".into(),
    })?;
    Ok(json!({
        "text": transcript,
        "model": model.model,
        "provider_id": provider.id,
    }))
}

async fn http_post_multipart(
    endpoint: &Endpoint,
    path: &str,
    body: &[u8],
    boundary: &str,
    secret: Option<&SecretValue>,
) -> Result<(u16, Vec<u8>), ModelError> {
    // Reuse the JSON transport by swapping the content type through
    // a thin wrapper: build the request here, same TLS/loopback rules.
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: multipart/form-data; \
         boundary={boundary}\r\nAccept: application/json\r\nAccept-Encoding: identity\r\n\
         Connection: close\r\nContent-Length: {}\r\n",
        endpoint.host,
        body.len()
    );
    if let Some(secret) = secret {
        use std::fmt::Write as _;
        let _ = write!(request, "Authorization: Bearer {}\r\n", secret.expose());
    }
    request.push_str("\r\n");
    let mut bytes = request.into_bytes();
    bytes.extend_from_slice(body);
    send_raw(endpoint, bytes).await
}

async fn send_raw(endpoint: &Endpoint, bytes: Vec<u8>) -> Result<(u16, Vec<u8>), ModelError> {
    let tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .map_err(|_| ModelError::Provider {
            kind: ErrorKind::ProviderUnavailable,
            message: format!(
                "model provider {}:{} is unreachable",
                endpoint.host, endpoint.port
            ),
        })?;
    let raw = if endpoint.https {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[allow(deprecated)]
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| ModelError::InvalidConfig("TLS protocol versions unavailable".into()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let server_name = rustls::pki_types::ServerName::try_from(endpoint.host.clone())
            .map_err(|_| ModelError::InvalidConfig("invalid TLS server name".into()))?;
        let mut stream =
            connector
                .connect(server_name, tcp)
                .await
                .map_err(|_| ModelError::Provider {
                    kind: ErrorKind::ProviderUnavailable,
                    message: "model provider TLS handshake failed".into(),
                })?;
        stream.write_all(&bytes).await.map_err(io_error)?;
        Box::pin(read_response(&mut stream)).await?
    } else {
        let mut stream = tcp;
        stream.write_all(&bytes).await.map_err(io_error)?;
        Box::pin(read_response(&mut stream)).await?
    };
    parse_http_response(&raw)
}

fn gemini_payload(request: &ChatRequest) -> Value {
    let mut contents = Vec::new();
    let mut system = Vec::new();
    for message in &request.messages {
        match message.role.as_str() {
            "system" => system.push(message.content.clone()),
            "tool" => contents.push(json!({
                "role": "user",
                "parts": [{"functionResponse": {
                    "name": "tool",
                    "response": {"result": message.content},
                }}],
            })),
            "assistant" if !message.tool_calls.is_empty() => {
                let parts: Vec<Value> = message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        let mut part = json!({"functionCall": {
                            "name": encode_tool_name(&call.name),
                            "args": call.arguments,
                        }});
                        if let Some((_, signature)) = call.id.split_once("::") {
                            part["thoughtSignature"] = Value::String(signature.to_owned());
                        }
                        part
                    })
                    .collect();
                contents.push(json!({"role": "model", "parts": parts}));
            }
            "assistant" => contents.push(json!({
                "role": "model",
                "parts": [{"text": message.content}],
            })),
            _ => contents.push(json!({
                "role": "user",
                "parts": [{"text": message.content}],
            })),
        }
    }
    let mut payload = json!({
        "contents": contents,
        "generationConfig": {"maxOutputTokens": request.max_output_tokens},
    });
    if !system.is_empty() {
        payload["systemInstruction"] = json!({"parts": [{"text": system.join("\n")}]});
    }
    if !request.tools.is_empty() {
        let declarations: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": encode_tool_name(&tool.name),
                    "description": tool.description,
                    "parameters": tool.input_schema,
                })
            })
            .collect();
        payload["tools"] = json!([{"functionDeclarations": declarations}]);
    }
    payload
}

fn parse_gemini_reply(text: &str) -> Result<ProviderReply, ModelError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|_| ModelError::Unavailable("gemini reply was not JSON".into()))?;
    let candidate = value
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first())
        .cloned()
        .unwrap_or(Value::Null);
    let parts = candidate
        .pointer("/content/parts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut reply_text = String::new();
    let mut tool_calls = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            reply_text.push_str(text);
        }
        if let Some(call) = part.get("functionCall") {
            let signature = part
                .get("thoughtSignature")
                .and_then(Value::as_str)
                .unwrap_or_default();
            tool_calls.push(ToolCall {
                id: format!("call-{index}::{signature}"),
                name: decode_tool_name(
                    call.get("name").and_then(Value::as_str).unwrap_or_default(),
                ),
                arguments: call.get("args").cloned().unwrap_or_else(|| json!({})),
            });
        }
    }
    let usage = value.get("usageMetadata").cloned().unwrap_or(Value::Null);
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or_default();
    Ok(ProviderReply {
        text: reply_text,
        tool_calls,
        usage: TokenUsage {
            input_tokens: count("promptTokenCount"),
            output_tokens: count("candidatesTokenCount"),
        },
        finish_reason: candidate
            .get("finishReason")
            .and_then(Value::as_str)
            .map(str::to_owned),
        streamed_chunks: 0,
    })
}

fn anthropic_payload(request: &ChatRequest, model: &str) -> Value {
    let mut messages = Vec::new();
    let mut system = Vec::new();
    for message in &request.messages {
        match message.role.as_str() {
            "system" => system.push(message.content.clone()),
            "tool" => messages.push(json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": message.content,
                }],
            })),
            "assistant" if !message.tool_calls.is_empty() => {
                let mut content = Vec::new();
                if !message.content.is_empty() {
                    content.push(json!({"type": "text", "text": message.content}));
                }
                for call in &message.tool_calls {
                    content.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": encode_tool_name(&call.name),
                        "input": call.arguments,
                    }));
                }
                messages.push(json!({"role": "assistant", "content": content}));
            }
            "assistant" => messages.push(json!({
                "role": "assistant",
                "content": message.content,
            })),
            _ => messages.push(json!({
                "role": "user",
                "content": message.content,
            })),
        }
    }
    let mut payload = json!({
        "model": model,
        "max_tokens": request.max_output_tokens,
        "messages": messages,
    });
    if !system.is_empty() {
        payload["system"] = Value::String(system.join("\n"));
    }
    if !request.tools.is_empty() {
        payload["tools"] = Value::Array(
            request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": encode_tool_name(&tool.name),
                        "description": tool.description,
                        "input_schema": tool.input_schema,
                    })
                })
                .collect(),
        );
    }
    payload
}

fn parse_anthropic_reply(text: &str) -> Result<ProviderReply, ModelError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|_| ModelError::Unavailable("anthropic reply was not JSON".into()))?;
    let mut reply_text = String::new();
    let mut tool_calls = Vec::new();
    for block in value
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                reply_text.push_str(
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
            }
            Some("tool_use") => tool_calls.push(ToolCall {
                id: block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                name: decode_tool_name(
                    block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                ),
                arguments: block.get("input").cloned().unwrap_or_else(|| json!({})),
            }),
            _ => {}
        }
    }
    let usage = value.get("usage").cloned().unwrap_or(Value::Null);
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or_default();
    Ok(ProviderReply {
        text: reply_text,
        tool_calls,
        usage: TokenUsage {
            input_tokens: count("input_tokens"),
            output_tokens: count("output_tokens"),
        },
        finish_reason: value
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(str::to_owned),
        streamed_chunks: 0,
    })
}

fn cohere_payload(request: &ChatRequest, model: &str) -> Value {
    let messages: Vec<Value> = request
        .messages
        .iter()
        .map(|message| {
            if message.role == "tool" {
                json!({
                    "role": "tool",
                    "tool_call_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": message.content,
                })
            } else if message.role == "assistant" && !message.tool_calls.is_empty() {
                json!({
                    "role": "assistant",
                    "content": message.content,
                    "tool_calls": message.tool_calls.iter().map(|call| json!({
                        "id": call.id,
                        "type": "function",
                        "function": {
                            "name": encode_tool_name(&call.name),
                            "arguments": call.arguments.to_string(),
                        },
                    })).collect::<Vec<_>>(),
                })
            } else {
                json!({"role": message.role, "content": message.content})
            }
        })
        .collect();
    let mut payload = json!({"model": model, "messages": messages});
    if !request.tools.is_empty() {
        payload["tools"] = Value::Array(tools_json(request));
    }
    payload
}

fn parse_cohere_reply(text: &str) -> Result<ProviderReply, ModelError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|_| ModelError::Unavailable("cohere reply was not JSON".into()))?;
    let message = value.pointer("/message").cloned().unwrap_or(Value::Null);
    let reply_text = message
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<String>()
        })
        .unwrap_or_default();
    let tool_calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .map(|call| ToolCall {
                    id: call
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    name: decode_tool_name(
                        call.pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    ),
                    arguments: call
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .and_then(|args| serde_json::from_str(args).ok())
                        .unwrap_or_else(|| json!({})),
                })
                .collect()
        })
        .unwrap_or_default();
    let usage = value
        .pointer("/usage/tokens")
        .cloned()
        .unwrap_or(Value::Null);
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or_default();
    Ok(ProviderReply {
        text: reply_text,
        tool_calls,
        usage: TokenUsage {
            input_tokens: count("input_tokens"),
            output_tokens: count("output_tokens"),
        },
        finish_reason: value
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_owned),
        streamed_chunks: 0,
    })
}

/// AWS SigV4 signing for Bedrock. Secret format:
/// `access_key:secret_key` or `access_key:secret_key:session_token`,
/// stored only in the OS keychain.
fn bedrock_headers(
    host: &str,
    path: &str,
    body: &[u8],
    secret: &SecretValue,
) -> Result<Vec<(String, String)>, ModelError> {
    use sha2::{Digest, Sha256};
    let parts: Vec<&str> = secret.expose().splitn(3, ':').collect();
    if parts.len() < 2 {
        return Err(ModelError::InvalidConfig(
            "bedrock secret must be access_key:secret_key[:session_token]".into(),
        ));
    }
    let region = host
        .strip_prefix("bedrock-runtime.")
        .and_then(|rest| rest.split('.').next())
        .unwrap_or("us-east-1");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (date, datetime) = civil_from_unix(now);
    let payload_hash = hex::encode(Sha256::digest(body));
    let canonical_headers =
        format!("content-type:application/json\nhost:{host}\nx-amz-date:{datetime}\n");
    let signed_headers = "content-type;host;x-amz-date";
    let canonical_request =
        format!("POST\n{path}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let scope = format!("{date}/{region}/bedrock/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{datetime}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );
    let hmac = |key: &[u8], data: &[u8]| -> Vec<u8> {
        ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key), data)
            .as_ref()
            .to_vec()
    };
    let k_date = hmac(format!("AWS4{}", parts[1]).as_bytes(), date.as_bytes());
    let k_region = hmac(&k_date, region.as_bytes());
    let k_service = hmac(&k_region, b"bedrock");
    let k_signing = hmac(&k_service, b"aws4_request");
    let signature = hex::encode(hmac(&k_signing, string_to_sign.as_bytes()));
    let mut headers = vec![
        ("x-amz-date".to_owned(), datetime),
        (
            "Authorization".to_owned(),
            format!(
                "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
                parts[0]
            ),
        ),
    ];
    if let Some(token) = parts.get(2) {
        headers.push(("x-amz-security-token".to_owned(), (*token).to_owned()));
    }
    Ok(headers)
}

/// (yyyymmdd, yyyymmddThhmmssZ) in UTC from unix seconds.
fn civil_from_unix(seconds: u64) -> (String, String) {
    let days = (seconds / 86_400) as i64;
    let secs_of_day = seconds % 86_400;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    let date = format!("{year:04}{m:02}{d:02}");
    let datetime = format!(
        "{date}T{:02}{:02}{:02}Z",
        secs_of_day / 3_600,
        (secs_of_day % 3_600) / 60,
        secs_of_day % 60
    );
    (date, datetime)
}

fn bedrock_payload(request: &ChatRequest) -> Value {
    let mut messages = Vec::new();
    let mut system = Vec::new();
    for message in &request.messages {
        match message.role.as_str() {
            "system" => system.push(json!({"text": message.content})),
            "tool" => messages.push(json!({
                "role": "user",
                "content": [{"toolResult": {
                    "toolUseId": message.tool_call_id.clone().unwrap_or_default(),
                    "content": [{"text": message.content}],
                }}],
            })),
            "assistant" if !message.tool_calls.is_empty() => {
                let mut content = Vec::new();
                if !message.content.is_empty() {
                    content.push(json!({"text": message.content}));
                }
                for call in &message.tool_calls {
                    content.push(json!({"toolUse": {
                        "toolUseId": call.id,
                        "name": encode_tool_name(&call.name),
                        "input": call.arguments,
                    }}));
                }
                messages.push(json!({"role": "assistant", "content": content}));
            }
            "assistant" => messages.push(json!({
                "role": "assistant",
                "content": [{"text": message.content}],
            })),
            _ => messages.push(json!({
                "role": "user",
                "content": [{"text": message.content}],
            })),
        }
    }
    let mut payload = json!({
        "messages": messages,
        "inferenceConfig": {"maxTokens": request.max_output_tokens},
    });
    if !system.is_empty() {
        payload["system"] = Value::Array(system);
    }
    if !request.tools.is_empty() {
        payload["toolConfig"] = json!({"tools": request.tools.iter().map(|tool| json!({
            "toolSpec": {
                "name": encode_tool_name(&tool.name),
                "description": tool.description,
                "inputSchema": {"json": tool.input_schema},
            }
        })).collect::<Vec<_>>()});
    }
    payload
}

fn parse_bedrock_reply(text: &str) -> Result<ProviderReply, ModelError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|_| ModelError::Unavailable("bedrock reply was not JSON".into()))?;
    let mut reply_text = String::new();
    let mut tool_calls = Vec::new();
    for block in value
        .pointer("/output/message/content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        if let Some(text) = block.get("text").and_then(Value::as_str) {
            reply_text.push_str(text);
        }
        if let Some(call) = block.get("toolUse") {
            tool_calls.push(ToolCall {
                id: call
                    .get("toolUseId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                name: decode_tool_name(
                    call.get("name").and_then(Value::as_str).unwrap_or_default(),
                ),
                arguments: call.get("input").cloned().unwrap_or_else(|| json!({})),
            });
        }
    }
    let usage = value.get("usage").cloned().unwrap_or(Value::Null);
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or_default();
    Ok(ProviderReply {
        text: reply_text,
        tool_calls,
        usage: TokenUsage {
            input_tokens: count("inputTokens"),
            output_tokens: count("outputTokens"),
        },
        finish_reason: value
            .get("stopReason")
            .and_then(Value::as_str)
            .map(str::to_owned),
        streamed_chunks: 0,
    })
}

/// Vertex AI: secret is a service-account JSON (stored only in the OS
/// keychain). Exchanges a signed JWT for an OAuth access token.
async fn vertex_access_token(
    secret: &SecretValue,
    deadline: Duration,
    cancel: CancellationToken,
) -> Result<String, ModelError> {
    use base64::Engine as _;
    let account: Value = serde_json::from_str(secret.expose()).map_err(|_| {
        ModelError::InvalidConfig("vertex secret must be service-account JSON".into())
    })?;
    let email = account["client_email"].as_str().unwrap_or_default();
    let key_pem = account["private_key"].as_str().unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let header = b64(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = b64(json!({
        "iss": email,
        "scope": "https://www.googleapis.com/auth/cloud-platform",
        "aud": "https://oauth2.googleapis.com/token",
        "iat": now,
        "exp": now + 3600,
    })
    .to_string()
    .as_bytes());
    let signing_input = format!("{header}.{claims}");
    let signature = rsa_sign_rs256(key_pem, signing_input.as_bytes())?;
    let jwt = format!("{signing_input}.{}", b64(&signature));
    let endpoint = parse_endpoint("https://oauth2.googleapis.com")?;
    let body =
        format!("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={jwt}");
    let raw = tokio::select! {
        result = tokio::time::timeout(deadline, http_post_form(&endpoint, "/token", body.as_bytes())) => {
            result.map_err(|_| ModelError::Provider {
                kind: ErrorKind::Timeout,
                message: "vertex token exchange timed out".into(),
            })?
        }
        () = cancel.cancelled() => {
            return Err(ModelError::Provider {
                kind: ErrorKind::Cancelled,
                message: "vertex token exchange cancelled".into(),
            });
        }
    }?;
    let (status, response) = raw;
    if !(200..300).contains(&status) {
        return Err(ModelError::Provider {
            kind: ErrorKind::PermissionDenied,
            message: format!("vertex token exchange returned HTTP {status}"),
        });
    }
    let value: Value = serde_json::from_slice(&response).unwrap_or(Value::Null);
    value["access_token"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| ModelError::Unavailable("vertex token response had no access_token".into()))
}

fn rsa_sign_rs256(key_pem: &str, data: &[u8]) -> Result<Vec<u8>, ModelError> {
    use rsa::pkcs1v15::SigningKey;
    use rsa::pkcs8::DecodePrivateKey;
    use rsa::signature::{SignatureEncoding, Signer};
    let key = rsa::RsaPrivateKey::from_pkcs8_pem(key_pem)
        .map_err(|_| ModelError::InvalidConfig("vertex private_key is not PKCS#8 PEM".into()))?;
    let signing_key = SigningKey::<rsa::sha2::Sha256>::new(key);
    Ok(signing_key.sign(data).to_bytes().into_vec())
}

async fn http_post_form(
    endpoint: &Endpoint,
    path: &str,
    body: &[u8],
) -> Result<(u16, Vec<u8>), ModelError> {
    http_post(
        endpoint,
        path,
        body,
        None,
        ModelProviderKind::Vertex,
        &[(
            "Content-Type".to_owned(),
            "application/x-www-form-urlencoded".to_owned(),
        )],
    )
    .await
}

#[cfg(test)]
mod cloud_tests {
    use super::{bedrock_headers, civil_from_unix, parse_bedrock_reply};
    use veytron_runtime::SecretValue;

    #[test]
    fn civil_time_is_correct() {
        assert_eq!(civil_from_unix(0).1, "19700101T000000Z");
        assert_eq!(civil_from_unix(1_798_541_311).0.len(), 8);
    }

    #[test]
    fn bedrock_signing_produces_authorization() {
        let secret =
            SecretValue::new("AKIDEXAMPLE:wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into());
        let headers = bedrock_headers(
            "bedrock-runtime.us-east-1.amazonaws.com",
            "/model/anthropic.claude/converse",
            b"{}",
            &secret,
        )
        .expect("sign");
        let auth = &headers[1].1;
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/"));
        assert!(auth.contains("/us-east-1/bedrock/aws4_request"));
        assert!(auth.contains("Signature="));
    }

    #[test]
    fn bedrock_reply_parses_tool_use() {
        let reply = parse_bedrock_reply(
            r#"{"output":{"message":{"content":[{"text":"hi"},{"toolUse":{"toolUseId":"t1","name":"agent_drun","input":{"agent":"glm","task":"x"}}}]}},"usage":{"inputTokens":10,"outputTokens":5},"stopReason":"tool_use"}"#,
        )
        .expect("parse");
        assert_eq!(reply.text, "hi");
        assert_eq!(reply.tool_calls[0].name, "agent.run");
        assert_eq!(reply.usage.input_tokens, 10);
    }
}
