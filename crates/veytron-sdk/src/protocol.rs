//! Message envelope and handshake version negotiation
//! (docs/04-integration/native-protocol.md §3-§5).

use semver::Version;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Protocol versions this SDK speaks, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["1.0"];

/// Message types on the native protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageType {
    /// Runtime starts the handshake.
    Hello,
    /// Provider accepts with the negotiated version.
    HelloAck,
    /// Runtime requests descriptors.
    Describe,
    /// Provider returns capability/event descriptors.
    DescribeResult,
    /// Runtime invokes a capability.
    Invoke,
    /// Provider returns the invocation result or error.
    InvokeResult,
    /// Provider progress, no final result yet.
    InvokeProgress,
    /// Agent requests a capability call from inside `agent.run`.
    CapabilityRequest,
    /// Runtime returns the capability request result.
    CapabilityResult,
    /// Runtime cancels an invocation or stream.
    Cancel,
    /// Provider publishes an event.
    Event,
    /// Runtime acknowledges durable event storage.
    EventAck,
    /// Runtime subscribes to provider events.
    Subscribe,
    /// Runtime unsubscribes.
    Unsubscribe,
    /// Either side opens a stream on an invocation.
    StreamOpen,
    /// Stream accepted.
    StreamAccept,
    /// Stream rejected with a reason.
    StreamReject,
    /// Stream data chunk.
    StreamData,
    /// Stream flow-control credit.
    StreamCredit,
    /// Stream closed with a reason.
    StreamClose,
    /// Health probe.
    Health,
    /// Health probe result.
    HealthResult,
    /// Graceful shutdown with drain deadline.
    Shutdown,
    /// Protocol-level error; connection stays open for valid frames.
    Error,
}

/// Wire envelope carried by every message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    /// Message type.
    #[serde(rename = "type")]
    pub message_type: MessageType,
    /// Unique id of this message on the connection (`UUIDv7`).
    pub message_id: Uuid,
    /// Invocation correlation id, for requests/responses/streams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<Uuid>,
    /// `message_id` this message replies to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<Uuid>,
    /// Chain id from caller to provider; required on every message.
    pub correlation_id: String,
    /// Relative invocation deadline in milliseconds (decision basis).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Message-type-specific body.
    pub payload: serde_json::Value,
}

impl Envelope {
    /// Builds an envelope with a fresh `UUIDv7` message id.
    #[must_use]
    pub fn new(
        message_type: MessageType,
        correlation_id: String,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            message_type,
            message_id: Uuid::now_v7(),
            request_id: None,
            in_reply_to: None,
            correlation_id,
            timeout_ms: None,
            payload,
        }
    }
}

/// Handshake negotiation failures.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum HandshakeError {
    /// No common protocol major version.
    #[error("no common protocol version (protocol_unsupported)")]
    Unsupported,
    /// A version string is not valid `SemVer`.
    #[error("invalid protocol version: {0}")]
    InvalidVersion(String),
}

/// Picks the highest mutually supported protocol version.
///
/// Compatibility is exact-major: the runtime supports at most two majors
/// concurrently and never silently falls back across majors.
///
/// # Errors
/// [`HandshakeError::Unsupported`] when no major matches,
/// [`HandshakeError::InvalidVersion`] for unparsable input.
pub fn negotiate_version(runtime: &[&str], provider: &[&str]) -> Result<Version, HandshakeError> {
    let parse = |raw: &str| -> Result<Version, HandshakeError> {
        // Wire versions are "MAJOR.MINOR"; normalize to SemVer.
        let normalized = if raw.matches('.').count() == 1 {
            format!("{raw}.0")
        } else {
            raw.to_owned()
        };
        Version::parse(&normalized).map_err(|_| HandshakeError::InvalidVersion(raw.to_owned()))
    };
    let runtime_versions: Vec<Version> =
        runtime.iter().map(|v| parse(v)).collect::<Result<_, _>>()?;
    let provider_versions: Vec<Version> = provider
        .iter()
        .map(|v| parse(v))
        .collect::<Result<_, _>>()?;
    let mut best: Option<Version> = None;
    for runtime_version in &runtime_versions {
        if let Some(provider_minor) = provider_versions
            .iter()
            .filter(|p| p.major == runtime_version.major)
            .map(|p| p.minor)
            .max()
        {
            let negotiated = Version::new(
                runtime_version.major,
                runtime_version.minor.min(provider_minor),
                0,
            );
            if best.as_ref().is_none_or(|b| negotiated > *b) {
                best = Some(negotiated);
            }
        }
    }
    let mut common = best.into_iter().collect::<Vec<_>>();
    common.pop().ok_or(HandshakeError::Unsupported)
}
