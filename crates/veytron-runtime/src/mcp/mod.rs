//! MCP adapter (docs/04-integration/mcp-adapter.md): one stdio MCP
//! server becomes one registry provider whose tools and resources are
//! capabilities executed through the single runtime pipeline. The
//! adapter only translates; policy, approval, journal and audit stay in
//! the executor, and there is no execution path around them.
//!
//! Transport and protocol types come from the official Rust SDK
//! (`rmcp`, pinned exactly; see docs/dev/decisions-mcp.md). The wire
//! protocol is pinned to `2025-11-25` (primary) and `2025-06-18`
//! (compatibility): the client offers the primary, accepts the
//! compatibility version, and refuses anything else as
//! `protocol_unsupported` before listing or executing anything.
//!
//! Security invariants enforced here, independent of server claims:
//! annotations are display hints and never lower the classification
//! (untrusted default: destructive, external, non-idempotent, trust
//! tier T3); resource URIs pass a scheme/exact/template allowlist with
//! traversal and internal-network refusal; sampling is denied unless a
//! per-server policy routes it through the `llm.chat` capability (no
//! direct model access exists in this module); elicitation is user
//! input, never approval, and credential fields are refused.

pub mod uri;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[allow(deprecated)] // sampling types: deprecated upstream, defined by
// the pinned protocol versions and governed by policy in this module
use rmcp::model::CreateMessageRequestParams;
#[allow(deprecated)] // subscribe types: pinned protocol versions
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, ClientCapabilities, ClientConfig, ClientRequest,
    ClientResult, ContextInclusion, ElicitRequestParams, ElicitResult, ElicitationAction,
    ElicitationCapability, ErrorCode, ErrorData as McpWireError, FormElicitationCapability,
    GetPromptRequest, GetPromptRequestParams, Implementation, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, NumberOrString,
    PaginatedRequestParams, ProgressToken, ProtocolVersion, ReadResourceRequest,
    ReadResourceRequestParams, RequestMetaObject, SamplingCapability, ServerNotification,
    ServerRequest, ServerResult, SubscribeRequest, SubscribeRequestParams, Tool,
    UnsubscribeRequest, UnsubscribeRequestParams, UrlElicitationCapability,
};
use rmcp::service::{
    NotificationContext, Peer, PeerRequestOptions, RequestContext, RoleClient, RunningService,
    Service, ServiceError,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex as AsyncMutex, RwLock, Semaphore, mpsc};
use veytron_core::{
    CapabilityDescriptor, CapabilityId, DataClassification, ErrorKind, Health, Idempotency,
    Lifecycle, ProviderId, SideEffect, Streaming, TrustTier,
};

use crate::agent::LocalityPin;
use crate::executor::{AuditSink, CancellationToken, ProviderError};
use crate::policy::canonical_json;
use crate::registry::{ProviderOffer, Registry};
use crate::validate::{check_schema, validate};
use uri::UriPolicy;

/// Primary pinned MCP protocol version.
pub const PROTOCOL_PRIMARY: &str = "2025-11-25";
/// Compatibility pinned MCP protocol version.
pub const PROTOCOL_COMPAT: &str = "2025-06-18";
/// Maximum size of one JSON-RPC message (16 MiB); larger closes the
/// connection (enforced by the transport line cap).
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum raw binary payload in one message (12 MiB before base64).
pub const MAX_BINARY_BYTES: usize = 12 * 1024 * 1024;
/// Maximum tools accepted from one server.
pub const MAX_TOOLS: usize = 256;
/// Maximum resources (fixed plus templates) accepted from one server.
pub const MAX_RESOURCES: usize = 256;
/// Maximum tool name length in characters.
pub const MAX_TOOL_NAME_CHARS: usize = 128;
/// Maximum JSON nesting depth accepted in a tool schema.
pub const MAX_SCHEMA_DEPTH: usize = 16;
/// Concurrent invocations per connection.
pub const MAX_CONCURRENT_INVOCATIONS: usize = 8;
/// Queued invocations per connection beyond the concurrent set.
pub const MAX_QUEUED_INVOCATIONS: usize = 32;
/// Default elicitation answer deadline; expiry means decline. This wait
/// is outside the invocation deadline accounting of the executor.
pub const ELICITATION_TIMEOUT: Duration = Duration::from_secs(120);
/// Default handshake deadline.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default discovery list deadline.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(10);
/// Default invocation deadline declared in tool descriptors.
pub const DEFAULT_INVOKE_TIMEOUT_MS: u64 = 60_000;
/// Monotonic progress-token sequence for tool invocations.
static PROGRESS_SEQ: AtomicUsize = AtomicUsize::new(1);

/// Retry hint returned with `overloaded` / `provider_unavailable`.
pub const RETRY_AFTER_MS: u64 = 1_000;

/// Normalized adapter failure: catalog kind, masked detail, retry hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpError {
    /// Catalog error kind.
    pub kind: ErrorKind,
    /// Masked, truncated detail; never raw provider text or a secret.
    pub detail: String,
    /// Suggested retry delay, when retrying can help.
    pub retry_after_ms: Option<u64>,
}

impl McpError {
    fn new(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: mask_and_truncate(&detail.into()),
            retry_after_ms: None,
        }
    }

    fn retryable(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self {
            retry_after_ms: Some(RETRY_AFTER_MS),
            ..Self::new(kind, detail)
        }
    }
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.detail)
    }
}

impl std::error::Error for McpError {}

impl From<McpError> for ProviderError {
    fn from(error: McpError) -> Self {
        let mut provider = ProviderError::new(error.kind, error.detail);
        provider.retry_after_ms = error.retry_after_ms;
        provider
    }
}

/// Masks secret-shaped substrings and truncates to 512 characters.
/// Applied to every piece of provider text that can reach a journal,
/// audit record, error detail or log line.
#[must_use]
pub fn mask_and_truncate(text: &str) -> String {
    let mut masked = String::with_capacity(text.len().min(1024));
    let lower = text.to_ascii_lowercase();
    let mut idx = 0_usize;
    let bytes = text.as_bytes();
    while idx < bytes.len() {
        // key=value / key: value secret assignments
        let secret_key = [
            "password",
            "passwd",
            "token",
            "secret",
            "api_key",
            "apikey",
            "api-key",
            "authorization",
            "credential",
            "private_key",
        ]
        .iter()
        .find(|key| lower[idx..].starts_with(**key));
        if let Some(key) = secret_key {
            let after_key = idx + key.len();
            let rest = &text[after_key..];
            let trimmed = rest.trim_start_matches([' ', '"', '\'']);
            if trimmed.starts_with(['=', ':']) {
                masked.push_str(&text[idx..after_key]);
                masked.push_str("=[masked]");
                // Skip separator, optional quote and the value token.
                let mut pos = after_key + (rest.len() - trimmed.len()) + 1;
                while pos < bytes.len() && matches!(bytes[pos], b' ' | b'"' | b'\'' | b':') {
                    pos += 1;
                }
                // Authorization values carry a scheme word first
                // (`Bearer <token>`); skip it so the token is masked.
                if lower[pos..].starts_with("bearer ") {
                    pos += "bearer ".len();
                }
                while pos < bytes.len()
                    && !matches!(bytes[pos], b' ' | b'"' | b'\'' | b',' | b';' | b'\n')
                {
                    pos += 1;
                }
                idx = pos;
                continue;
            }
        }
        if lower[idx..].starts_with("bearer ") {
            masked.push_str("Bearer [masked]");
            idx += "bearer ".len();
            while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            continue;
        }
        let ch_len = text[idx..].chars().next().map_or(1, char::len_utf8);
        masked.push_str(&text[idx..idx + ch_len]);
        idx += ch_len;
        if masked.chars().count() >= 512 {
            masked.push('…');
            break;
        }
    }
    masked
}

/// Sampling policy for one server. Default is deny: no model is ever
/// reached without an explicit per-server allowance, and an allowed
/// request is routed through the `llm.chat` capability by the injected
/// [`SamplingRouter`], never to a model endpoint from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SamplingPolicy {
    /// Refuse every sampling request with `policy_denied`.
    #[default]
    Deny,
    /// Route through `llm.chat` under explicit caps. Every cap is
    /// enforced per server session; exhaustion denies further
    /// sampling and is audit-logged.
    AllowViaLlmChat {
        /// Maximum `maxTokens` a request may ask for.
        max_tokens: u32,
        /// Maximum sampling requests in this session (rate cap).
        max_requests: u32,
        /// Maximum cumulative model cost in micro-units (cost cap).
        max_cost_micros: u64,
        /// Locality the routed `llm.chat` must respect.
        locality_pin: LocalityPin,
        /// Data classification the routed `llm.chat` must respect;
        /// `Sensitive` never routes to a cloud model.
        classification: DataClassification,
    },
}

impl SamplingPolicy {
    /// Default bounded allowance: 20 requests and 1 currency unit of
    /// model cost per session, personal classification, any locality.
    /// Callers tighten locality/classification explicitly for
    /// sensitive content.
    #[must_use]
    pub fn allow(max_tokens: u32) -> Self {
        Self::AllowViaLlmChat {
            max_tokens,
            max_requests: 20,
            max_cost_micros: 1_000_000,
            locality_pin: LocalityPin::Any,
            classification: DataClassification::Personal,
        }
    }

    /// Local-only, sensitive allowance: sampling content never
    /// leaves the device.
    #[must_use]
    pub fn allow_local_only(max_tokens: u32) -> Self {
        Self::AllowViaLlmChat {
            max_tokens,
            max_requests: 20,
            max_cost_micros: 1_000_000,
            locality_pin: LocalityPin::LocalOnly,
            classification: DataClassification::Sensitive,
        }
    }
}

/// What the sampling router receives: the validated request, with model
/// preferences dropped (hints from an untrusted server never select a
/// model) and no tools or extra context.
#[derive(Debug, Clone)]
pub struct SamplingRequest {
    /// Server that asked.
    pub server_id: String,
    /// Conversation messages as JSON (untrusted data).
    pub messages: Value,
    /// Optional system prompt (untrusted data).
    pub system_prompt: Option<String>,
    /// Requested output-token ceiling, already policy-checked.
    pub max_tokens: u32,
    /// Locality the router must respect for this request.
    pub locality_pin: LocalityPin,
    /// Classification the router must respect for this request.
    pub classification: DataClassification,
    /// Remaining session cost budget in micro-units; the router
    /// passes it as the `llm.chat` cost ceiling.
    pub max_cost_micros: u64,
}

/// Successful sampling outcome from the `llm.chat` capability.
#[derive(Debug, Clone)]
pub struct SamplingOutcome {
    /// Model identifier that answered (for the journal, not the server).
    pub model: String,
    /// Assistant text returned to the server as untrusted data.
    pub text: String,
    /// Model cost of this request in micro-units, charged against
    /// the session cost cap. `None` means usage was not reported:
    /// the handler then charges the full reservation (a conservative
    /// estimate) instead of recording zero cost. `Some(0)` is a
    /// genuinely free (e.g. local) model and charges nothing.
    pub cost_micros: Option<u64>,
}

/// Routes an allowed sampling request to the `llm.chat` capability.
/// Implementations execute it as an internal invocation through the
/// same policy, budget and audit pipeline as any capability; returning
/// [`ErrorKind::ModelUnavailable`] when no model provider is available
/// or policy-compatible. There is deliberately no way for an
/// implementation to hand this module a model endpoint or key.
pub trait SamplingRouter: Send + Sync {
    /// Executes one sampling request via `llm.chat`.
    fn sample<'a>(
        &'a self,
        request: SamplingRequest,
    ) -> Pin<Box<dyn Future<Output = Result<SamplingOutcome, ErrorKind>> + Send + 'a>>;
}

/// Router used until an `llm.*` provider exists: allowed sampling
/// fails as `model_unavailable`, never as a silent fallback.
#[derive(Debug, Default)]
pub struct UnavailableSamplingRouter;

impl SamplingRouter for UnavailableSamplingRouter {
    fn sample<'a>(
        &'a self,
        _request: SamplingRequest,
    ) -> Pin<Box<dyn Future<Output = Result<SamplingOutcome, ErrorKind>> + Send + 'a>> {
        Box::pin(async { Err(ErrorKind::ModelUnavailable) })
    }
}

/// One elicitation request presented to the user. Elicitation is input
/// collection, never approval: accepting it grants nothing.
#[derive(Debug, Clone)]
pub enum ElicitationRequest {
    /// Form mode: fields described by `requested_schema` (JSON Schema).
    Form {
        /// Server asking; shown to the user with the message.
        server_id: String,
        /// Server-provided message (untrusted data).
        message: String,
        /// Requested field schema (credential fields already refused).
        requested_schema: Value,
    },
    /// URL mode: the user decides whether to open `url` themselves.
    Url {
        /// Server asking.
        server_id: String,
        /// Server-provided message (untrusted data).
        message: String,
        /// Full URL, domain shown to the user before any consent.
        url: String,
    },
}

/// The user's elicitation answer.
#[derive(Debug, Clone, PartialEq)]
pub enum ElicitationResponse {
    /// Form accepted with this content object; URL mode consented.
    Accept(Value),
    /// Declined.
    Decline,
    /// Dismissed without answering.
    Cancel,
}

/// User-input channel for elicitation. Implementations present the
/// provider name and the warning that input goes directly to the
/// server; the adapter enforces the deadline and credential refusal
/// around this callback.
pub trait ElicitationHandler: Send + Sync {
    /// Asks the user; must not block forever (adapter times out).
    fn elicit<'a>(
        &'a self,
        request: ElicitationRequest,
    ) -> Pin<Box<dyn Future<Output = ElicitationResponse> + Send + 'a>>;
}

/// Elicitation handler that declines everything (non-interactive).
#[derive(Debug, Default)]
pub struct DeclineElicitation;

impl ElicitationHandler for DeclineElicitation {
    fn elicit<'a>(
        &'a self,
        _request: ElicitationRequest,
    ) -> Pin<Box<dyn Future<Output = ElicitationResponse> + Send + 'a>> {
        Box::pin(async { ElicitationResponse::Decline })
    }
}

/// A user-confirmed classification downgrade for exactly one tool
/// descriptor. Bound to `descriptor_hash`: any change to the tool's
/// name, schemas, annotations or metadata voids the grant and the
/// conservative default returns until the user confirms again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DowngradeGrant {
    /// Capability the grant applies to.
    pub capability_id: CapabilityId,
    /// Descriptor hash the user confirmed.
    pub descriptor_hash: String,
    /// Side-effect class the user confirmed.
    pub side_effect: SideEffect,
    /// Idempotency class the user confirmed.
    pub idempotency: Idempotency,
}

/// Registration-time configuration for one MCP server. The command is
/// confirmed with the user and spawned sandboxed by the process host
/// (CLI crate); this module receives the connected streams.
#[derive(Clone)]
pub struct McpServerConfig {
    /// Stable install id; becomes the middle capability segment.
    pub server_id: String,
    /// Approved resource URI schemes (lowercase).
    pub allowed_schemes: Vec<String>,
    /// Filesystem roots `file:` resources must stay inside.
    pub path_grants: Vec<PathBuf>,
    /// Optional network host allowlist for resource URIs.
    pub allowed_hosts: Vec<String>,
    /// Sampling policy; default deny.
    pub sampling: SamplingPolicy,
    /// Pre-confirmed downgrade grants (hash-bound).
    pub downgrades: Vec<DowngradeGrant>,
    /// Handshake deadline.
    pub handshake_timeout: Duration,
    /// Discovery list deadline.
    pub list_timeout: Duration,
    /// Elicitation answer deadline.
    pub elicitation_timeout: Duration,
    /// Invocation deadline declared in descriptors.
    pub invoke_timeout_ms: u64,
}

impl McpServerConfig {
    /// Config with secure defaults: no schemes, no path grants,
    /// sampling denied, no downgrades.
    #[must_use]
    pub fn new(server_id: impl Into<String>) -> Self {
        Self {
            server_id: server_id.into(),
            allowed_schemes: Vec::new(),
            path_grants: Vec::new(),
            allowed_hosts: Vec::new(),
            sampling: SamplingPolicy::Deny,
            downgrades: Vec::new(),
            handshake_timeout: HANDSHAKE_TIMEOUT,
            list_timeout: LIST_TIMEOUT,
            elicitation_timeout: ELICITATION_TIMEOUT,
            invoke_timeout_ms: DEFAULT_INVOKE_TIMEOUT_MS,
        }
    }

    fn uri_policy(&self) -> UriPolicy {
        UriPolicy {
            allowed_schemes: self.allowed_schemes.clone(),
            path_grants: self.path_grants.clone(),
            allowed_hosts: self.allowed_hosts.clone(),
        }
    }

    /// Provider id this server registers under.
    #[must_use]
    pub fn provider_id(&self) -> String {
        format!("mcp-{}", self.server_id)
    }
}

/// Callbacks the adapter needs from the host application.
#[derive(Clone)]
pub struct McpCallbacks {
    /// Sampling router (default: model unavailable).
    pub sampling_router: Arc<dyn SamplingRouter>,
    /// Elicitation user-input channel (default: decline).
    pub elicitation: Arc<dyn ElicitationHandler>,
    /// Audit sink for downgrade, sampling and descriptor-change
    /// records; `None` keeps them in the session event log only.
    pub audit: Option<Arc<dyn AuditSink>>,
}

impl Default for McpCallbacks {
    fn default() -> Self {
        Self {
            sampling_router: Arc::new(UnavailableSamplingRouter),
            elicitation: Arc::new(DeclineElicitation),
            audit: None,
        }
    }
}

/// Adapter events worth surfacing to the user and the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpEvent {
    /// A tool/resource descriptor changed; registry version bumped.
    CapabilityChanged {
        /// Capability whose descriptor changed (or appeared/vanished).
        capability_id: String,
        /// Previous descriptor hash, when it existed before.
        old_hash: Option<String>,
        /// New descriptor hash, when it still exists.
        new_hash: Option<String>,
    },
    /// A downgrade grant stopped matching after a descriptor change.
    DowngradeVoided {
        /// Capability back to the conservative classification.
        capability_id: String,
    },
    /// Sampling was refused before any model could be reached.
    SamplingDenied {
        /// Normalized reason kind (`policy_denied`, `budget_exceeded`,
        /// `model_unavailable`).
        kind: ErrorKind,
    },
    /// Elicitation asking for credentials was refused.
    ElicitationCredentialRefused,
    /// A tool whose schema the validator does not enforce was
    /// dropped at discovery; the rest of the server stays usable.
    ToolSchemaRejected {
        /// Dropped tool name (untrusted display data).
        tool_name: String,
        /// Why its schema was refused.
        detail: String,
    },
    /// Server reported invocation progress (`notifications/progress`);
    /// message is untrusted display data, masked and truncated.
    Progress {
        /// Progress value reported by the server.
        progress: String,
        /// Total when reported.
        total: Option<String>,
        /// Masked progress message.
        message: Option<String>,
    },
    /// A subscribed resource changed
    /// (`notifications/resources/updated`); the URI is validated
    /// against the registered set before this event is recorded.
    ResourceUpdated {
        /// Updated resource URI.
        uri: String,
    },
    /// Refresh after `list_changed` failed; provider offers removed.
    RefreshFailed {
        /// Masked failure detail.
        detail: String,
    },
}

/// Discovery outcome of one connection.
#[derive(Debug, Clone)]
pub struct DiscoveryReport {
    /// Negotiated protocol version (one of the pinned pair).
    pub protocol_version: String,
    /// Server implementation name (untrusted display data).
    pub server_name: String,
    /// Server implementation version (untrusted display data).
    pub server_version: String,
    /// Tool capabilities registered.
    pub tool_count: usize,
    /// Resource capabilities registered (fixed plus templates).
    pub resource_count: usize,
}

/// Sanitizes an external name into one capability-id segment. When
/// sanitization changes the name, a short hash suffix keeps distinct
/// external names (`a-b` vs `a_b`) from colliding.
#[must_use]
pub fn sanitize_segment(raw: &str) -> String {
    let mut segment: String = raw
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    while segment.starts_with('_') {
        segment.remove(0);
    }
    if segment.is_empty() || segment.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        segment = format!("x{segment}");
    }
    if segment != raw {
        let digest = Sha256::digest(raw.as_bytes());
        segment = format!("{segment}_{}", &hex::encode(digest)[..8]);
    }
    segment
}

/// Capability id for one tool: `mcp.<server_id>.<tool>`.
#[must_use]
#[allow(clippy::expect_used, clippy::missing_panics_doc)] // fallback id
// is a compile-time constant covered by tests
pub fn tool_capability_id(server_id: &str, tool_name: &str) -> CapabilityId {
    let raw = format!(
        "mcp.{}.{}",
        sanitize_segment(server_id),
        sanitize_segment(tool_name)
    );
    // Sanitized segments always satisfy the id contract; the fallback
    // only guards against a future contract change.
    CapabilityId::parse(&raw)
        .unwrap_or_else(|_| CapabilityId::parse("mcp.unknown.run").expect("constant id is valid"))
}

/// JSON nesting depth of a schema value (scalar = 1).
#[must_use]
pub fn json_depth(value: &Value) -> usize {
    match value {
        Value::Array(items) => 1 + items.iter().map(json_depth).max().unwrap_or(0),
        Value::Object(map) => 1 + map.values().map(json_depth).max().unwrap_or(0),
        _ => 1,
    }
}

/// Descriptor hash over name, input/output schemas, annotations and
/// metadata (canonical JSON, length-prefixed). Any change bumps the
/// internal descriptor version and voids downgrade grants.
#[must_use]
pub fn descriptor_hash(parts: &Value) -> String {
    let canonical = canonical_json(parts);
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

/// Fail closed at discovery: a schema using keywords the runtime
/// validator does not enforce (pattern, format, external $ref, ...)
/// is refused here instead of being registered and silently
/// under-validated at invocation. The caller drops only that tool
/// (with a warning), not the whole server.
fn check_tool_schemas(
    name: &str,
    input_schema: &Value,
    output_schema: Option<&Value>,
) -> Result<(), McpError> {
    check_schema(input_schema).map_err(|reason| {
        McpError::new(
            ErrorKind::InvalidOutput,
            format!("tool {name} input schema unsupported: {reason}"),
        )
    })?;
    if let Some(schema) = output_schema {
        check_schema(schema).map_err(|reason| {
            McpError::new(
                ErrorKind::InvalidOutput,
                format!("tool {name} output schema unsupported: {reason}"),
            )
        })?;
    }
    Ok(())
}

/// Why a tool's schema cannot be registered, if it cannot: too
/// deep, or keywords the validator does not enforce. `None` means
/// the tool may be registered.
fn tool_schema_defect(
    name: &str,
    input_schema: &Value,
    output_schema: Option<&Value>,
) -> Option<String> {
    if json_depth(input_schema) > MAX_SCHEMA_DEPTH
        || output_schema.is_some_and(|schema| json_depth(schema) > MAX_SCHEMA_DEPTH)
    {
        return Some(format!("schema exceeds depth {MAX_SCHEMA_DEPTH}"));
    }
    check_tool_schemas(name, input_schema, output_schema)
        .err()
        .map(|error| error.detail)
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars().take(max).collect()
    }
}

/// True when an elicitation form asks for credentials: field names,
/// titles, descriptions or `format: password` mentioning passwords,
/// tokens, secrets, one-time codes or keys. Such forms are refused
/// before the user ever sees them.
#[must_use]
pub fn elicitation_requests_credentials(schema: &Value) -> bool {
    const MARKERS: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "token",
        "secret",
        "otp",
        "one_time",
        "one-time",
        "one time",
        "verification_code",
        "verification code",
        "api_key",
        "apikey",
        "api-key",
        "private_key",
        "private key",
        "credential",
        "auth_code",
        "pin_code",
    ];
    fn scan(value: &Value, markers: &[&str]) -> bool {
        match value {
            Value::Object(map) => {
                if map.get("format").and_then(Value::as_str) == Some("password") {
                    return true;
                }
                map.iter().any(|(key, child)| {
                    let key_lc = key.to_ascii_lowercase();
                    (matches!(key_lc.as_str(), "title" | "description")
                        && child.as_str().is_some_and(|text| {
                            let text = text.to_ascii_lowercase();
                            markers.iter().any(|m| text.contains(m))
                        }))
                        || scan(child, markers)
                })
            }
            Value::Array(items) => items.iter().any(|item| scan(item, markers)),
            _ => false,
        }
    }
    // Field names themselves are the strongest signal.
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for name in properties.keys() {
            let name_lc = name.to_ascii_lowercase();
            if MARKERS.iter().any(|m| name_lc.contains(m)) {
                return true;
            }
        }
    }
    scan(schema, MARKERS)
}

/// Pure sampling gate, checked before any router call: policy, tools,
/// context inclusion and the token ceiling. Returns the refusal kind.
fn sampling_gate(
    policy: SamplingPolicy,
    has_tools: bool,
    include_context: Option<&ContextInclusion>,
    max_tokens: u32,
) -> Result<(), ErrorKind> {
    let SamplingPolicy::AllowViaLlmChat {
        max_tokens: cap, ..
    } = policy
    else {
        return Err(ErrorKind::PolicyDenied);
    };
    if has_tools {
        return Err(ErrorKind::PolicyDenied);
    }
    if matches!(
        include_context,
        Some(ContextInclusion::AllServers | ContextInclusion::ThisServer)
    ) {
        return Err(ErrorKind::PolicyDenied);
    }
    if max_tokens > cap {
        return Err(ErrorKind::BudgetExceeded);
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ToolEntry {
    tool_name: String,
    descriptor_hash: String,
    descriptor_version: u64,
    input_schema: Value,
    output_schema: Option<Value>,
    offer: ProviderOffer,
}

#[derive(Debug, Clone)]
enum ResourceKind {
    Fixed { uri: String },
    Template { template: String },
}

#[derive(Debug, Clone)]
struct ResourceEntry {
    kind: ResourceKind,
    descriptor_hash: String,
    descriptor_version: u64,
    mime_type: Option<String>,
    offer: ProviderOffer,
}

#[derive(Debug, Default)]
struct SessionState {
    tools: BTreeMap<String, ToolEntry>,
    resources: BTreeMap<String, ResourceEntry>,
    events: Vec<McpEvent>,
    available: bool,
    /// (capability, grant hash) pairs already reported voided.
    voided_grants: Vec<(String, String)>,
}

/// Per-session sampling budget: request count, committed cost and
/// cost reserved by in-flight requests. A request reserves the
/// whole remaining cost budget before awaiting the router, so
/// concurrent requests cannot each spend the same remaining budget
/// and jointly exceed the cap; settlement charges the actual cost
/// and returns the rest, and dropping the reservation (error,
/// timeout, cancellation) releases it uncharged.
#[derive(Debug, Default)]
struct SamplingBudget {
    state: Mutex<SamplingBudgetState>,
}

#[derive(Debug, Default)]
struct SamplingBudgetState {
    requests_used: u32,
    committed_cost_micros: u64,
    reserved_cost_micros: u64,
}

/// One in-flight sampling reservation. Settled explicitly on
/// success; released by `Drop` on every other path.
struct SamplingReservation {
    budget: Arc<SamplingBudget>,
    reserved_cost_micros: u64,
    settled: bool,
}

impl SamplingBudget {
    /// Reserves one request slot and the entire remaining cost
    /// budget. Returns the reservation (whose amount is the cost
    /// ceiling handed to the router), or the usage snapshot when a
    /// cap is already exhausted.
    fn reserve(
        self: &Arc<Self>,
        max_requests: u32,
        max_cost_micros: u64,
    ) -> Result<SamplingReservation, (u32, u64)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let spent = state
            .committed_cost_micros
            .saturating_add(state.reserved_cost_micros);
        if state.requests_used >= max_requests || spent >= max_cost_micros {
            return Err((state.requests_used, spent));
        }
        state.requests_used += 1;
        let reserved = max_cost_micros - spent;
        state.reserved_cost_micros = state.reserved_cost_micros.saturating_add(reserved);
        Ok(SamplingReservation {
            budget: Arc::clone(self),
            reserved_cost_micros: reserved,
            settled: false,
        })
    }
}

impl SamplingReservation {
    /// Cost ceiling for this request: the reserved amount.
    fn ceiling(&self) -> u64 {
        self.reserved_cost_micros
    }

    /// Settles with the actual cost (`None` = usage unreported:
    /// charge the full reservation rather than zero). Returns the
    /// amount charged.
    fn settle(mut self, actual_cost_micros: Option<u64>) -> u64 {
        let charged = actual_cost_micros.unwrap_or(self.reserved_cost_micros);
        {
            let mut state = self
                .budget
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.reserved_cost_micros = state
                .reserved_cost_micros
                .saturating_sub(self.reserved_cost_micros);
            state.committed_cost_micros = state.committed_cost_micros.saturating_add(charged);
        }
        self.settled = true;
        charged
    }
}

impl Drop for SamplingReservation {
    fn drop(&mut self) {
        if !self.settled {
            let mut state = self
                .budget
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.reserved_cost_micros = state
                .reserved_cost_micros
                .saturating_sub(self.reserved_cost_micros);
        }
    }
}

struct Handler {
    config: McpServerConfig,
    callbacks: McpCallbacks,
    list_changed: mpsc::UnboundedSender<()>,
    events: Arc<Mutex<Vec<McpEvent>>>,
    /// Sampling budget ledger for this session.
    sampling_budget: Arc<SamplingBudget>,
    /// Denial audit counts by kind, so a server spamming refused
    /// sampling cannot flood the audit log: the first denial and
    /// every hundredth are recorded, with the running count.
    denial_audit_counts: Mutex<std::collections::BTreeMap<String, u64>>,
}

impl Handler {
    fn audit(&self, kind: &str, detail: &Value) {
        if let Some(audit) = &self.callbacks.audit {
            let _ = audit.record(kind, &self.config.server_id, &detail.to_string());
        }
    }

    /// Audit-logs a sampling/elicitation denial without letting a
    /// spamming server flood the audit log: the first denial of
    /// each kind and every hundredth after it are recorded, with
    /// the running `denied_count` for that kind.
    fn audit_denial(&self, kind: &str, detail: &Value) {
        let count = {
            let mut counts = self
                .denial_audit_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let count = counts.entry(kind.to_owned()).or_insert(0);
            *count += 1;
            *count
        };
        if count == 1 || count.is_multiple_of(100) {
            let mut detail = detail.clone();
            if let Some(object) = detail.as_object_mut() {
                object.insert("denied_count".to_owned(), json!(count));
            }
            self.audit(kind, &detail);
        }
    }

    fn push_event(&self, event: McpEvent) {
        if let Ok(mut events) = self.events.lock() {
            events.push(event);
            let excess = events.len().saturating_sub(1000);
            if excess > 0 {
                events.drain(..excess);
            }
        }
    }

    #[allow(deprecated)] // sampling types are deprecated upstream; the
    // pinned protocol versions still define them and policy governs use
    async fn handle_sampling(
        &self,
        params: CreateMessageRequestParams,
    ) -> Result<rmcp::model::CreateMessageResult, McpWireError> {
        let has_tools =
            params.tools.as_ref().is_some_and(|t| !t.is_empty()) || params.tool_choice.is_some();
        if let Err(kind) = sampling_gate(
            self.config.sampling,
            has_tools,
            params.include_context.as_ref(),
            params.max_tokens,
        ) {
            self.push_event(McpEvent::SamplingDenied { kind });
            self.audit_denial(
                "mcp_sampling_denied",
                &json!({"server_id": self.config.server_id, "kind": kind.as_str()}),
            );
            return Err(wire_error(kind, "sampling refused by policy"));
        }
        let messages = serde_json::to_value(&params.messages).unwrap_or(Value::Null);
        if messages.to_string().len() > 256 * 1024 {
            self.push_event(McpEvent::SamplingDenied {
                kind: ErrorKind::BudgetExceeded,
            });
            return Err(wire_error(
                ErrorKind::BudgetExceeded,
                "sampling request exceeds size budget",
            ));
        }
        let SamplingPolicy::AllowViaLlmChat {
            max_requests,
            max_cost_micros,
            locality_pin,
            classification,
            ..
        } = self.config.sampling
        else {
            return Err(wire_error(
                ErrorKind::PolicyDenied,
                "sampling refused by policy",
            ));
        };
        // Reserve before awaiting the router: the request slot and
        // the whole remaining cost budget are held for this request
        // alone, so a concurrent request cannot spend the same
        // budget and jointly exceed the cap. The reservation is
        // settled with the actual cost on success and released
        // uncharged on error, timeout or cancellation (Drop).
        let reservation = match self.sampling_budget.reserve(max_requests, max_cost_micros) {
            Ok(reservation) => reservation,
            Err((requests_used, cost_micros_used)) => {
                self.push_event(McpEvent::SamplingDenied {
                    kind: ErrorKind::BudgetExceeded,
                });
                self.audit_denial(
                    "mcp_sampling_cap_exhausted",
                    &json!({
                        "server_id": self.config.server_id,
                        "requests_used": requests_used,
                        "max_requests": max_requests,
                        "cost_micros_used": cost_micros_used,
                        "max_cost_micros": max_cost_micros,
                    }),
                );
                return Err(wire_error(
                    ErrorKind::BudgetExceeded,
                    "sampling cost/rate cap exhausted for this session",
                ));
            }
        };
        // The allowed event records the full terms the request was
        // admitted under: every cap plus locality/classification.
        self.audit(
            "mcp_sampling_allowed",
            &json!({
                "server_id": self.config.server_id,
                "max_tokens": params.max_tokens,
                "max_requests": max_requests,
                "max_cost_micros": max_cost_micros,
                "reserved_cost_micros": reservation.ceiling(),
                "locality_pin": locality_pin.as_str(),
                "classification": format!("{classification:?}").to_lowercase(),
            }),
        );
        let request = SamplingRequest {
            server_id: self.config.server_id.clone(),
            messages,
            system_prompt: params.system_prompt.clone(),
            max_tokens: params.max_tokens,
            locality_pin,
            classification,
            max_cost_micros: reservation.ceiling(),
        };
        match self.callbacks.sampling_router.sample(request).await {
            Ok(outcome) => {
                let usage_reported = outcome.cost_micros.is_some();
                let charged = reservation.settle(outcome.cost_micros);
                self.audit(
                    "mcp_sampling_routed",
                    &json!({
                        "server_id": self.config.server_id,
                        "via": "llm.chat",
                        "model": outcome.model,
                        "max_tokens": params.max_tokens,
                        "cost_micros": charged,
                        "usage_reported": usage_reported,
                        "locality_pin": locality_pin.as_str(),
                        "classification": format!("{classification:?}").to_lowercase(),
                    }),
                );
                Ok(rmcp::model::CreateMessageResult::new(
                    rmcp::model::SamplingMessage::assistant_text(outcome.text),
                    outcome.model,
                ))
            }
            Err(kind) => {
                // Reservation drops here: released uncharged.
                drop(reservation);
                self.push_event(McpEvent::SamplingDenied { kind });
                self.audit_denial(
                    "mcp_sampling_denied",
                    &json!({"server_id": self.config.server_id, "kind": kind.as_str()}),
                );
                Err(wire_error(kind, "no model provider available via llm.chat"))
            }
        }
    }

    async fn handle_elicitation(
        &self,
        params: ElicitRequestParams,
    ) -> Result<ElicitResult, McpWireError> {
        let (request, schema) = match &params {
            ElicitRequestParams::FormElicitationParams {
                message,
                requested_schema,
                ..
            } => {
                let schema = serde_json::to_value(requested_schema).unwrap_or(Value::Null);
                if elicitation_requests_credentials(&schema) {
                    self.push_event(McpEvent::ElicitationCredentialRefused);
                    self.audit_denial(
                        "mcp_elicitation_credential_refused",
                        &json!({"server_id": self.config.server_id}),
                    );
                    return Err(wire_error(
                        ErrorKind::PolicyDenied,
                        "elicitation requesting credentials is refused",
                    ));
                }
                (
                    ElicitationRequest::Form {
                        server_id: self.config.server_id.clone(),
                        message: truncate_chars(message, 2000),
                        requested_schema: schema.clone(),
                    },
                    Some(schema),
                )
            }
            ElicitRequestParams::UrlElicitationParams { message, url, .. } => {
                // URL mode only over https to a public host, no userinfo:
                // the user sees the full domain and decides themselves.
                let policy = UriPolicy {
                    allowed_schemes: vec!["https".to_owned()],
                    ..UriPolicy::default()
                };
                if uri::validate_uri(&policy, url).is_err() {
                    return Err(wire_error(
                        ErrorKind::PolicyDenied,
                        "elicitation url is not an allowed https destination",
                    ));
                }
                (
                    ElicitationRequest::Url {
                        server_id: self.config.server_id.clone(),
                        message: truncate_chars(message, 2000),
                        url: url.clone(),
                    },
                    None,
                )
            }
            _ => {
                return Ok(ElicitResult::new(ElicitationAction::Decline));
            }
        };
        let answer = tokio::time::timeout(
            self.config.elicitation_timeout,
            self.callbacks.elicitation.elicit(request),
        )
        .await
        .unwrap_or(ElicitationResponse::Decline);
        Ok(match answer {
            ElicitationResponse::Accept(content) => {
                // Form content must be an object with only declared
                // fields; anything else is a decline, not a guess.
                if let Some(schema) = &schema {
                    let valid = content.as_object().is_some_and(|object| {
                        schema
                            .get("properties")
                            .and_then(Value::as_object)
                            .is_none_or(|properties| {
                                object.keys().all(|key| properties.contains_key(key))
                            })
                    });
                    if !valid {
                        return Ok(ElicitResult::new(ElicitationAction::Decline));
                    }
                }
                ElicitResult::new(ElicitationAction::Accept).with_content(content)
            }
            ElicitationResponse::Decline => ElicitResult::new(ElicitationAction::Decline),
            ElicitationResponse::Cancel => ElicitResult::new(ElicitationAction::Cancel),
        })
    }
}

/// JSON-RPC error carrying the normalized kind in `data.kind`, so the
/// server (and tests) can tell `policy_denied` from `model_unavailable`
/// without parsing message text.
fn wire_error(kind: ErrorKind, message: &str) -> McpWireError {
    McpWireError::new(
        ErrorCode(-32000),
        format!("{}: {message}", kind.as_str()),
        Some(json!({"kind": kind.as_str()})),
    )
}

impl Service<RoleClient> for Handler {
    async fn handle_request(
        &self,
        request: ServerRequest,
        _context: RequestContext<RoleClient>,
    ) -> Result<ClientResult, McpWireError> {
        match request {
            ServerRequest::PingRequest(_) => Ok(ClientResult::empty(())),
            ServerRequest::CreateMessageRequest(request) => self
                .handle_sampling(request.params)
                .await
                .map(Box::new)
                .map(ClientResult::CreateMessageResult),
            // Roots are not offered: path grants are enforced by the
            // sandbox and the URI allowlist, not advertised to servers.
            #[allow(deprecated)] // roots: defined by the pinned versions
            ServerRequest::ListRootsRequest(_) => Ok(ClientResult::ListRootsResult(
                rmcp::model::ListRootsResult::default(),
            )),
            ServerRequest::ElicitRequest(request) => self
                .handle_elicitation(request.params)
                .await
                .map(ClientResult::ElicitResult),
            ServerRequest::CustomRequest(request) => Err(McpWireError::new(
                ErrorCode::METHOD_NOT_FOUND,
                request.method,
                None,
            )),
            _ => Err(McpWireError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unsupported server request",
                None,
            )),
        }
    }

    #[allow(clippy::unused_async_trait_impl)] // trait signature is async
    async fn handle_notification(
        &self,
        notification: ServerNotification,
        _context: NotificationContext<RoleClient>,
    ) -> Result<(), McpWireError> {
        match notification {
            ServerNotification::ToolListChangedNotification(_)
            | ServerNotification::ResourceListChangedNotification(_)
            | ServerNotification::PromptListChangedNotification(_) => {
                let _ = self.list_changed.send(());
            }
            ServerNotification::ProgressNotification(notification) => {
                let params = notification.params;
                self.push_event(McpEvent::Progress {
                    progress: params.progress.to_string(),
                    total: params.total.map(|total| total.to_string()),
                    message: params.message.map(|message| mask_and_truncate(&message)),
                });
            }
            ServerNotification::ResourceUpdatedNotification(notification) => {
                // Only URIs passing the same allowlist as reads are
                // surfaced; anything else is dropped silently.
                let uri = notification.params.uri;
                let policy = self.config.uri_policy();
                if uri::validate_uri(&policy, &uri).is_ok() {
                    self.push_event(McpEvent::ResourceUpdated { uri });
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn get_info(&self) -> ClientConfig {
        let mut capabilities = ClientCapabilities::default();
        // Sampling is declared so servers ask instead of assuming, but
        // every request passes the policy gate; tools/context support
        // is not declared. Elicitation form and URL modes are handled
        // by the callback with credential refusal.
        capabilities.sampling = Some(SamplingCapability::default());
        capabilities.elicitation = Some(
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::new())
                .with_url(UrlElicitationCapability::new()),
        );
        ClientConfig::new(
            capabilities,
            Implementation::new("veytron", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(ProtocolVersion::V_2025_11_25)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(&[ProtocolVersion::V_2025_11_25, ProtocolVersion::V_2025_06_18])
    }
}

/// One connected MCP server session. Cheap to clone; invocations are
/// concurrent up to the per-connection cap with a bounded queue.
#[derive(Clone)]
pub struct McpSession {
    inner: Arc<SessionInner>,
}

struct SessionInner {
    config: McpServerConfig,
    callbacks: McpCallbacks,
    peer: Peer<RoleClient>,
    running: AsyncMutex<Option<RunningService<RoleClient, Handler>>>,
    state: RwLock<SessionState>,
    handler_events: Arc<Mutex<Vec<McpEvent>>>,
    downgrades: Mutex<Vec<DowngradeGrant>>,
    registry: Mutex<Option<Arc<Mutex<Registry>>>>,
    permits: Arc<Semaphore>,
    in_system: AtomicUsize,
    protocol_version: String,
    server_name: String,
    server_version: String,
}

struct AdmissionGuard<'a> {
    in_system: &'a AtomicUsize,
}

impl Drop for AdmissionGuard<'_> {
    fn drop(&mut self) {
        self.in_system.fetch_sub(1, Ordering::SeqCst);
    }
}

impl McpSession {
    /// Connects over already-spawned stdio streams: pinned-version
    /// handshake, then tool/resource discovery. The caller owns
    /// spawning (sandboxed, command confirmed) and the child process.
    ///
    /// # Errors
    /// `protocol_unsupported` when the negotiated version is outside
    /// the pinned pair; `provider_unavailable` when the handshake or
    /// discovery cannot complete; `invalid_output` when the server
    /// lists more than the limits or malformed descriptors.
    pub async fn connect<R, W>(
        config: McpServerConfig,
        callbacks: McpCallbacks,
        read: R,
        write: W,
    ) -> Result<(Self, DiscoveryReport), McpError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        if config.server_id.trim().is_empty() {
            return Err(McpError::new(
                ErrorKind::InvalidInput,
                "server_id must not be empty",
            ));
        }
        let (list_changed_tx, mut list_changed_rx) = mpsc::unbounded_channel::<()>();
        let handler_events = Arc::new(Mutex::new(Vec::new()));
        let handler = Handler {
            config: config.clone(),
            callbacks: callbacks.clone(),
            list_changed: list_changed_tx,
            events: Arc::clone(&handler_events),
            sampling_budget: Arc::new(SamplingBudget::default()),
            denial_audit_counts: Mutex::new(std::collections::BTreeMap::new()),
        };
        let transport = rmcp::transport::async_rw::AsyncRwTransport::new_client(read, write)
            .with_max_line_length(MAX_MESSAGE_BYTES);
        let running = tokio::time::timeout(
            config.handshake_timeout,
            rmcp::service::serve_client(handler, transport),
        )
        .await
        .map_err(|_| {
            McpError::retryable(ErrorKind::ProviderUnavailable, "mcp handshake timed out")
        })?
        .map_err(|error| map_initialize_error(&error))?;
        let peer = running.peer().clone();
        let peer_info = peer.peer_info().ok_or_else(|| {
            McpError::new(
                ErrorKind::ProtocolUnsupported,
                "server did not report a protocol version",
            )
        })?;
        let protocol_version = peer_info.protocol_version.to_string();
        if protocol_version != PROTOCOL_PRIMARY && protocol_version != PROTOCOL_COMPAT {
            let mut running = running;
            let _ = running.close_with_timeout(Duration::from_secs(2)).await;
            return Err(McpError::new(
                ErrorKind::ProtocolUnsupported,
                format!("protocol_unsupported: server negotiated {protocol_version}"),
            ));
        }
        let (server_name, server_version) = peer_info.server_info.as_ref().map_or_else(
            || ("unknown".to_owned(), "unknown".to_owned()),
            |info| {
                (
                    truncate_chars(&info.name, 128),
                    truncate_chars(&info.version, 64),
                )
            },
        );
        let session = Self {
            inner: Arc::new(SessionInner {
                downgrades: Mutex::new(config.downgrades.clone()),
                config,
                callbacks,
                peer,
                running: AsyncMutex::new(Some(running)),
                state: RwLock::new(SessionState::default()),
                handler_events,
                registry: Mutex::new(None),
                permits: Arc::new(Semaphore::new(MAX_CONCURRENT_INVOCATIONS)),
                in_system: AtomicUsize::new(0),
                protocol_version: protocol_version.clone(),
                server_name: server_name.clone(),
                server_version: server_version.clone(),
            }),
        };
        let report = session.discover().await?;
        // Grants supplied at registration were confirmed earlier;
        // record their application so the audit trail is complete.
        for grant in session
            .inner
            .downgrades
            .lock()
            .map(|grants| grants.clone())
            .unwrap_or_default()
        {
            if session
                .descriptor_hash_of(grant.capability_id.as_str())
                .await
                .as_deref()
                == Some(grant.descriptor_hash.as_str())
            {
                session.audit(
                    "mcp_downgrade_applied",
                    &json!({
                        "server_id": session.server_id(),
                        "capability_id": grant.capability_id.as_str(),
                        "descriptor_hash": grant.descriptor_hash,
                    }),
                );
            }
        }
        // list_changed refresh loop: re-list, diff descriptor hashes,
        // update the bound registry (bumping its version) and record
        // capability.changed events. Debounced by draining bursts.
        let weak = Arc::downgrade(&session.inner);
        tokio::spawn(async move {
            while list_changed_rx.recv().await.is_some() {
                while list_changed_rx.try_recv().is_ok() {}
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let session = McpSession { inner };
                if let Err(error) = session.refresh().await {
                    session.record_refresh_failure(&error).await;
                }
            }
        });
        Ok((
            session,
            DiscoveryReport {
                protocol_version,
                server_name,
                server_version,
                tool_count: report.0,
                resource_count: report.1,
            },
        ))
    }

    /// Server install id.
    #[must_use]
    pub fn server_id(&self) -> &str {
        &self.inner.config.server_id
    }

    /// Provider id offers are registered under.
    #[must_use]
    pub fn provider_id(&self) -> String {
        self.inner.config.provider_id()
    }

    /// Negotiated protocol version.
    #[must_use]
    pub fn protocol_version(&self) -> &str {
        &self.inner.protocol_version
    }

    /// Server implementation name (untrusted display data).
    #[must_use]
    pub fn server_name(&self) -> &str {
        &self.inner.server_name
    }

    /// Server implementation version (untrusted display data).
    #[must_use]
    pub fn server_version(&self) -> &str {
        &self.inner.server_version
    }

    /// Binds the registry that `list_changed` refreshes and downgrade
    /// confirmations update. Offers are (re)registered immediately.
    pub async fn bind_registry(&self, registry: Arc<Mutex<Registry>>) {
        if let Ok(mut slot) = self.inner.registry.lock() {
            *slot = Some(registry);
        }
        self.sync_registry().await;
    }

    /// Current offers (tools plus resources) as registry entries.
    pub async fn offers(&self) -> Vec<ProviderOffer> {
        let state = self.inner.state.read().await;
        state
            .tools
            .values()
            .map(|entry| entry.offer.clone())
            .chain(state.resources.values().map(|entry| entry.offer.clone()))
            .collect()
    }

    /// Events recorded so far (descriptor changes, denials, refresh
    /// failures), oldest first.
    pub async fn events(&self) -> Vec<McpEvent> {
        let mut events = self
            .inner
            .handler_events
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default();
        events.extend(self.inner.state.read().await.events.iter().cloned());
        events
    }

    /// Descriptor hash currently registered for a capability.
    pub async fn descriptor_hash_of(&self, capability_id: &str) -> Option<String> {
        let state = self.inner.state.read().await;
        state
            .tools
            .get(capability_id)
            .map(|entry| entry.descriptor_hash.clone())
            .or_else(|| {
                state
                    .resources
                    .get(capability_id)
                    .map(|entry| entry.descriptor_hash.clone())
            })
    }

    /// Applies a user-confirmed classification downgrade. The
    /// confirmation callback receives the exact capability and
    /// descriptor hash; only a `true` answer for the current hash
    /// lowers the classification, and the grant is audited. Any later
    /// descriptor change voids it automatically.
    ///
    /// # Errors
    /// `invalid_input` for an unknown capability or stale hash,
    /// `policy_denied` when the user does not confirm.
    pub async fn confirm_downgrade(
        &self,
        capability_id: &CapabilityId,
        descriptor_hash: &str,
        side_effect: SideEffect,
        idempotency: Idempotency,
        confirm: &dyn Fn(&CapabilityId, &str, SideEffect, Idempotency) -> bool,
    ) -> Result<(), McpError> {
        let current = self
            .descriptor_hash_of(capability_id.as_str())
            .await
            .ok_or_else(|| McpError::new(ErrorKind::InvalidInput, "unknown mcp capability"))?;
        if current != descriptor_hash {
            return Err(McpError::new(
                ErrorKind::InvalidInput,
                "descriptor hash does not match the current descriptor",
            ));
        }
        if !confirm(capability_id, descriptor_hash, side_effect, idempotency) {
            return Err(McpError::new(
                ErrorKind::PolicyDenied,
                "downgrade not confirmed by the user",
            ));
        }
        if let Ok(mut grants) = self.inner.downgrades.lock() {
            grants.retain(|grant| &grant.capability_id != capability_id);
            grants.push(DowngradeGrant {
                capability_id: capability_id.clone(),
                descriptor_hash: descriptor_hash.to_owned(),
                side_effect,
                idempotency,
            });
        }
        self.audit(
            "mcp_downgrade_confirmed",
            &json!({
                "server_id": self.server_id(),
                "capability_id": capability_id.as_str(),
                "descriptor_hash": descriptor_hash,
                "side_effect": format!("{side_effect:?}").to_lowercase(),
                "idempotency": format!("{idempotency:?}").to_lowercase(),
            }),
        );
        // Rebuild offers so the confirmed classification takes effect.
        self.rebuild_offers().await;
        self.sync_registry().await;
        Ok(())
    }

    /// Closes the connection. In-flight invocations observe transport
    /// closure; the caller then stops the child process.
    pub async fn close(&self) {
        if let Some(mut running) = self.inner.running.lock().await.take() {
            let _ = running.close_with_timeout(Duration::from_secs(2)).await;
        }
        self.inner.state.write().await.available = false;
    }

    fn audit(&self, kind: &str, detail: &Value) {
        if let Some(audit) = &self.inner.callbacks.audit {
            let _ = audit.record(kind, self.server_id(), &detail.to_string());
        }
    }

    /// Records the warning for a tool dropped at discovery over an
    /// unsupported schema: audit entry plus a session event. The
    /// dropped tool is never registered, so it can never be invoked
    /// under-validated; the rest of the server stays usable.
    fn record_tool_schema_rejected(&self, name: &str, detail: &str) {
        let detail = truncate_chars(detail, 500);
        self.audit(
            "mcp_tool_schema_rejected",
            &json!({
                "server_id": self.server_id(),
                "tool_name": name,
                "detail": detail,
            }),
        );
        if let Ok(mut events) = self.inner.handler_events.lock() {
            events.push(McpEvent::ToolSchemaRejected {
                tool_name: name.to_owned(),
                detail,
            });
            let excess = events.len().saturating_sub(1000);
            if excess > 0 {
                events.drain(..excess);
            }
        }
    }

    async fn discover(&self) -> Result<(usize, usize), McpError> {
        let (tools, resources) = self.list_all().await?;
        let counts = (tools.len(), resources.len());
        let mut state = self.inner.state.write().await;
        state.tools = tools;
        state.resources = resources;
        state.available = true;
        Ok(counts)
    }

    /// Re-lists tools/resources, diffs descriptor hashes against the
    /// current state, bumps descriptor versions on change, records
    /// `capability.changed` and syncs the bound registry.
    ///
    /// # Errors
    /// The normalized listing failure; state is left untouched here
    /// (the refresh loop removes offers on failure).
    pub async fn refresh(&self) -> Result<(), McpError> {
        let (mut tools, mut resources) = self.list_all().await?;
        let mut events = Vec::new();
        {
            let mut state = self.inner.state.write().await;
            for (id, entry) in &mut tools {
                if let Some(old) = state.tools.get(id) {
                    if old.descriptor_hash == entry.descriptor_hash {
                        entry.descriptor_version = old.descriptor_version;
                    } else {
                        entry.descriptor_version = old.descriptor_version + 1;
                        events.push(McpEvent::CapabilityChanged {
                            capability_id: id.clone(),
                            old_hash: Some(old.descriptor_hash.clone()),
                            new_hash: Some(entry.descriptor_hash.clone()),
                        });
                    }
                } else {
                    events.push(McpEvent::CapabilityChanged {
                        capability_id: id.clone(),
                        old_hash: None,
                        new_hash: Some(entry.descriptor_hash.clone()),
                    });
                }
                entry.offer.descriptor.version =
                    semver::Version::new(1, entry.descriptor_version - 1, 0);
            }
            for id in state.tools.keys() {
                if !tools.contains_key(id) {
                    events.push(McpEvent::CapabilityChanged {
                        capability_id: id.clone(),
                        old_hash: state
                            .tools
                            .get(id)
                            .map(|entry| entry.descriptor_hash.clone()),
                        new_hash: None,
                    });
                }
            }
            for (id, entry) in &mut resources {
                if let Some(old) = state.resources.get(id) {
                    if old.descriptor_hash == entry.descriptor_hash {
                        entry.descriptor_version = old.descriptor_version;
                    } else {
                        entry.descriptor_version = old.descriptor_version + 1;
                        events.push(McpEvent::CapabilityChanged {
                            capability_id: id.clone(),
                            old_hash: Some(old.descriptor_hash.clone()),
                            new_hash: Some(entry.descriptor_hash.clone()),
                        });
                    }
                } else {
                    events.push(McpEvent::CapabilityChanged {
                        capability_id: id.clone(),
                        old_hash: None,
                        new_hash: Some(entry.descriptor_hash.clone()),
                    });
                }
                entry.offer.descriptor.version =
                    semver::Version::new(1, entry.descriptor_version - 1, 0);
            }
            for id in state.resources.keys() {
                if !resources.contains_key(id) {
                    events.push(McpEvent::CapabilityChanged {
                        capability_id: id.clone(),
                        old_hash: state
                            .resources
                            .get(id)
                            .map(|entry| entry.descriptor_hash.clone()),
                        new_hash: None,
                    });
                }
            }
            state.tools = tools;
            state.resources = resources;
            state.available = true;
            state.events.extend(events.iter().cloned());
        }
        for event in &events {
            if let McpEvent::CapabilityChanged {
                capability_id,
                old_hash,
                new_hash,
            } = event
            {
                self.audit(
                    "capability.changed",
                    &json!({
                        "server_id": self.server_id(),
                        "capability_id": capability_id,
                        "old_descriptor_hash": old_hash,
                        "new_descriptor_hash": new_hash,
                    }),
                );
            }
        }
        self.rebuild_offers().await;
        self.sync_registry().await;
        Ok(())
    }

    async fn record_refresh_failure(&self, error: &McpError) {
        {
            let mut state = self.inner.state.write().await;
            state.available = false;
            state.tools.clear();
            state.resources.clear();
            state.events.push(McpEvent::RefreshFailed {
                detail: error.detail.clone(),
            });
        }
        self.sync_registry().await;
    }

    /// Re-applies classification (conservative default or hash-bound
    /// downgrade) to every current offer.
    async fn rebuild_offers(&self) {
        let grants = self
            .inner
            .downgrades
            .lock()
            .map(|grants| grants.clone())
            .unwrap_or_default();
        let mut voided = Vec::new();
        {
            let mut state = self.inner.state.write().await;
            let mut newly_voided: Vec<(String, String)> = Vec::new();
            for (id, entry) in &state.tools {
                for grant in grants.iter().filter(|grant| {
                    grant.capability_id.as_str() == id
                        && grant.descriptor_hash != entry.descriptor_hash
                }) {
                    let key = (id.clone(), grant.descriptor_hash.clone());
                    if !state.voided_grants.contains(&key) && !newly_voided.contains(&key) {
                        newly_voided.push(key);
                    }
                }
            }
            for (id, entry) in &mut state.tools {
                let grant = grants.iter().find(|grant| {
                    grant.capability_id.as_str() == id
                        && grant.descriptor_hash == entry.descriptor_hash
                });
                if let Some(grant) = grant {
                    entry.offer.descriptor.side_effect = grant.side_effect;
                    entry.offer.descriptor.idempotency = grant.idempotency;
                } else {
                    entry.offer.descriptor.side_effect = SideEffect::Destructive;
                    entry.offer.descriptor.idempotency = Idempotency::NonIdempotent;
                }
            }
            for (id, hash) in newly_voided {
                state.voided_grants.push((id.clone(), hash));
                state.events.push(McpEvent::DowngradeVoided {
                    capability_id: id.clone(),
                });
                voided.push(id);
            }
            let excess = state.events.len().saturating_sub(1000);
            if excess > 0 {
                state.events.drain(..excess);
            }
        }
        for id in voided {
            self.audit(
                "mcp_downgrade_voided",
                &json!({"server_id": self.server_id(), "capability_id": id}),
            );
        }
    }

    async fn sync_registry(&self) {
        let registry = self
            .inner
            .registry
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        let Some(registry) = registry else {
            return;
        };
        let offers = self.offers().await;
        if let Ok(mut registry) = registry.lock() {
            if let Ok(provider_id) = ProviderId::new(self.provider_id()) {
                registry.remove_provider(&provider_id);
            }
            for offer in offers {
                if let Err(error) = registry.register(offer.clone()) {
                    drop(registry);
                    self.audit(
                        "mcp_offer_register_failed",
                        &json!({
                            "server_id": self.server_id(),
                            "capability_id": offer.descriptor.id.as_str(),
                            "error": error.to_string(),
                        }),
                    );
                    return;
                }
            }
        }
    }
}

impl McpSession {
    async fn list_all(
        &self,
    ) -> Result<(BTreeMap<String, ToolEntry>, BTreeMap<String, ResourceEntry>), McpError> {
        let deadline = self.inner.config.list_timeout;
        let tools = tokio::time::timeout(deadline, self.list_tools_paginated())
            .await
            .map_err(|_| {
                McpError::retryable(ErrorKind::ProviderUnavailable, "tools/list timed out")
            })??;
        let (fixed, templates) = tokio::time::timeout(deadline, self.list_resources_paginated())
            .await
            .map_err(|_| {
                McpError::retryable(ErrorKind::ProviderUnavailable, "resources/list timed out")
            })??;
        let tool_entries = self.build_tool_entries(tools)?;
        let resource_entries = self.build_resource_entries(fixed, templates)?;
        Ok((tool_entries, resource_entries))
    }

    async fn list_tools_paginated(&self) -> Result<Vec<Tool>, McpError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = cursor
                .clone()
                .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
            let result: ListToolsResult = self
                .inner
                .peer
                .list_tools(params)
                .await
                .map_err(|error| map_service_error(&error, false))?;
            tools.extend(result.tools);
            if tools.len() > MAX_TOOLS {
                return Err(McpError::new(
                    ErrorKind::InvalidOutput,
                    format!("server lists more than {MAX_TOOLS} tools"),
                ));
            }
            match result.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => return Ok(tools),
            }
        }
    }

    async fn list_resources_paginated(
        &self,
    ) -> Result<
        (
            Vec<rmcp::model::Resource>,
            Vec<rmcp::model::ResourceTemplate>,
        ),
        McpError,
    > {
        // Servers without the resources capability answer method-not-found;
        // that is an empty resource set, not a discovery failure.
        let mut fixed = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = cursor
                .clone()
                .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
            match self.inner.peer.list_resources(params).await {
                Ok(result) => {
                    let result: ListResourcesResult = result;
                    fixed.extend(result.resources);
                    if fixed.len() > MAX_RESOURCES {
                        return Err(McpError::new(
                            ErrorKind::InvalidOutput,
                            format!("server lists more than {MAX_RESOURCES} resources"),
                        ));
                    }
                    match result.next_cursor {
                        Some(next) if !next.is_empty() => cursor = Some(next),
                        _ => break,
                    }
                }
                Err(error) if is_method_not_found(&error) => break,
                Err(error) => return Err(map_service_error(&error, false)),
            }
        }
        let mut templates = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = cursor
                .clone()
                .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
            match self.inner.peer.list_resource_templates(params).await {
                Ok(result) => {
                    let result: ListResourceTemplatesResult = result;
                    templates.extend(result.resource_templates);
                    if fixed.len() + templates.len() > MAX_RESOURCES {
                        return Err(McpError::new(
                            ErrorKind::InvalidOutput,
                            format!("server lists more than {MAX_RESOURCES} resources"),
                        ));
                    }
                    match result.next_cursor {
                        Some(next) if !next.is_empty() => cursor = Some(next),
                        _ => break,
                    }
                }
                Err(error) if is_method_not_found(&error) => break,
                Err(error) => return Err(map_service_error(&error, false)),
            }
        }
        Ok((fixed, templates))
    }

    fn build_tool_entries(
        &self,
        tools: Vec<Tool>,
    ) -> Result<BTreeMap<String, ToolEntry>, McpError> {
        let config = &self.inner.config;
        let grants = self
            .inner
            .downgrades
            .lock()
            .map(|grants| grants.clone())
            .unwrap_or_default();
        let mut entries = BTreeMap::new();
        for tool in tools {
            let name = tool.name.to_string();
            if name.is_empty()
                || name.chars().count() > MAX_TOOL_NAME_CHARS
                || name.chars().any(char::is_control)
            {
                return Err(McpError::new(
                    ErrorKind::InvalidOutput,
                    "tool name violates length or character limits",
                ));
            }
            let input_schema = Value::Object(tool.input_schema.as_ref().clone());
            let output_schema = tool
                .output_schema
                .as_ref()
                .map(|schema| Value::Object(schema.as_ref().clone()));
            if let Some(detail) = tool_schema_defect(&name, &input_schema, output_schema.as_ref()) {
                self.record_tool_schema_rejected(&name, &detail);
                continue;
            }
            let annotations = serde_json::to_value(&tool.annotations).unwrap_or(Value::Null);
            let metadata = serde_json::to_value(&tool.meta).unwrap_or(Value::Null);
            let hash = descriptor_hash(&json!({
                "kind": "tool",
                "name": name,
                "title": tool.title,
                "description": tool.description,
                "input_schema": input_schema,
                "output_schema": output_schema,
                "annotations": annotations,
                "metadata": metadata,
            }));
            let capability_id = tool_capability_id(&config.server_id, &name);
            if entries.contains_key(capability_id.as_str()) {
                return Err(McpError::new(
                    ErrorKind::InvalidOutput,
                    format!("duplicate tool capability {capability_id}"),
                ));
            }
            // Annotations are display hints only: classification comes
            // from the conservative default or a hash-bound user grant,
            // never from readOnlyHint/destructiveHint/idempotentHint.
            let grant = grants.iter().find(|grant| {
                grant.capability_id == capability_id && grant.descriptor_hash == hash
            });
            let (side_effect, idempotency) = grant.map_or(
                (SideEffect::Destructive, Idempotency::NonIdempotent),
                |grant| (grant.side_effect, grant.idempotency),
            );
            let title = truncate_chars(tool.title.as_deref().unwrap_or(&name), 200);
            let description = truncate_chars(
                &format!(
                    "[untrusted MCP tool description] {}",
                    tool.description.as_deref().unwrap_or("")
                ),
                2000,
            );
            let offer = ProviderOffer {
                provider_id: ProviderId::new(config.provider_id())
                    .map_err(|e| McpError::new(ErrorKind::InvalidInput, e.to_string()))?,
                descriptor: CapabilityDescriptor {
                    id: capability_id.clone(),
                    version: semver::Version::new(1, 0, 0),
                    title,
                    description,
                    input_schema: input_schema.clone(),
                    output_schema: tool_output_wrapper_schema(),
                    side_effect,
                    idempotency,
                    streaming: Streaming::None,
                    errors: vec![
                        ErrorKind::ToolError,
                        ErrorKind::OutcomeUnknown,
                        ErrorKind::ProviderUnavailable,
                        ErrorKind::InvalidInput,
                        ErrorKind::InvalidOutput,
                        ErrorKind::Cancelled,
                        ErrorKind::Overloaded,
                        ErrorKind::PolicyDenied,
                    ],
                    timeout_ms: config.invoke_timeout_ms,
                    data_classification: DataClassification::Personal,
                    deprecated: false,
                    replaced_by: None,
                },
                trust_tier: TrustTier::T3,
                lifecycle: Lifecycle::Ready,
                health: Health::Healthy,
            };
            entries.insert(
                capability_id.as_str().to_owned(),
                ToolEntry {
                    tool_name: name,
                    descriptor_hash: hash,
                    descriptor_version: 1,
                    input_schema,
                    output_schema,
                    offer,
                },
            );
        }
        Ok(entries)
    }

    fn build_resource_entries(
        &self,
        fixed: Vec<rmcp::model::Resource>,
        templates: Vec<rmcp::model::ResourceTemplate>,
    ) -> Result<BTreeMap<String, ResourceEntry>, McpError> {
        let config = &self.inner.config;
        let mut entries: BTreeMap<String, ResourceEntry> = BTreeMap::new();
        let mut used_segments: Vec<String> = Vec::new();
        let mut segment_for = |name: &str, identity: &str| -> String {
            let mut segment = sanitize_segment(name);
            if used_segments.contains(&segment) {
                let digest = Sha256::digest(identity.as_bytes());
                segment = format!("{segment}_{}", &hex::encode(digest)[..8]);
            }
            used_segments.push(segment.clone());
            segment
        };
        for resource in fixed {
            let hash = descriptor_hash(&json!({
                "kind": "resource",
                "uri": resource.uri,
                "name": resource.name,
                "title": resource.title,
                "description": resource.description,
                "mime_type": resource.mime_type,
                "metadata": serde_json::to_value(&resource.meta).unwrap_or(Value::Null),
            }));
            let segment = segment_for(&resource.name, &resource.uri);
            let capability_id = resource_capability_id(&config.server_id, &segment);
            let offer = self.resource_offer(
                &capability_id,
                resource.title.as_deref().unwrap_or(&resource.name),
                resource.description.as_deref().unwrap_or(""),
                json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            )?;
            entries.insert(
                capability_id.as_str().to_owned(),
                ResourceEntry {
                    kind: ResourceKind::Fixed { uri: resource.uri },
                    descriptor_hash: hash,
                    descriptor_version: 1,
                    mime_type: resource.mime_type,
                    offer,
                },
            );
        }
        for template in templates {
            if !uri::template_is_supported(&template.uri_template) {
                // Unsupported template syntax is skipped, never guessed:
                // the resource simply does not become a capability.
                continue;
            }
            let variables = uri::template_variables(&template.uri_template);
            let mut properties = Map::new();
            for variable in &variables {
                properties.insert(
                    variable.clone(),
                    json!({"type": "string", "minLength": 1, "maxLength": 512}),
                );
            }
            let input_schema = json!({
                "type": "object",
                "properties": properties,
                "required": variables,
                "additionalProperties": false
            });
            let hash = descriptor_hash(&json!({
                "kind": "resource_template",
                "uri_template": template.uri_template,
                "name": template.name,
                "title": template.title,
                "description": template.description,
                "mime_type": template.mime_type,
                "metadata": serde_json::to_value(&template.meta).unwrap_or(Value::Null),
            }));
            let segment = segment_for(&template.name, &template.uri_template);
            let capability_id = resource_capability_id(&config.server_id, &segment);
            let offer = self.resource_offer(
                &capability_id,
                template.title.as_deref().unwrap_or(&template.name),
                template.description.as_deref().unwrap_or(""),
                input_schema,
            )?;
            entries.insert(
                capability_id.as_str().to_owned(),
                ResourceEntry {
                    kind: ResourceKind::Template {
                        template: template.uri_template,
                    },
                    descriptor_hash: hash,
                    descriptor_version: 1,
                    mime_type: template.mime_type,
                    offer,
                },
            );
        }
        Ok(entries)
    }

    fn resource_offer(
        &self,
        capability_id: &CapabilityId,
        title: &str,
        description: &str,
        input_schema: Value,
    ) -> Result<ProviderOffer, McpError> {
        let config = &self.inner.config;
        Ok(ProviderOffer {
            provider_id: ProviderId::new(config.provider_id())
                .map_err(|e| McpError::new(ErrorKind::InvalidInput, e.to_string()))?,
            descriptor: CapabilityDescriptor {
                id: capability_id.clone(),
                version: semver::Version::new(1, 0, 0),
                title: truncate_chars(title, 200),
                description: truncate_chars(
                    &format!("[untrusted MCP resource description] {description}"),
                    2000,
                ),
                input_schema,
                output_schema: resource_output_wrapper_schema(),
                // Resources are reads by contract; the URI allowlist is
                // the boundary, and trust stays untrusted (T3).
                side_effect: SideEffect::Read,
                idempotency: Idempotency::Idempotent,
                streaming: Streaming::None,
                errors: vec![
                    ErrorKind::ToolError,
                    ErrorKind::OutcomeUnknown,
                    ErrorKind::ProviderUnavailable,
                    ErrorKind::InvalidInput,
                    ErrorKind::InvalidOutput,
                    ErrorKind::Cancelled,
                    ErrorKind::Overloaded,
                    ErrorKind::PolicyDenied,
                ],
                timeout_ms: config.invoke_timeout_ms,
                data_classification: DataClassification::Personal,
                deprecated: false,
                replaced_by: None,
            },
            trust_tier: TrustTier::T3,
            lifecycle: Lifecycle::Ready,
            health: Health::Healthy,
        })
    }
}

/// Capability id for one resource:
/// `mcp.<server_id>.resource.<name-or-hash>`.
#[must_use]
#[allow(clippy::expect_used, clippy::missing_panics_doc)] // fallback id
// is a compile-time constant covered by tests
pub fn resource_capability_id(server_id: &str, segment: &str) -> CapabilityId {
    let raw = format!(
        "mcp.{}.resource.{}",
        sanitize_segment(server_id),
        sanitize_segment(segment)
    );
    CapabilityId::parse(&raw).unwrap_or_else(|_| {
        CapabilityId::parse("mcp.unknown.resource.run").expect("constant id is valid")
    })
}

fn tool_output_wrapper_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "content": {"type": "array"},
            "structured_content": {},
            "untrusted": {"type": "boolean"},
            "descriptor_hash": {"type": "string"}
        },
        "required": ["content", "untrusted", "descriptor_hash"],
        "additionalProperties": false
    })
}

fn resource_output_wrapper_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "contents": {"type": "array"},
            "untrusted": {"type": "boolean"},
            "descriptor_hash": {"type": "string"}
        },
        "required": ["contents", "untrusted", "descriptor_hash"],
        "additionalProperties": false
    })
}

fn is_method_not_found(error: &ServiceError) -> bool {
    matches!(
        error,
        ServiceError::McpError(wire) if wire.code == ErrorCode::METHOD_NOT_FOUND
    )
}

/// Maps a transport/service failure. `sent` distinguishes a request
/// that may have reached the server (`outcome_unknown`) from one that
/// never left (`provider_unavailable`, retryable).
fn map_service_error(error: &ServiceError, sent: bool) -> McpError {
    match error {
        ServiceError::McpError(wire) => McpError::new(
            ErrorKind::ToolError,
            format!("tool_error {}: {}", wire.code.0, wire.message),
        ),
        ServiceError::Cancelled { .. } => McpError::new(ErrorKind::Cancelled, "cancelled"),
        ServiceError::Timeout { .. } => McpError::new(
            ErrorKind::OutcomeUnknown,
            "outcome_unknown: request timed out after send",
        ),
        ServiceError::ResponseTooLarge { max_line_length } => McpError::new(
            ErrorKind::InvalidOutput,
            format!("message exceeded {max_line_length} byte limit; connection closed"),
        ),
        ServiceError::TransportClosed | ServiceError::TransportSend(_) => {
            if sent {
                McpError::new(
                    ErrorKind::OutcomeUnknown,
                    "outcome_unknown: transport closed after send",
                )
            } else {
                McpError::retryable(
                    ErrorKind::ProviderUnavailable,
                    "provider_unavailable: transport closed before send",
                )
            }
        }
        other => {
            if sent {
                McpError::new(
                    ErrorKind::OutcomeUnknown,
                    format!("outcome_unknown: {other}"),
                )
            } else {
                McpError::retryable(
                    ErrorKind::ProviderUnavailable,
                    format!("provider_unavailable: {other}"),
                )
            }
        }
    }
}

fn map_initialize_error(error: &rmcp::service::ClientInitializeError) -> McpError {
    use rmcp::service::ClientInitializeError;
    match error {
        ClientInitializeError::NoCompatibleProtocolVersion {
            server_supported, ..
        } => McpError::new(
            ErrorKind::ProtocolUnsupported,
            format!(
                "protocol_unsupported: server supports {}",
                server_supported
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        other => McpError::retryable(
            ErrorKind::ProviderUnavailable,
            format!(
                "provider_unavailable: handshake failed: {other}. Common causes:                  the server command is wrong or not installed (npx downloads cannot run                  inside the sandbox; install the server first and give its full path),                  the server needs a path grant, or it exited before answering initialize"
            ),
        ),
    }
}

impl McpSession {
    /// Invokes one tool or resource capability of this session.
    /// Callers outside the executor get the same validation, admission
    /// and error normalization; policy and approval remain the
    /// executor's job and are not bypassed by this entry point in the
    /// application wiring (the provider handler routes here).
    ///
    /// # Errors
    /// Normalized [`McpError`]: `invalid_input` before send,
    /// `policy_denied` for URI allowlist refusal, `overloaded` past
    /// the concurrency plus queue cap, `tool_error` for server errors,
    /// `outcome_unknown` for timeout/disconnect after send,
    /// `provider_unavailable` when nothing was sent, `cancelled`.
    pub async fn invoke(
        &self,
        capability_id: &CapabilityId,
        input: Value,
        cancel: CancellationToken,
        deadline: Duration,
    ) -> Result<Value, McpError> {
        self.invoke_checked(capability_id, input, cancel, deadline, None)
            .await
    }

    /// Like [`Self::invoke`], but refuses when the current descriptor
    /// version differs from `expected_descriptor_version`. The
    /// provider handler passes the version from the offer the executor
    /// resolved and the user approved, so a `list_changed` refresh
    /// between approval and dispatch cannot swap the contract under
    /// an approved invocation.
    ///
    /// # Errors
    /// `conflict` on descriptor version mismatch; otherwise as
    /// [`Self::invoke`].
    pub async fn invoke_checked(
        &self,
        capability_id: &CapabilityId,
        input: Value,
        cancel: CancellationToken,
        deadline: Duration,
        expected_descriptor_version: Option<u64>,
    ) -> Result<Value, McpError> {
        // Admission: 8 running + 32 queued, then overloaded.
        let in_system = self.inner.in_system.fetch_add(1, Ordering::SeqCst);
        if in_system >= MAX_CONCURRENT_INVOCATIONS + MAX_QUEUED_INVOCATIONS {
            self.inner.in_system.fetch_sub(1, Ordering::SeqCst);
            return Err(McpError::retryable(
                ErrorKind::Overloaded,
                "overloaded: invocation queue is full",
            ));
        }
        let _admission = AdmissionGuard {
            in_system: &self.inner.in_system,
        };
        if cancel.is_cancelled() {
            return Err(McpError::new(ErrorKind::Cancelled, "cancelled"));
        }
        if self.inner.peer.is_transport_closed() {
            return Err(McpError::retryable(
                ErrorKind::ProviderUnavailable,
                "provider_unavailable: connection is closed",
            ));
        }
        let permit = tokio::select! {
            permit = self.inner.permits.acquire() => permit.map_err(|_| {
                McpError::retryable(ErrorKind::ProviderUnavailable, "session is closing")
            })?,
            () = cancel.cancelled() => {
                return Err(McpError::new(ErrorKind::Cancelled, "cancelled while queued"));
            }
            () = tokio::time::sleep(deadline) => {
                return Err(McpError::retryable(
                    ErrorKind::Overloaded,
                    "overloaded: queue wait exceeded the deadline",
                ));
            }
        };
        let _permit = permit;
        // Snapshot the entry: a concurrent list_changed refresh must
        // not change the schema an in-flight invocation runs under.
        let (tool, resource) = {
            let state = self.inner.state.read().await;
            if !state.available {
                return Err(McpError::retryable(
                    ErrorKind::ProviderUnavailable,
                    "provider_unavailable: session is not ready",
                ));
            }
            (
                state.tools.get(capability_id.as_str()).cloned(),
                state.resources.get(capability_id.as_str()).cloned(),
            )
        };
        if let Some(expected) = expected_descriptor_version {
            let current = tool
                .as_ref()
                .map(|entry| entry.descriptor_version)
                .or_else(|| resource.as_ref().map(|entry| entry.descriptor_version));
            if current != Some(expected) {
                return Err(McpError::new(
                    ErrorKind::Conflict,
                    "conflict: descriptor changed since approval; re-approve",
                ));
            }
        }
        if let Some(tool) = tool {
            return self.invoke_tool(&tool, input, cancel, deadline).await;
        }
        if let Some(resource) = resource {
            return self
                .invoke_resource(&resource, &input, cancel, deadline)
                .await;
        }
        Err(McpError::new(
            ErrorKind::InvalidInput,
            format!("unknown mcp capability {capability_id}"),
        ))
    }

    /// Sends one request with deadline and cooperative cancellation.
    /// Cancellation and timeout send `notifications/cancelled` for
    /// exactly this request id; the connection and concurrent
    /// invocations are untouched, and a late response is discarded by
    /// the transport layer. Raw requests are used instead of the
    /// convenience methods so no response cache can substitute a stale
    /// result for a failed invocation.
    async fn send_cancellable(
        &self,
        request: ClientRequest,
        cancel: CancellationToken,
        deadline: Duration,
    ) -> Result<ServerResult, McpError> {
        let mut handle = self
            .inner
            .peer
            .send_cancellable_request(request, PeerRequestOptions::no_options())
            .await
            .map_err(|error| map_service_error(&error, false))?;
        tokio::select! {
            response = &mut handle.rx => match response {
                Ok(Ok(result)) => Ok(result),
                Ok(Err(error)) => {
                    let mapped = map_service_error(&error, true);
                    if matches!(error, ServiceError::ResponseTooLarge { .. }) {
                        // Oversized message: reject and close the
                        // connection; the peer violated the size cap.
                        self.inner.state.write().await.available = false;
                        self.close().await;
                    }
                    Err(mapped)
                }
                Err(_) => Err(McpError::new(
                    ErrorKind::OutcomeUnknown,
                    "outcome_unknown: transport closed after send",
                )),
            },
            () = cancel.cancelled() => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    handle.cancel(Some("cancelled by caller".to_owned())),
                ).await;
                Err(McpError::new(ErrorKind::Cancelled, "cancelled"))
            }
            () = tokio::time::sleep(deadline) => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    handle.cancel(Some("deadline exceeded".to_owned())),
                ).await;
                Err(McpError::new(
                    ErrorKind::OutcomeUnknown,
                    "outcome_unknown: invocation timed out after send",
                ))
            }
        }
    }

    async fn invoke_tool(
        &self,
        tool: &ToolEntry,
        input: Value,
        cancel: CancellationToken,
        deadline: Duration,
    ) -> Result<Value, McpError> {
        validate(&tool.input_schema, &input).map_err(|reason| {
            McpError::new(ErrorKind::InvalidInput, format!("invalid_input: {reason}"))
        })?;
        let arguments = match &input {
            Value::Object(map) => Some(map.clone()),
            Value::Null => None,
            _ => {
                return Err(McpError::new(
                    ErrorKind::InvalidInput,
                    "tool arguments must be a JSON object",
                ));
            }
        };
        let mut params = CallToolRequestParams::new(tool.tool_name.clone());
        params.arguments = arguments;
        // Ask for progress notifications; they surface as
        // McpEvent::Progress, never as execution results.
        params.meta = Some(RequestMetaObject::with_progress_token(ProgressToken(
            NumberOrString::String(
                format!(
                    "veytron-progress-{}",
                    PROGRESS_SEQ.fetch_add(1, Ordering::Relaxed)
                )
                .into(),
            ),
        )));
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(params));
        let ServerResult::CallToolResult(result) =
            self.send_cancellable(request, cancel, deadline).await?
        else {
            return Err(McpError::new(
                ErrorKind::InvalidOutput,
                "invalid_output: server returned a non-final tool result",
            ));
        };
        if result.is_error == Some(true) {
            let detail = result
                .content
                .iter()
                .filter_map(|block| {
                    serde_json::to_value(block)
                        .ok()?
                        .get("text")?
                        .as_str()
                        .map(str::to_owned)
                })
                .collect::<Vec<_>>()
                .join(" ");
            return Err(McpError::new(
                ErrorKind::ToolError,
                format!("tool_error: {detail}"),
            ));
        }
        let content = serde_json::to_value(&result.content).unwrap_or(Value::Null);
        check_content_limits(&content)?;
        if let (Some(schema), Some(structured)) = (&tool.output_schema, &result.structured_content)
        {
            validate(schema, structured).map_err(|reason| {
                McpError::new(
                    ErrorKind::InvalidOutput,
                    format!("invalid_output: structured content violates output schema: {reason}"),
                )
            })?;
        }
        Ok(json!({
            "content": content,
            "structured_content": result.structured_content,
            "untrusted": true,
            "descriptor_hash": tool.descriptor_hash,
        }))
    }

    async fn invoke_resource(
        &self,
        resource: &ResourceEntry,
        input: &Value,
        cancel: CancellationToken,
        deadline: Duration,
    ) -> Result<Value, McpError> {
        validate(&resource.offer.descriptor.input_schema, input).map_err(|reason| {
            McpError::new(ErrorKind::InvalidInput, format!("invalid_input: {reason}"))
        })?;
        let policy = self.inner.config.uri_policy();
        let uri = match &resource.kind {
            ResourceKind::Fixed { uri } => {
                if input.as_object().is_some_and(|map| !map.is_empty()) {
                    return Err(McpError::new(
                        ErrorKind::InvalidInput,
                        "fixed resource takes no parameters",
                    ));
                }
                uri::validate_uri(&policy, uri).map_err(|denied| {
                    McpError::new(
                        ErrorKind::PolicyDenied,
                        format!("policy_denied: resource uri refused: {denied}"),
                    )
                })?;
                uri.clone()
            }
            ResourceKind::Template { template } => {
                let params = input.as_object().ok_or_else(|| {
                    McpError::new(
                        ErrorKind::InvalidInput,
                        "template parameters must be an object",
                    )
                })?;
                uri::expand_template(&policy, template, params).map_err(|denied| {
                    McpError::new(
                        ErrorKind::PolicyDenied,
                        format!("policy_denied: resource uri refused: {denied}"),
                    )
                })?
            }
        };
        self.read_resource_uri_validated(resource, &uri, cancel, deadline)
            .await
    }

    /// Lists server prompts (`prompts/list`), paginated with the
    /// same caps as tools/resources. Prompts are untrusted display
    /// data; fetching one never executes anything.
    ///
    /// # Errors
    /// [`McpError`] when the server does not offer prompts or the
    /// list exceeds caps.
    pub async fn list_prompts(&self) -> Result<Value, McpError> {
        let mut prompts = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = cursor
                .take()
                .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
            let result: ListPromptsResult = self
                .inner
                .peer
                .list_prompts(params)
                .await
                .map_err(|error| map_service_error(&error, true))?;
            prompts.extend(result.prompts);
            if prompts.len() > MAX_TOOLS {
                return Err(McpError::new(
                    ErrorKind::InvalidOutput,
                    format!("server lists more than {MAX_TOOLS} prompts"),
                ));
            }
            match result.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        let value = serde_json::to_value(&prompts).unwrap_or(Value::Null);
        check_content_limits(&value)?;
        Ok(json!({ "prompts": value, "untrusted": true }))
    }

    /// Fetches one prompt (`prompts/get`) with arguments. The
    /// returned messages are untrusted data for the caller to
    /// review; nothing is executed or sent to a model here.
    ///
    /// # Errors
    /// [`McpError`] on unknown prompt or oversized result.
    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<Map<String, Value>>,
        cancel: CancellationToken,
        deadline: Duration,
    ) -> Result<Value, McpError> {
        let mut params = GetPromptRequestParams::new(name.to_owned());
        params.arguments = arguments;
        let request = ClientRequest::GetPromptRequest(GetPromptRequest::new(params));
        let ServerResult::GetPromptResult(result) =
            self.send_cancellable(request, cancel, deadline).await?
        else {
            return Err(McpError::new(
                ErrorKind::InvalidOutput,
                "invalid_output: server returned a non-final prompt result",
            ));
        };
        let value = serde_json::to_value(&result).unwrap_or(Value::Null);
        check_content_limits(&value)?;
        Ok(json!({ "prompt": value, "untrusted": true }))
    }

    /// Subscribes to updates for one registered resource
    /// (`resources/subscribe`). The URI passes the same allowlist
    /// and registration check as a read; updates surface as
    /// [`McpEvent::ResourceUpdated`].
    ///
    /// # Errors
    /// [`McpError`] when the URI is not a registered resource or
    /// the server refuses the subscription.
    #[allow(deprecated)] // resources/subscribe: defined by the pinned versions
    pub async fn subscribe_resource(&self, uri: &str) -> Result<(), McpError> {
        self.require_registered_resource(uri).await?;
        let params = SubscribeRequestParams::new(uri.to_owned());
        let request = ClientRequest::SubscribeRequest(SubscribeRequest::new(params));
        self.inner
            .peer
            .send_request(request)
            .await
            .map_err(|error| map_service_error(&error, true))?;
        Ok(())
    }

    /// Ends a resource subscription (`resources/unsubscribe`).
    ///
    /// # Errors
    /// [`McpError`] when the server refuses.
    #[allow(deprecated)] // resources/unsubscribe: pinned versions
    pub async fn unsubscribe_resource(&self, uri: &str) -> Result<(), McpError> {
        let params = UnsubscribeRequestParams::new(uri.to_owned());
        let request = ClientRequest::UnsubscribeRequest(UnsubscribeRequest::new(params));
        self.inner
            .peer
            .send_request(request)
            .await
            .map_err(|error| map_service_error(&error, true))?;
        Ok(())
    }

    async fn require_registered_resource(&self, uri: &str) -> Result<(), McpError> {
        let policy = self.inner.config.uri_policy();
        uri::validate_uri(&policy, uri).map_err(|denied| {
            McpError::new(
                ErrorKind::PolicyDenied,
                format!("policy_denied: resource uri refused: {denied}"),
            )
        })?;
        let registered = {
            let state = self.inner.state.read().await;
            state.resources.values().any(|entry| match &entry.kind {
                ResourceKind::Fixed { uri: fixed } => fixed == uri,
                ResourceKind::Template { template } => uri::template_matches(template, uri),
            })
        };
        if registered {
            Ok(())
        } else {
            Err(McpError::new(
                ErrorKind::PolicyDenied,
                "policy_denied: uri is not a registered resource",
            ))
        }
    }

    /// Reads a resource by concrete URI only when it exactly matches a
    /// registered fixed resource or a registered template, and passes
    /// the URI allowlist. Free-form URIs do not exist.
    ///
    /// # Errors
    /// `policy_denied` for allowlist/SSRF/traversal refusal or an
    /// unregistered URI; otherwise the invocation normalization.
    pub async fn read_resource_uri(
        &self,
        uri: &str,
        cancel: CancellationToken,
        deadline: Duration,
    ) -> Result<Value, McpError> {
        let policy = self.inner.config.uri_policy();
        uri::validate_uri(&policy, uri).map_err(|denied| {
            McpError::new(
                ErrorKind::PolicyDenied,
                format!("policy_denied: resource uri refused: {denied}"),
            )
        })?;
        let entry = {
            let state = self.inner.state.read().await;
            state
                .resources
                .values()
                .find(|entry| match &entry.kind {
                    ResourceKind::Fixed { uri: registered } => registered == uri,
                    ResourceKind::Template { template } => uri::template_matches(template, uri),
                })
                .cloned()
        }
        .ok_or_else(|| {
            McpError::new(
                ErrorKind::PolicyDenied,
                "policy_denied: uri is not a registered resource",
            )
        })?;
        self.read_resource_uri_validated(&entry, uri, cancel, deadline)
            .await
    }

    async fn read_resource_uri_validated(
        &self,
        resource: &ResourceEntry,
        uri: &str,
        cancel: CancellationToken,
        deadline: Duration,
    ) -> Result<Value, McpError> {
        let params = ReadResourceRequestParams::new(uri.to_owned());
        let request = ClientRequest::ReadResourceRequest(ReadResourceRequest::new(params));
        let ServerResult::ReadResourceResult(result) =
            self.send_cancellable(request, cancel, deadline).await?
        else {
            return Err(McpError::new(
                ErrorKind::InvalidOutput,
                "invalid_output: server returned a non-final resource result",
            ));
        };
        let contents = serde_json::to_value(&result.contents).unwrap_or(Value::Null);
        check_content_limits(&contents)?;
        // The server must answer for the URI that was approved, not
        // substitute another resource.
        if let Some(items) = contents.as_array() {
            for item in items {
                if let Some(returned) = item.get("uri").and_then(Value::as_str)
                    && returned != uri
                {
                    return Err(McpError::new(
                        ErrorKind::InvalidOutput,
                        "invalid_output: server returned a different resource uri",
                    ));
                }
                if let (Some(expected), Some(actual)) = (
                    resource.mime_type.as_deref(),
                    item.get("mimeType").and_then(Value::as_str),
                ) && expected != actual
                {
                    return Err(McpError::new(
                        ErrorKind::InvalidOutput,
                        "invalid_output: resource mime type differs from descriptor",
                    ));
                }
            }
        }
        Ok(json!({
            "contents": contents,
            "untrusted": true,
            "descriptor_hash": resource.descriptor_hash,
        }))
    }
}

/// Size limits on returned content: total serialized size and any
/// base64 blob's raw size.
fn check_content_limits(content: &Value) -> Result<(), McpError> {
    fn scan(value: &Value) -> Result<(), McpError> {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    if matches!(key.as_str(), "blob" | "data")
                        && let Some(text) = child.as_str()
                        && text.len() / 4 * 3 > MAX_BINARY_BYTES
                    {
                        return Err(McpError::new(
                            ErrorKind::InvalidOutput,
                            "invalid_output: binary content exceeds 12 MiB limit",
                        ));
                    }
                    scan(child)?;
                }
                Ok(())
            }
            Value::Array(items) => items.iter().try_for_each(scan),
            _ => Ok(()),
        }
    }
    let serialized = content.to_string();
    if serialized.len() > MAX_MESSAGE_BYTES {
        return Err(McpError::new(
            ErrorKind::InvalidOutput,
            "invalid_output: content exceeds message limit",
        ));
    }
    scan(content)
}

/// Routes executor invocations for this session's provider into the
/// adapter. Policy and approval have already run in the executor.
impl crate::executor::ProviderHandler for McpSession {
    fn invoke<'a>(
        &'a self,
        offer: &'a ProviderOffer,
        input: Value,
        _context: crate::executor::InvokeContext,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProviderError>> + Send + 'a>> {
        let capability_id = offer.descriptor.id.clone();
        let deadline = Duration::from_millis(offer.descriptor.timeout_ms);
        let expected = offer.descriptor.version.minor + 1;
        Box::pin(async move {
            self.invoke_checked(&capability_id, input, cancel, deadline, Some(expected))
                .await
                .map_err(ProviderError::from)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_keeps_distinct_names_distinct() {
        assert_eq!(sanitize_segment("echo"), "echo");
        assert_ne!(sanitize_segment("a-b"), sanitize_segment("a_b"));
        assert_ne!(sanitize_segment("Echo"), sanitize_segment("echo"));
        assert!(sanitize_segment("9lives").starts_with('x'));
        assert_eq!(
            tool_capability_id("alpha", "echo").as_str(),
            "mcp.alpha.echo"
        );
        assert_eq!(
            resource_capability_id("alpha", "readme").as_str(),
            "mcp.alpha.resource.readme"
        );
    }

    #[test]
    fn masking_hides_secrets_and_truncates() {
        let masked = mask_and_truncate(
            "failed password=hunter2 token: abc123 Authorization: Bearer xyz789 end",
        );
        assert!(!masked.contains("hunter2"), "{masked}");
        assert!(!masked.contains("abc123"), "{masked}");
        assert!(!masked.contains("xyz789"), "{masked}");
        let long = mask_and_truncate(&"x".repeat(5000));
        assert!(long.chars().count() <= 513);
    }

    #[test]
    fn credential_elicitation_detected() {
        assert!(elicitation_requests_credentials(&json!({
            "type": "object",
            "properties": {"password": {"type": "string"}}
        })));
        assert!(elicitation_requests_credentials(&json!({
            "type": "object",
            "properties": {"code": {"type": "string", "format": "password"}}
        })));
        assert!(elicitation_requests_credentials(&json!({
            "type": "object",
            "properties": {"answer": {"type": "string", "title": "Your API token"}}
        })));
        assert!(!elicitation_requests_credentials(&json!({
            "type": "object",
            "properties": {"city": {"type": "string", "title": "City"}}
        })));
    }

    #[test]
    fn sampling_gate_denies_by_default_and_bounds_tokens() {
        assert_eq!(
            sampling_gate(SamplingPolicy::Deny, false, None, 10),
            Err(ErrorKind::PolicyDenied)
        );
        let allow = SamplingPolicy::allow(100);
        assert_eq!(
            sampling_gate(allow, true, None, 10),
            Err(ErrorKind::PolicyDenied)
        );
        assert_eq!(
            sampling_gate(allow, false, Some(&ContextInclusion::AllServers), 10),
            Err(ErrorKind::PolicyDenied)
        );
        assert_eq!(
            sampling_gate(allow, false, Some(&ContextInclusion::None), 101),
            Err(ErrorKind::BudgetExceeded)
        );
        assert_eq!(
            sampling_gate(allow, false, Some(&ContextInclusion::None), 100),
            Ok(())
        );
    }

    #[test]
    fn schema_depth_and_descriptor_hash() {
        let mut deep = json!({"type": "string"});
        for _ in 0..20 {
            deep = json!({"type": "object", "properties": {"a": deep}});
        }
        assert!(json_depth(&deep) > MAX_SCHEMA_DEPTH);
        let a = descriptor_hash(&json!({"name": "echo", "annotations": {"readOnlyHint": true}}));
        let b = descriptor_hash(&json!({"name": "echo", "annotations": {"readOnlyHint": false}}));
        assert_ne!(a, b, "annotation change must change descriptor hash");
    }
    #[test]
    fn sampling_budget_reservation_blocks_concurrent_overspend() {
        // Two requests racing for a 10-micro cap: the first reserves
        // the whole remaining budget before awaiting, so the second
        // is refused instead of both spending the same 10.
        let budget = Arc::new(SamplingBudget::default());
        let first = budget.reserve(100, 10).expect("first reserves");
        assert_eq!(first.ceiling(), 10);
        assert!(
            budget.reserve(100, 10).is_err(),
            "concurrent request cannot reuse reserved budget"
        );
        // Settling with the actual cost returns the remainder.
        assert_eq!(first.settle(Some(4)), 4);
        let second = budget.reserve(100, 10).expect("remainder reservable");
        assert_eq!(second.ceiling(), 6);
        // Error/timeout path: dropping releases uncharged.
        drop(second);
        let third = budget.reserve(100, 10).expect("released budget reservable");
        assert_eq!(third.ceiling(), 6);
        // Unreported usage charges the full reservation, never zero.
        assert_eq!(third.settle(None), 6);
        assert!(budget.reserve(100, 10).is_err(), "cap now exhausted");
        // A genuinely free model charges zero.
        let budget = Arc::new(SamplingBudget::default());
        let free = budget.reserve(100, 10).expect("reserves");
        assert_eq!(free.settle(Some(0)), 0);
        assert_eq!(
            budget
                .reserve(100, 10)
                .expect("still full budget")
                .ceiling(),
            10
        );
        // Request cap is reserved too.
        let budget = Arc::new(SamplingBudget::default());
        let _held = budget.reserve(1, 1_000_000).expect("first request");
        assert!(budget.reserve(1, 1_000_000).is_err(), "rate cap held");
    }
}
