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

/// Key fragments whose values are never shown in an approval summary.
const SECRET_KEY_FRAGMENTS: &[&str] = &[
    "api_key",
    "apikey",
    "secret",
    "password",
    "passwd",
    "token",
    "authorization",
    "credential",
    "private_key",
    "access_key",
];

/// Input keys that name the exact target of an action.
const TARGET_KEYS: &[&str] = &[
    "path",
    "file",
    "filename",
    "uri",
    "url",
    "id",
    "name",
    "target",
    "destination",
    "recipient",
    "record",
    "key",
];

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SECRET_KEY_FRAGMENTS
        .iter()
        .any(|fragment| lower.contains(fragment))
}

/// Strips terminal control characters so untrusted input cannot
/// spoof prompt lines or inject escape sequences.
#[must_use]
pub fn sanitize_for_terminal(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_control() && ch != '\t' {
                '\u{fffd}'
            } else {
                ch
            }
        })
        .collect()
}

fn summarize_value(key: &str, value: &Value, depth: usize) -> Value {
    if is_secret_key(key) {
        return Value::String("[redacted]".to_owned());
    }
    match value {
        Value::String(text) => {
            let clean = sanitize_for_terminal(text);
            if clean.chars().count() > 200 {
                let truncated: String = clean.chars().take(200).collect();
                Value::String(format!(
                    "{truncated}… [{} chars total]",
                    clean.chars().count()
                ))
            } else {
                Value::String(clean)
            }
        }
        Value::Array(items) => {
            if depth >= 3 {
                return Value::String(format!("[{} items]", items.len()));
            }
            Value::Array(
                items
                    .iter()
                    .take(10)
                    .map(|item| summarize_value(key, item, depth + 1))
                    .collect(),
            )
        }
        Value::Object(map) => {
            if depth >= 3 {
                return Value::String(format!("[{} fields]", map.len()));
            }
            Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), summarize_value(k, v, depth + 1)))
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

/// Input summary for approval display: secrets redacted, long strings
/// truncated with their length, control characters stripped.
#[must_use]
pub fn approval_input_summary(input: &Value) -> String {
    let summarized = summarize_value("", input, 0);
    let text = serde_json::to_string_pretty(&summarized)
        .unwrap_or_else(|_| "[unprintable input]".to_owned());
    if text.chars().count() > 2000 {
        let truncated: String = text.chars().take(2000).collect();
        format!("{truncated}\n… [summary truncated]")
    } else {
        text
    }
}

/// Exact target summary for destructive actions: target-naming fields
/// verbatim (sanitized, never truncated), or the full redacted input
/// when no target field is present so nothing is hidden.
#[must_use]
pub fn approval_target_summary(input: &Value) -> String {
    if let Value::Object(map) = input {
        let targets: Vec<String> = map
            .iter()
            .filter(|(key, _)| TARGET_KEYS.contains(&key.to_ascii_lowercase().as_str()))
            .filter(|(key, _)| !is_secret_key(key))
            .map(|(key, value)| {
                let rendered = match value {
                    Value::String(text) => sanitize_for_terminal(text),
                    other => sanitize_for_terminal(&other.to_string()),
                };
                format!("{key} = {rendered}")
            })
            .collect();
        if !targets.is_empty() {
            return targets.join("\n");
        }
    }
    approval_input_summary(input)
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
