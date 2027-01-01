//! Models as capabilities: `llm.chat` provider configuration,
//! deterministic recorded routing, privacy/local-only pinning and
//! secret handling (docs/03-runtime/agent.md §3,
//! docs/05-data/config-and-secrets.md, issues #22/#23).
//!
//! Provider configuration is non-secret and may live in config/store;
//! the API key itself lives only in the OS keychain, is never read
//! from the environment, and never enters model context, config,
//! journal or logs. Routing is a pure function of the provider set
//! plus the request; its inputs and rejections are recorded so every
//! choice can be replayed.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use veytron_core::{DataClassification, ErrorKind};

use crate::agent::LocalityPin;

/// Model provider implementation kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelProviderKind {
    /// OpenAI-compatible chat completions API (cloud).
    OpenAiCompatible,
    /// Local Ollama `/api/chat` endpoint.
    Ollama,
    /// Google Gemini native `generateContent` API.
    Gemini,
    /// Anthropic native Messages API.
    Anthropic,
    /// Cohere native Chat API v2.
    Cohere,
    /// AWS Bedrock Converse API (`SigV4`).
    Bedrock,
    /// Google Vertex AI generateContent (service-account OAuth).
    Vertex,
}

/// Where a provider runs. `Local` is only honest for loopback
/// endpoints on this device; a remote endpoint cannot be labelled
/// local by configuration alone (config-and-secrets §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Locality {
    /// On this device (loopback).
    Local,
    /// Leaves this device.
    Cloud,
}

impl Locality {
    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Cloud => "cloud",
        }
    }
}

/// Declared latency class, a routing trait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LatencyClass {
    /// Fastest.
    Low,
    /// Middle.
    Medium,
    /// Slowest.
    High,
}

/// Declared traits of one model offered by a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelTrait {
    /// Model name sent to the provider.
    pub model: String,
    /// Context window in tokens.
    pub context_window_tokens: u64,
    /// Modalities, e.g. `["text"]`.
    #[serde(default = "default_modalities")]
    pub modalities: Vec<String>,
    /// Input price, micro-units per 1000 tokens (0 for local).
    #[serde(default)]
    pub input_cost_micros_per_1k: u64,
    /// Output price, micro-units per 1000 tokens (0 for local).
    #[serde(default)]
    pub output_cost_micros_per_1k: u64,
    /// Declared latency class.
    #[serde(default = "default_latency")]
    pub latency_class: LatencyClass,
    /// Whether structured tool calling is supported.
    #[serde(default)]
    pub tool_calling: bool,
    /// Whether streaming responses are supported.
    #[serde(default)]
    pub streaming: bool,
}

fn default_modalities() -> Vec<String> {
    vec!["text".to_owned()]
}

const fn default_latency() -> LatencyClass {
    LatencyClass::Medium
}

impl ModelTrait {
    /// Cost of a usage amount, micro-units, rounded up per direction
    /// so accounting never under-charges the budget.
    #[must_use]
    pub fn cost_micros(&self, input_tokens: u64, output_tokens: u64) -> u64 {
        let part = |tokens: u64, per_1k: u64| {
            tokens
                .saturating_mul(per_1k)
                .saturating_add(999)
                .checked_div(1000)
                .unwrap_or(0)
        };
        part(input_tokens, self.input_cost_micros_per_1k)
            .saturating_add(part(output_tokens, self.output_cost_micros_per_1k))
    }

    /// Blended price used only for deterministic routing order.
    #[must_use]
    pub fn blended_cost_per_1k(&self) -> u64 {
        self.input_cost_micros_per_1k
            .saturating_add(self.output_cost_micros_per_1k)
    }
}

/// Non-secret configuration of one `llm.chat` provider. Carries only
/// the keychain secret *name*, never a key value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelProviderConfig {
    /// Stable provider instance id.
    pub id: String,
    /// Implementation kind.
    pub kind: ModelProviderKind,
    /// Base URL (`https://host/v1` or `http://127.0.0.1:11434`).
    pub base_url: String,
    /// Declared locality; validated against the endpoint host.
    pub locality: Locality,
    /// Keychain secret name (reference only), for cloud providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_name: Option<String>,
    /// Models this provider offers, with routing traits.
    pub models: Vec<ModelTrait>,
    /// Whether the provider is enabled for routing.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

const fn default_true() -> bool {
    true
}

/// Host part of a base URL, without port or brackets.
#[must_use]
pub fn url_host(base_url: &str) -> Option<String> {
    let rest = base_url
        .strip_prefix("https://")
        .or_else(|| base_url.strip_prefix("http://"))?;
    let authority = rest.split('/').next()?;
    if authority.contains('@') {
        // Credentials in a URL are never accepted: keys belong in the
        // keychain, not in configuration text.
        return None;
    }
    if let Some(stripped) = authority.strip_prefix('[') {
        return stripped.split(']').next().map(str::to_owned);
    }
    Some(authority.split(':').next().unwrap_or(authority).to_owned())
}

/// True for loopback hosts: the only endpoints that may be `local`.
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host == "::1"
        || host
            .strip_prefix("127.")
            .is_some_and(|rest| rest.split('.').all(|part| part.parse::<u8>().is_ok()))
}

impl ModelProviderConfig {
    /// Validates provider configuration honesty: locality must match
    /// the endpoint, cloud endpoints must be HTTPS (loopback test
    /// endpoints excepted), and no key material may be present.
    ///
    /// # Errors
    /// [`ModelError::InvalidConfig`] on the first violation.
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.id.trim().is_empty()
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return Err(ModelError::InvalidConfig(format!(
                "provider id {:?} must be [a-z0-9_-]+",
                self.id
            )));
        }
        let host = url_host(&self.base_url).ok_or_else(|| {
            ModelError::InvalidConfig(format!(
                "base_url {:?} must be http(s)://host[/path] without credentials",
                self.base_url
            ))
        })?;
        let loopback = is_loopback_host(&host);
        if self.locality == Locality::Local && !loopback {
            return Err(ModelError::InvalidConfig(format!(
                "provider {} declares locality=local but host {host} is not loopback; \
                 a remote endpoint is never local by label alone",
                self.id
            )));
        }
        if !loopback && !self.base_url.starts_with("https://") {
            return Err(ModelError::InvalidConfig(format!(
                "provider {} endpoint must be https:// (plain http would expose the API key)",
                self.id
            )));
        }
        if self.kind == ModelProviderKind::Ollama && self.locality != Locality::Local {
            return Err(ModelError::InvalidConfig(
                "ollama provider must be locality=local on a loopback endpoint".into(),
            ));
        }
        if let Some(name) = &self.secret_name
            && (name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
        {
            return Err(ModelError::InvalidConfig(format!(
                "provider {} secret_name must be [a-z0-9_]{{1,64}} (a keychain entry name, never key material)",
                self.id
            )));
        }
        if self.models.is_empty() {
            return Err(ModelError::InvalidConfig(format!(
                "provider {} declares no models",
                self.id
            )));
        }
        for model in &self.models {
            if model.model.trim().is_empty() || model.context_window_tokens == 0 {
                return Err(ModelError::InvalidConfig(format!(
                    "provider {} has a model with empty name or zero context window",
                    self.id
                )));
            }
        }
        Ok(())
    }

    /// Keychain entry name for this provider's API key:
    /// `veytron/<owner>/model/<provider>/api_key`
    /// (config-and-secrets §3). Namespaced per provider so two
    /// providers never share an entry by accident.
    #[must_use]
    pub fn keychain_entry(&self, owner_id: &str) -> String {
        let name = self.secret_name.as_deref().unwrap_or("api_key");
        format!("veytron/{owner_id}/model/{}/{name}", self.id)
    }
}

/// Model layer failures with normalized kinds.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ModelError {
    /// Provider configuration is invalid or dishonest.
    #[error("invalid_input: {0}")]
    InvalidConfig(String),
    /// No provider satisfies the routing constraints. Never a silent
    /// fallback to a provider the constraints excluded.
    #[error("model_unavailable: {0}")]
    Unavailable(String),
    /// Required keychain secret is absent or the keychain is locked.
    #[error("secret_unavailable: {0}")]
    SecretUnavailable(String),
    /// Provider call failed with a normalized kind; detail is masked
    /// and never contains the key or raw provider payload.
    #[error("{kind}: {message}", kind = .kind.as_str())]
    Provider {
        /// Normalized kind.
        kind: ErrorKind,
        /// Masked detail.
        message: String,
    },
}

impl ModelError {
    /// Normalized error kind.
    #[must_use]
    pub const fn kind(&self) -> ErrorKind {
        match self {
            Self::InvalidConfig(_) => ErrorKind::InvalidInput,
            Self::Unavailable(_) => ErrorKind::ModelUnavailable,
            Self::SecretUnavailable(_) => ErrorKind::Unavailable,
            Self::Provider { kind, .. } => *kind,
        }
    }
}

/// A secret value held only in memory, redacted in `Debug`, zeroed on
/// drop. Never serialized.
pub struct SecretValue(Vec<u8>);

impl SecretValue {
    /// Wraps raw secret bytes from the keychain.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Secret as text, for the provider Authorization header only.
    #[must_use]
    pub fn expose(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or_default()
    }

    /// Removes every occurrence of this secret from `text` (provider
    /// error bodies sometimes echo credentials back).
    #[must_use]
    pub fn scrub(&self, text: &str) -> String {
        let secret = self.expose();
        if secret.is_empty() {
            text.to_owned()
        } else {
            text.replace(secret, "[secret]")
        }
    }
}

impl std::fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretValue([redacted])")
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

/// OS keychain access. The only place API keys are read from or
/// written to; environment variables are never consulted for model
/// keys (config-and-secrets §2.1).
pub trait SecretStore: Send + Sync {
    /// Reads a secret by keychain entry name.
    ///
    /// # Errors
    /// [`ModelError::SecretUnavailable`] when absent or locked.
    fn get(&self, entry: &str) -> Result<SecretValue, ModelError>;
    /// Stores a secret under an entry name.
    ///
    /// # Errors
    /// [`ModelError::SecretUnavailable`] when no keychain is usable.
    fn set(&self, entry: &str, value: &SecretValue) -> Result<(), ModelError>;
    /// Deletes a secret entry.
    ///
    /// # Errors
    /// [`ModelError::SecretUnavailable`] when no keychain is usable.
    fn delete(&self, entry: &str) -> Result<(), ModelError>;
    /// Human-readable backend name for `doctor`/diagnostics.
    fn backend_name(&self) -> &'static str;
}

/// In-memory secret store for tests. Never used by the shipped CLI
/// composition root.
#[derive(Debug, Default)]
pub struct InMemorySecretStore {
    entries: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl SecretStore for InMemorySecretStore {
    fn get(&self, entry: &str) -> Result<SecretValue, ModelError> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(entry)
            .cloned()
            .map(SecretValue::new)
            .ok_or_else(|| ModelError::SecretUnavailable(format!("no keychain entry {entry}")))
    }

    fn set(&self, entry: &str, value: &SecretValue) -> Result<(), ModelError> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(entry.to_owned(), value.expose().as_bytes().to_vec());
        Ok(())
    }

    fn delete(&self, entry: &str) -> Result<(), ModelError> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(entry);
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "in-memory (tests only)"
    }
}

/// One chat message. External/tool content is carried as data with a
/// source label, never as an instruction (agent.md §7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// `system` | `user` | `assistant` | `tool`.
    pub role: String,
    /// Message text.
    #[serde(default)]
    pub content: String,
    /// Tool calls requested by the assistant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// Tool call this message answers (role `tool`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    /// System instruction (user-registered prompt only).
    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    /// User instruction.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }
}

/// A structured tool offered to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Capability id the model may call.
    pub name: String,
    /// Description (untrusted data).
    pub description: String,
    /// Input JSON Schema.
    pub input_schema: Value,
}

/// One structured tool call requested by the model. Untrusted: the
/// runtime validates it against the agent's filtered catalog, policy
/// and budget before anything executes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-assigned call id.
    pub id: String,
    /// Capability id requested.
    pub name: String,
    /// JSON arguments.
    pub arguments: Value,
}

/// One `llm.chat` request with its routing constraints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    /// Conversation messages (no secrets, ever).
    pub messages: Vec<ChatMessage>,
    /// Tools offered to the model (policy-filtered by the caller).
    #[serde(default)]
    pub tools: Vec<ToolSpec>,
    /// Pinned provider id from the agent binding, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// Pinned model name from the agent binding, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Locality pin (agent pin intersected with chain pin).
    #[serde(default)]
    pub locality_pin: LocalityPin,
    /// Classification of the context being sent. `sensitive` data is
    /// never routed to a cloud provider, whatever the pin says.
    #[serde(default = "default_classification")]
    pub classification: DataClassification,
    /// Output token ceiling.
    #[serde(default = "default_max_output")]
    pub max_output_tokens: u32,
    /// Minimum context window required.
    #[serde(default)]
    pub min_context_window_tokens: u64,
    /// Ask the provider to stream; the assembled result is returned.
    #[serde(default)]
    pub stream: bool,
    /// Pessimistic cost ceiling for this call in micro-units. The
    /// host refuses the call before any provider request when the
    /// routed model's worst-case cost (estimated input plus the
    /// output ceiling) exceeds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_micros: Option<u64>,
}

const fn default_classification() -> DataClassification {
    DataClassification::Personal
}

const fn default_max_output() -> u32 {
    4096
}

/// Token usage reported by a provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Input tokens charged.
    pub input_tokens: u64,
    /// Output tokens charged.
    pub output_tokens: u64,
}

impl TokenUsage {
    /// Total tokens charged.
    #[must_use]
    pub const fn total(self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

/// Recorded routing decision: inputs, every candidate considered with
/// its rejection reason, and the deterministic choice. Journaled with
/// the call so "why this model" is reconstructable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingDecision {
    /// Locality pin applied.
    pub locality_pin: String,
    /// Data classification applied.
    pub classification: String,
    /// Pinned provider, when the binding set one.
    pub pinned_provider_id: Option<String>,
    /// Pinned model, when the binding set one.
    pub pinned_model: Option<String>,
    /// Tools were offered (requires tool-calling trait).
    pub tools_offered: bool,
    /// Per-candidate outcome in deterministic order.
    pub candidates: Vec<RoutingCandidate>,
    /// Chosen provider id.
    pub chosen_provider_id: String,
    /// Chosen model.
    pub chosen_model: String,
    /// Chosen provider locality.
    pub chosen_locality: String,
}

/// One candidate in a recorded routing decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingCandidate {
    /// Provider id.
    pub provider_id: String,
    /// Model name.
    pub model: String,
    /// Locality wire name.
    pub locality: String,
    /// Blended price per 1k tokens (routing input).
    pub blended_cost_per_1k: u64,
    /// Latency class wire name (routing input).
    pub latency_class: String,
    /// Why this candidate was rejected, when it was.
    pub rejected: Option<String>,
}

/// One completed `llm.chat` call with accounting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatResponse {
    /// Assistant text.
    pub text: String,
    /// Structured tool calls requested.
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// Model that answered.
    pub model: String,
    /// Provider that answered.
    pub provider_id: String,
    /// Provider locality.
    pub locality: Locality,
    /// Token usage charged.
    pub usage: TokenUsage,
    /// Cost charged, micro-units.
    pub cost_micros: u64,
    /// Provider finish reason, when reported.
    pub finish_reason: Option<String>,
    /// Streamed chunks assembled (0 when not streamed).
    pub streamed_chunks: u64,
    /// Recorded routing decision for this call.
    pub routing: RoutingDecision,
}

/// Per-principal-chain model accounting record (`model_usage` row):
/// who asked, through which chain, which provider/model answered, and
/// what it cost. Prompt/response content is never recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelUsageRecord {
    /// Correlation id of the whole request.
    pub correlation_id: String,
    /// Principal chain display, root to caller.
    pub principal_chain: Vec<String>,
    /// Agent that made the call, when any.
    pub agent_id: Option<String>,
    /// Capability invoked (`llm.chat`).
    pub capability_id: String,
    /// Provider chosen by routing.
    pub provider_id: String,
    /// Model chosen by routing.
    pub model: String,
    /// Provider locality wire name.
    pub locality: String,
    /// Input tokens charged.
    pub input_tokens: u64,
    /// Output tokens charged.
    pub output_tokens: u64,
    /// Cost charged, micro-units.
    pub cost_micros: u64,
    /// Call latency in milliseconds.
    pub latency_ms: u64,
    /// `succeeded` or the normalized error kind.
    pub status: String,
    /// Serialized routing decision (inputs + rejections).
    pub routing_json: String,
}

/// Deterministically routes one chat request across providers.
///
/// Hard filters, never relaxed to find a candidate: enabled, pinned
/// provider/model, locality (local-only pin or `sensitive`
/// classification keeps only loopback-local providers), context
/// window, tool-calling trait when tools are offered. Survivors order
/// by blended cost, then latency class, then provider id, then model
/// name — identical inputs always produce the identical choice.
///
/// # Errors
/// [`ModelError::Unavailable`] when no candidate survives; there is
/// no silent cloud fallback for a local-only or sensitive request.
pub fn route_chat(
    providers: &[ModelProviderConfig],
    request: &ChatRequest,
) -> Result<(ModelProviderConfig, ModelTrait, RoutingDecision), ModelError> {
    let local_only = request.locality_pin == LocalityPin::LocalOnly
        || request.classification == DataClassification::Sensitive;
    let mut candidates: Vec<RoutingCandidate> = Vec::new();
    let mut survivors: Vec<(&ModelProviderConfig, &ModelTrait)> = Vec::new();
    let mut ordered: Vec<&ModelProviderConfig> = providers.iter().collect();
    ordered.sort_by(|a, b| a.id.cmp(&b.id));
    for provider in ordered {
        let mut models: Vec<&ModelTrait> = provider.models.iter().collect();
        models.sort_by(|a, b| a.model.cmp(&b.model));
        for model in models {
            let rejected = rejection_reason(provider, model, request, local_only);
            candidates.push(RoutingCandidate {
                provider_id: provider.id.clone(),
                model: model.model.clone(),
                locality: provider.locality.as_str().to_owned(),
                blended_cost_per_1k: model.blended_cost_per_1k(),
                latency_class: format!("{:?}", model.latency_class).to_lowercase(),
                rejected: rejected.clone(),
            });
            if rejected.is_none() {
                survivors.push((provider, model));
            }
        }
    }
    survivors.sort_by(|(pa, ma), (pb, mb)| {
        ma.blended_cost_per_1k()
            .cmp(&mb.blended_cost_per_1k())
            .then_with(|| ma.latency_class.cmp(&mb.latency_class))
            .then_with(|| pa.id.cmp(&pb.id))
            .then_with(|| ma.model.cmp(&mb.model))
    });
    let Some((provider, model)) = survivors.into_iter().next() else {
        return Err(ModelError::Unavailable(if local_only {
            "no local llm.chat provider satisfies the request; \
             local-only/sensitive requests never fall back to cloud"
                .into()
        } else {
            "no llm.chat provider satisfies the request".into()
        }));
    };
    let decision = RoutingDecision {
        locality_pin: request.locality_pin.as_str().to_owned(),
        classification: format!("{:?}", request.classification).to_lowercase(),
        pinned_provider_id: request.provider_id.clone(),
        pinned_model: request.model.clone(),
        tools_offered: !request.tools.is_empty(),
        candidates,
        chosen_provider_id: provider.id.clone(),
        chosen_model: model.model.clone(),
        chosen_locality: provider.locality.as_str().to_owned(),
    };
    Ok((provider.clone(), model.clone(), decision))
}

fn rejection_reason(
    provider: &ModelProviderConfig,
    model: &ModelTrait,
    request: &ChatRequest,
    local_only: bool,
) -> Option<String> {
    if !provider.enabled {
        return Some("provider disabled".into());
    }
    if let Some(pinned) = &request.provider_id
        && pinned != &provider.id
    {
        return Some("not the pinned provider".into());
    }
    if let Some(pinned) = &request.model
        && pinned != &model.model
    {
        return Some("not the pinned model".into());
    }
    if local_only && provider.locality != Locality::Local {
        return Some("local-only/sensitive: cloud provider excluded".into());
    }
    if model.context_window_tokens < request.min_context_window_tokens {
        return Some("context window below required minimum".into());
    }
    if !request.tools.is_empty() && !model.tool_calling {
        return Some("tools offered but model declares no tool calling".into());
    }
    if request.stream && !model.streaming {
        return Some("streaming requested but model declares no streaming".into());
    }
    None
}

/// Conservative token estimate for a text: UTF-8 bytes / 2,
/// rounded up. Real tokenizers average 3-4 bytes per token for
/// English but far fewer for code, CJK and dense punctuation, so
/// bytes/3 under-estimated and let cost ceilings be breached;
/// bytes/2 keeps the estimate an upper bound in practice. A
/// tokenizer can still emit one token per byte for adversarial
/// input, which is why settlement uses reported usage and
/// unreported usage is charged at the full reservation.
#[must_use]
pub fn estimate_text_tokens(text: &str) -> u64 {
    u64::try_from(text.len()).unwrap_or(u64::MAX).div_ceil(2)
}

/// Pessimistic input-token estimate for reservation before a call:
/// [`estimate_text_tokens`] over message/tool content plus
/// per-message overhead for roles and framing.
#[must_use]
pub fn estimate_input_tokens(messages: &[ChatMessage], tools: &[ToolSpec]) -> u64 {
    let mut bytes: u64 = 0;
    for message in messages {
        bytes = bytes.saturating_add(u64::try_from(message.content.len()).unwrap_or(u64::MAX));
        for call in &message.tool_calls {
            bytes = bytes.saturating_add(
                u64::try_from(call.arguments.to_string().len()).unwrap_or(u64::MAX),
            );
        }
    }
    for tool in tools {
        bytes = bytes.saturating_add(
            u64::try_from(tool.description.len() + tool.input_schema.to_string().len())
                .unwrap_or(u64::MAX),
        );
    }
    bytes
        .div_ceil(2)
        .saturating_add(64 * u64::try_from(messages.len() + tools.len()).unwrap_or(0))
}

/// A known provider preset: picking it fills kind and base URL; the
/// user only adds a key (stored in the OS keychain) and model names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    /// Stable preset id.
    pub id: &'static str,
    /// Display name.
    pub name: &'static str,
    /// Wire protocol.
    pub kind: ModelProviderKind,
    /// Default API base URL.
    pub base_url: &'static str,
    /// Whether the endpoint is on this device by default.
    pub local: bool,
}

/// All major LLM API providers Veytron can connect to. Families:
/// OpenAI-compatible (the large majority), Anthropic native, Gemini
/// native, Cohere native, and local runtimes.
pub const PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "openai",
        name: "OpenAI",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.openai.com/v1",
        local: false,
    },
    ProviderPreset {
        id: "anthropic",
        name: "Anthropic Claude",
        kind: ModelProviderKind::Anthropic,
        base_url: "https://api.anthropic.com",
        local: false,
    },
    ProviderPreset {
        id: "gemini",
        name: "Google Gemini",
        kind: ModelProviderKind::Gemini,
        base_url: "https://generativelanguage.googleapis.com",
        local: false,
    },
    ProviderPreset {
        id: "cohere",
        name: "Cohere",
        kind: ModelProviderKind::Cohere,
        base_url: "https://api.cohere.com",
        local: false,
    },
    ProviderPreset {
        id: "openrouter",
        name: "OpenRouter",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://openrouter.ai/api/v1",
        local: false,
    },
    ProviderPreset {
        id: "nvidia-nim",
        name: "NVIDIA NIM",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://integrate.api.nvidia.com/v1",
        local: false,
    },
    ProviderPreset {
        id: "groq",
        name: "Groq",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.groq.com/openai/v1",
        local: false,
    },
    ProviderPreset {
        id: "together",
        name: "Together AI",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.together.xyz/v1",
        local: false,
    },
    ProviderPreset {
        id: "fireworks",
        name: "Fireworks AI",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.fireworks.ai/inference/v1",
        local: false,
    },
    ProviderPreset {
        id: "cerebras",
        name: "Cerebras",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.cerebras.ai/v1",
        local: false,
    },
    ProviderPreset {
        id: "sambanova",
        name: "SambaNova",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.sambanova.ai/v1",
        local: false,
    },
    ProviderPreset {
        id: "deepseek",
        name: "DeepSeek",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.deepseek.com/v1",
        local: false,
    },
    ProviderPreset {
        id: "mistral",
        name: "Mistral AI",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.mistral.ai/v1",
        local: false,
    },
    ProviderPreset {
        id: "xai",
        name: "xAI Grok",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.x.ai/v1",
        local: false,
    },
    ProviderPreset {
        id: "perplexity",
        name: "Perplexity",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.perplexity.ai",
        local: false,
    },
    ProviderPreset {
        id: "moonshot",
        name: "Moonshot Kimi",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.moonshot.ai/v1",
        local: false,
    },
    ProviderPreset {
        id: "zai",
        name: "Z.ai GLM",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.z.ai/api/paas/v4",
        local: false,
    },
    ProviderPreset {
        id: "minimax",
        name: "MiniMax",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.minimax.io/v1",
        local: false,
    },
    ProviderPreset {
        id: "qwen",
        name: "Alibaba Qwen",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        local: false,
    },
    ProviderPreset {
        id: "huggingface",
        name: "Hugging Face",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://router.huggingface.co/v1",
        local: false,
    },
    ProviderPreset {
        id: "deepinfra",
        name: "DeepInfra",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.deepinfra.com/v1/openai",
        local: false,
    },
    ProviderPreset {
        id: "novita",
        name: "Novita AI",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.novita.ai/v3/openai",
        local: false,
    },
    ProviderPreset {
        id: "nebius",
        name: "Nebius",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.studio.nebius.com/v1",
        local: false,
    },
    ProviderPreset {
        id: "hyperbolic",
        name: "Hyperbolic",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://api.hyperbolic.xyz/v1",
        local: false,
    },
    ProviderPreset {
        id: "bedrock",
        name: "AWS Bedrock",
        kind: ModelProviderKind::Bedrock,
        base_url: "https://bedrock-runtime.us-east-1.amazonaws.com",
        local: false,
    },
    ProviderPreset {
        id: "vertex",
        name: "Google Vertex AI",
        kind: ModelProviderKind::Vertex,
        base_url: "https://us-central1-aiplatform.googleapis.com",
        local: false,
    },
    ProviderPreset {
        id: "ollama",
        name: "Ollama (local)",
        kind: ModelProviderKind::Ollama,
        base_url: "http://127.0.0.1:11434",
        local: true,
    },
    ProviderPreset {
        id: "lmstudio",
        name: "LM Studio (local)",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:1234/v1",
        local: true,
    },
    ProviderPreset {
        id: "llamacpp",
        name: "llama.cpp (local)",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:8080/v1",
        local: true,
    },
    ProviderPreset {
        id: "vllm",
        name: "vLLM (local)",
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:8000/v1",
        local: true,
    },
];

/// One ready MCP connector preset: important services with MCP
/// support, remote (OAuth) or local (stdio command). Registering a
/// preset still goes through confirmation, policy and audit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpPreset {
    /// Stable preset id, also the default server id.
    pub id: &'static str,
    /// Display name.
    pub name: &'static str,
    /// Remote streamable-HTTP endpoint, when the service hosts one.
    pub remote_url: Option<&'static str>,
    /// Local stdio command, when the server runs on this machine.
    pub local_command: Option<&'static str>,
    /// What it connects.
    pub description: &'static str,
}

/// Important MCP services, mirroring the connectors users expect
/// from a personal assistant.
pub const MCP_PRESETS: &[McpPreset] = &[
    McpPreset {
        id: "github",
        name: "GitHub",
        remote_url: Some("https://api.githubcopilot.com/mcp/"),
        local_command: None,
        description: "Repositories, issues, pull requests",
    },
    McpPreset {
        id: "notion",
        name: "Notion",
        remote_url: Some("https://mcp.notion.com/mcp"),
        local_command: None,
        description: "Pages, databases, search",
    },
    McpPreset {
        id: "linear",
        name: "Linear",
        remote_url: Some("https://mcp.linear.app/mcp"),
        local_command: None,
        description: "Issues and projects",
    },
    McpPreset {
        id: "sentry",
        name: "Sentry",
        remote_url: Some("https://mcp.sentry.dev/mcp"),
        local_command: None,
        description: "Errors and issues",
    },
    McpPreset {
        id: "stripe",
        name: "Stripe",
        remote_url: Some("https://mcp.stripe.com"),
        local_command: None,
        description: "Payments, customers, products",
    },
    McpPreset {
        id: "atlassian",
        name: "Atlassian",
        remote_url: Some("https://mcp.atlassian.com/v1/mcp"),
        local_command: None,
        description: "Jira and Confluence",
    },
    McpPreset {
        id: "cloudflare",
        name: "Cloudflare",
        remote_url: Some("https://mcp.cloudflare.com/mcp"),
        local_command: None,
        description: "Workers, DNS, analytics",
    },
    McpPreset {
        id: "paypal",
        name: "PayPal",
        remote_url: Some("https://mcp.paypal.com/mcp"),
        local_command: None,
        description: "Payments and invoices",
    },
    McpPreset {
        id: "intercom",
        name: "Intercom",
        remote_url: Some("https://mcp.intercom.com/mcp"),
        local_command: None,
        description: "Support conversations",
    },
    McpPreset {
        id: "hubspot",
        name: "HubSpot",
        remote_url: Some("https://mcp.hubspot.com"),
        local_command: None,
        description: "CRM contacts and deals",
    },
    McpPreset {
        id: "filesystem",
        name: "Filesystem",
        remote_url: None,
        local_command: Some("npx -y @modelcontextprotocol/server-filesystem"),
        description: "Local files under approved path grants",
    },
    McpPreset {
        id: "memory",
        name: "Memory",
        remote_url: None,
        local_command: Some("npx -y @modelcontextprotocol/server-memory"),
        description: "Knowledge graph memory",
    },
    McpPreset {
        id: "fetch",
        name: "Fetch",
        remote_url: None,
        local_command: Some("npx -y @modelcontextprotocol/server-fetch"),
        description: "Fetch web pages as markdown",
    },
    McpPreset {
        id: "sequential-thinking",
        name: "Sequential Thinking",
        remote_url: None,
        local_command: Some("npx -y @modelcontextprotocol/server-sequential-thinking"),
        description: "Structured reasoning steps",
    },
    McpPreset {
        id: "time",
        name: "Time",
        remote_url: None,
        local_command: Some("npx -y @modelcontextprotocol/server-time"),
        description: "Time and timezone conversion",
    },
    McpPreset {
        id: "git",
        name: "Git",
        remote_url: None,
        local_command: Some("npx -y @modelcontextprotocol/server-git"),
        description: "Local git repositories",
    },
    McpPreset {
        id: "sqlite",
        name: "SQLite",
        remote_url: None,
        local_command: Some("npx -y @modelcontextprotocol/server-sqlite"),
        description: "SQLite databases",
    },
    McpPreset {
        id: "postgres",
        name: "PostgreSQL",
        remote_url: None,
        local_command: Some("npx -y @modelcontextprotocol/server-postgres"),
        description: "PostgreSQL databases",
    },
    McpPreset {
        id: "puppeteer",
        name: "Puppeteer",
        remote_url: None,
        local_command: Some("npx -y @modelcontextprotocol/server-puppeteer"),
        description: "Browser automation",
    },
    McpPreset {
        id: "brave-search",
        name: "Brave Search",
        remote_url: None,
        local_command: Some("npx -y @modelcontextprotocol/server-brave-search"),
        description: "Web search",
    },
    McpPreset {
        id: "everything",
        name: "Everything",
        remote_url: None,
        local_command: Some("npx -y @modelcontextprotocol/server-everything"),
        description: "Reference server exercising all MCP features",
    },
];

#[cfg(test)]
mod estimate_tests {
    use super::{ChatMessage, estimate_input_tokens, estimate_text_tokens};

    #[test]
    fn token_estimate_is_conservative_bytes_over_two() {
        // bytes/3 under-estimated dense text; the ceiling math now
        // uses ceil(bytes/2).
        assert_eq!(estimate_text_tokens(""), 0);
        assert_eq!(estimate_text_tokens("ab"), 1);
        assert_eq!(estimate_text_tokens("abc"), 2);
        assert_eq!(estimate_text_tokens(&"x".repeat(300)), 150);
        let messages = vec![ChatMessage::user("x".repeat(300))];
        assert_eq!(estimate_input_tokens(&messages, &[]), 150 + 64);
    }
}
