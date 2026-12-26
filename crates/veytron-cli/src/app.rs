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
    ExecutionOutcome, ExecutionRequest, Executor, IntentEntry, JournalSink, PolicyEngine,
    PolicyRule, ProviderError, ProviderHandler, ProviderOffer, builtin_offers, invoke_builtin,
};

use crate::store::{IntentRecord, Store, StoreError};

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

pub(crate) struct StoreJournal(pub SharedStore);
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

pub(crate) struct StoreAudit(pub SharedStore);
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
pub(crate) struct RuntimeHandler {
    pub store: SharedStore,
    pub host: Option<Arc<crate::mcp_host::McpHost>>,
}

impl ProviderHandler for RuntimeHandler {
    fn invoke<'a>(
        &'a self,
        offer: &'a ProviderOffer,
        input: Value,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProviderError>> + Send + 'a>> {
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
            Some(host) => ProviderHandler::invoke(&**host, offer, input, cancel),
            None => {
                Box::pin(async { Err(ProviderError::kind_only(ErrorKind::ProviderUnavailable)) })
            }
        }
    }
}

/// Interactive TTY approver: shows the exact invocation and binding hash.
/// Constructed only when stdin is a terminal; otherwise `DenyApprover`.
pub struct TtyApprover;

impl Approver for TtyApprover {
    fn approve(&self, request: &ApprovalRequest) -> bool {
        let mut stderr = std::io::stderr();
        let _ = writeln!(
            stderr,
            "approval required: {} via {} (side effect: {})\n  chain: {}\n  binding: {}\n  approve? [y/N] ",
            request.capability_id,
            request.provider_id,
            request.side_effect,
            request.chain_display,
            request.binding_hash
        );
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
    for offer in builtin_offers()
        .into_iter()
        .chain(crate::providers::local_offers())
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
    let executor = Executor::new(
        Arc::new(RuntimeHandler {
            store: Arc::clone(&store),
            host: None,
        }),
        Arc::new(StoreJournal(Arc::clone(&store))),
        Arc::new(StoreAudit(store)),
        approver,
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

/// Sets one policy override. Interactive-only: refuses without a TTY and
/// requires explicit confirmation; the change is audited. OS re-auth is
/// not yet available cross-platform and is tracked as a known gap.
///
/// # Errors
/// [`AppError`] when non-interactive, unconfirmed or the store fails.
pub fn policy_set(
    db_path: &Path,
    capability_id: &str,
    principal: veytron_core::PrincipalKind,
    decision: Decision,
    confirmed: bool,
) -> Result<u64, AppError> {
    if !std::io::stdin().is_terminal() {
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

/// TTY command confirmer for MCP discovery: shows the exact argv and
/// requires an explicit yes. Non-interactive use refuses.
pub struct TtyCommandConfirmer;

impl crate::mcp_host::CommandConfirmer for TtyCommandConfirmer {
    fn confirm_command(&self, server_id: &str, argv: &[String]) -> bool {
        if !std::io::stdin().is_terminal() {
            return false;
        }
        let mut stderr = std::io::stderr();
        let _ = writeln!(
            stderr,
            "mcp server {server_id} will run sandboxed with this exact command:\n  {}\n  confirm? [y/N] ",
            argv.join(" ")
        );
        let _ = stderr.flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }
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
                            "mcp server {server_id} asks for input (sent directly to the server, not an approval):\n  {message}\n  schema: {requested_schema}\n  answer as one JSON object line, empty to decline:"
                        );
                        let _ = stderr.flush();
                        let mut line = String::new();
                        if std::io::stdin().read_line(&mut line).is_err()
                            || line.trim().is_empty()
                        {
                            return ElicitationResponse::Decline;
                        }
                        serde_json::from_str::<Value>(line.trim()).map_or(
                            ElicitationResponse::Decline,
                            ElicitationResponse::Accept,
                        )
                    }
                    ElicitationRequest::Url {
                        server_id,
                        message,
                        url,
                    } => {
                        let _ = writeln!(
                            stderr,
                            "mcp server {server_id} asks you to open:\n  {url}\n  {message}\n  consent to open it yourself? [y/N] "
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
#[allow(clippy::too_many_arguments)]
pub async fn mcp_run(
    db_path: &Path,
    data_root: &Path,
    server_id: &str,
    argv: Vec<String>,
    allowed_schemes: Vec<String>,
    path_grants: Vec<std::path::PathBuf>,
    capability_id: Option<&str>,
    input: Value,
) -> Result<Value, AppError> {
    let (store, registry, policy) = open_app(db_path)?;
    let registry = Arc::new(Mutex::new(registry));
    let host = Arc::new(crate::mcp_host::McpHost::new());
    let mut config = veytron_runtime::mcp::McpServerConfig::new(server_id);
    config.allowed_schemes = allowed_schemes;
    config.path_grants.clone_from(&path_grants);
    let callbacks = veytron_runtime::mcp::McpCallbacks {
        elicitation: Arc::new(TtyElicitation),
        audit: Some(Arc::new(StoreAudit(Arc::clone(&store)))),
        ..veytron_runtime::mcp::McpCallbacks::default()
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
            let approver: Arc<dyn Approver> = if std::io::stdin().is_terminal() {
                Arc::new(TtyApprover)
            } else {
                Arc::new(DenyApprover)
            };
            let executor = Executor::new(
                Arc::new(RuntimeHandler {
                    store: Arc::clone(&store),
                    host: Some(Arc::clone(&host)),
                }),
                Arc::new(StoreJournal(Arc::clone(&store))),
                Arc::new(StoreAudit(store)),
                approver,
            );
            let snapshot = registry
                .lock()
                .map_err(|_| AppError::InvalidInput("registry lock poisoned".to_owned()))?
                .snapshot();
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
