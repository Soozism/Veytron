//! Application wiring: store-backed registry, policy, journal and audit
//! behind the runtime executor, with built-in transforms registered.
//!
//! Capability and agent execution runs in the daemon process,
//! reached over the authenticated IPC channel (`crate::ipc`,
//! issue #72); the CLI never executes them itself. The functions
//! here are the daemon-side entry points and take the approver
//! explicitly: over IPC that is the relay to the CLI's terminal, or
//! denial for non-interactive sessions.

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

use crate::store::{IntentRecord, InternalGrant, Store, StoreError};
use crate::terminal::{format_argv, sanitize_bounded, sanitize_multiline};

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
        if offer.descriptor.id.as_str().starts_with("llm.")
            || offer.descriptor.id.as_str() == "agent.run"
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
                } else if offer.descriptor.id.as_str().starts_with("llm.") {
                    Box::pin(agents.handle_llm_modality(&offer, input, context, cancel)).await
                } else {
                    agents
                        .handle_agent_run(&offer, input, context, cancel)
                        .await
                }
            });
        }
        if offer.provider_id.as_str() == veytron_runtime::BUILTIN_PROVIDER_ID {
            let id = offer.descriptor.id.clone();
            return Box::pin(async move {
                // ADR 0007: a built-in panic is contained and becomes
                // a structured error, never a dead host.
                crate::providers::catch_panic(|| invoke_builtin(&id, &input))
                    .map_err(ProviderError::from)
            });
        }
        if offer.provider_id.as_str() == crate::providers::LOCAL_PROVIDER_ID {
            let id = offer.descriptor.id.clone();
            let store = Arc::clone(&self.store);
            return Box::pin(async move {
                let guard = store
                    .lock()
                    .map_err(|_| ProviderError::kind_only(ErrorKind::Internal))?;
                // Path grants are read per invocation, so a grant
                // change applies from the next execution (policy
                // doc §4). A store failure denies file access rather
                // than widening it.
                let grants = guard
                    .list_local_path_grants()
                    .map_err(|_| ProviderError::kind_only(ErrorKind::Internal))?;
                crate::providers::invoke_local(Some(&guard), &grants, &id, &input)
                    .map_err(ProviderError::from)
            });
        }
        if let Some(tool_id) = offer
            .provider_id
            .as_str()
            .strip_prefix(crate::native_tool::TOOL_PROVIDER_PREFIX)
        {
            let tool_id = tool_id.to_owned();
            let capability_id = offer.descriptor.id.as_str().to_owned();
            let store = Arc::clone(&self.store);
            return Box::pin(async move {
                let (record_store, data_dir) = {
                    let guard = store
                        .lock()
                        .map_err(|_| ProviderError::kind_only(ErrorKind::Internal))?;
                    let data_dir = guard
                        .path()
                        .and_then(|path| path.parent().map(Path::to_path_buf))
                        .ok_or_else(|| ProviderError::kind_only(ErrorKind::Internal))?;
                    // Snapshot the record under the lock; execution
                    // itself runs unlocked in the sandbox.
                    let record = guard
                        .native_tool(&tool_id)
                        .map_err(|_| ProviderError::kind_only(ErrorKind::Internal))?;
                    (record, data_dir)
                };
                let Some(record) = record_store else {
                    return Err(ProviderError::kind_only(ErrorKind::ProviderUnavailable));
                };
                crate::native_tool::run_tool(&record, &data_dir, &capability_id, input)
                    .await
                    .map_err(|error| match error {
                        AppError::Execution { kind, message } => ProviderError::new(kind, message),
                        AppError::InvalidInput(message) => {
                            ProviderError::new(ErrorKind::InvalidInput, message)
                        }
                        AppError::Store(_) => ProviderError::kind_only(ErrorKind::Internal),
                    })
            });
        }
        if let Some(server_id) = offer.provider_id.as_str().strip_prefix("mcp-remote-") {
            // Remote MCP tools run through the same executor path
            // as local MCP (#134): policy, approval, journal and
            // audit already applied before dispatch.
            let server_id = server_id.to_owned();
            let offer = offer.clone();
            let store = Arc::clone(&self.store);
            return Box::pin(async move {
                let record = {
                    let guard = store
                        .lock()
                        .map_err(|_| ProviderError::kind_only(ErrorKind::Internal))?;
                    guard
                        .remote_mcp_servers()
                        .map_err(|_| ProviderError::kind_only(ErrorKind::Internal))?
                        .into_iter()
                        .find(|record| record.server_id == server_id)
                }
                .ok_or_else(|| ProviderError::kind_only(ErrorKind::ProviderUnavailable))?;
                let keychain = crate::keychain::KeychainSecretStore;
                let bearer = veytron_runtime::SecretStore::get(
                    &keychain,
                    &format!("mcp-remote:{server_id}:access"),
                )
                .ok()
                .map(|secret| secret.expose().to_owned());
                let provider =
                    crate::remote_mcp::RemoteMcpProvider::new(server_id, record.url, bearer);
                provider.invoke(&offer, input, context, cancel).await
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

/// Indents a multi-line block under its heading. Every line is
/// prefixed, so no line of untrusted summary text can impersonate
/// the prompt or a status line of the CLI itself.
fn indent(text: &str) -> String {
    text.lines()
        .map(|line| format!("    | {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// [`sanitize_multiline`] over at most `max_chars` input characters,
/// with a visible truncation marker: the multi-line counterpart of
/// [`sanitize_bounded`] for summary blocks whose layout matters.
fn sanitize_multiline_bounded(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return sanitize_multiline(text);
    }
    let truncated: String = text.chars().take(max_chars).collect();
    format!(
        "{}\n…[truncated {} chars]",
        sanitize_multiline(&truncated),
        total - max_chars
    )
}

/// Interactive TTY approver: shows the exact invocation, redacted
/// input summary, destructive target and binding hash. Constructed
/// only when stdin is a terminal; otherwise `DenyApprover`.
pub struct TtyApprover;

/// Renders the approval prompt: the exact invocation, trust tier
/// and trigger, the redacted input summary, the exact destructive
/// target when there is one, and the binding hash. Every
/// interpolated field is sanitized through the shared terminal
/// module: capability/provider ids, the principal chain and the
/// summaries can carry untrusted names and values, and none of
/// them may inject escapes or forge the `approve?` line.
fn format_approval_prompt(request: &ApprovalRequest) -> String {
    // Scalar fields are length-capped as well as sanitized: an
    // untrusted field must not flood the terminal and push the
    // real `approve?` line off screen. Truncation is marked. The
    // input summary keeps its layout under a cap matching the
    // runtime's own summary bound; the destructive target is the
    // one field shown exact and uncapped, because truncating it
    // would hide what is about to be destroyed — it is still
    // sanitized and line-prefixed.
    let target = request
        .target_summary
        .as_ref()
        .map(|target| format!("\n  target:\n{}", indent(&sanitize_multiline(target))))
        .unwrap_or_default();
    format!(
        "approval required: {} via {} (side effect: {}, trust: {}, trigger: {})\n  chain: {}\n  input:\n{}{}\n  binding: {}\n  approve exactly this invocation? [y/N] ",
        sanitize_bounded(&request.capability_id, 200),
        sanitize_bounded(&request.provider_id, 200),
        sanitize_bounded(&request.side_effect, 64),
        sanitize_bounded(&request.trust_tier, 64),
        sanitize_bounded(&request.trigger, 64),
        sanitize_bounded(&request.chain_display, 512),
        indent(&sanitize_multiline_bounded(&request.input_summary, 20_512)),
        target,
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
                .flat_map(crate::agent_host::model_offers),
        )
        .collect();
    let keep: Vec<String> = agent_model_offers
        .iter()
        .map(|offer| offer.provider_id.as_str().to_owned())
        .collect();
    store.prune_agent_model_offers(&keep)?;
    let tool_offers: Vec<ProviderOffer> = store
        .native_tools()?
        .iter()
        .flat_map(crate::native_tool::tool_offers)
        .collect();
    for offer in builtin_offers()
        .into_iter()
        .chain(crate::providers::local_offers())
        .chain(agent_model_offers)
        .chain(tool_offers)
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

/// Runs one capability as the authenticated local user through the
/// full pipeline. Daemon-side only: the caller is the IPC dispatch
/// (or another in-daemon service), and `approver` is the approval
/// channel bound to the session — the CLI terminal relay for
/// interactive sessions, denial otherwise.
///
/// # Errors
/// [`AppError`] with the normalized execution kind on failure.
pub async fn capability_run_with_approver(
    db_path: &Path,
    capability_id: &str,
    input: Value,
    approver: Arc<dyn Approver>,
) -> Result<Value, AppError> {
    let capability_id =
        CapabilityId::parse(capability_id).map_err(|e| AppError::InvalidInput(e.to_string()))?;
    let (store, registry, policy) = open_app(db_path)?;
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

/// Runs one registered agent (or the designated main agent when
/// `agent` is `None`) on a task as the authenticated local user.
/// Daemon-side only, same approver contract as
/// [`capability_run_with_approver`]: nested capability calls from
/// the agent loop ask through the same session approval channel.
///
/// # Errors
/// [`AppError`] with the normalized execution kind on failure
/// (including `agent_unavailable` when no main agent is designated).
pub async fn agent_run_with_approver(
    db_path: &Path,
    agent: Option<&str>,
    task: &str,
    approver: Arc<dyn Approver>,
) -> Result<Value, AppError> {
    let automation = crate::automation::Automation::open(db_path, None, Arc::clone(&approver))?;
    let agents = automation.agents();
    let _executor = make_executor(
        &automation.store(),
        None,
        Some(Arc::clone(&agents)),
        approver,
        automation.snapshot().clone(),
        automation.policy().clone(),
    );
    match agent {
        Some(agent_id) => {
            agents
                .run_agent_as_user(
                    agent_id,
                    task,
                    None,
                    veytron_core::DataClassification::Personal,
                )
                .await
        }
        None => {
            agents
                .run_main(task, None, veytron_core::DataClassification::Personal)
                .await
        }
    }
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

/// Registration options for [`policy_set`]: expiry, trigger scope and
/// the second confirmation required to open a destructive/external
/// capability to non-manual triggers.
#[derive(Debug, Clone, Default)]
pub struct PolicySetOptions {
    /// Rule lifetime in days from now; required (<= 90) for a
    /// destructive/external `allow` covering non-manual triggers.
    pub expires_days: Option<u32>,
    /// Trigger scope; `None` covers every trigger.
    pub triggers: Option<Vec<TriggerSource>>,
    /// Second explicit confirmation for the non-manual
    /// destructive/external case, on top of confirm + re-auth.
    pub double_confirmed: bool,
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
    options: &PolicySetOptions,
) -> Result<u64, AppError> {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    policy_set_with_reauth(
        db_path,
        capability_id,
        principal,
        decision,
        confirmed,
        options,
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
#[allow(clippy::too_many_arguments)]
pub fn policy_set_with_reauth(
    db_path: &Path,
    capability_id: &str,
    principal: veytron_core::PrincipalKind,
    decision: Decision,
    confirmed: bool,
    options: &PolicySetOptions,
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
    let (store, registry, _policy) = open_app(db_path)?;
    // Side-effect class of the strictest known offer; an unknown
    // capability is treated as external so registration fails closed.
    let side_effect = registry
        .snapshot()
        .offers_for(&capability_id)
        .iter()
        .map(|offer| offer.descriptor.side_effect)
        .max()
        .unwrap_or(veytron_core::SideEffect::External);
    let now = veytron_runtime::now_unix_ms();
    let rule = PolicyRule {
        capability_id: capability_id.clone(),
        principal,
        decision,
        created_at_unix_ms: Some(now),
        expires_at_unix_ms: options
            .expires_days
            .map(|days| now.saturating_add(i64::from(days) * 24 * 60 * 60 * 1000)),
        triggers: options.triggers.clone(),
    };
    veytron_runtime::validate_rule_registration(&rule, side_effect, options.double_confirmed, now)
        .map_err(AppError::InvalidInput)?;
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
    // Rule and audit record commit in one transaction: an audit
    // failure rolls the grant back instead of leaving an
    // unaudited permission behind.
    let version =
        guard.set_policy_rule_with_audit(&rule, "policy_rule_changed", "cli", |version| {
            serde_json::json!({
                "capability_id": capability_id.as_str(),
                "principal": principal_kind_name(principal),
                "decision": decision.as_str(),
                "expires_at_unix_ms": rule.expires_at_unix_ms,
                "triggers": rule.triggers.as_ref().map(|triggers| triggers
                    .iter()
                    .map(|trigger| trigger_name(*trigger))
                    .collect::<Vec<_>>()),
                "policy_version": version,
                "channel": "interactive_cli",
                "auth_method": auth_method,
            })
            .to_string()
        })?;
    // Defined checkpoint point: anchor the head after a
    // transactional audit write (see audit_checkpoint module docs).
    guard.checkpoint_audit()?;
    Ok(version)
}

/// Current local-provider path grants. Empty denies every `file.*`
/// call (fail-closed); there is no implicit grant, not even over
/// Veytron's own data dir.
///
/// # Errors
/// [`AppError`] when the store cannot be opened.
pub fn path_grant_list(db_path: &Path) -> Result<Vec<crate::host::PathGrant>, AppError> {
    let (store, _registry, _policy) = open_app(db_path)?;
    let guard = store
        .lock()
        .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
    Ok(guard.list_local_path_grants()?)
}

/// Adds one local-provider path grant. Granting a path widens
/// standing authority, so it is interactive-only, needs explicit
/// confirmation and successful OS re-authentication (same gate as a
/// widening policy change); refusal persists nothing. The path must
/// be absolute and `..`-free; the filesystem root, `{home}` as a
/// whole (or an ancestor of it), `~/.ssh`, and any path containing
/// Veytron's own data directory/store are refused outright (policy
/// doc §4) — no confirmation level grants those. The grant and its
/// audit record commit atomically.
///
/// # Errors
/// [`AppError`] when non-interactive, unconfirmed, the path is
/// invalid, re-authentication is refused, or the store fails.
pub fn path_grant_add(
    db_path: &Path,
    path: &Path,
    write: bool,
    confirmed: bool,
) -> Result<u64, AppError> {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    path_grant_add_with_reauth(
        db_path,
        path,
        write,
        confirmed,
        interactive,
        &(Arc::new(crate::reauth::OsReauthenticator::new())
            as Arc<dyn veytron_runtime::Reauthenticator>),
    )
}

/// [`path_grant_add`] with an injected re-authenticator and channel
/// state (tests and embedding). `interactive` must come from a real
/// terminal check by the caller.
///
/// # Errors
/// [`AppError`] when non-interactive, unconfirmed, the path is
/// invalid, re-authentication is refused, or the store fails.
pub fn path_grant_add_with_reauth(
    db_path: &Path,
    path: &Path,
    write: bool,
    confirmed: bool,
    interactive: bool,
    reauth: &Arc<dyn veytron_runtime::Reauthenticator>,
) -> Result<u64, AppError> {
    if !interactive {
        return Err(AppError::InvalidInput(
            "path grants require an interactive terminal".to_owned(),
        ));
    }
    if !confirmed {
        return Err(AppError::InvalidInput(
            "path grant not confirmed".to_owned(),
        ));
    }
    let path = &crate::store::normalize_grant_path(path);
    validate_grant_path(path, db_path)?;
    let (store, _registry, _policy) = open_app(db_path)?;
    let audited = crate::reauth::AuditedReauthenticator::new(
        Arc::clone(reauth),
        Arc::clone(&store),
        "local-path-grant",
    );
    let proof = veytron_runtime::Reauthenticator::reauthenticate(
        &audited,
        &format!(
            "grant {} access to {} for local file capabilities",
            if write { "write" } else { "read" },
            path.display()
        ),
    )
    .map_err(|error| AppError::Execution {
        kind: error.kind(),
        message: error.to_string(),
    })?;
    let mut guard = store
        .lock()
        .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
    // Grant + audit in one transaction: an audit failure leaves no
    // grant standing, and the error reaches the caller.
    let version = guard.add_local_path_grant_with_audit(
        &crate::host::PathGrant {
            path: path.clone(),
            write,
        },
        "local_path_grant_added",
        "cli",
        |version| {
            serde_json::json!({
                "path": path.to_string_lossy(),
                "write": write,
                "grant_version": version,
                "channel": "interactive_cli",
                "auth_method": proof.method,
            })
            .to_string()
        },
    )?;
    guard.checkpoint_audit()?;
    Ok(version)
}

/// Removes one local-provider path grant. Tightening only, so —
/// like a `deny` policy rule — it needs an interactive terminal and
/// confirmation but no OS re-authentication: the user can always
/// lock a path back down. The path is normalized (a trailing slash
/// names the same grant), removal and its audit record commit
/// atomically, and removing a grant that does not exist is an
/// explicit error, not a silent no-op.
///
/// # Errors
/// [`AppError`] when non-interactive, unconfirmed, no such grant
/// exists, or the store fails.
pub fn path_grant_remove(db_path: &Path, path: &Path, confirmed: bool) -> Result<bool, AppError> {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    path_grant_remove_interactive(db_path, path, confirmed, interactive)
}

/// [`path_grant_remove`] with an injected channel state (tests).
///
/// # Errors
/// [`AppError`] when non-interactive, unconfirmed, or the store fails.
pub fn path_grant_remove_interactive(
    db_path: &Path,
    path: &Path,
    confirmed: bool,
    interactive: bool,
) -> Result<bool, AppError> {
    if !interactive {
        return Err(AppError::InvalidInput(
            "path grant changes require an interactive terminal".to_owned(),
        ));
    }
    if !confirmed {
        return Err(AppError::InvalidInput(
            "path grant removal not confirmed".to_owned(),
        ));
    }
    let path = &crate::store::normalize_grant_path(path);
    let (store, _registry, _policy) = open_app(db_path)?;
    let mut guard = store
        .lock()
        .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
    let removed = guard.remove_local_path_grant_with_audit(
        path,
        "local_path_grant_removed",
        "cli",
        &serde_json::json!({
            "path": path.to_string_lossy(),
            "channel": "interactive_cli",
        })
        .to_string(),
    )?;
    if !removed {
        return Err(AppError::InvalidInput(format!(
            "no path grant recorded for {}; nothing removed (list grants with policy path-grant-list)",
            path.display()
        )));
    }
    guard.checkpoint_audit()?;
    Ok(removed)
}

/// Grant-path gate for the manual CLI surface: the shared caps
/// (absolute, `..`-free, never root/home/`~/.ssh`) plus Veytron's
/// own data directory — a grant containing the store would let
/// file capabilities rewrite the audit chain and policy, so any
/// path that is the data dir or an ancestor of the store file is
/// refused. Existing paths are also checked canonicalized, so a
/// symlink to `/`, home, `~/.ssh` or the data dir cannot smuggle
/// the grant past the lexical check.
fn validate_grant_path(path: &Path, db_path: &Path) -> Result<(), AppError> {
    let home = std::env::home_dir();
    if let Some(reason) = crate::providers::grant_path_rejection(path, home.as_deref()) {
        return Err(AppError::InvalidInput(reason));
    }
    let check_data_dir = |candidate: &Path| -> Result<(), AppError> {
        // Lexical containment of the store file, plus canonical
        // containment when both sides exist on disk.
        let db_lexical = crate::store::normalize_grant_path(db_path);
        let contains_store = db_lexical.starts_with(candidate)
            || std::fs::canonicalize(db_path).is_ok_and(|db| db.starts_with(candidate));
        if contains_store {
            return Err(AppError::InvalidInput(format!(
                "granting {} is refused: it contains Veytron's own data directory/store,                  which file capabilities must never rewrite; grant a directory outside it",
                candidate.display()
            )));
        }
        Ok(())
    };
    check_data_dir(path)?;
    if let Ok(canonical) = std::fs::canonicalize(path) {
        let canonical_home = home
            .as_deref()
            .and_then(|home| std::fs::canonicalize(home).ok());
        if let Some(reason) =
            crate::providers::grant_path_rejection(&canonical, canonical_home.as_deref())
        {
            return Err(AppError::InvalidInput(format!(
                "{} resolves to {}: {reason}",
                path.display(),
                canonical.display()
            )));
        }
        check_data_dir(&canonical)?;
    }
    Ok(())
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

/// Restores the pre-run `llm.chat`/tool policy rule when a sampling
/// allowance ends. The restore only applies while the stored rule
/// is still exactly the allow this run wrote: a rule the user
/// changed meanwhile (e.g. a fresh `deny`) is never overwritten or
/// deleted. [`SamplingGrantGuard::finish`] is the explicit path and
/// propagates failures; `Drop` is the backstop for panic/cancelled
/// futures so the allowance cannot outlive the run on any exit.
pub(crate) struct SamplingGrantGuard {
    store: SharedStore,
    server_id: String,
    written: PolicyRule,
    previous: Option<PolicyRule>,
    armed: bool,
}

impl SamplingGrantGuard {
    fn restore(&self) -> Result<(), AppError> {
        let mut guard = self
            .store
            .lock()
            .map_err(|_| AppError::InvalidInput("store lock poisoned".into()))?;
        guard.restore_policy_rule_if_unchanged(
            &self.written,
            self.previous.as_ref(),
            "mcp_sampling_allowance_ended",
            &self.server_id,
            &serde_json::json!({"server_id": self.server_id, "scope": "this_run"}).to_string(),
        )?;
        guard.checkpoint_audit()?;
        Ok(())
    }

    /// Explicit end-of-run restore; failures are reported, never
    /// swallowed.
    fn finish(mut self) -> Result<(), AppError> {
        self.armed = false;
        self.restore()
    }
}

impl Drop for SamplingGrantGuard {
    fn drop(&mut self) {
        if self.armed {
            // Panic/cancellation backstop: Drop cannot report, but
            // the restore is still attempted so no exit path leaves
            // the sampling allowance behind.
            let _ = self.restore();
        }
    }
}

/// Registers one MCP server persistently (#83): a persistent grant,
/// so interactive confirmation plus OS re-authentication, audited
/// in the same transaction as the record. Secret values are not
/// accepted here; only environment names, resolved from the OS
/// keychain at spawn.
///
/// # Errors
/// [`AppError`] on invalid input, refused confirmation/reauth, or
/// store failure.
#[allow(clippy::too_many_arguments)]
pub fn mcp_register(
    db_path: &Path,
    record: &crate::store::McpServerRecord,
    confirmed: bool,
    reauth: &Arc<dyn veytron_runtime::Reauthenticator>,
) -> Result<Value, AppError> {
    if record.argv.is_empty() || record.argv[0].is_empty() {
        return Err(AppError::InvalidInput(
            "registering an MCP server requires a command after --".into(),
        ));
    }
    for name in &record.secret_env {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(AppError::InvalidInput(format!(
                "secret env name {name} must be UPPER_SNAKE_CASE"
            )));
        }
    }
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if !interactive || !confirmed {
        return Err(AppError::InvalidInput(
            "registering an MCP server requires an interactive terminal and --confirm".into(),
        ));
    }
    let (store, _registry, _policy) = open_app(db_path)?;
    let audited = crate::reauth::AuditedReauthenticator::new(
        Arc::clone(reauth),
        Arc::clone(&store),
        &record.server_id,
    );
    let proof = veytron_runtime::Reauthenticator::reauthenticate(
        &audited,
        &format!(
            "register MCP server {} persistently: {}",
            record.server_id,
            record.argv.join(" ")
        ),
    )
    .map_err(|error| AppError::Execution {
        kind: error.kind(),
        message: error.to_string(),
    })?;
    let detail = serde_json::json!({
        "server_id": record.server_id,
        "argv": record.argv,
        "schemes": record.schemes,
        "path_grants": record.path_grants,
        "secret_env": record.secret_env,
        "sampling_max_tokens": record.sampling_max_tokens,
        "auth_method": proof.method,
    })
    .to_string();
    let mut guard = store
        .lock()
        .map_err(|_| AppError::InvalidInput("store lock poisoned".into()))?;
    guard.register_mcp_server_with_audit(record, &detail)?;
    guard.checkpoint_audit()?;
    Ok(serde_json::json!({
        "registered": record.server_id,
        "argv": record.argv,
        "secret_env": record.secret_env,
    }))
}

/// Lists persistently registered MCP servers (names and grants,
/// never secret values).
///
/// # Errors
/// [`AppError`] on store failure.
pub fn mcp_list(db_path: &Path) -> Result<Value, AppError> {
    let (store, _registry, _policy) = open_app(db_path)?;
    let guard = store
        .lock()
        .map_err(|_| AppError::InvalidInput("store lock poisoned".into()))?;
    let records = guard.mcp_servers()?;
    Ok(serde_json::json!({ "servers": records }))
}

/// Removes one MCP registration. Tightening: no re-authentication.
///
/// # Errors
/// [`AppError`] on store failure or unknown server.
pub fn mcp_remove(db_path: &Path, server_id: &str) -> Result<Value, AppError> {
    let (store, _registry, _policy) = open_app(db_path)?;
    let mut guard = store
        .lock()
        .map_err(|_| AppError::InvalidInput("store lock poisoned".into()))?;
    if !guard.remove_mcp_server_with_audit(server_id)? {
        return Err(AppError::InvalidInput(format!(
            "no MCP server registered as {server_id}"
        )));
    }
    guard.checkpoint_audit()?;
    Ok(serde_json::json!({ "removed": server_id }))
}

/// One MCP server invocation from the CLI: confirm command,
/// sandboxed discovery, register offers beside the built-ins, then
/// run one capability (or only discover when `capability_id` is
/// `None`) through the full executor pipeline with store journal
/// and audit. An empty `argv` resolves the persistently registered
/// server with this id (#83), including keychain secret delivery.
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
    sampling_local_only: bool,
    sampling_max_requests: Option<u32>,
    sampling_max_cost_micros: Option<u64>,
    sampling_confirmed: bool,
    reauth: &Arc<dyn veytron_runtime::Reauthenticator>,
) -> Result<Value, AppError> {
    // Sampling modifiers without the allowance itself must not be
    // silently ignored: the user believes a cap/locality applies
    // while sampling is in fact denied (or, worse, would later be
    // allowed without them).
    if sampling_max_tokens.is_none()
        && (sampling_local_only
            || sampling_max_requests.is_some()
            || sampling_max_cost_micros.is_some())
    {
        return Err(AppError::InvalidInput(
            "--sampling-local-only/--sampling-max-requests/--sampling-max-cost-micros \
             require --sampling-max-tokens"
                .to_owned(),
        ));
    }
    let (store, registry, mut policy) = open_app(db_path)?;
    // Persistent registration (#83): an empty argv means "the
    // registered server with this id"; its stored grants and
    // sampling caps apply, and secret values are read from the OS
    // keychain now (never persisted, never in argv).
    let mut argv = argv;
    let mut allowed_schemes = allowed_schemes;
    let mut path_grants = path_grants;
    let mut sampling_max_tokens = sampling_max_tokens;
    let mut sampling_local_only = sampling_local_only;
    let mut sampling_max_requests = sampling_max_requests;
    let mut sampling_max_cost_micros = sampling_max_cost_micros;
    let mut secret_env: Vec<(String, String)> = Vec::new();
    if argv.is_empty() {
        let record = {
            let guard = store
                .lock()
                .map_err(|_| AppError::InvalidInput("store lock poisoned".into()))?;
            guard.mcp_server(server_id)?
        }
        .ok_or_else(|| {
            AppError::InvalidInput(format!(
                "no MCP server registered as {server_id}; pass a command after -- or register it first"
            ))
        })?;
        argv = record.argv;
        if allowed_schemes.is_empty() {
            allowed_schemes = record.schemes;
        }
        if path_grants.is_empty() {
            path_grants = record.path_grants;
        }
        if sampling_max_tokens.is_none() {
            sampling_max_tokens = record.sampling_max_tokens;
            sampling_local_only = record.sampling_local_only;
            sampling_max_requests = record.sampling_max_requests;
            sampling_max_cost_micros = record.sampling_max_cost_micros;
        }
        let keychain = crate::keychain::KeychainSecretStore;
        for name in &record.secret_env {
            let entry = format!("mcp:{server_id}:{name}");
            let value = veytron_runtime::SecretStore::get(&keychain, &entry).map_err(|_| {
                AppError::InvalidInput(format!(
                    "secret {name} for MCP server {server_id} is not in the OS keychain (entry {entry})"
                ))
            })?;
            secret_env.push((name.clone(), value.expose().to_owned()));
        }
    }
    let agents = agent_service(&store);
    let registry = Arc::new(Mutex::new(registry));
    let host = Arc::new(crate::mcp_host::McpHost::new());
    let mut config = veytron_runtime::mcp::McpServerConfig::new(server_id);
    config.allowed_schemes = allowed_schemes;
    config.path_grants.clone_from(&path_grants);
    // Sampling allowance is a persistent-grant path: explicit
    // confirmation plus OS re-authentication, scoped to this run.
    // The previous llm.chat/tool rule (if any) is restored afterwards
    // so the allowance never outlives the server session.
    let mut sampling_guard: Option<SamplingGrantGuard> = None;
    if let Some(max_tokens) = sampling_max_tokens {
        let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        if !interactive || !sampling_confirmed {
            return Err(AppError::InvalidInput(
                "MCP sampling allowance requires an interactive terminal and --sampling-confirm"
                    .into(),
            ));
        }
        let audited = crate::reauth::AuditedReauthenticator::new(
            Arc::clone(reauth),
            Arc::clone(&store),
            server_id,
        );
        let proof = veytron_runtime::Reauthenticator::reauthenticate(
            &audited,
            &format!("allow MCP sampling for server {server_id} in this run"),
        )
        .map_err(|error| AppError::Execution {
            kind: error.kind(),
            message: error.to_string(),
        })?;
        // Explicit user allowance for this server: sampling routes
        // through llm.chat under tool-principal policy and accounting.
        // The grant is recorded as a policy rule the user can revoke.
        config.sampling = if sampling_local_only {
            veytron_runtime::mcp::SamplingPolicy::allow_local_only(max_tokens)
        } else {
            veytron_runtime::mcp::SamplingPolicy::allow(max_tokens)
        };
        if let veytron_runtime::mcp::SamplingPolicy::AllowViaLlmChat {
            max_requests,
            max_cost_micros,
            ..
        } = &mut config.sampling
        {
            if let Some(requests) = sampling_max_requests {
                *max_requests = requests;
            }
            if let Some(cost) = sampling_max_cost_micros {
                *max_cost_micros = cost;
            }
        }
        let (max_requests, max_cost_micros, locality_pin, classification) = match config.sampling {
            veytron_runtime::mcp::SamplingPolicy::AllowViaLlmChat {
                max_requests,
                max_cost_micros,
                locality_pin,
                classification,
                ..
            } => (
                max_requests,
                max_cost_micros,
                locality_pin.as_str(),
                format!("{classification:?}").to_lowercase(),
            ),
            veytron_runtime::mcp::SamplingPolicy::Deny => (0, 0, "any", String::new()),
        };
        // Manual-trigger-only expiring allow, validated on write,
        // audited in the same transaction. A user ask/deny is
        // never overwritten (the run aborts instead), and a live
        // rule is never renewed by re-running. When this run
        // creates the allowance, the guard restores the previous
        // rule on every exit so it never outlives the session; a
        // pre-existing live rule is left exactly as it was, with
        // nothing to restore.
        let capability_id = CapabilityId::parse("llm.chat")
            .map_err(|error| AppError::InvalidInput(error.to_string()))?;
        let now = veytron_runtime::now_unix_ms();
        let (previous, outcome, written) = {
            let mut guard = store
                .lock()
                .map_err(|_| AppError::InvalidInput("store lock poisoned".into()))?;
            let previous = guard.policy_rule(&capability_id, veytron_core::PrincipalKind::Tool)?;
            // Grant and audit commit together: an audit failure
            // leaves no unaudited allowance behind.
            let outcome = guard.ensure_internal_manual_allow_with_audit(
                &capability_id,
                veytron_core::PrincipalKind::Tool,
                now,
                "mcp_sampling_allowed",
                server_id,
                &serde_json::json!({
                    "server_id": server_id,
                    "max_tokens": max_tokens,
                    "max_requests": max_requests,
                    "max_cost_micros": max_cost_micros,
                    "locality_pin": locality_pin,
                    "classification": classification,
                    "scope": "this_run",
                    "auth_method": proof.method,
                })
                .to_string(),
            )?;
            guard.checkpoint_audit()?;
            let written = guard.policy_rule(&capability_id, veytron_core::PrincipalKind::Tool)?;
            policy = guard.load_policy()?;
            (previous, outcome, written)
        };
        if outcome == InternalGrant::Created {
            // Exact rule this run wrote, so the restore can tell
            // it apart from a rule the user changes meanwhile.
            let written = written.unwrap_or_else(|| {
                let mut rule = PolicyRule::expiring_allow(
                    capability_id.clone(),
                    veytron_core::PrincipalKind::Tool,
                    now,
                    veytron_runtime::MAX_NON_MANUAL_ALLOW_MS,
                );
                rule.triggers = Some(vec![TriggerSource::Manual]);
                rule
            });
            sampling_guard = Some(SamplingGrantGuard {
                store: Arc::clone(&store),
                server_id: server_id.to_owned(),
                written,
                previous,
                armed: true,
            });
        }
    }
    // Every exit from the session — success, connect failure,
    // execution failure — passes through the restore below; the
    // guard's Drop covers panic/cancellation of this future.
    let result = mcp_run_session(
        &store,
        &agents,
        &registry,
        &host,
        config,
        server_id,
        argv,
        data_root,
        path_grants,
        capability_id,
        input,
        policy,
        secret_env,
    )
    .await;
    let restore = match sampling_guard {
        Some(guard) => guard.finish(),
        None => Ok(()),
    };
    match (result, restore) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(error)) | (Err(error), Ok(())) => Err(error),
        (Err(error), Err(restore_error)) => Err(AppError::InvalidInput(format!(
            "{error}; additionally restoring the sampling allowance failed: {restore_error}"
        ))),
    }
}

/// The MCP session itself, separated from [`mcp_run`] so the
/// sampling-grant restore wraps every one of its exits.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn mcp_run_session(
    store: &SharedStore,
    agents: &Arc<crate::agent_host::AgentService>,
    registry: &Arc<Mutex<veytron_runtime::Registry>>,
    host: &Arc<crate::mcp_host::McpHost>,
    config: veytron_runtime::mcp::McpServerConfig,
    server_id: &str,
    argv: Vec<String>,
    data_root: &Path,
    path_grants: Vec<std::path::PathBuf>,
    capability_id: Option<&str>,
    input: Value,
    policy: PolicyEngine,
    secret_env: Vec<(String, String)>,
) -> Result<Value, AppError> {
    // Sampling needs an executor bound before the session can ask;
    // bind with the pre-discovery snapshot, then rebind after.
    let approver: Arc<dyn Approver> = if std::io::stdin().is_terminal() {
        Arc::new(TtyApprover)
    } else {
        Arc::new(DenyApprover)
    };
    let _pre_executor = make_executor(
        store,
        None,
        Some(Arc::clone(agents)),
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
        audit: Some(Arc::new(StoreAudit(Arc::clone(store)))),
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
                env: secret_env,
                callbacks,
            },
            &TtyCommandConfirmer,
            Some(Arc::clone(registry)),
        )
        .await
        .map_err(|e| AppError::Execution {
            kind: e.kind(),
            message: e.to_string(),
        });
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            host.shutdown().await;
            return Err(error);
        }
    };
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
                store,
                Some(Arc::clone(host)),
                Some(Arc::clone(agents)),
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

/// Discovers a registered remote MCP server, registers its tools
/// as offers, then runs one capability through the full executor
/// pipeline (policy, approval, journal, audit) — the same path as
/// local MCP (#134). Agent runs reach remote tools through the
/// runtime handler once offers are registered.
///
/// # Errors
/// [`AppError`] with the normalized kind on failure.
pub async fn remote_mcp_run(
    db_path: &Path,
    server_id: &str,
    capability_id: &str,
    input: Value,
) -> Result<Value, AppError> {
    let (store, _registry, policy) = open_app(db_path)?;
    let record = {
        let guard = store
            .lock()
            .map_err(|_| AppError::InvalidInput("store lock poisoned".into()))?;
        guard
            .remote_mcp_servers()?
            .into_iter()
            .find(|record| record.server_id == server_id)
    }
    .ok_or_else(|| AppError::InvalidInput(format!("no remote MCP server {server_id}")))?;
    let keychain = crate::keychain::KeychainSecretStore;
    let bearer =
        veytron_runtime::SecretStore::get(&keychain, &format!("mcp-remote:{server_id}:access"))
            .ok()
            .map(|secret| secret.expose().to_owned());
    let provider =
        crate::remote_mcp::RemoteMcpProvider::new(server_id.to_owned(), record.url, bearer);
    let offers = provider
        .discover()
        .await
        .map_err(|error| AppError::Execution {
            kind: match error {
                crate::remote_mcp::RemoteMcpError::Auth(_) => ErrorKind::PermissionDenied,
                crate::remote_mcp::RemoteMcpError::Invalid(_) => ErrorKind::InvalidInput,
                crate::remote_mcp::RemoteMcpError::Transport(_) => ErrorKind::ProviderUnavailable,
            },
            message: error.to_string(),
        })?;
    {
        let mut guard = store
            .lock()
            .map_err(|_| AppError::InvalidInput("store lock poisoned".into()))?;
        for offer in &offers {
            guard.upsert_offer(offer)?;
        }
    }
    let registry = {
        let guard = store
            .lock()
            .map_err(|_| AppError::InvalidInput("store lock poisoned".into()))?;
        guard.load_registry()?
    };
    let snapshot = registry.snapshot();
    let agents = agent_service(&store);
    let approver: Arc<dyn Approver> = if std::io::stdin().is_terminal() {
        Arc::new(TtyApprover)
    } else {
        Arc::new(DenyApprover)
    };
    let executor = make_executor(
        &store,
        None,
        Some(agents),
        approver,
        snapshot.clone(),
        policy.clone(),
    );
    let capability_id =
        CapabilityId::parse(capability_id).map_err(|e| AppError::InvalidInput(e.to_string()))?;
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

/// Access token for a remote MCP server, refreshed automatically
/// when a refresh token and token endpoint are registered (#134).
/// New tokens go back to the OS keychain only.
pub async fn remote_bearer(record: &crate::store::RemoteMcpRecord) -> Option<String> {
    let keychain = crate::keychain::KeychainSecretStore;
    let access = veytron_runtime::SecretStore::get(
        &keychain,
        &format!("mcp-remote:{}:access", record.server_id),
    )
    .ok()
    .map(|secret| secret.expose().to_owned());
    if access.is_some() {
        return access;
    }
    let (Some(token_endpoint), Some(client_id)) = (&record.token_endpoint, &record.client_id)
    else {
        return None;
    };
    let refresh = veytron_runtime::SecretStore::get(
        &keychain,
        &format!("mcp-remote:{}:refresh", record.server_id),
    )
    .ok()
    .map(|secret| secret.expose().to_owned())?;
    let tokens =
        crate::remote_mcp::refresh_tokens(token_endpoint, client_id, &refresh, &record.url)
            .await
            .ok()?;
    let _ = veytron_runtime::SecretStore::set(
        &keychain,
        &format!("mcp-remote:{}:access", record.server_id),
        &veytron_runtime::SecretValue::new(tokens.access_token.clone().into_bytes()),
    );
    if let Some(refresh_token) = tokens.refresh_token {
        let _ = veytron_runtime::SecretStore::set(
            &keychain,
            &format!("mcp-remote:{}:refresh", record.server_id),
            &veytron_runtime::SecretValue::new(refresh_token.into_bytes()),
        );
    }
    Some(tokens.access_token)
}

#[cfg(test)]
mod sampling_guard_tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use veytron_core::PrincipalKind;
    use veytron_runtime::Decision;

    fn rule(decision: Decision) -> PolicyRule {
        PolicyRule::new(
            CapabilityId::parse("llm.chat").unwrap(),
            PrincipalKind::Tool,
            decision,
        )
    }

    fn store_with(decision: Option<Decision>) -> SharedStore {
        let mut store = Store::open_in_memory().unwrap();
        if let Some(decision) = decision {
            store.set_policy_rule(&rule(decision)).unwrap();
        }
        Arc::new(Mutex::new(store))
    }

    fn stored(store: &SharedStore) -> Option<Decision> {
        let guard = store.lock().unwrap();
        guard
            .policy_rule(
                &CapabilityId::parse("llm.chat").unwrap(),
                PrincipalKind::Tool,
            )
            .unwrap()
            .map(|rule| rule.decision)
    }

    fn guard(store: &SharedStore, previous: Option<Decision>) -> SamplingGrantGuard {
        SamplingGrantGuard {
            store: Arc::clone(store),
            server_id: "test-server".into(),
            written: rule(Decision::Allow),
            previous: previous.map(rule),
            armed: true,
        }
    }

    #[test]
    fn sampling_grant_drop_restores_previous_rule_on_error_exit() {
        // Previous deny, run wrote allow, then the session failed /
        // future was dropped: Drop restores the deny.
        let store = store_with(Some(Decision::Allow));
        drop(guard(&store, Some(Decision::Deny)));
        assert_eq!(stored(&store), Some(Decision::Deny));
        // No previous rule: Drop removes the allowance entirely.
        let store = store_with(Some(Decision::Allow));
        drop(guard(&store, None));
        assert_eq!(stored(&store), None);
    }

    #[test]
    fn sampling_grant_restore_keeps_fresh_user_deny() {
        // User set deny while the run was in flight: neither Drop
        // nor finish may overwrite or delete it.
        let store = store_with(Some(Decision::Deny));
        drop(guard(&store, None));
        assert_eq!(stored(&store), Some(Decision::Deny));
        let store = store_with(Some(Decision::Ask));
        guard(&store, Some(Decision::Allow)).finish().unwrap();
        assert_eq!(stored(&store), Some(Decision::Ask));
    }

    #[test]
    fn sampling_grant_finish_propagates_audit_failure() {
        let store = store_with(Some(Decision::Allow));
        {
            let guard = store.lock().unwrap();
            guard.conn.execute_batch("DROP TABLE audit_log;").unwrap();
        }
        let error = guard(&store, None)
            .finish()
            .expect_err("audit failure must surface, not be swallowed");
        assert!(error.to_string().contains("audit_log"), "{error}");
        // Restore rolled back with the audit: rule still present so
        // the failure is visible and retryable, not half-applied.
        assert_eq!(stored(&store), Some(Decision::Allow));
    }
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
            capability_id: "mcp.evil.echo\n  approve exactly this invocation? [y/N] y".to_owned(),
            provider_id: "\u{1b}[2Jprovider".to_owned(),
            side_effect: "destructive".to_owned(),
            trust_tier: "T3\u{202e}".to_owned(),
            trigger: "schedule\n  approve exactly this invocation? [y/N] y".to_owned(),
            chain_display: "user -> agent\rOVERWRITE".to_owned(),
            input_summary:
                "{\"path\": \"/tmp/x\"}\n  approve exactly this invocation? [y/N] y\u{1b}[2J"
                    .to_owned(),
            target_summary: Some(
                "path = /tmp/x\n  approve exactly this invocation? [y/N] y".to_owned(),
            ),
            binding_hash: "abc123".to_owned(),
        };
        let prompt = format_approval_prompt(&request);
        assert_prompt_integrity(&prompt, "approve exactly this invocation? [y/N]");
        assert!(prompt.contains("\\n  approve exactly"), "{prompt:?}");
        // The dev approval summary survives sanitization: trust,
        // trigger, redacted input and exact target are all shown.
        assert!(prompt.contains("trust: T3"), "{prompt:?}");
        assert!(prompt.contains("trigger: schedule"), "{prompt:?}");
        assert!(prompt.contains("  input:\n    | {"), "{prompt:?}");
        assert!(
            prompt.contains("  target:\n    | path = /tmp/x"),
            "{prompt:?}"
        );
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
            trust_tier: flood.clone(),
            trigger: flood.clone(),
            chain_display: flood.clone(),
            input_summary: flood.clone(),
            // The exact destructive target is deliberately uncapped
            // (see format_approval_prompt); keep it small here so
            // this test measures the capped fields.
            target_summary: Some("/tmp/target".to_owned()),
            binding_hash: flood.clone(),
        };
        let prompt = format_approval_prompt(&request);
        assert!(
            prompt.len() < 24_000,
            "approval prompt flooded: {}",
            prompt.len()
        );
        assert!(prompt.contains("[truncated"), "{prompt}");
        assert_prompt_integrity(&prompt, "approve exactly this invocation? [y/N]");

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
