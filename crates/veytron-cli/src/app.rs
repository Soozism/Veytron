//! Application wiring: store-backed registry, policy, journal and audit
//! behind the runtime executor, with built-in transforms registered.
//!
//! Until the daemon IPC channel lands, capability execution runs in the
//! CLI process against the same store the daemon owns; the pipeline,
//! policy and journal are identical either way.

use std::future::Future;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use thiserror::Error;
use veytron_core::{CapabilityId, ErrorKind, Principal, PrincipalChain, TriggerSource};
use veytron_runtime::{
    ApprovalRequest, Approver, AuditSink, CancellationToken, Catalog, Decision, DenyApprover,
    ExecutionOutcome, ExecutionRequest, Executor, IntentEntry, InvokeContext, JournalSink,
    PolicyEngine, PolicyRule, ProviderError, ProviderHandler, ProviderOffer, builtin_offers,
    invoke_builtin,
};

use crate::store::{IntentRecord, Store, StoreError};
use crate::terminal::{format_argv, sanitize_bounded};

/// Application failures.
#[derive(Debug, Error)]
pub enum AppError {
    /// Store failure.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Execution failure with normalized kind.
    #[error("{kind}: {message}", kind = .kind.as_str())]
    Execution {
        /// Normalized error kind.
        kind: ErrorKind,
        /// Human-readable reason.
        message: String,
    },
    /// Invalid user input at the CLI boundary.
    #[error("invalid input: {0}")]
    InvalidInput(String),
}

/// Shared store handle for journal/audit sinks.
pub type SharedStore = Arc<Mutex<Store>>;

/// Journal sink backed by the shared store.
pub struct StoreJournal(pub SharedStore);
impl JournalSink for StoreJournal {
    fn record_intent(&self, intent: &IntentEntry<'_>) -> Result<(), String> {
        let chain_json = serde_json::to_string(&intent.request.chain.principals)
            .unwrap_or_else(|_| "[]".to_owned());
        let registry_version = i64::try_from(intent.registry_version).unwrap_or(i64::MAX);
        let store = self
            .0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?;
        store
            .record_intent_full(&IntentRecord {
                execution_id: &intent.request.execution_id,
                correlation_id: &intent.request.correlation_id,
                capability_id: intent.request.capability_id.as_str(),
                principal_kind: principal_kind_name(intent.request.principal.kind),
                principal_id: &intent.request.principal.id,
                trigger_source: trigger_name(intent.request.trigger),
                input_hash: intent.input_hash,
                provider_id: Some(intent.provider_id),
                registry_version: Some(registry_version),
                resolution_json: Some(intent.resolution_json),
                policy_decision: Some(intent.policy_decision.as_str()),
                principal_chain_json: Some(&chain_json),
                idempotency_key: intent.idempotency_key,
            })
            .map_err(|e| e.to_string())
    }

    fn record_outcome(&self, execution_id: &str, outcome: &ExecutionOutcome) -> Result<(), String> {
        let store = self
            .0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?;
        store
            .record_outcome(
                execution_id,
                state_name(outcome.state),
                outcome.error_kind.map(ErrorKind::as_str),
                outcome.output_hash.as_deref(),
                outcome.duration_ms,
            )
            .map_err(|e| e.to_string())
    }
}

/// Audit sink backed by the shared store.
pub struct StoreAudit(pub SharedStore);
impl AuditSink for StoreAudit {
    fn record(&self, kind: &str, correlation_id: &str, detail_json: &str) -> Result<(), String> {
        let mut store = self
            .0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?;
        store
            .append_audit(kind, correlation_id, detail_json)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// Routes invocations by provider: built-ins, first-party local
/// providers, and connected MCP sessions. One executor pipeline for all.
pub struct RuntimeHandler {
    /// Shared store for journal/audit and host providers.
    pub store: SharedStore,
    /// Connected MCP sessions, when any.
    pub host: Option<Arc<crate::mcp_host::McpHost>>,
    /// Agent/model service, when configured.
    pub agents: Option<Arc<crate::agent_host::AgentService>>,
}

/// Builds an executor whose handler can serve agent/model offers and
/// binds it into the agent service so the agent loop's nested calls
/// re-enter this executor (same approver, journal and audit).
pub fn make_executor(
    store: &SharedStore,
    host: Option<Arc<crate::mcp_host::McpHost>>,
    agents: Option<Arc<crate::agent_host::AgentService>>,
    approver: Arc<dyn Approver>,
    snapshot: veytron_runtime::RegistrySnapshot,
    policy: PolicyEngine,
) -> Arc<Executor<RuntimeHandler, StoreJournal, StoreAudit>> {
    let executor = Arc::new(Executor::new(
        Arc::new(RuntimeHandler {
            store: Arc::clone(store),
            host,
            agents: agents.clone(),
        }),
        Arc::new(StoreJournal(Arc::clone(store))),
        Arc::new(StoreAudit(Arc::clone(store))),
        approver,
    ));
    if let Some(agents) = agents {
        agents.bind_executor(&executor, snapshot, policy);
    }
    executor
}

/// Agent service over an open store (OS keychain secrets).
#[must_use]
pub fn agent_service(store: &SharedStore) -> Arc<crate::agent_host::AgentService> {
    Arc::new(crate::agent_host::AgentService::new(Arc::clone(store)))
}

impl ProviderHandler for RuntimeHandler {
    fn invoke<'a>(
        &'a self,
        offer: &'a ProviderOffer,
        input: Value,
        context: InvokeContext,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProviderError>> + Send + 'a>> {
        if offer.descriptor.id.as_str() == "llm.chat" || offer.descriptor.id.as_str() == "agent.run"
        {
            let Some(agents) = &self.agents else {
                return Box::pin(async {
                    Err(ProviderError::kind_only(ErrorKind::ModelUnavailable))
                });
            };
            let agents = Arc::clone(agents);
            let offer = offer.clone();
            return Box::pin(async move {
                if offer.descriptor.id.as_str() == "llm.chat" {
                    Box::pin(agents.handle_llm_chat(&offer, input, context, cancel)).await
                } else {
                    agents
                        .handle_agent_run(&offer, input, context, cancel)
                        .await
                }
            });
        }
        if offer.provider_id.as_str() == veytron_runtime::BUILTIN_PROVIDER_ID {
            let id = offer.descriptor.id.clone();
            return Box::pin(
                async move { invoke_builtin(&id, &input).map_err(ProviderError::from) },
            );
        }
        if offer.provider_id.as_str() == crate::providers::LOCAL_PROVIDER_ID {
            let id = offer.descriptor.id.clone();
            let store = Arc::clone(&self.store);
            return Box::pin(async move {
                let guard = store
                    .lock()
                    .map_err(|_| ProviderError::kind_only(ErrorKind::Internal))?;
                crate::providers::invoke_local(Some(&guard), &id, &input)
                    .map_err(ProviderError::from)
            });
        }
        match &self.host {
            Some(host) => ProviderHandler::invoke(&**host, offer, input, context, cancel),
            None => {
                Box::pin(async { Err(ProviderError::kind_only(ErrorKind::ProviderUnavailable)) })
            }
        }
    }
}

/// Interactive TTY approver: shows the exact invocation and binding hash.
/// Constructed only when stdin is a terminal; otherwise `DenyApprover`.
pub struct TtyApprover;

/// Renders the approval prompt. Every interpolated field is
/// sanitized through the shared terminal module: capability/provider
/// ids and the principal chain can carry untrusted names, and none
/// of them may inject escapes or forge the `approve?` line.
fn format_approval_prompt(request: &ApprovalRequest) -> String {
    // Every field is length-capped as well as sanitized: an
    // untrusted field must not flood the terminal and push the
    // real `approve?` line off screen. Truncation is marked.
    format!(
        "approval required: {} via {} (side effect: {})\n  chain: {}\n  binding: {}\n  approve? [y/N] ",
        sanitize_bounded(&request.capability_id, 200),
        sanitize_bounded(&request.provider_id, 200),
        sanitize_bounded(&request.side_effect, 64),
        sanitize_bounded(&request.chain_display, 512),
        sanitize_bounded(&request.binding_hash, 200)
    )
}

impl Approver for TtyApprover {
    fn approve(&self, request: &ApprovalRequest) -> bool {
        let mut stderr = std::io::stderr();
        let _ = writeln!(stderr, "{}", format_approval_prompt(request));
        let _ = stderr.flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }
}

/// Opens the store, registers built-ins (write-through) and loads policy.
pub(crate) fn open_app(
    db_path: &Path,
) -> Result<(SharedStore, veytron_runtime::Registry, PolicyEngine), AppError> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| AppError::InvalidInput(format!("data dir: {e}")))?;
    }
    let mut store = Store::open(db_path)?;
    let existing = store.load_registry()?;
    let snapshot = existing.snapshot();
    let agent_model_offers: Vec<ProviderOffer> = store
        .list_agents()?
        .iter()
        .map(crate::agent_host::agent_offer)
        .chain(
            store
                .list_model_providers()?
                .iter()
                .map(crate::agent_host::model_offer),
        )
        .collect();
    let keep: Vec<String> = agent_model_offers
        .iter()
        .map(|offer| offer.provider_id.as_str().to_owned())
        .collect();
    store.prune_agent_model_offers(&keep)?;
    for offer in builtin_offers()
        .into_iter()
        .chain(crate::providers::local_offers())
        .chain(agent_model_offers)
    {
        let present = snapshot
            .offers_for(&offer.descriptor.id)
            .iter()
            .any(|o| o.provider_id == offer.provider_id && o.descriptor == offer.descriptor);
        if !present {
            store.upsert_offer(&offer)?;
        }
    }
    let registry = store.load_registry()?;
    let policy = store.load_policy()?;
    Ok((Arc::new(Mutex::new(store)), registry, policy))
}

/// Catalog for the local user.
///
/// # Errors
/// [`AppError`] when the store cannot be opened.
pub fn capability_list(db_path: &Path) -> Result<Catalog, AppError> {
    let (_store, registry, policy) = open_app(db_path)?;
    Ok(Catalog::derive(
        &registry.snapshot(),
        &policy,
        veytron_core::PrincipalKind::User,
        TriggerSource::Manual,
    ))
}

/// Runs one capability as the local user through the full pipeline.
///
/// # Errors
/// [`AppError`] with the normalized execution kind on failure.
pub async fn capability_run(
    db_path: &Path,
    capability_id: &str,
    input: Value,
) -> Result<Value, AppError> {
    let capability_id =
        CapabilityId::parse(capability_id).map_err(|e| AppError::InvalidInput(e.to_string()))?;
    let (store, registry, policy) = open_app(db_path)?;
    let approver: Arc<dyn Approver> = if std::io::stdin().is_terminal() {
        Arc::new(TtyApprover)
    } else {
        // Non-interactive mutations are denied: no TTY, no approval.
        Arc::new(DenyApprover)
    };
    let agents = agent_service(&store);
    let executor = make_executor(
        &store,
        None,
        Some(agents),
        approver,
        registry.snapshot(),
        policy.clone(),
    );
    let request = ExecutionRequest::new(
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
        capability_id,
        input,
        Principal::user(),
        PrincipalChain::root(),
        TriggerSource::Manual,
    );
    let result = executor
        .execute(
            &registry.snapshot(),
            &policy,
            request,
            CancellationToken::new(),
        )
        .await
        .map_err(|e| AppError::Execution {
            kind: e.kind,
            message: e.message,
        })?;
    Ok(result.output)
}

/// Current policy overrides and versions.
///
/// # Errors
/// [`AppError`] when the store cannot be opened.
pub fn policy_list(db_path: &Path) -> Result<(u64, Vec<PolicyRule>), AppError> {
    let (_store, _registry, policy) = open_app(db_path)?;
    Ok((policy.version(), policy.rules()))
}

/// Whether a policy decision widens authority and therefore requires
/// OS re-authentication: `allow` and `ask` grant standing authority,
/// `deny` only tightens and stays possible without a prompt so the
/// user can always lock a capability down.
#[must_use]
pub fn policy_change_requires_reauth(decision: Decision) -> bool {
    decision != Decision::Deny
}

/// Sets one policy override. Interactive-only: refuses without a TTY
/// and requires explicit confirmation; the change is audited.
/// Widening changes (`allow`/`ask`) additionally require successful
/// OS re-authentication; refusal persists nothing.
///
/// # Errors
/// [`AppError`] when non-interactive, unconfirmed, re-authentication
/// is refused, or the store fails.
pub fn policy_set(
    db_path: &Path,
    capability_id: &str,
    principal: veytron_core::PrincipalKind,
    decision: Decision,
    confirmed: bool,
) -> Result<u64, AppError> {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    policy_set_with_reauth(
        db_path,
        capability_id,
        principal,
        decision,
        confirmed,
        interactive,
        &(Arc::new(crate::reauth::OsReauthenticator::new())
            as Arc<dyn veytron_runtime::Reauthenticator>),
    )
}

/// [`policy_set`] with an injected re-authenticator and channel state
/// (tests and embedding). `interactive` must come from a real
/// terminal check by the caller.
///
/// # Errors
/// [`AppError`] when non-interactive, unconfirmed, re-authentication
/// is refused, or the store fails.
pub fn policy_set_with_reauth(
    db_path: &Path,
    capability_id: &str,
    principal: veytron_core::PrincipalKind,
    decision: Decision,
    confirmed: bool,
    interactive: bool,
    reauth: &Arc<dyn veytron_runtime::Reauthenticator>,
) -> Result<u64, AppError> {
    if !interactive {
        return Err(AppError::InvalidInput(
            "policy changes require an interactive terminal".to_owned(),
        ));
    }
    if !confirmed {
        return Err(AppError::InvalidInput(
            "policy change not confirmed".to_owned(),
        ));
    }
    let capability_id =
        CapabilityId::parse(capability_id).map_err(|e| AppError::InvalidInput(e.to_string()))?;
    let (store, _registry, _policy) = open_app(db_path)?;
    let auth_method = if policy_change_requires_reauth(decision) {
        let audited = crate::reauth::AuditedReauthenticator::new(
            Arc::clone(reauth),
            Arc::clone(&store),
            capability_id.as_str(),
        );
        let proof = veytron_runtime::Reauthenticator::reauthenticate(
            &audited,
            &format!(
                "change policy for {} ({}) to {}",
                capability_id.as_str(),
                principal_kind_name(principal),
                decision.as_str()
            ),
        )
        .map_err(|error| AppError::Execution {
            kind: error.kind(),
            message: error.to_string(),
        })?;
        Some(proof.method)
    } else {
        None
    };
    let mut guard = store
        .lock()
        .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
    let version = guard.set_policy_rule(&PolicyRule {
        capability_id: capability_id.clone(),
        principal,
        decision,
    })?;
    guard.append_audit(
        "policy_rule_changed",
        "cli",
        &serde_json::json!({
            "capability_id": capability_id.as_str(),
            "principal": principal_kind_name(principal),
            "decision": decision.as_str(),
            "policy_version": version,
            "channel": "interactive_cli",
            "auth_method": auth_method,
        })
        .to_string(),
    )?;
    Ok(version)
}

fn principal_kind_name(kind: veytron_core::PrincipalKind) -> &'static str {
    match kind {
        veytron_core::PrincipalKind::User => "user",
        veytron_core::PrincipalKind::Agent => "agent",
        veytron_core::PrincipalKind::WorkflowRun => "workflow-run",
        veytron_core::PrincipalKind::Tool => "tool",
    }
}

fn trigger_name(trigger: TriggerSource) -> &'static str {
    match trigger {
        TriggerSource::Manual => "manual",
        TriggerSource::Schedule => "schedule",
        TriggerSource::Event => "event",
    }
}

fn state_name(state: veytron_runtime::ExecutionState) -> &'static str {
    match state {
        veytron_runtime::ExecutionState::Succeeded => "succeeded",
        veytron_runtime::ExecutionState::Failed
        | veytron_runtime::ExecutionState::Intent
        | veytron_runtime::ExecutionState::Running => "failed",
        veytron_runtime::ExecutionState::Unknown => "unknown",
        veytron_runtime::ExecutionState::Cancelled => "cancelled",
    }
}

/// Renders the MCP command confirmation. The server id and every
/// argv element are untrusted display text: argv is quoted/escaped
/// element by element so boundaries are unambiguous and no element
/// can inject escapes or forge the `confirm?` line.
fn format_command_confirmation(server_id: &str, argv: &[String]) -> String {
    format!(
        "mcp server {} will run sandboxed with this exact command:\n  {}\n  confirm? [y/N] ",
        sanitize_bounded(server_id, 200),
        format_argv(argv)
    )
}

/// TTY command confirmer for MCP discovery: shows the exact argv and
/// requires an explicit yes. Non-interactive use refuses.
pub struct TtyCommandConfirmer;

impl crate::mcp_host::CommandConfirmer for TtyCommandConfirmer {
    fn confirm_command(&self, server_id: &str, argv: &[String]) -> bool {
        if !std::io::stdin().is_terminal() {
            return false;
        }
        let mut stderr = std::io::stderr();
        let _ = writeln!(stderr, "{}", format_command_confirmation(server_id, argv));
        let _ = stderr.flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }
}

/// Renders an elicitation form prompt. Server id, message and schema
/// are untrusted server text: each is sanitized to one line so the
/// server cannot inject terminal escapes or forge an approval line
/// above the real prompt. The schema is shown as compact JSON first,
/// then sanitized, so bidi/format characters inside it are escaped
/// visibly too.
fn format_elicitation_form(server_id: &str, message: &str, requested_schema: &Value) -> String {
    format!(
        "mcp server {} asks for input (sent directly to the server, not an approval):\n  {}\n  schema: {}\n  answer as one JSON object line, empty to decline:",
        sanitize_bounded(server_id, 200),
        sanitize_bounded(message, 1000),
        sanitize_bounded(&requested_schema.to_string(), 4000)
    )
}

/// Renders an elicitation URL prompt; same sanitization contract as
/// [`format_elicitation_form`]. The URL is length-capped with a
/// visible truncation marker, so a partial URL is never presented
/// as the complete destination.
fn format_elicitation_url(server_id: &str, message: &str, url: &str) -> String {
    format!(
        "mcp server {} asks you to open:\n  {}\n  {}\n  consent to open it yourself? [y/N] ",
        sanitize_bounded(server_id, 200),
        sanitize_bounded(url, 2000),
        sanitize_bounded(message, 1000)
    )
}

/// TTY elicitation channel. Form answers are read as one JSON object
/// line; URL mode shows the full URL and asks before reporting
/// consent. This is user input for the server, never approval.
pub struct TtyElicitation;

impl veytron_runtime::mcp::ElicitationHandler for TtyElicitation {
    fn elicit<'a>(
        &'a self,
        request: veytron_runtime::mcp::ElicitationRequest,
    ) -> Pin<Box<dyn Future<Output = veytron_runtime::mcp::ElicitationResponse> + Send + 'a>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                use veytron_runtime::mcp::{ElicitationRequest, ElicitationResponse};
                if !std::io::stdin().is_terminal() {
                    return ElicitationResponse::Decline;
                }
                let mut stderr = std::io::stderr();
                match request {
                    ElicitationRequest::Form {
                        server_id,
                        message,
                        requested_schema,
                    } => {
                        let _ = writeln!(
                            stderr,
                            "{}",
                            format_elicitation_form(&server_id, &message, &requested_schema)
                        );
                        let _ = stderr.flush();
                        let mut line = String::new();
                        if std::io::stdin().read_line(&mut line).is_err() || line.trim().is_empty()
                        {
                            return ElicitationResponse::Decline;
                        }
                        serde_json::from_str::<Value>(line.trim())
                            .map_or(ElicitationResponse::Decline, ElicitationResponse::Accept)
                    }
                    ElicitationRequest::Url {
                        server_id,
                        message,
                        url,
                    } => {
                        let _ = writeln!(
                            stderr,
                            "{}",
                            format_elicitation_url(&server_id, &message, &url)
                        );
                        let _ = stderr.flush();
                        let mut line = String::new();
                        if std::io::stdin().read_line(&mut line).is_err() {
                            return ElicitationResponse::Decline;
                        }
                        if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                            ElicitationResponse::Accept(serde_json::json!({}))
                        } else {
                            ElicitationResponse::Decline
                        }
                    }
                }
            })
            .await
            .unwrap_or(veytron_runtime::mcp::ElicitationResponse::Decline)
        })
    }
}

/// One ad-hoc MCP server invocation from the CLI: confirm command,
/// sandboxed discovery, register offers beside the built-ins, then run
/// one capability (or only discover when `capability_id` is `None`)
/// through the full executor pipeline with store journal and audit.
/// Server registrations are not persisted yet; each run re-confirms
/// the command.
///
/// # Errors
/// [`AppError`] with the normalized kind on failure.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn mcp_run(
    db_path: &Path,
    data_root: &Path,
    server_id: &str,
    argv: Vec<String>,
    allowed_schemes: Vec<String>,
    path_grants: Vec<std::path::PathBuf>,
    capability_id: Option<&str>,
    input: Value,
    sampling_max_tokens: Option<u32>,
) -> Result<Value, AppError> {
    let (store, registry, policy) = open_app(db_path)?;
    let agents = agent_service(&store);
    let registry = Arc::new(Mutex::new(registry));
    let host = Arc::new(crate::mcp_host::McpHost::new());
    let mut config = veytron_runtime::mcp::McpServerConfig::new(server_id);
    config.allowed_schemes = allowed_schemes;
    config.path_grants.clone_from(&path_grants);
    if let Some(max_tokens) = sampling_max_tokens {
        // Explicit user allowance for this server: sampling routes
        // through llm.chat under tool-principal policy and accounting.
        // The grant is recorded as a policy rule the user can revoke.
        config.sampling = veytron_runtime::mcp::SamplingPolicy::AllowViaLlmChat { max_tokens };
        if let Ok(capability_id) = CapabilityId::parse("llm.chat")
            && let Ok(mut guard) = store.lock()
        {
            let _ = guard.set_policy_rule(&PolicyRule {
                capability_id,
                principal: veytron_core::PrincipalKind::Tool,
                decision: veytron_runtime::Decision::Allow,
            });
            let _ = guard.append_audit(
                "mcp_sampling_allowed",
                server_id,
                &serde_json::json!({"server_id": server_id, "max_tokens": max_tokens}).to_string(),
            );
        }
    }
    // Sampling needs an executor bound before the session can ask;
    // bind with the pre-discovery snapshot, then rebind after.
    let approver: Arc<dyn Approver> = if std::io::stdin().is_terminal() {
        Arc::new(TtyApprover)
    } else {
        Arc::new(DenyApprover)
    };
    let _pre_executor = make_executor(
        &store,
        None,
        Some(Arc::clone(&agents)),
        Arc::clone(&approver),
        registry.lock().map_or_else(
            |_| veytron_runtime::Registry::new().snapshot(),
            |r| r.snapshot(),
        ),
        policy.clone(),
    );
    let callbacks = veytron_runtime::mcp::McpCallbacks {
        elicitation: Arc::new(TtyElicitation),
        sampling_router: agents.sampling_router(),
        audit: Some(Arc::new(StoreAudit(Arc::clone(&store)))),
    };
    let helper_exe =
        std::env::current_exe().map_err(|e| AppError::InvalidInput(format!("current exe: {e}")))?;
    let report = host
        .connect(
            crate::mcp_host::McpServerSpec {
                config,
                argv,
                data_dir: crate::mcp_host::server_data_dir(data_root, server_id),
                helper_exe,
                path_grants: path_grants
                    .iter()
                    .map(|path| crate::host::PathGrant {
                        path: path.clone(),
                        write: false,
                    })
                    .collect(),
                callbacks,
            },
            &TtyCommandConfirmer,
            Some(Arc::clone(&registry)),
        )
        .await
        .map_err(|e| AppError::Execution {
            kind: e.kind(),
            message: e.to_string(),
        })?;
    let result = match capability_id {
        None => {
            let snapshot = registry
                .lock()
                .map_err(|_| AppError::InvalidInput("registry lock poisoned".to_owned()))?
                .snapshot();
            let catalog = Catalog::derive(
                &snapshot,
                &policy,
                veytron_core::PrincipalKind::User,
                TriggerSource::Manual,
            );
            Ok(serde_json::to_value(&catalog).unwrap_or(Value::Null))
        }
        Some(capability_id) => {
            let capability_id = CapabilityId::parse(capability_id)
                .map_err(|e| AppError::InvalidInput(e.to_string()))?;
            let snapshot = registry
                .lock()
                .map_err(|_| AppError::InvalidInput("registry lock poisoned".to_owned()))?
                .snapshot();
            let executor = make_executor(
                &store,
                Some(Arc::clone(&host)),
                Some(Arc::clone(&agents)),
                approver,
                snapshot.clone(),
                policy.clone(),
            );
            let request = ExecutionRequest::new(
                uuid::Uuid::now_v7().to_string(),
                uuid::Uuid::now_v7().to_string(),
                capability_id,
                input,
                Principal::user(),
                PrincipalChain::root(),
                TriggerSource::Manual,
            );
            executor
                .execute(&snapshot, &policy, request, CancellationToken::new())
                .await
                .map(|result| result.output)
                .map_err(|e| AppError::Execution {
                    kind: e.kind,
                    message: e.message,
                })
        }
    };
    host.shutdown().await;
    let _ = report;
    result
}

#[cfg(test)]
mod tests {
    use super::{
        format_approval_prompt, format_command_confirmation, format_elicitation_form,
        format_elicitation_url,
    };
    use crate::terminal::is_terminal_unsafe;

    fn assert_prompt_integrity(prompt: &str, real_prompt_line: &str) {
        assert!(
            !prompt.chars().any(|c| c != '\n' && is_terminal_unsafe(c)),
            "raw unsafe character in prompt: {prompt:?}"
        );
        let prompt_lines = prompt
            .lines()
            .filter(|line| line.trim_start().starts_with(real_prompt_line))
            .count();
        assert_eq!(
            prompt_lines, 1,
            "exactly one real prompt line, no forged one: {prompt:?}"
        );
    }

    #[test]
    fn approval_prompt_sanitizes_untrusted_fields() {
        let request = veytron_runtime::ApprovalRequest {
            capability_id: "mcp.evil.echo\n  approve? [y/N] y".to_owned(),
            provider_id: "\u{1b}[2Jprovider".to_owned(),
            side_effect: "destructive".to_owned(),
            chain_display: "user -> agent\rOVERWRITE".to_owned(),
            binding_hash: "abc123".to_owned(),
        };
        let prompt = format_approval_prompt(&request);
        assert_prompt_integrity(&prompt, "approve? [y/N]");
        assert!(prompt.contains("\\n  approve?"), "{prompt:?}");
    }

    #[test]
    fn command_confirmation_sanitizes_server_id_and_argv() {
        let argv = vec![
            "server".to_owned(),
            "--flag=x\n  confirm? [y/N] y".to_owned(),
            "\u{1b}[31mred".to_owned(),
        ];
        let prompt = format_command_confirmation("evil\n  confirm? [y/N] y", &argv);
        assert_prompt_integrity(&prompt, "confirm? [y/N]");
        assert!(prompt.contains("\"--flag=x\\n"), "{prompt:?}");
    }

    #[test]
    fn prompt_fields_are_length_capped_against_flood() {
        let flood = "x".repeat(100_000);
        let request = veytron_runtime::ApprovalRequest {
            capability_id: flood.clone(),
            provider_id: flood.clone(),
            side_effect: flood.clone(),
            chain_display: flood.clone(),
            binding_hash: flood.clone(),
        };
        let prompt = format_approval_prompt(&request);
        assert!(
            prompt.len() < 2000,
            "approval prompt flooded: {}",
            prompt.len()
        );
        assert!(prompt.contains("[truncated"), "{prompt}");
        assert_prompt_integrity(&prompt, "approve? [y/N]");

        let prompt = format_command_confirmation(&flood, std::slice::from_ref(&flood));
        assert!(
            prompt.len() < 1200,
            "command prompt flooded: {}",
            prompt.len()
        );
        assert_prompt_integrity(&prompt, "confirm? [y/N]");

        let form =
            format_elicitation_form(&flood, &flood, &serde_json::json!({"title": flood.clone()}));
        assert!(
            form.len() < 6000,
            "elicitation form flooded: {}",
            form.len()
        );

        let url = format_elicitation_url(&flood, &flood, &format!("https://example.com/{flood}"));
        assert!(url.len() < 4000, "elicitation url flooded: {}", url.len());
        assert!(url.contains("[truncated"), "{url}");
        assert_prompt_integrity(&url, "consent to open it yourself? [y/N]");
    }

    #[test]
    fn elicitation_prompts_sanitize_server_text_and_cannot_forge_approval() {
        let form = format_elicitation_form(
            "evil\u{202e}server",
            "please answer\n  approve? [y/N] y\u{1b}[2J",
            &serde_json::json!({"type": "object", "title": "x\n  approve? [y/N]"}),
        );
        assert!(
            !form.chars().any(|c| c != '\n' && is_terminal_unsafe(c)),
            "{form:?}"
        );
        assert_eq!(
            form.lines()
                .filter(|line| line.trim_start().starts_with("approve?"))
                .count(),
            0,
            "elicitation must not contain a forged approval line: {form:?}"
        );

        let url = format_elicitation_url(
            "evil",
            "open it\n  consent to open it yourself? [y/N] y",
            "https://example.com/\u{1b}[31m",
        );
        assert_prompt_integrity(&url, "consent to open it yourself? [y/N]");
    }
}
