//! The single execution pipeline (docs/03-runtime/execution-engine.md §2):
//! resolve, validate input, policy, approval, journal intent, execute with
//! deadline and cancellation, validate output, journal outcome. Built-ins
//! pass through the same pipeline; there is no internal shortcut.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{Notify, Semaphore};
use veytron_core::{
    CapabilityId, ErrorKind, Idempotency, Principal, PrincipalChain, TriggerSource,
};

use crate::catalog::{ResolveRequest, resolve};
use crate::journal::{ExecutionOutcome, ExecutionState};
use crate::policy::{ApprovalBinding, Decision, PolicyEngine, canonical_json, payload_hash};
use crate::registry::{ProviderOffer, RegistrySnapshot};
use crate::validate::validate;

/// Default execution deadline; approval wait is separate and excluded.
pub const DEFAULT_DEADLINE: Duration = Duration::from_secs(60);
/// Approval wait cap; silence means denial.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
/// Global concurrent execution cap.
pub const MAX_CONCURRENT: usize = 32;
/// Per-provider concurrent execution cap.
pub const MAX_PER_PROVIDER: usize = 4;

/// Cooperative cancellation for one invocation. Cancelling never kills a
/// shared long-lived provider; it only abandons this invocation and its
/// late response is discarded.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    inner: Arc<CancellationInner>,
}

#[derive(Debug, Default)]
struct CancellationInner {
    cancelled: Mutex<bool>,
    notify: Notify,
}

impl CancellationToken {
    /// Fresh, uncancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation.
    pub fn cancel(&self) {
        if let Ok(mut flag) = self.inner.cancelled.lock() {
            *flag = true;
        }
        self.inner.notify.notify_waiters();
    }

    /// True once cancellation was requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.lock().is_ok_and(|flag| *flag)
    }

    /// Resolves when cancellation is requested.
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            self.inner.notify.notified().await;
        }
    }
}

/// One invocation request. The principal and chain are authenticated by
/// the runtime channel before this struct is built.
#[derive(Debug, Clone)]
pub struct ExecutionRequest {
    /// Unique execution id.
    pub execution_id: String,
    /// Correlation id of the whole chain.
    pub correlation_id: String,
    /// Capability requested.
    pub capability_id: CapabilityId,
    /// Contract MAJOR version requested.
    pub major_version: u64,
    /// JSON input.
    pub input: Value,
    /// Authenticated direct caller.
    pub principal: Principal,
    /// Full chain from the user to the caller.
    pub chain: PrincipalChain,
    /// What started the invocation.
    pub trigger: TriggerSource,
    /// Caller deadline; capped by the contract timeout, never above it.
    pub deadline: Duration,
    /// Resolver constraints.
    pub constraints: ResolveRequest,
    /// Idempotency key (workflow step / scheduler occurrence), journaled
    /// with intent and reused verbatim on resume.
    pub idempotency_key: Option<String>,
    /// True when a registered workflow's approved sensitive scope covers
    /// this exact invocation: an `ask` decision is satisfied by the
    /// registration approval (audited), a `deny` never is.
    pub scope_approved: bool,
    /// Provider the approved scope was registered against; scope
    /// approval only applies when resolution picks this provider.
    pub scope_provider_id: Option<String>,
}

impl ExecutionRequest {
    /// Request with default deadline and no extra constraints.
    #[must_use]
    pub fn new(
        execution_id: String,
        correlation_id: String,
        capability_id: CapabilityId,
        input: Value,
        principal: Principal,
        chain: PrincipalChain,
        trigger: TriggerSource,
    ) -> Self {
        Self {
            execution_id,
            correlation_id,
            capability_id,
            major_version: 1,
            input,
            principal,
            chain,
            trigger,
            deadline: DEFAULT_DEADLINE,
            constraints: ResolveRequest::default(),
            idempotency_key: None,
            scope_approved: false,
            scope_provider_id: None,
        }
    }
}

/// Successful execution result.
#[derive(Debug, Clone)]
pub struct ExecutionResult {
    /// Provider output JSON.
    pub output: Value,
    /// Provider that executed.
    pub provider_id: String,
    /// Registry version resolved against.
    pub registry_version: u64,
}

/// Normalized execution failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionError {
    /// Catalog error kind.
    pub kind: ErrorKind,
    /// Human-readable reason.
    pub message: String,
}

impl ExecutionError {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

/// Normalized provider failure: catalog kind plus a masked,
/// human-readable detail. Providers never return raw secrets here;
/// adapters mask provider text before constructing this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    /// Catalog error kind.
    pub kind: ErrorKind,
    /// Masked detail (never a raw provider payload or secret).
    pub message: String,
    /// Suggested retry delay for `overloaded`/`provider_unavailable`.
    pub retry_after_ms: Option<u64>,
}

impl ProviderError {
    /// Failure with a masked detail message.
    #[must_use]
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_ms: None,
        }
    }

    /// Failure carrying only the kind's wire name as detail.
    #[must_use]
    pub fn kind_only(kind: ErrorKind) -> Self {
        Self::new(kind, kind.as_str())
    }

    /// Sets the suggested retry delay.
    #[must_use]
    pub const fn with_retry_after_ms(mut self, retry_after_ms: u64) -> Self {
        self.retry_after_ms = Some(retry_after_ms);
        self
    }
}

impl From<ErrorKind> for ProviderError {
    fn from(kind: ErrorKind) -> Self {
        Self::kind_only(kind)
    }
}

/// Authenticated invocation context handed to a provider handler.
/// Built by the executor from the request; a provider can never claim
/// a different principal or chain than the one recorded here.
#[derive(Debug, Clone)]
pub struct InvokeContext {
    /// Authenticated direct caller.
    pub principal: Principal,
    /// Full chain from the user to the caller.
    pub chain: PrincipalChain,
    /// Correlation id of the whole chain.
    pub correlation_id: String,
    /// What started the invocation.
    pub trigger: TriggerSource,
}

/// Dispatches one invocation to a provider (built-in, process host, MCP).
pub trait ProviderHandler: Send + Sync {
    /// Invokes the offer; must observe `cancel` cooperatively.
    fn invoke<'a>(
        &'a self,
        offer: &'a ProviderOffer,
        input: Value,
        context: InvokeContext,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProviderError>> + Send + 'a>>;
}

/// Write-ahead journal sink. Intent must be durable before dispatch;
/// failure to record intent means no execution.
pub trait JournalSink: Send + Sync {
    /// Records intent plus resolution and policy inputs for replay.
    ///
    /// # Errors
    /// Message when the intent could not be made durable.
    fn record_intent(&self, intent: &IntentEntry<'_>) -> Result<(), String>;
    /// Records the terminal outcome.
    ///
    /// # Errors
    /// Message when the outcome could not be recorded.
    fn record_outcome(&self, execution_id: &str, outcome: &ExecutionOutcome) -> Result<(), String>;
}

/// Intent fields handed to the journal.
#[derive(Debug)]
pub struct IntentEntry<'a> {
    /// The request being executed.
    pub request: &'a ExecutionRequest,
    /// Hash of the canonical input (raw input is not journaled).
    pub input_hash: &'a str,
    /// Provider chosen by the resolver.
    pub provider_id: &'a str,
    /// Registry version resolved against.
    pub registry_version: u64,
    /// Serialized resolution (candidates, scores) for replay.
    pub resolution_json: &'a str,
    /// Policy decision applied.
    pub policy_decision: Decision,
    /// Idempotency key journaled with intent, when present.
    pub idempotency_key: Option<&'a str>,
    /// Whether registration scope approval satisfied an `ask`.
    pub scope_approved: bool,
}

/// Audit sink for policy and approval decisions. A decision without an
/// audit record is not complete; audit failure blocks execution.
pub trait AuditSink: Send + Sync {
    /// Appends one audit event.
    ///
    /// # Errors
    /// Message when the audit record could not be written.
    fn record(&self, kind: &str, correlation_id: &str, detail_json: &str) -> Result<(), String>;
}

/// Interactive approval channel. Implementations must only return true
/// from a real user interaction bound to `binding_hash`; non-interactive
/// channels return false.
pub trait Approver: Send + Sync {
    /// Asks the user to approve exactly this invocation.
    fn approve(&self, request: &ApprovalRequest) -> bool;
}

/// What the user is shown before approving. The summary fields are
/// mandatory: approval without seeing the input and, for destructive
/// actions, the exact target is forbidden
/// (docs/03-runtime/policy-approval-audit.md §3).
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    /// Capability id.
    pub capability_id: String,
    /// Provider id.
    pub provider_id: String,
    /// Side-effect class wire name.
    pub side_effect: String,
    /// Provider trust tier wire name (T0..T3).
    pub trust_tier: String,
    /// Trigger source wire name.
    pub trigger: String,
    /// Principal chain display, root to caller.
    pub chain_display: String,
    /// Human-readable input summary with secrets redacted and
    /// control characters stripped.
    pub input_summary: String,
    /// Exact target summary for destructive actions (path/URI/id
    /// fields verbatim, sanitized); `None` for other side effects.
    pub target_summary: Option<String>,
    /// Hash binding this approval to the exact invocation.
    pub binding_hash: String,
}

/// Key segments whose values are never shown in an approval
/// summary. Matching is by segment (split on non-alphanumerics and
/// camelCase humps, lowercased) so `X-Api-Key`, `session_id`,
/// `signingKey` and `otp_code` all match, while `author` does not
/// match `auth` and `monkey` does not match `key`.
const SECRET_KEY_SEGMENTS: &[&str] = &[
    "apikey",
    "secret",
    "password",
    "passwd",
    "pwd",
    "passcode",
    "token",
    "authorization",
    "auth",
    "credential",
    "credentials",
    "cookie",
    "cookies",
    "session",
    "bearer",
    "otp",
    "jwt",
    "csrf",
    "xsrf",
    "private",
    "signature",
    "pin",
];

/// Joined (separator-free) key forms that are secret even when no
/// single segment matches, e.g. `sessionid`, `clientsecret`.
const SECRET_KEY_JOINED: &[&str] = &[
    "apikey",
    "sessionid",
    "clientsecret",
    "accesstoken",
    "refreshtoken",
    "idtoken",
    "privatekey",
    "accesskey",
    "secretkey",
    "signingkey",
    "encryptionkey",
    "authkey",
    "sshkey",
    "setcookie",
];

/// Input keys that name the exact target of an action. Collected at
/// any nesting depth for destructive actions.
const TARGET_KEYS: &[&str] = &[
    "path",
    "paths",
    "file",
    "files",
    "filename",
    "filenames",
    "filepath",
    "source_path",
    "destination_path",
    "src_path",
    "dest_path",
    "source",
    "destination",
    "directory",
    "folder",
    "uri",
    "url",
    "id",
    "ids",
    "name",
    "names",
    "target",
    "targets",
    "recipient",
    "recipients",
    "record",
    "records",
    "key",
];

/// Splits a key into lowercase segments on non-alphanumerics and
/// camelCase humps: `X-Api-Key` becomes x/api/key,
/// `sessionId` becomes session/id.
fn key_segments(key: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for ch in key.chars() {
        if ch.is_ascii_alphanumeric() {
            if ch.is_ascii_uppercase() && previous_lower && !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            previous_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
            current.push(ch.to_ascii_lowercase());
        } else {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            previous_lower = false;
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

fn is_secret_key(key: &str) -> bool {
    let segments = key_segments(key);
    if segments
        .iter()
        .any(|segment| SECRET_KEY_SEGMENTS.contains(&segment.as_str()))
    {
        return true;
    }
    // Any `*_key` / bare `key` names key material (api_key,
    // signing_key, encryption_key, key itself); `key_id`/`key_name`
    // are identifiers and stay visible.
    if segments.last().is_some_and(|segment| segment == "key") {
        return true;
    }
    let joined: String = segments.concat();
    SECRET_KEY_JOINED.contains(&joined.as_str())
}

/// Whether a character is a bidi control or zero-width/format
/// character that can visually reorder or hide prompt text
/// (Trojan-Source style spoofing).
fn is_bidi_or_zero_width(ch: char) -> bool {
    matches!(ch,
        '\u{00ad}' // soft hyphen
        | '\u{061c}' // arabic letter mark
        | '\u{180e}' // mongolian vowel separator
        | '\u{200b}'..='\u{200f}' // zero-width space/joiners, LRM/RLM
        | '\u{202a}'..='\u{202e}' // bidi embeddings/overrides
        | '\u{2060}'..='\u{2064}' // word joiner, invisible operators
        | '\u{2066}'..='\u{2069}' // bidi isolates
        | '\u{feff}' // BOM / zero-width no-break space
    )
}

/// Strips terminal control characters so untrusted input cannot
/// spoof prompt lines or inject escape sequences, and escapes
/// bidi/zero-width characters visibly (`\u{202e}`) so they cannot
/// reorder or hide what the user is approving.
#[must_use]
pub fn sanitize_for_terminal(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    for ch in text.chars() {
        if is_bidi_or_zero_width(ch) {
            use std::fmt::Write as _;
            let _ = write!(clean, "\\u{{{:04x}}}", ch as u32);
        } else if ch.is_control() && ch != '\t' {
            clean.push('\u{fffd}');
        } else {
            clean.push(ch);
        }
    }
    clean
}

/// Redacts credentials embedded in free text: URL userinfo
/// (`scheme://user:pass@host`), secret query parameters
/// (`?api_key=...`), `Bearer`/`Basic` tokens, and `secret=value`
/// pairs for secret-named keys.
fn redact_secrets_in_text(text: &str) -> String {
    let mut out = redact_url_credentials(text);
    out = redact_auth_tokens(&out);
    redact_secret_assignments(&out)
}

fn redact_url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        let authority_start = pos + 3;
        let authority_end = rest[authority_start..]
            .find(['/', '?', '#', ' ', '"', '\'', '<', '>'])
            .map_or(rest.len(), |offset| authority_start + offset);
        let authority = &rest[authority_start..authority_end];
        out.push_str(&rest[..authority_start]);
        if let Some(at) = authority.rfind('@') {
            out.push_str("[redacted]@");
            out.push_str(&authority[at + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &rest[authority_end..];
        // Redact secret query parameters in the remainder of this
        // URL (up to whitespace or a quote).
        let url_end = rest
            .find([' ', '"', '\'', '<', '>', '\n', '\t'])
            .unwrap_or(rest.len());
        out.push_str(&redact_query_params(&rest[..url_end]));
        rest = &rest[url_end..];
    }
    out.push_str(rest);
    out
}

fn redact_query_params(url_tail: &str) -> String {
    let Some(query_start) = url_tail.find('?') else {
        return url_tail.to_owned();
    };
    let (head, query) = url_tail.split_at(query_start + 1);
    let mut out = String::from(head);
    for (index, pair) in query.split('&').enumerate() {
        if index > 0 {
            out.push('&');
        }
        match pair.split_once('=') {
            Some((name, _value)) if is_secret_key(name) => {
                out.push_str(name);
                out.push_str("=[redacted]");
            }
            _ => out.push_str(pair),
        }
    }
    out
}

fn redact_auth_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let lower = text.to_ascii_lowercase();
    let mut index = 0;
    while index < text.len() {
        let mut matched = None;
        for scheme in ["bearer ", "basic "] {
            if lower[index..].starts_with(scheme) {
                matched = Some(scheme.len());
                break;
            }
        }
        if let Some(scheme_len) = matched {
            out.push_str(&text[index..index + scheme_len]);
            let token_start = index + scheme_len;
            let token_end = text[token_start..]
                .find(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | ';' | ','))
                .map_or(text.len(), |offset| token_start + offset);
            if token_end > token_start {
                out.push_str("[redacted]");
            }
            index = token_end;
        } else {
            let ch_len = text[index..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&text[index..index + ch_len]);
            index += ch_len;
        }
    }
    out
}

fn redact_secret_assignments(text: &str) -> String {
    // Handles `name=value` and `name: value` for secret names in
    // free text (headers, connection strings, form bodies).
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(eq) = rest.find(['=', ':']) else {
            out.push_str(rest);
            return out;
        };
        // Candidate name: the token immediately before the separator.
        let before = &rest[..eq];
        let name_start = before
            .rfind(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')))
            .map_or(0, |pos| pos + 1);
        let name = &before[name_start..];
        if name.is_empty() || !is_secret_key(name) {
            out.push_str(&rest[..=eq]);
            rest = &rest[eq + 1..];
            continue;
        }
        out.push_str(&rest[..=eq]);
        let after = &rest[eq + 1..];
        let value = after.trim_start_matches([' ', '\t']);
        out.push_str(&after[..after.len() - value.len()]);
        let value_end = value
            .find(|ch: char| ch.is_whitespace() || matches!(ch, ';' | ',' | '&' | '"' | '\''))
            .unwrap_or(value.len());
        if value_end > 0 {
            out.push_str("[redacted]");
        }
        rest = &value[value_end..];
    }
}

/// Display limits for a summary rendering.
#[derive(Clone, Copy)]
struct SummaryLimits {
    string_chars: usize,
    items: usize,
    depth: usize,
    total_chars: usize,
}

/// Ordinary input summary limits.
const INPUT_LIMITS: SummaryLimits = SummaryLimits {
    string_chars: 200,
    items: 10,
    depth: 3,
    total_chars: 2000,
};

/// Destructive fallback limits: much larger, so the exact target
/// cannot hide behind summary truncation when no known target field
/// is present.
const DESTRUCTIVE_FALLBACK_LIMITS: SummaryLimits = SummaryLimits {
    string_chars: 4000,
    items: 100,
    depth: 8,
    total_chars: 20_000,
};

/// Known-target rendering limits: effectively exact. A destructive
/// target is shown in full (redacted and sanitized), never cut.
const TARGET_LIMITS: SummaryLimits = SummaryLimits {
    string_chars: usize::MAX,
    items: usize::MAX,
    depth: 32,
    total_chars: usize::MAX,
};

fn summarize_value(key: &str, value: &Value, depth: usize, limits: SummaryLimits) -> Value {
    if is_secret_key(key) {
        return Value::String("[redacted]".to_owned());
    }
    match value {
        Value::String(text) => {
            let clean = sanitize_for_terminal(&redact_secrets_in_text(text));
            if clean.chars().count() > limits.string_chars {
                let truncated: String = clean.chars().take(limits.string_chars).collect();
                Value::String(format!(
                    "{truncated}… [{} chars total]",
                    clean.chars().count()
                ))
            } else {
                Value::String(clean)
            }
        }
        Value::Array(items) => {
            if depth >= limits.depth {
                return Value::String(format!("[{} items]", items.len()));
            }
            let mut summarized: Vec<Value> = items
                .iter()
                .take(limits.items)
                .map(|item| summarize_value(key, item, depth + 1, limits))
                .collect();
            if items.len() > limits.items {
                summarized.push(Value::String(format!(
                    "… [{} more items]",
                    items.len() - limits.items
                )));
            }
            Value::Array(summarized)
        }
        Value::Object(map) => {
            if depth >= limits.depth {
                return Value::String(format!("[{} fields]", map.len()));
            }
            Value::Object(
                map.iter()
                    .map(|(k, v)| {
                        (
                            sanitize_for_terminal(k),
                            summarize_value(k, v, depth + 1, limits),
                        )
                    })
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

fn render_summary(input: &Value, limits: SummaryLimits) -> String {
    let summarized = summarize_value("", input, 0, limits);
    let text = serde_json::to_string_pretty(&summarized)
        .unwrap_or_else(|_| "[unprintable input]".to_owned());
    if text.chars().count() > limits.total_chars {
        let truncated: String = text.chars().take(limits.total_chars).collect();
        format!("{truncated}\n… [summary truncated]")
    } else {
        text
    }
}

/// Input summary for approval display: secrets redacted (including
/// credentials embedded in URLs and free text), long strings
/// truncated with their length, control and bidi/zero-width
/// characters neutralized.
#[must_use]
pub fn approval_input_summary(input: &Value) -> String {
    render_summary(input, INPUT_LIMITS)
}

/// Renders one target value exactly: strings verbatim (sanitized,
/// embedded credentials redacted), objects/arrays recursively
/// redacted — never raw `to_string` of an unredacted value.
fn render_target_value(value: &Value) -> String {
    match value {
        Value::String(text) => sanitize_for_terminal(&redact_secrets_in_text(text)),
        other => {
            let summarized = summarize_value("", other, 0, TARGET_LIMITS);
            serde_json::to_string_pretty(&summarized)
                .unwrap_or_else(|_| "[unprintable target]".to_owned())
        }
    }
}

/// Collects target-naming fields at any depth, labelled by their
/// dotted path. A collected target object/array is rendered whole
/// (redacted), so its children are not collected again.
fn collect_targets(value: &Value, path: &str, depth: usize, out: &mut Vec<String>) {
    if depth > 8 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let child_path = if path.is_empty() {
                    sanitize_for_terminal(key)
                } else {
                    format!("{path}.{}", sanitize_for_terminal(key))
                };
                if TARGET_KEYS.contains(&key.to_ascii_lowercase().as_str()) {
                    if is_secret_key(key) {
                        // e.g. a target literally named `key`: its
                        // value is key material, never printed.
                        out.push(format!("{child_path} = [redacted]"));
                    } else {
                        out.push(format!("{child_path} = {}", render_target_value(child)));
                    }
                } else {
                    collect_targets(child, &child_path, depth + 1, out);
                }
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                collect_targets(item, &format!("{path}[{index}]"), depth + 1, out);
            }
        }
        _ => {}
    }
}

/// Exact target summary for destructive actions: every
/// target-naming field (top-level or nested: `paths`, `files`,
/// `source_path`, `destination_path`, nested `target`, ...) shown
/// in full with secrets redacted, or — when no target field is
/// present — the redacted input under much larger limits so the
/// exact target cannot hide behind truncation.
#[must_use]
pub fn approval_target_summary(input: &Value) -> String {
    let mut targets = Vec::new();
    collect_targets(input, "", 0, &mut targets);
    if !targets.is_empty() {
        return targets.join("\n");
    }
    render_summary(input, DESTRUCTIVE_FALLBACK_LIMITS)
}

/// Approver that always denies: the non-interactive default.
#[derive(Debug, Default)]
pub struct DenyApprover;

impl Approver for DenyApprover {
    fn approve(&self, _request: &ApprovalRequest) -> bool {
        false
    }
}

/// The executor: one pipeline for every caller.
pub struct Executor<H, J, A> {
    handler: Arc<H>,
    journal: Arc<J>,
    audit: Arc<A>,
    approver: Arc<dyn Approver>,
    global_permits: Arc<Semaphore>,
    provider_permits: Mutex<BTreeMap<String, Arc<Semaphore>>>,
}

impl<H, J, A> Executor<H, J, A>
where
    H: ProviderHandler,
    J: JournalSink,
    A: AuditSink,
{
    /// Builds an executor over handler, journal and audit sinks.
    pub fn new(
        handler: Arc<H>,
        journal: Arc<J>,
        audit: Arc<A>,
        approver: Arc<dyn Approver>,
    ) -> Self {
        Self {
            handler,
            journal,
            audit,
            approver,
            global_permits: Arc::new(Semaphore::new(MAX_CONCURRENT)),
            provider_permits: Mutex::new(BTreeMap::new()),
        }
    }

    fn provider_semaphore(&self, provider_id: &str) -> Arc<Semaphore> {
        let mut map = self
            .provider_permits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.entry(provider_id.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(MAX_PER_PROVIDER)))
            .clone()
    }

    /// Runs one invocation through the full pipeline.
    ///
    /// # Errors
    /// [`ExecutionError`] with the normalized kind of the failing step.
    pub async fn execute(
        &self,
        snapshot: &RegistrySnapshot,
        policy: &PolicyEngine,
        request: ExecutionRequest,
        cancel: CancellationToken,
    ) -> Result<ExecutionResult, ExecutionError> {
        let started = Instant::now();
        let mut constraints = request.constraints.clone();
        constraints.major_version = request.major_version;
        constraints.capability_id = Some(request.capability_id.clone());
        let (resolution, offer) = resolve(
            snapshot,
            policy,
            request.principal.kind,
            request.trigger,
            &constraints,
            &request.capability_id,
        )
        .map_err(|e| ExecutionError::new(e.kind, e.message))?;

        validate(&offer.descriptor.input_schema, &request.input)
            .map_err(|reason| ExecutionError::new(ErrorKind::InvalidInput, reason))?;

        let canonical_input = canonical_json(&request.input);
        let input_hash = payload_hash(&canonical_input);
        let decision = resolution.decision;
        self.audit
            .record(
                "policy_decision",
                &request.correlation_id,
                &serde_json::json!({
                    "capability_id": request.capability_id.as_str(),
                    "provider_id": offer.provider_id.as_str(),
                    "principal_kind": format!("{:?}", request.principal.kind),
                    "principal_id": request.principal.id,
                    "chain": request.chain.principals.iter()
                        .map(|p| format!("{:?}:{}", p.kind, p.id)).collect::<Vec<_>>(),
                    "decision": decision.as_str(),
                    "policy_version": policy.version(),
                    "registry_version": resolution.registry_version,
                })
                .to_string(),
            )
            .map_err(|e| ExecutionError::new(ErrorKind::Internal, format!("audit failed: {e}")))?;

        if decision == Decision::Deny {
            return Err(ExecutionError::new(
                ErrorKind::PolicyDenied,
                "policy denies this invocation",
            ));
        }
        let scope_applies = request.scope_approved
            && request
                .scope_provider_id
                .as_deref()
                .is_none_or(|provider| provider == offer.provider_id.as_str());
        if decision == Decision::Ask && scope_applies {
            self.audit
                .record(
                    "workflow_scope_approved",
                    &request.correlation_id,
                    &serde_json::json!({
                        "capability_id": request.capability_id.as_str(),
                        "provider_id": offer.provider_id.as_str(),
                        "principal_id": request.principal.id,
                        "idempotency_key": request.idempotency_key,
                    })
                    .to_string(),
                )
                .map_err(|e| {
                    ExecutionError::new(ErrorKind::Internal, format!("audit failed: {e}"))
                })?;
        } else if decision == Decision::Ask {
            self.request_approval(policy, &request, &offer, &canonical_input)
                .await?;
        }

        let resolution_json = serde_json::to_string(&resolution).unwrap_or_default();
        self.journal
            .record_intent(&IntentEntry {
                request: &request,
                input_hash: &input_hash,
                provider_id: offer.provider_id.as_str(),
                registry_version: resolution.registry_version,
                resolution_json: &resolution_json,
                policy_decision: decision,
                idempotency_key: request.idempotency_key.as_deref(),
                scope_approved: request.scope_approved,
            })
            .map_err(|e| {
                ExecutionError::new(ErrorKind::Internal, format!("journal intent failed: {e}"))
            })?;

        let outcome = self.dispatch(&offer, &request, cancel, started).await;
        let (state, error_kind, output) = match &outcome {
            Ok(value) => (ExecutionState::Succeeded, None, Some(value.clone())),
            Err((state, kind, _)) => (*state, Some(*kind), None),
        };
        let output_hash = output
            .as_ref()
            .map(|value| payload_hash(&canonical_json(value)));
        self.journal
            .record_outcome(
                &request.execution_id,
                &ExecutionOutcome {
                    state,
                    error_kind,
                    output_hash,
                    duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                },
            )
            .map_err(|e| {
                ExecutionError::new(ErrorKind::Internal, format!("journal outcome failed: {e}"))
            })?;

        match outcome {
            Ok(output) => Ok(ExecutionResult {
                output,
                provider_id: offer.provider_id.as_str().to_owned(),
                registry_version: resolution.registry_version,
            }),
            Err((_, kind, message)) => Err(ExecutionError::new(kind, message)),
        }
    }

    async fn request_approval(
        &self,
        policy: &PolicyEngine,
        request: &ExecutionRequest,
        offer: &ProviderOffer,
        canonical_input: &str,
    ) -> Result<(), ExecutionError> {
        let binding = ApprovalBinding {
            capability_id: &request.capability_id,
            provider_id: &offer.provider_id,
            canonical_input,
            chain: &request.chain,
            grant_version: policy.grant_version(),
            policy_version: policy.version(),
        };
        let approval = ApprovalRequest {
            capability_id: request.capability_id.as_str().to_owned(),
            provider_id: offer.provider_id.as_str().to_owned(),
            side_effect: format!("{:?}", offer.descriptor.side_effect).to_lowercase(),
            trust_tier: format!("{:?}", offer.trust_tier),
            trigger: format!("{:?}", request.trigger).to_lowercase(),
            input_summary: approval_input_summary(&request.input),
            target_summary: (offer.descriptor.side_effect == veytron_core::SideEffect::Destructive)
                .then(|| approval_target_summary(&request.input)),
            chain_display: request
                .chain
                .principals
                .iter()
                .map(|p| format!("{:?}:{}", p.kind, p.id))
                .collect::<Vec<_>>()
                .join(" -> "),
            binding_hash: binding.hash(),
        };
        let approver = Arc::clone(&self.approver);
        let binding_hash = approval.binding_hash.clone();
        // Approval wait has its own cap and never consumes the deadline.
        let granted = tokio::time::timeout(
            APPROVAL_TIMEOUT,
            tokio::task::spawn_blocking(move || approver.approve(&approval)),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false);
        self.audit
            .record(
                "approval_result",
                &request.correlation_id,
                &serde_json::json!({
                    "capability_id": request.capability_id.as_str(),
                    "binding_hash": binding_hash,
                    "approved": granted,
                })
                .to_string(),
            )
            .map_err(|e| ExecutionError::new(ErrorKind::Internal, format!("audit failed: {e}")))?;
        if granted {
            Ok(())
        } else {
            Err(ExecutionError::new(
                ErrorKind::ApprovalRequired,
                "user approval was not granted",
            ))
        }
    }

    async fn dispatch(
        &self,
        offer: &ProviderOffer,
        request: &ExecutionRequest,
        cancel: CancellationToken,
        started: Instant,
    ) -> Result<Value, (ExecutionState, ErrorKind, String)> {
        let contract_cap = Duration::from_millis(offer.descriptor.timeout_ms);
        // Caller may ask for less than the contract cap, never more.
        let deadline = request.deadline.min(contract_cap);
        let _global = tokio::time::timeout(deadline, self.global_permits.acquire())
            .await
            .map_err(|_| timeout_outcome(offer))?
            .map_err(|_| {
                (
                    ExecutionState::Failed,
                    ErrorKind::ResourceExhausted,
                    "executor shutting down".to_owned(),
                )
            })?;
        let provider_semaphore = self.provider_semaphore(offer.provider_id.as_str());
        let _provider = tokio::time::timeout(deadline, provider_semaphore.acquire())
            .await
            .map_err(|_| timeout_outcome(offer))?
            .map_err(|_| {
                (
                    ExecutionState::Failed,
                    ErrorKind::ResourceExhausted,
                    "executor shutting down".to_owned(),
                )
            })?;

        let remaining = deadline.saturating_sub(started.elapsed());
        // The handler gets its own token so deadline expiry and caller
        // cancellation both become a cooperative cancel the provider
        // can observe (for MCP: notifications/cancelled for exactly
        // this request), instead of silently dropping its future.
        #[allow(clippy::items_after_statements)]
        enum DispatchEnd {
            Done(Result<Value, ProviderError>),
            Cancelled,
            TimedOut,
        }
        let handler_cancel = CancellationToken::new();
        let context = InvokeContext {
            principal: request.principal.clone(),
            chain: request.chain.clone(),
            correlation_id: request.correlation_id.clone(),
            trigger: request.trigger,
        };
        let mut invocation = Box::pin(self.handler.invoke(
            offer,
            request.input.clone(),
            context,
            handler_cancel.clone(),
        ));
        let end = tokio::select! {
            result = &mut invocation => DispatchEnd::Done(result),
            () = cancel.cancelled() => DispatchEnd::Cancelled,
            () = tokio::time::sleep(remaining) => DispatchEnd::TimedOut,
        };
        match end {
            DispatchEnd::Done(Ok(output)) => {
                validate(&offer.descriptor.output_schema, &output).map_err(|reason| {
                    (
                        ExecutionState::Failed,
                        ErrorKind::InvalidOutput,
                        format!("provider output invalid: {reason}"),
                    )
                })?;
                Ok(output)
            }
            DispatchEnd::Done(Err(error)) => Err((
                // An outcome the provider cannot confirm is journaled
                // `unknown`, never as a fabricated definite failure.
                match error.kind {
                    ErrorKind::OutcomeUnknown => ExecutionState::Unknown,
                    ErrorKind::Cancelled => ExecutionState::Cancelled,
                    _ => ExecutionState::Failed,
                },
                error.kind,
                error.message,
            )),
            DispatchEnd::Cancelled | DispatchEnd::TimedOut => {
                handler_cancel.cancel();
                // Brief grace for the handler to send its cancellation
                // and settle; a late result is discarded either way.
                let _ = tokio::time::timeout(Duration::from_secs(1), &mut invocation).await;
                if matches!(end, DispatchEnd::Cancelled) {
                    Err((
                        ExecutionState::Cancelled,
                        ErrorKind::Cancelled,
                        "cancelled by caller".to_owned(),
                    ))
                } else {
                    Err(timeout_outcome(offer))
                }
            }
        }
    }
}

fn timeout_outcome(offer: &ProviderOffer) -> (ExecutionState, ErrorKind, String) {
    // A timed-out non-idempotent effect may or may not have happened:
    // surface `unknown`, never a fabricated failure or success.
    if offer.descriptor.idempotency == Idempotency::NonIdempotent {
        (
            ExecutionState::Unknown,
            ErrorKind::OutcomeUnknown,
            "deadline exceeded; external effect unknown".to_owned(),
        )
    } else {
        (
            ExecutionState::Failed,
            ErrorKind::Timeout,
            "deadline exceeded".to_owned(),
        )
    }
}

/// Bounded priority queue with aging (docs §6): user first, then workflow,
/// schedule, event, agent; waiting raises priority one step every 10 s so
/// nothing starves. Expired requests are dropped, never executed late.
#[derive(Debug)]
pub struct ExecutionQueue<T> {
    capacity: usize,
    entries: Vec<QueuedEntry<T>>,
}

#[derive(Debug)]
struct QueuedEntry<T> {
    priority: u8,
    enqueued_at: Instant,
    deadline: Instant,
    item: T,
}

/// Queue priority by caller origin; lower is sooner.
#[must_use]
pub fn queue_priority(principal: veytron_core::PrincipalKind, trigger: TriggerSource) -> u8 {
    use veytron_core::PrincipalKind::{Agent, Tool, User, WorkflowRun};
    match (principal, trigger) {
        (User, _) => 0,
        (WorkflowRun, _) => 1,
        (_, TriggerSource::Schedule) => 2,
        (_, TriggerSource::Event) => 3,
        (Agent | Tool, TriggerSource::Manual) => 4,
    }
}

impl<T> ExecutionQueue<T> {
    /// Queue holding at most `capacity` waiting requests.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Vec::new(),
        }
    }

    /// Enqueues, or fails fast with `resource_exhausted` when full.
    ///
    /// # Errors
    /// [`ErrorKind::ResourceExhausted`] when the queue is full.
    pub fn push(&mut self, priority: u8, deadline: Instant, item: T) -> Result<(), ErrorKind> {
        if self.entries.len() >= self.capacity {
            return Err(ErrorKind::ResourceExhausted);
        }
        self.entries.push(QueuedEntry {
            priority,
            enqueued_at: Instant::now(),
            deadline,
            item,
        });
        Ok(())
    }

    /// Pops the highest effective priority entry, dropping expired ones.
    /// Returns the dropped count alongside.
    pub fn pop(&mut self) -> (Option<T>, usize) {
        let now = Instant::now();
        let before = self.entries.len();
        self.entries.retain(|entry| entry.deadline > now);
        let dropped = before - self.entries.len();
        if self.entries.is_empty() {
            return (None, dropped);
        }
        let mut best = 0_usize;
        let mut best_effective = u8::MAX;
        for (index, entry) in self.entries.iter().enumerate() {
            let waited_steps =
                u8::try_from(entry.enqueued_at.elapsed().as_secs() / 10).unwrap_or(u8::MAX);
            let effective = entry.priority.saturating_sub(waited_steps);
            if effective < best_effective {
                best_effective = effective;
                best = index;
            }
        }
        (Some(self.entries.remove(best).item), dropped)
    }

    /// Waiting request count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when nothing waits.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
