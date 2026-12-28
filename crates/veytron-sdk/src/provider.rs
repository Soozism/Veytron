//! Provider-building API (docs/04-integration/sdk.md §1): implement
//! [`Provider`], hand it to [`serve`], and the SDK owns the native
//! protocol loop — handshake, describe, invoke, health, shutdown.
//! The daemon re-validates everything; this is convenience, not a
//! security boundary.

use std::io::{self, Read, Write};

use serde_json::{Value, json};

use crate::framing::{FrameDecoder, encode_frame};
use crate::protocol::{Envelope, MessageType, PROTOCOL_VERSIONS};

/// One capability a provider offers, as declared to `describe`.
#[derive(Debug, Clone)]
pub struct CapabilityDecl {
    /// Capability id, e.g. `notes.search`.
    pub id: String,
    /// JSON Schema for the invocation input.
    pub input_schema: Value,
    /// JSON Schema for the invocation output.
    pub output_schema: Value,
    /// Declared side effect: `none`, `read`, `write`, `destructive`.
    pub side_effect: String,
    /// Declared idempotency: `idempotent` or `non_idempotent`.
    pub idempotency: String,
}

/// Invocation failure returned to the runtime as a structured error.
#[derive(Debug, Clone)]
pub struct ProviderFailure {
    /// Normalized error kind, e.g. `invalid_input`.
    pub kind: String,
    /// Human-readable message (never secrets).
    pub message: String,
}

impl ProviderFailure {
    /// Builds a failure with the given kind and message.
    #[must_use]
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

/// A native Veytron provider: a tool, external agent, or model
/// provider running as its own process.
pub trait Provider {
    /// Stable provider id; must match the installed manifest id.
    fn provider_id(&self) -> &str;
    /// Capabilities offered to the runtime at `describe`.
    fn capabilities(&self) -> Vec<CapabilityDecl>;
    /// Executes one invocation.
    ///
    /// # Errors
    /// [`ProviderFailure`] with a normalized kind; the runtime maps
    /// it into the execution journal unchanged.
    fn invoke(&mut self, capability_id: &str, input: Value) -> Result<Value, ProviderFailure>;
}

fn reply(request: &Envelope, message_type: MessageType, payload: Value) -> Envelope {
    let mut envelope = Envelope::new(message_type, request.correlation_id.clone(), payload);
    envelope.request_id = request.request_id;
    envelope.in_reply_to = Some(request.message_id);
    envelope
}

fn handle<P: Provider>(provider: &mut P, request: &Envelope) -> Option<Envelope> {
    match request.message_type {
        MessageType::Hello => Some(reply(
            request,
            MessageType::HelloAck,
            json!({
                "protocol_versions": PROTOCOL_VERSIONS,
                "provider_id": provider.provider_id(),
            }),
        )),
        MessageType::Describe => {
            let capabilities: Vec<Value> = provider
                .capabilities()
                .iter()
                .map(|cap| {
                    json!({
                        "id": cap.id,
                        "input_schema": cap.input_schema,
                        "output_schema": cap.output_schema,
                        "side_effect": cap.side_effect,
                        "idempotency": cap.idempotency,
                    })
                })
                .collect();
            Some(reply(
                request,
                MessageType::DescribeResult,
                json!({ "capabilities": capabilities }),
            ))
        }
        MessageType::Invoke => {
            let capability_id = request
                .payload
                .get("capability_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let input = request.payload.get("input").cloned().unwrap_or(Value::Null);
            let payload = match provider.invoke(&capability_id, input) {
                Ok(output) => json!({ "output": output }),
                Err(failure) => json!({
                    "error": { "kind": failure.kind, "message": failure.message }
                }),
            };
            Some(reply(request, MessageType::InvokeResult, payload))
        }
        MessageType::Health => Some(reply(
            request,
            MessageType::HealthResult,
            json!({ "status": "ok" }),
        )),
        MessageType::Shutdown => None,
        _ => Some(reply(
            request,
            MessageType::Error,
            json!({ "kind": "protocol_error", "message": "unsupported message type" }),
        )),
    }
}

/// Runs the protocol loop over `input`/`output` until shutdown or
/// EOF. [`serve_stdio`] is the usual entry point.
///
/// # Errors
/// [`io::Error`] on channel failure or a corrupt frame (the next
/// message boundary is then unknown, so the loop stops).
pub fn serve<P: Provider, R: Read, W: Write>(
    provider: &mut P,
    mut input: R,
    mut output: W,
) -> io::Result<()> {
    let mut decoder = FrameDecoder::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        let frames = decoder
            .push(&buffer[..read])
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        for frame in frames {
            let request: Envelope = serde_json::from_value(frame)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
            match handle(provider, &request) {
                Some(response) => {
                    let value = serde_json::to_value(&response)
                        .map_err(|error| io::Error::other(error.to_string()))?;
                    let encoded = encode_frame(&value)
                        .map_err(|error| io::Error::other(error.to_string()))?;
                    output.write_all(&encoded)?;
                    output.flush()?;
                }
                None => return Ok(()),
            }
        }
    }
}

/// Runs the protocol loop on stdin/stdout — the provider process
/// entry point.
///
/// # Errors
/// [`io::Error`] on channel failure or a corrupt frame.
pub fn serve_stdio<P: Provider>(provider: &mut P) -> io::Result<()> {
    let stdin = io::stdin().lock();
    let stdout = io::stdout().lock();
    serve(provider, stdin, stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing::FrameDecoder;

    struct Echo;

    impl Provider for Echo {
        #[allow(clippy::unnecessary_literal_bound)]
        fn provider_id(&self) -> &str {
            "echo-tool"
        }
        fn capabilities(&self) -> Vec<CapabilityDecl> {
            vec![CapabilityDecl {
                id: "echo.say".to_owned(),
                input_schema: json!({ "type": "object" }),
                output_schema: json!({ "type": "object" }),
                side_effect: "none".to_owned(),
                idempotency: "idempotent".to_owned(),
            }]
        }
        fn invoke(&mut self, capability_id: &str, input: Value) -> Result<Value, ProviderFailure> {
            if capability_id == "echo.say" {
                Ok(json!({ "echo": input }))
            } else {
                Err(ProviderFailure::new("invalid_input", "unknown capability"))
            }
        }
    }

    fn frame(envelope: &Envelope) -> Vec<u8> {
        encode_frame(&serde_json::to_value(envelope).expect("value")).expect("frame")
    }

    #[test]
    fn sdk_provider_handshake_describe_invoke_shutdown() {
        let mut input = Vec::new();
        for (kind, payload) in [
            (MessageType::Hello, json!({ "provider_id": "echo-tool" })),
            (MessageType::Describe, json!({})),
            (
                MessageType::Invoke,
                json!({ "capability_id": "echo.say", "input": { "text": "hi" } }),
            ),
            (
                MessageType::Invoke,
                json!({ "capability_id": "nope", "input": {} }),
            ),
            (MessageType::Shutdown, json!({})),
        ] {
            input.extend(frame(&Envelope::new(kind, "corr-1".to_owned(), payload)));
        }
        let mut output = Vec::new();
        serve(&mut Echo, &input[..], &mut output).expect("serve");
        let frames = FrameDecoder::new().push(&output).expect("decode");
        let types: Vec<String> = frames
            .iter()
            .map(|f| f["type"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            types,
            [
                "hello_ack",
                "describe_result",
                "invoke_result",
                "invoke_result"
            ]
        );
        assert_eq!(frames[0]["payload"]["provider_id"], "echo-tool");
        assert_eq!(frames[1]["payload"]["capabilities"][0]["id"], "echo.say");
        assert_eq!(frames[2]["payload"]["output"]["echo"]["text"], "hi");
        assert_eq!(frames[3]["payload"]["error"]["kind"], "invalid_input");
    }
}
