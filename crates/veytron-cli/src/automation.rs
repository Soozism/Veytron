//! Scheduler + workflow service wiring: registration with approved
//! scope, unattended scheduled execution through the executor, missed
//! runs, overlap, main-agent queueing, and the daily-report setup.
//!
//! The daemon ticks this service; the CLI drives the same functions for
//! manual runs and tests use a fake `now`. Every fire is claimed in one
//! SQLite transaction before any execution starts.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use veytron_core::{
    CapabilityId, ErrorKind, Idempotency, Principal, PrincipalChain, PrincipalKind, TriggerSource,
};
use veytron_runtime::{
    AgentBudget, AgentManifest, Approver, AuthoringService, CancellationToken, DenyApprover,
    DraftState, EventWaiter, Executor, LlmChat, Occurrence, OnUnavailable, OverlapDecision,
    PolicyEngine, Reauthenticator, RegisteredWorkflow, RegistrySnapshot, RunRecord, RunState,
    Schedule, ScheduleKind, ScheduleState, ScheduleTarget, StepFailure, StepInvocation, StepOutput,
    StepRunner, SystemClock, WorkflowDefinition, WorkflowEngine, WorkflowError, WorkflowInstance,
    WorkflowTrigger, local_date, overlap_decision, plan_missed, validate_definition,
};

use crate::app::{
    AppError, RuntimeHandler, SharedStore, StoreAudit, StoreJournal, agent_service, make_executor,
    open_app,
};
use crate::automation_store::{
    AgentQueueRecord, OccurrenceRecord, StoreWorkflowJournal, StoreWorkflowStore,
};
use crate::mcp_host::McpHost;
use crate::store::now_unix_ms;

/// Grace window: an occurrence fired within this of its scheduled time
/// is on-time, not missed.
pub const MISSED_GRACE_MS: i64 = 60_000;

/// Audit kind recording a scheduler failure. `veytron status` and
/// `veytron doctor` surface the latest entry of this kind, so a tick
/// failure stays visible after the daemon stops.
pub const SCHEDULER_FAILURE_AUDIT_KIND: &str = "scheduler_tick_failed";

/// The most recent scheduler failure, with a sanitized, bounded
/// message. Surfaced by `veytron status` and `veytron doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerFailure {
    /// When the failure happened, unix milliseconds.
    pub at_unix_ms: i64,
    /// Sanitized, bounded failure message (phase-prefixed).
    pub message: String,
}

impl SchedulerFailure {
    /// Builds a failure from a phase and a raw message, sanitizing
    /// and bounding the message for terminal/status display.
    #[must_use]
    pub fn new(at_unix_ms: i64, phase: &str, message: &str) -> Self {
        Self {
            at_unix_ms,
            message: crate::terminal::sanitize_bounded(&format!("{phase}: {message}"), 1024),
        }
    }
}

/// Report of one scheduler tick.
#[derive(Debug, Default, Serialize)]
pub struct TickReport {
    /// Occurrences fired this tick.
    pub fired: Vec<String>,
    /// Occurrences skipped by missed/overlap policy (journaled).
    pub skipped: Vec<String>,
    /// Occurrences queued by overlap policy.
    pub queued: Vec<String>,
    /// Main-agent requests queued (not executed).
    pub agent_queued: Vec<String>,
    /// Queued main-agent requests drained and executed this tick.
    pub agent_executed: Vec<String>,
    /// Occurrences that failed (including `agent_unavailable`).
    pub failed: Vec<String>,
    /// Expired main-agent queue entries (never executed).
    pub expired: Vec<String>,
    /// Tick-level failure, when the tick could not run cleanly
    /// (refresh failure, store failure, or failed occurrences).
    /// Never silently dropped: the daemon publishes it in its
    /// status and it is audited.
    pub error: Option<SchedulerFailure>,
}

/// Report of resuming incomplete runs at daemon startup.
#[derive(Debug, Default)]
pub struct ResumeReport {
    /// Runs actually resumed.
    pub resumed: usize,
    /// Failure that kept some (or all) runs from resuming.
    pub error: Option<SchedulerFailure>,
}

/// Report of reconciling claimed occurrences at daemon startup.
#[derive(Debug, Default)]
pub struct ReconcileReport {
    /// Occurrences reconciled.
    pub reconciled: usize,
    /// Failure that kept some (or all) occurrences unreconciled.
    pub error: Option<SchedulerFailure>,
}

/// Outcome of one fired occurrence. `terminal: false` is the queued
/// main-agent request: recorded and waiting, explicitly not executed
/// and not finished, so it can never read as a success.
struct OccurrenceOutcome {
    status: String,
    detail: Option<String>,
    terminal: bool,
}

impl OccurrenceOutcome {
    fn terminal(status: &str) -> Self {
        Self {
            status: status.to_owned(),
            detail: None,
            terminal: true,
        }
    }
}

/// Step runner backed by the real executor.
struct ExecutorRunner {
    executor: Arc<Executor<RuntimeHandler, StoreJournal, StoreAudit>>,
    snapshot: RegistrySnapshot,
    policy: PolicyEngine,
    agents: Arc<crate::agent_host::AgentService>,
}

impl StepRunner for ExecutorRunner {
    fn invoke<'a>(
        &'a self,
        invocation: StepInvocation,
    ) -> Pin<Box<dyn Future<Output = Result<StepOutput, StepFailure>> + Send + 'a>> {
        Box::pin(async move {
            let execution_id = uuid::Uuid::now_v7().to_string();
            let mut request = veytron_runtime::ExecutionRequest::new(
                execution_id.clone(),
                invocation.correlation_id.clone(),
                invocation.capability_id.clone(),
                invocation.input.clone(),
                Principal {
                    kind: PrincipalKind::WorkflowRun,
                    id: invocation.run_id.clone(),
                },
                PrincipalChain {
                    principals: vec![
                        Principal::user(),
                        Principal {
                            kind: PrincipalKind::WorkflowRun,
                            id: invocation.run_id.clone(),
                        },
                    ],
                },
                invocation.trigger,
            );
            request.major_version = invocation.major_version;
            request.idempotency_key = Some(invocation.idempotency_key.clone());
            request.scope_approved = invocation.scope_approved;
            request.scope_provider_id = invocation.scope_provider_id.clone();
            if invocation.capability_id.as_str() == "agent.run"
                && let Some(agent) = invocation.input.get("agent").and_then(Value::as_str)
            {
                // The engine pinned the destination at run start
                // (`main` = whoever was designated then). Route to
                // exactly that provider and name it concretely, so a
                // designation change mid-run neither moves the
                // destination nor trips the handler's main check.
                // No pin for `main` fails closed here too; the engine
                // already refuses to dispatch it.
                let Some(pinned) = invocation.pinned_provider_id.clone() else {
                    return Err(StepFailure {
                        kind: ErrorKind::AgentUnavailable,
                        message: format!(
                            "agent step for {agent:?} has no provider pinned at run start"
                        ),
                    });
                };
                let provider =
                    veytron_core::ProviderId::new(pinned.clone()).map_err(|error| StepFailure {
                        kind: ErrorKind::Internal,
                        message: error.to_string(),
                    })?;
                request.constraints.preferred_provider_id = Some(provider.clone());
                request.constraints.required_provider_id = Some(provider);
                if agent == "main"
                    && let Some(concrete) = pinned.strip_prefix("agent-")
                    && let Some(object) = request.input.as_object_mut()
                {
                    object.insert("agent".to_owned(), Value::String(concrete.to_owned()));
                }
            }
            if invocation.capability_id.as_str() == "agent.run" {
                request.deadline = std::time::Duration::from_secs(300);
            }
            self.executor
                .execute(
                    &self.snapshot,
                    &self.policy,
                    request,
                    CancellationToken::new(),
                )
                .await
                .map(|result| {
                    let model_cost_micros = result
                        .output
                        .pointer("/usage/cost_micros")
                        .and_then(Value::as_u64)
                        .or_else(|| result.output.get("cost_micros").and_then(Value::as_u64))
                        .unwrap_or(0);
                    StepOutput {
                        output: result.output,
                        execution_id,
                        model_cost_micros,
                    }
                })
                .map_err(|error| StepFailure {
                    kind: error.kind,
                    message: error.message,
                })
        })
    }

    fn idempotency_of(&self, capability_id: &CapabilityId, major: u64) -> Option<Idempotency> {
        self.snapshot
            .offers_for(capability_id)
            .iter()
            .find(|offer| offer.descriptor.version.major == major)
            .map(|offer| offer.descriptor.idempotency)
    }

    fn resolve_main_provider(&self) -> Option<String> {
        // Strictly the designated main agent — never the fallback:
        // `agent = "main"` in a workflow means main (workflow.md §2).
        self.agents.designated_main_provider()
    }
}

/// Event waiter over the durable events table.
struct StoreEventWaiter {
    store: SharedStore,
}

impl EventWaiter for StoreEventWaiter {
    fn wait<'a>(
        &'a self,
        topic: &'a str,
        after_ms: i64,
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Value>, StepFailure>> + Send + 'a>> {
        Box::pin(async move {
            let deadline =
                tokio::time::Instant::now() + std::time::Duration::from_millis(deadline_ms);
            loop {
                let payload = {
                    let guard = self.store.lock().map_err(|_| StepFailure {
                        kind: ErrorKind::Internal,
                        message: "store lock poisoned".to_owned(),
                    })?;
                    guard
                        .event_payload_after(topic, after_ms)
                        .map_err(|error| StepFailure {
                            kind: ErrorKind::Internal,
                            message: error.to_string(),
                        })?
                };
                if payload.is_some() {
                    return Ok(payload);
                }
                if tokio::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
    }
}

/// The automation service over one store/registry/policy snapshot.
pub struct Automation {
    store: SharedStore,
    snapshot: RegistrySnapshot,
    policy: PolicyEngine,
    host: Option<Arc<McpHost>>,
    approver: Arc<dyn Approver>,
    agents: Arc<crate::agent_host::AgentService>,
    reauth: Arc<dyn Reauthenticator>,
    /// Message and time of the last audited scheduler failure. A
    /// tick that keeps failing the same way (e.g. every 30 s while
    /// the store is broken) audits at most once an hour, not once
    /// per tick; the failure is still reported, with a fresh
    /// timestamp, on every tick.
    last_audited_failure: Option<(String, i64)>,
}

impl Automation {
    /// Opens the app store (registering built-in + local offers) and
    /// builds the service. `approver` is the interactive channel for
    /// manual runs; scheduled execution always uses denial for anything
    /// outside the approved scope.
    ///
    /// # Errors
    /// [`AppError`] when the store cannot be opened.
    pub fn open(
        db_path: &std::path::Path,
        host: Option<Arc<McpHost>>,
        approver: Arc<dyn Approver>,
    ) -> Result<Self, AppError> {
        let (store, registry, policy) = open_app(db_path)?;
        Ok(Self::from_parts(
            store,
            registry.snapshot(),
            policy,
            host,
            approver,
        ))
    }

    /// Builds from already-open parts (tests, daemon, MCP sessions).
    #[must_use]
    pub fn from_parts(
        store: SharedStore,
        snapshot: RegistrySnapshot,
        policy: PolicyEngine,
        host: Option<Arc<McpHost>>,
        approver: Arc<dyn Approver>,
    ) -> Self {
        let agents = agent_service(&store);
        Self {
            store,
            snapshot,
            policy,
            host,
            approver,
            agents,
            reauth: Arc::new(crate::reauth::OsReauthenticator::new()),
            last_audited_failure: None,
        }
    }

    /// Agent/model service sharing this store.
    #[must_use]
    pub fn agents(&self) -> Arc<crate::agent_host::AgentService> {
        Arc::clone(&self.agents)
    }

    /// Replaces the agent service (tests inject in-memory secrets and
    /// a fake re-authenticator).
    pub fn set_agents(&mut self, agents: Arc<crate::agent_host::AgentService>) {
        self.agents = agents;
    }

    /// Replaces the OS re-authenticator gating workflow registration
    /// and draft approval (tests inject a fake provider).
    pub fn set_reauth(&mut self, reauth: Arc<dyn Reauthenticator>) {
        self.reauth = reauth;
    }

    /// Runs audited OS re-authentication for one grant, mapping
    /// refusal to an application error that persists nothing.
    fn reauthenticate(&self, correlation_id: &str, reason: &str) -> Result<String, AppError> {
        let audited = crate::reauth::AuditedReauthenticator::new(
            Arc::clone(&self.reauth),
            Arc::clone(&self.store),
            correlation_id,
        );
        audited
            .reauthenticate(reason)
            .map(|proof| proof.method)
            .map_err(|error| AppError::Execution {
                kind: error.kind(),
                message: error.to_string(),
            })
    }

    /// Reloads registry offers and policy from the store. The daemon
    /// calls this before every scheduler tick and every execution
    /// (via [`Automation::tick`], [`Automation::run_workflow`] and
    /// the resume paths), so a policy change or an agent/model
    /// removal made by another process takes effect without a
    /// daemon restart.
    ///
    /// Agent/model offers are store-owned: stale ones are pruned and
    /// only new or changed ones are written, so refreshing on every
    /// tick does not churn the registry version. Offers that exist
    /// only in memory (connected MCP sessions) are preserved;
    /// everything else comes fresh from the store.
    ///
    /// # Errors
    /// [`AppError`] on store failure. Callers must fail closed: a
    /// failed refresh means the current snapshot/policy may be
    /// stale, so nothing may execute under it.
    pub fn refresh(&mut self) -> Result<(), AppError> {
        let (registry, policy) = {
            let guard = self
                .store
                .lock()
                .map_err(|_| AppError::InvalidInput("store lock poisoned".into()))?;
            let offers = {
                let mut offers: Vec<veytron_runtime::ProviderOffer> = guard
                    .list_agents()?
                    .iter()
                    .map(crate::agent_host::agent_offer)
                    .collect();
                offers.extend(
                    guard
                        .list_model_providers()?
                        .iter()
                        .flat_map(crate::agent_host::model_offers),
                );
                offers
            };
            let keep: Vec<String> = offers
                .iter()
                .map(|offer| offer.provider_id.as_str().to_owned())
                .collect();
            guard.prune_agent_model_offers(&keep)?;
            let persisted = guard.load_registry()?.snapshot();
            let mut guard = guard;
            for offer in &offers {
                let unchanged = persisted
                    .offers_for(&offer.descriptor.id)
                    .iter()
                    .any(|existing| existing == offer);
                if !unchanged {
                    guard.upsert_offer(offer)?;
                }
            }
            (guard.load_registry()?, guard.load_policy()?)
        };
        let persisted = registry.snapshot();
        // Preserve in-memory-only offers (MCP sessions): providers
        // that are neither store-owned agent/model offers nor in
        // the persisted registry. Agent/model offers are never
        // preserved, so a removal takes effect here.
        let preserved: Vec<veytron_runtime::ProviderOffer> = self
            .snapshot
            .all_offers()
            .filter(|offer| {
                let provider = offer.provider_id.as_str();
                !provider.starts_with(crate::agent_host::AGENT_PROVIDER_PREFIX)
                    && !provider.starts_with(crate::agent_host::MODEL_PROVIDER_PREFIX)
                    && !persisted
                        .offers_for(&offer.descriptor.id)
                        .iter()
                        .any(|existing| existing.provider_id == offer.provider_id)
            })
            .cloned()
            .collect();
        self.snapshot = if preserved.is_empty() {
            persisted
        } else {
            let version = persisted.version.max(self.snapshot.version);
            let mut offers: Vec<veytron_runtime::ProviderOffer> =
                persisted.all_offers().cloned().collect();
            offers.extend(preserved);
            veytron_runtime::Registry::restore(version, offers)
                .map_err(|error| AppError::InvalidInput(error.to_string()))?
                .snapshot()
        };
        self.policy = policy;
        Ok(())
    }

    /// Records a scheduler failure: audits it (a distinct message,
    /// or the same message again after an hour) and returns it for
    /// the caller to publish in status/doctor. The message is
    /// sanitized before it reaches the audit log or any status
    /// surface.
    fn record_scheduler_failure(
        &mut self,
        at_unix_ms: i64,
        phase: &str,
        message: &str,
    ) -> SchedulerFailure {
        /// Re-audit window for an identical consecutive failure.
        const REAUDIT_AFTER_MS: i64 = 3_600_000;
        let failure = SchedulerFailure::new(at_unix_ms, phase, message);
        tracing::error!(error = %failure.message, "scheduler failure");
        let already_audited =
            self.last_audited_failure
                .as_ref()
                .is_some_and(|(last_message, last_at)| {
                    last_message == &failure.message
                        && at_unix_ms.saturating_sub(*last_at) < REAUDIT_AFTER_MS
                });
        if !already_audited {
            self.audit(
                SCHEDULER_FAILURE_AUDIT_KIND,
                "scheduler",
                &json!({
                    "at_unix_ms": failure.at_unix_ms,
                    "phase": phase,
                    "message": failure.message,
                }),
            );
            self.last_audited_failure = Some((failure.message.clone(), at_unix_ms));
        }
        failure
    }

    /// Refreshes before an execution, recording and returning the
    /// failure instead of executing under a stale snapshot/policy.
    fn refresh_or_record(&mut self, at_unix_ms: i64, phase: &str) -> Result<(), SchedulerFailure> {
        self.refresh()
            .map_err(|error| self.record_scheduler_failure(at_unix_ms, phase, &error.to_string()))
    }

    /// Shared store handle.
    #[must_use]
    pub fn store(&self) -> SharedStore {
        Arc::clone(&self.store)
    }

    /// Registry snapshot in use.
    #[must_use]
    pub fn snapshot(&self) -> &RegistrySnapshot {
        &self.snapshot
    }

    /// Policy engine in use.
    #[must_use]
    pub fn policy(&self) -> &PolicyEngine {
        &self.policy
    }

    fn engine(
        &self,
        unattended: bool,
    ) -> WorkflowEngine<StoreWorkflowJournal, ExecutorRunner, StoreEventWaiter, SystemClock> {
        let approver: Arc<dyn Approver> = if unattended {
            Arc::new(DenyApprover)
        } else {
            Arc::clone(&self.approver)
        };
        let executor = make_executor(
            &self.store,
            self.host.clone(),
            Some(Arc::clone(&self.agents)),
            approver,
            self.snapshot.clone(),
            self.policy.clone(),
        );
        WorkflowEngine::new(
            Arc::new(StoreWorkflowJournal(Arc::clone(&self.store))),
            Arc::new(ExecutorRunner {
                executor,
                snapshot: self.snapshot.clone(),
                policy: self.policy.clone(),
                agents: Arc::clone(&self.agents),
            }),
            Arc::new(StoreEventWaiter {
                store: Arc::clone(&self.store),
            }),
            Arc::new(SystemClock),
        )
    }

    fn audit(&self, kind: &str, correlation_id: &str, detail: &Value) {
        // An audit append that fails must not vanish silently: the
        // action it describes would otherwise look clean.
        match self.store.lock() {
            Ok(mut guard) => {
                if let Err(error) = guard.append_audit(kind, correlation_id, &detail.to_string()) {
                    tracing::error!(
                        kind,
                        error = %crate::terminal::sanitize_bounded(&error.to_string(), 1024),
                        "audit append failed"
                    );
                }
            }
            Err(_) => {
                tracing::error!(kind, "audit append failed: store lock poisoned");
            }
        }
    }

    /// Validates and registers a workflow definition. Registration is
    /// an interactive user act granting unattended execution scope:
    /// `interactive` must be true and OS re-authentication must
    /// succeed, after validation and before anything is persisted.
    /// The approved sensitive scope is derived and stored with the
    /// version.
    ///
    /// # Errors
    /// [`AppError`] on validation, non-interactive registration,
    /// refused re-authentication, or a duplicate version.
    pub fn register_workflow(
        &self,
        definition: WorkflowDefinition,
        interactive: bool,
    ) -> Result<RegisteredWorkflow, AppError> {
        if !interactive {
            return Err(AppError::InvalidInput(
                "workflow registration requires an interactive user channel".to_owned(),
            ));
        }
        let scope = validate_definition(
            &definition,
            &self.snapshot,
            &self.policy,
            TriggerSource::Schedule,
        )
        .map_err(|error| AppError::InvalidInput(error.to_string()))?;
        let auth_method = self.reauthenticate(
            &definition.id,
            &format!(
                "register workflow {} version {}",
                definition.id, definition.version
            ),
        )?;
        let registered = RegisteredWorkflow {
            definition,
            approved_scope: scope,
            registered_at_ms: now_unix_ms(),
        };
        {
            let guard = self
                .store
                .lock()
                .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
            guard.register_workflow(&registered)?;
        }
        self.audit(
            "workflow_registered",
            &registered.definition.id,
            &json!({
                "workflow_id": registered.definition.id,
                "version": registered.definition.version.to_string(),
                "non_deterministic": registered.definition.non_deterministic(),
                "scope_steps": registered.approved_scope.steps.len(),
                "channel": "interactive_cli",
                "auth_method": auth_method,
                // Registration creates no path grant (fail-closed);
                // these are the grants the user must add manually.
                "required_path_grants_not_created": crate::providers::derive_path_grants(
                    &registered.definition,
                )
                .iter()
                .map(|grant| grant.path.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            }),
        );
        Ok(registered)
    }

    /// Approves a pending workflow draft and registers it. Draft
    /// approval grants the same unattended scope as direct
    /// registration, so it is gated identically: interactive channel
    /// plus successful OS re-authentication, checked after the draft
    /// is known pending and before registration. Refusal leaves the
    /// draft pending and registers nothing.
    ///
    /// # Errors
    /// [`AppError`] on non-interactive approval, unknown or
    /// non-pending draft, refused re-authentication, or validation
    /// failure at approval time.
    pub fn approve_draft(
        &self,
        draft_id: &str,
        interactive: bool,
    ) -> Result<RegisteredWorkflow, AppError> {
        if !interactive {
            return Err(AppError::InvalidInput(
                "draft approval requires an interactive user channel".to_owned(),
            ));
        }
        {
            let guard = self
                .store
                .lock()
                .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
            let draft = guard
                .load_draft(draft_id)?
                .ok_or_else(|| AppError::InvalidInput(format!("draft {draft_id} not found")))?;
            if draft.state != DraftState::PendingApproval {
                return Err(AppError::InvalidInput(format!(
                    "draft {draft_id} is {}, not pending approval",
                    draft.state.as_str()
                )));
            }
            // Validate against current registry/policy before
            // prompting, so the user is never asked to verify a
            // grant that approval would then refuse; approval
            // re-validates again before registering.
            validate_definition(
                &draft.definition,
                &self.snapshot,
                &self.policy,
                TriggerSource::Schedule,
            )
            .map_err(|error| AppError::InvalidInput(error.to_string()))?;
        }
        let auth_method =
            self.reauthenticate(draft_id, &format!("approve workflow draft {draft_id}"))?;
        let registered = self
            .authoring(None)
            .approve_draft(draft_id, true, &self.snapshot, &self.policy, now_unix_ms())
            .map_err(|error| AppError::InvalidInput(error.to_string()))?;
        self.audit(
            "workflow_registered",
            &registered.definition.id,
            &json!({
                "workflow_id": registered.definition.id,
                "version": registered.definition.version.to_string(),
                "non_deterministic": registered.definition.non_deterministic(),
                "scope_steps": registered.approved_scope.steps.len(),
                "channel": "interactive_cli",
                "auth_method": auth_method,
                "draft_id": draft_id,
                "required_path_grants_not_created": crate::providers::derive_path_grants(
                    &registered.definition,
                )
                .iter()
                .map(|grant| grant.path.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            }),
        );
        Ok(registered)
    }

    /// Loads a registered workflow.
    ///
    /// # Errors
    /// [`AppError`] when unknown or the store fails.
    pub fn load_workflow(
        &self,
        workflow_id: &str,
        version: Option<&str>,
    ) -> Result<RegisteredWorkflow, AppError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
        guard
            .load_workflow(workflow_id, version)?
            .ok_or_else(|| AppError::InvalidInput(format!("workflow {workflow_id} not registered")))
    }

    /// Runs a registered workflow manually (interactive approver).
    /// Registry/policy are refreshed first; a failed refresh fails
    /// closed instead of executing under a stale snapshot.
    ///
    /// # Errors
    /// [`AppError`] on refresh failure, unknown workflow or run failure.
    pub async fn run_workflow(
        &mut self,
        workflow_id: &str,
        version: Option<&str>,
        input: Value,
    ) -> Result<RunRecord, AppError> {
        self.refresh_or_record(now_unix_ms(), "refresh")
            .map_err(|failure| AppError::InvalidInput(failure.message))?;
        let workflow = self.load_workflow(workflow_id, version)?;
        self.engine(false)
            .start_run(
                uuid::Uuid::now_v7().to_string(),
                uuid::Uuid::now_v7().to_string(),
                workflow,
                input,
                TriggerSource::Manual,
                None,
                None,
            )
            .await
            .map_err(workflow_error)
    }

    /// Creates a live instance of a registered workflow template
    /// (#132). Variables belong to the instance; the template is
    /// shared. Fails closed when the template is not registered.
    ///
    /// # Errors
    /// [`AppError`] on unknown template or invalid trigger.
    pub fn create_instance(
        &self,
        instance_id: &str,
        workflow_id: &str,
        variables: Value,
        trigger: WorkflowTrigger,
        max_runs_per_hour: u64,
    ) -> Result<WorkflowInstance, AppError> {
        trigger.validate().map_err(AppError::InvalidInput)?;
        let workflow = self.load_workflow(workflow_id, None)?;
        let instance = WorkflowInstance {
            instance_id: instance_id.to_owned(),
            workflow_id: workflow_id.to_owned(),
            version: workflow.definition.version.to_string(),
            variables,
            state: json!({}),
            trigger,
            status: "active".into(),
            max_runs_per_hour,
            run_count: 0,
            last_run_at_ms: None,
        };
        let guard = self
            .store
            .lock()
            .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
        guard.create_instance(&instance)?;
        Ok(instance)
    }

    /// Runs one instance now with trigger input. Run input exposed
    /// to steps as `run.variables`, `run.state`, `run.trigger`.
    /// Persistent state is updated from the run outcome and saved,
    /// so the instance resumes after restart instead of restarting.
    ///
    /// # Errors
    /// [`AppError`] on unknown/stopped instance or run failure.
    pub async fn run_instance(
        &mut self,
        instance_id: &str,
        trigger_input: Value,
    ) -> Result<RunRecord, AppError> {
        let mut instance = {
            let guard = self
                .store
                .lock()
                .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
            guard.load_instance(instance_id)?.ok_or_else(|| {
                AppError::InvalidInput(format!("instance {instance_id} not found"))
            })?
        };
        if instance.status != "active" {
            return Err(AppError::InvalidInput(format!(
                "instance {instance_id} is {}",
                instance.status
            )));
        }
        let now = now_unix_ms();
        if instance.max_runs_per_hour > 0
            && let Some(last) = instance.last_run_at_ms
            && now - last < 3_600_000 / i64::try_from(instance.max_runs_per_hour).unwrap_or(1)
        {
            return Err(AppError::InvalidInput(format!(
                "instance {instance_id} hit its runs-per-hour cap"
            )));
        }
        let input = json!({
            "variables": instance.variables,
            "state": instance.state,
            "trigger": trigger_input,
        });
        let record = self
            .run_workflow(&instance.workflow_id, Some(&instance.version), input)
            .await?;
        instance.run_count += 1;
        instance.last_run_at_ms = Some(now);
        instance.state = json!({
            "last_run_id": record.run_id,
            "last_state": format!("{:?}", record.state),
            "run_count": instance.run_count,
        });
        let guard = self
            .store
            .lock()
            .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
        guard.save_instance(&instance)?;
        Ok(record)
    }

    /// Stops a live instance; state and history remain.
    ///
    /// # Errors
    /// [`AppError`] on unknown instance.
    pub fn stop_instance(&self, instance_id: &str) -> Result<(), AppError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
        let mut instance = guard
            .load_instance(instance_id)?
            .ok_or_else(|| AppError::InvalidInput(format!("instance {instance_id} not found")))?;
        instance.status = "stopped".into();
        guard.save_instance(&instance)?;
        Ok(())
    }

    /// Fires due interval/loop instances during a scheduler tick.
    /// Event instances fire from the event path; manual instances
    /// never fire here. One instance never runs concurrently with
    /// itself because ticks are sequential.
    async fn tick_instances(&mut self, now_ms: i64, report: &mut TickReport) {
        let instances = {
            let loaded = self
                .store
                .lock()
                .map_err(|_| "store lock poisoned".to_owned())
                .and_then(|guard| guard.list_instances().map_err(|error| error.to_string()));
            match loaded {
                Ok(instances) => instances,
                Err(message) => {
                    report.error =
                        Some(self.record_scheduler_failure(now_ms, "list_instances", &message));
                    return;
                }
            }
        };
        for instance in instances {
            if instance.status != "active" {
                continue;
            }
            let due = match &instance.trigger {
                WorkflowTrigger::Interval { interval_ms } => {
                    instance.last_run_at_ms.is_none_or(|last| {
                        now_ms - last >= i64::try_from(*interval_ms).unwrap_or(i64::MAX)
                    })
                }
                WorkflowTrigger::Loop {
                    pause_ms,
                    max_iterations,
                } => {
                    (*max_iterations == 0 || instance.run_count < *max_iterations)
                        && instance.last_run_at_ms.is_none_or(|last| {
                            now_ms - last >= i64::try_from(*pause_ms).unwrap_or(i64::MAX)
                        })
                }
                // Event instances fire below from the journal.
                WorkflowTrigger::Manual
                | WorkflowTrigger::Event { .. }
                | WorkflowTrigger::Stream { .. } => false,
            };
            if due
                && let Err(error) = self
                    .run_instance(&instance.instance_id, json!({"fired_at_ms": now_ms}))
                    .await
            {
                report
                    .failed
                    .push(format!("instance {}: {error}", instance.instance_id));
            }
            let stream_topic = match &instance.trigger {
                WorkflowTrigger::Event { topic } => Some((topic, false)),
                WorkflowTrigger::Stream { topic } => Some((topic, true)),
                _ => None,
            };
            if let Some((topic, latest_only)) = stream_topic {
                // Fire once per unseen journal event on the topic;
                // instance state records the last event id so a
                // restart never refires it.
                let events = {
                    let loaded = self
                        .store
                        .lock()
                        .map_err(|_| "store lock".to_owned())
                        .and_then(|guard| {
                            guard.events_for_topic(topic, 50).map_err(|e| e.to_string())
                        });
                    loaded.unwrap_or_default()
                };
                let seen = instance.state["last_event_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let mut after_seen = seen.is_empty();
                let events: Vec<_> = if latest_only {
                    events.into_iter().rev().take(1).collect()
                } else {
                    events
                };
                for event in events {
                    if !after_seen {
                        after_seen = event.event_id == seen;
                        continue;
                    }
                    let input = json!({
                        "event_id": event.event_id,
                        "topic": event.topic,
                        "payload": event.payload,
                        "occurred_at_ms": event.occurred_at_ms,
                    });
                    match self.run_instance(&instance.instance_id, input).await {
                        Ok(_) => {
                            if let Ok(guard) = self.store.lock()
                                && let Ok(Some(mut fresh)) =
                                    guard.load_instance(&instance.instance_id)
                            {
                                fresh.state["last_event_id"] = json!(event.event_id);
                                let _ = guard.save_instance(&fresh);
                            }
                        }
                        Err(error) => {
                            report
                                .failed
                                .push(format!("instance {}: {error}", instance.instance_id));
                            break;
                        }
                    }
                }
            }
        }
    }

    /// Resumes an incomplete run (crash recovery). Registry/policy
    /// are refreshed first; a failed refresh fails closed.
    ///
    /// # Errors
    /// [`AppError`] on refresh failure, unknown run or failure.
    pub async fn resume_run(&mut self, run_id: &str) -> Result<RunRecord, AppError> {
        self.refresh_or_record(now_unix_ms(), "refresh")
            .map_err(|failure| AppError::InvalidInput(failure.message))?;
        self.resume_run_refreshed(run_id).await
    }

    async fn resume_run_refreshed(&self, run_id: &str) -> Result<RunRecord, AppError> {
        self.engine(true)
            .resume_run(run_id)
            .await
            .map_err(workflow_error)
    }

    /// Resumes every incomplete run. Registry/policy are refreshed
    /// first; a failed refresh resumes nothing (fail-closed) and is
    /// reported and audited. Waiting runs whose unknown step needs
    /// a user decision stay waiting and are not counted as
    /// failures; a run that fails to resume is reported, never
    /// silently skipped.
    pub async fn resume_incomplete(&mut self) -> ResumeReport {
        let mut report = ResumeReport::default();
        if let Err(failure) = self.refresh_or_record(now_unix_ms(), "refresh") {
            report.error = Some(failure);
            return report;
        }
        let runs = {
            let runs = self
                .store
                .lock()
                .map_err(|_| "store lock poisoned".to_owned())
                .and_then(|guard| guard.incomplete_runs().map_err(|error| error.to_string()));
            match runs {
                Ok(runs) => runs,
                Err(message) => {
                    report.error =
                        Some(self.record_scheduler_failure(now_unix_ms(), "resume", &message));
                    return report;
                }
            }
        };
        for run in runs {
            if run.state == RunState::Waiting {
                continue;
            }
            match self.resume_run_refreshed(&run.run_id).await {
                Ok(_) => report.resumed += 1,
                Err(error) => {
                    report.error = Some(self.record_scheduler_failure(
                        now_unix_ms(),
                        "resume",
                        &format!("run {}: {error}", run.run_id),
                    ));
                }
            }
        }
        if report.error.is_none() {
            self.last_audited_failure = None;
        }
        report
    }

    /// Creates a schedule after validating the definition and its
    /// target. Workflow targets must name a *registered* workflow —
    /// drafts can never be scheduled. Computes the first
    /// `next_fire_at` from `now_ms`.
    ///
    /// # Errors
    /// [`AppError`] on invalid definition or unknown target.
    pub fn create_schedule(
        &self,
        mut schedule: Schedule,
        now_ms: i64,
        confirmed: bool,
    ) -> Result<Schedule, AppError> {
        if !confirmed {
            return Err(AppError::InvalidInput(
                "schedule creation requires explicit confirmation".into(),
            ));
        }
        schedule
            .validate()
            .map_err(|error| AppError::InvalidInput(error.to_string()))?;
        match &schedule.target {
            ScheduleTarget::Workflow {
                workflow_id,
                version,
                ..
            } => {
                self.load_workflow(workflow_id, version.as_deref())?;
            }
            ScheduleTarget::Capability { capability_id, .. } => {
                let parsed = CapabilityId::parse(capability_id)
                    .map_err(|error| AppError::InvalidInput(error.to_string()))?;
                if self.snapshot.offers_for(&parsed).is_empty() {
                    return Err(AppError::InvalidInput(format!(
                        "no provider offers {capability_id}"
                    )));
                }
            }
            ScheduleTarget::MainAgent { .. } => {}
        }
        // A persistent schedule is standing authority to run work
        // unattended: OS re-authentication before it is stored.
        let auth_method = self.reauthenticate(
            &schedule.id,
            &format!("create persistent schedule {}", schedule.id),
        )?;
        let next = schedule
            .next_occurrence_after(now_ms)
            .map_err(|error| AppError::InvalidInput(error.to_string()))?;
        schedule.next_fire_at_ms = next.map(|occurrence| occurrence.scheduled_at_ms);
        if schedule.next_fire_at_ms.is_none() {
            schedule.state = ScheduleState::Completed;
        } else if schedule.state == ScheduleState::Completed {
            schedule.state = ScheduleState::Enabled;
        }
        {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
            // A main-agent schedule is explicit unattended
            // authority (confirm + reauth above): widen the
            // internal llm.chat/agent.run grants to the Schedule
            // trigger so nested calls evaluate honestly as
            // scheduled instead of resetting to manual (#88). A
            // user ask/deny still blocks creation.
            if matches!(schedule.target, ScheduleTarget::MainAgent { .. }) {
                for (capability, principal) in [
                    ("llm.chat", PrincipalKind::Agent),
                    ("agent.run", PrincipalKind::Agent),
                    ("agent.run", PrincipalKind::User),
                ] {
                    let capability_id = CapabilityId::parse(capability)
                        .map_err(|error| AppError::InvalidInput(error.to_string()))?;
                    guard.ensure_internal_schedule_allow(
                        &capability_id,
                        principal,
                        now_unix_ms(),
                    )?;
                }
            }
            guard.upsert_schedule(&schedule)?;
        }
        self.audit(
            "schedule_created",
            &schedule.id,
            &json!({
                "schedule_id": schedule.id,
                "next_fire_at_ms": schedule.next_fire_at_ms,
                "missed_policy": format!("{:?}", schedule.missed_policy),
                "auth_method": auth_method,
            }),
        );
        Ok(schedule)
    }

    /// Enables/disables a schedule, recomputing `next_fire_at` from
    /// `now_ms` on enable (occurrences while disabled do not catch up).
    ///
    /// # Errors
    /// [`AppError`] on unknown schedule.
    pub fn set_schedule_state(
        &self,
        schedule_id: &str,
        enabled: bool,
        now_ms: i64,
    ) -> Result<Schedule, AppError> {
        let mut schedule = {
            let guard = self
                .store
                .lock()
                .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
            guard.load_schedule(schedule_id)?.ok_or_else(|| {
                AppError::InvalidInput(format!("schedule {schedule_id} not found"))
            })?
        };
        if schedule.state == ScheduleState::Completed {
            return Err(AppError::InvalidInput(format!(
                "schedule {schedule_id} is completed and cannot change state"
            )));
        }
        if enabled {
            // Re-enabling restores standing unattended authority.
            self.reauthenticate(
                schedule_id,
                &format!("enable persistent schedule {schedule_id}"),
            )?;
            schedule.state = ScheduleState::Enabled;
            schedule.next_fire_at_ms = schedule
                .next_occurrence_after(now_ms)
                .map_err(|error| AppError::InvalidInput(error.to_string()))?
                .map(|occurrence| occurrence.scheduled_at_ms);
            if schedule.next_fire_at_ms.is_none() {
                schedule.state = ScheduleState::Completed;
            }
        } else {
            schedule.state = ScheduleState::Disabled;
        }
        let guard = self
            .store
            .lock()
            .map_err(|_| AppError::InvalidInput("store lock poisoned".to_owned()))?;
        guard.upsert_schedule(&schedule)?;
        Ok(schedule)
    }

    /// One scheduler tick at `now_ms`: refresh registry/policy from
    /// the store, expire agent queue, fire queued overlap
    /// occurrences whose slot freed, then claim and fire every due
    /// occurrence of every enabled schedule. Execution is
    /// unattended: anything outside the approved scope is denied,
    /// not prompted.
    ///
    /// The refresh is what makes a policy change or an agent/model
    /// removal apply to a long-running daemon without a restart.
    /// If it fails, the tick fails closed — nothing expires, claims
    /// or executes under a possibly stale snapshot — and the
    /// failure is audited and returned in [`TickReport::error`].
    /// Store failures mid-tick and failed occurrences are likewise
    /// reported in `error`, never swallowed.
    pub async fn tick(&mut self, now_ms: i64) -> TickReport {
        let mut report = TickReport::default();
        if let Err(failure) = self.refresh_or_record(now_ms, "refresh") {
            report.error = Some(failure);
            return report;
        }
        let expired = self
            .store
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())
            .and_then(|mut guard| {
                guard
                    .expire_agent_queue(now_ms)
                    .map_err(|error| error.to_string())
            });
        match expired {
            Ok(expired) => report.expired = expired,
            Err(message) => {
                report.error =
                    Some(self.record_scheduler_failure(now_ms, "expire_agent_queue", &message));
                return report;
            }
        }
        for occurrence_id in &report.expired {
            self.audit(
                "schedule_agent_queue_expired",
                occurrence_id,
                &json!({
                    "occurrence_id": occurrence_id,
                    "error_kind": "agent_unavailable",
                    "executed": false,
                    "reason": "main agent did not become available before \
                               the queue TTL expired; request was not executed",
                }),
            );
        }
        self.drain_agent_queue(now_ms, &mut report).await;
        self.fire_queued(now_ms, &mut report).await;
        let schedules = {
            let schedules = self
                .store
                .lock()
                .map_err(|_| "store lock poisoned".to_owned())
                .and_then(|guard| guard.list_schedules().map_err(|error| error.to_string()));
            match schedules {
                Ok(schedules) => schedules,
                Err(message) => {
                    report.error =
                        Some(self.record_scheduler_failure(now_ms, "list_schedules", &message));
                    return report;
                }
            }
        };
        for schedule in schedules {
            if schedule.state != ScheduleState::Enabled {
                continue;
            }
            let Some(next_fire) = schedule.next_fire_at_ms else {
                continue;
            };
            let jitter_probe = Occurrence {
                occurrence_id: format!("{}@{}", schedule.id, next_fire),
                scheduled_at_ms: next_fire,
                local: String::new(),
                dst: None,
            };
            if next_fire + schedule.jitter_ms_for(&jitter_probe) > now_ms {
                continue;
            }
            self.tick_schedule(&schedule, now_ms, &mut report).await;
        }
        self.tick_instances(now_ms, &mut report).await;
        if report.error.is_none() && !report.failed.is_empty() {
            let message = format!("failed occurrences: {}", report.failed.join(", "));
            report.error = Some(self.record_scheduler_failure(now_ms, "execution", &message));
        }
        if report.error.is_none() {
            self.last_audited_failure = None;
        }
        report
    }

    async fn fire_queued(&mut self, now_ms: i64, report: &mut TickReport) {
        let queued = self
            .store
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())
            .and_then(|guard| {
                guard
                    .queued_occurrences()
                    .map_err(|error| error.to_string())
            });
        let queued = match queued {
            Ok(queued) => queued,
            Err(message) => {
                report.error = Some(self.record_scheduler_failure(now_ms, "fire_queued", &message));
                return;
            }
        };
        for record in queued {
            let loaded = self
                .store
                .lock()
                .map_err(|_| "store lock poisoned".to_owned())
                .and_then(|guard| {
                    let schedule = guard
                        .load_schedule(&record.schedule_id)
                        .map_err(|error| error.to_string())?;
                    let running = guard
                        .count_occurrences(&record.schedule_id, &["fired"])
                        .map_err(|error| error.to_string())?;
                    Ok((schedule, running))
                });
            let (schedule, running) = match loaded {
                Ok(loaded) => loaded,
                Err(message) => {
                    report.error =
                        Some(self.record_scheduler_failure(now_ms, "fire_queued", &message));
                    continue;
                }
            };
            let Some(schedule) = schedule else {
                // Queued occurrence whose schedule was deleted: it
                // can never fire, so close it explicitly instead of
                // leaving it queued (and invisible) forever.
                let detail = "schedule deleted before queued occurrence fired";
                let closed = self
                    .store
                    .lock()
                    .map_err(|_| "store lock poisoned".to_owned())
                    .and_then(|guard| {
                        guard
                            .update_occurrence(
                                &record.occurrence_id,
                                "failed",
                                Some(detail),
                                Some(now_ms),
                            )
                            .map_err(|error| error.to_string())
                    });
                if let Err(message) = closed {
                    report.error =
                        Some(self.record_scheduler_failure(now_ms, "fire_queued", &message));
                }
                report.failed.push(record.occurrence_id.clone());
                continue;
            };
            if running > 0 {
                continue;
            }
            let claimed = self
                .store
                .lock()
                .map_err(|_| "store lock poisoned".to_owned())
                .and_then(|guard| {
                    guard
                        .update_occurrence(&record.occurrence_id, "fired", None, None)
                        .map_err(|error| error.to_string())
                });
            if let Err(message) = claimed {
                // The claim state is unknown; executing anyway
                // could double-fire, so fail closed for this one.
                report.error = Some(self.record_scheduler_failure(now_ms, "fire_queued", &message));
                continue;
            }
            self.execute_occurrence(&schedule, &record, now_ms, report)
                .await;
        }
    }

    #[allow(clippy::too_many_lines)] // claim + audit + fire in one place
    async fn tick_schedule(&mut self, schedule: &Schedule, now_ms: i64, report: &mut TickReport) {
        let Some(next_fire) = schedule.next_fire_at_ms else {
            return;
        };
        // Plan from just before the earliest un-fired occurrence.
        let plan = match plan_missed(schedule, next_fire - 1, now_ms) {
            Ok(plan) => plan,
            Err(error) => {
                if let Some(message) = self.mark_broken(schedule, &error.to_string()) {
                    report.error =
                        Some(self.record_scheduler_failure(now_ms, "mark_broken", &message));
                }
                report.failed.push(schedule.id.clone());
                return;
            }
        };
        let counts = self
            .store
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())
            .and_then(|guard| {
                let running = guard
                    .count_occurrences(&schedule.id, &["fired"])
                    .map_err(|error| error.to_string())?;
                let queued = guard
                    .count_occurrences(&schedule.id, &["queued"])
                    .map_err(|error| error.to_string())?;
                Ok((running, queued > 0))
            });
        let (running, already_queued) = match counts {
            Ok(counts) => counts,
            Err(message) => {
                report.error =
                    Some(self.record_scheduler_failure(now_ms, "tick_schedule", &message));
                return;
            }
        };
        let mut records: Vec<OccurrenceRecord> = Vec::new();
        let mut to_fire: Vec<OccurrenceRecord> = Vec::new();
        for occurrence in &plan.skipped {
            records.push(Self::occurrence_record(
                schedule,
                occurrence,
                "skipped",
                now_ms,
                Some(format!(
                    "missed-run policy {:?}; {} skipped in total",
                    schedule.missed_policy, plan.skipped_total
                )),
            ));
            report.skipped.push(occurrence.occurrence_id.clone());
        }
        let mut running_now = usize::try_from(running).unwrap_or(0);
        let mut queued_now = already_queued;
        for occurrence in &plan.fire {
            let decision = overlap_decision(schedule.overlap_policy, running_now, queued_now);
            match decision {
                OverlapDecision::Fire => {
                    let record =
                        Self::occurrence_record(schedule, occurrence, "fired", now_ms, None);
                    records.push(record.clone());
                    to_fire.push(record);
                    running_now += 1;
                }
                OverlapDecision::Queue => {
                    let record =
                        Self::occurrence_record(schedule, occurrence, "queued", now_ms, None);
                    records.push(record);
                    report.queued.push(occurrence.occurrence_id.clone());
                    queued_now = true;
                }
                OverlapDecision::Skip => {
                    records.push(Self::occurrence_record(
                        schedule,
                        occurrence,
                        "overlap_skipped",
                        now_ms,
                        Some("overlap policy".to_owned()),
                    ));
                    report.skipped.push(occurrence.occurrence_id.clone());
                }
            }
        }
        let new_next = plan.next.as_ref().map(|o| o.scheduled_at_ms);
        let new_state = if new_next.is_none() {
            ScheduleState::Completed
        } else {
            ScheduleState::Enabled
        };
        let mut updated = schedule.clone();
        updated.next_fire_at_ms = new_next;
        updated.state = new_state;
        let claimed = self
            .store
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())
            .and_then(|mut guard| {
                guard
                    .claim_occurrences(
                        &schedule.id,
                        Some(next_fire),
                        &records,
                        new_next,
                        new_state,
                        &updated,
                    )
                    .map_err(|error| error.to_string())
            });
        let inserted = match claimed {
            Ok(inserted) => inserted,
            Err(message) => {
                // A claim failure is not "another tick won": the
                // occurrences were not claimed and must not fire,
                // and the failure must be visible.
                report.error =
                    Some(self.record_scheduler_failure(now_ms, "claim_occurrences", &message));
                return;
            }
        };
        let Some(inserted) = inserted else {
            // Another tick claimed this window; firing again would
            // duplicate occurrences.
            return;
        };
        for record in &records {
            self.audit(
                "schedule_occurrence",
                &record.occurrence_id,
                &json!({
                    "occurrence_id": record.occurrence_id,
                    "schedule_id": record.schedule_id,
                    "scheduled_at_ms": record.scheduled_at_ms,
                    "status": record.status,
                    "missed": record.missed,
                    "dst": record.dst_mark,
                    "jitter_ms": record.jitter_ms,
                    "trigger": "schedule",
                }),
            );
        }
        for record in to_fire {
            // Only newly inserted fire records execute; a pre-existing
            // occurrence id is never re-fired.
            if inserted.contains(&record.occurrence_id) {
                self.execute_occurrence(schedule, &record, now_ms, report)
                    .await;
            }
        }
    }

    fn occurrence_record(
        schedule: &Schedule,
        occurrence: &Occurrence,
        status: &str,
        now_ms: i64,
        detail: Option<String>,
    ) -> OccurrenceRecord {
        OccurrenceRecord {
            occurrence_id: occurrence.occurrence_id.clone(),
            schedule_id: schedule.id.clone(),
            scheduled_at_ms: occurrence.scheduled_at_ms,
            status: status.to_owned(),
            missed: occurrence.scheduled_at_ms < now_ms - MISSED_GRACE_MS,
            dst_mark: occurrence.dst.map(|mark| mark.as_str().to_owned()),
            jitter_ms: schedule.jitter_ms_for(occurrence),
            detail,
            created_at_ms: now_ms,
            finished_at_ms: if status == "skipped" || status == "overlap_skipped" {
                Some(now_ms)
            } else {
                None
            },
        }
    }

    /// Marks a schedule broken and audits it. Returns the store
    /// failure when the broken state could not be persisted, so
    /// the caller can surface it instead of assuming it stuck.
    fn mark_broken(&self, schedule: &Schedule, reason: &str) -> Option<String> {
        let mut broken = schedule.clone();
        broken.state = ScheduleState::Broken;
        let persisted = self
            .store
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())
            .and_then(|guard| {
                guard
                    .upsert_schedule(&broken)
                    .map_err(|error| error.to_string())
            });
        self.audit(
            "schedule_broken",
            &schedule.id,
            &json!({
                "schedule_id": schedule.id,
                "reason": crate::terminal::sanitize_bounded(reason, 1024),
            }),
        );
        persisted.err()
    }

    async fn execute_occurrence(
        &mut self,
        schedule: &Schedule,
        record: &OccurrenceRecord,
        now_ms: i64,
        report: &mut TickReport,
    ) {
        report.fired.push(record.occurrence_id.clone());
        let outcome: Result<OccurrenceOutcome, (ErrorKind, String)> = match &schedule.target {
            ScheduleTarget::Workflow {
                workflow_id,
                version,
                input,
            } => {
                self.run_scheduled_workflow(
                    schedule,
                    record,
                    workflow_id,
                    version.as_deref(),
                    input,
                )
                .await
            }
            ScheduleTarget::Capability {
                capability_id,
                major_version,
                input,
            } => {
                self.run_scheduled_capability(
                    schedule,
                    record,
                    capability_id,
                    *major_version,
                    input,
                )
                .await
            }
            ScheduleTarget::MainAgent {
                task,
                budget,
                on_unavailable,
                queue_ttl_seconds,
                fallback_agent_id,
            } => {
                self.run_scheduled_main_agent(
                    record,
                    task,
                    *budget,
                    *on_unavailable,
                    *queue_ttl_seconds,
                    fallback_agent_id.as_deref(),
                    now_ms,
                    report,
                )
                .await
            }
        };
        let (status, detail, terminal) = match &outcome {
            Ok(outcome) => (
                outcome.status.clone(),
                outcome.detail.clone(),
                outcome.terminal,
            ),
            Err((kind, message)) => {
                report.failed.push(record.occurrence_id.clone());
                let status = if *kind == ErrorKind::AgentUnavailable {
                    "agent_unavailable"
                } else {
                    "failed"
                };
                (
                    status.to_owned(),
                    Some(format!("{}: {message}", kind.as_str())),
                    true,
                )
            }
        };
        let recorded = self
            .store
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())
            .and_then(|guard| {
                guard
                    .update_occurrence(
                        &record.occurrence_id,
                        &status,
                        detail.as_deref(),
                        // A queued main-agent request is not finished:
                        // no finish instant, so nothing downstream can
                        // read it as done.
                        terminal.then(now_unix_ms),
                    )
                    .map_err(|error| error.to_string())
            });
        if let Err(message) = recorded {
            report.error =
                Some(self.record_scheduler_failure(now_ms, "record_occurrence", &message));
        }
        if terminal {
            self.audit(
                "schedule_occurrence_finished",
                &record.occurrence_id,
                &json!({
                    "occurrence_id": record.occurrence_id,
                    "status": status,
                    "detail": detail,
                    "missed": record.missed,
                }),
            );
        } else {
            self.audit(
                "schedule_agent_queue_queued",
                &record.occurrence_id,
                &json!({
                    "occurrence_id": record.occurrence_id,
                    "schedule_id": record.schedule_id,
                    "status": status,
                    "detail": detail,
                    "executed": false,
                    "trigger": "schedule",
                }),
            );
        }
    }

    /// Designated main agent, else the schedule's explicit fallback,
    /// else the designation fallback inside `resolve_main` — but only
    /// when this process can actually route `agent.run` to it (its
    /// offer is in the registry snapshot). An agent registered after
    /// this process opened counts as unavailable here: the request
    /// queues (or stays queued) instead of being claimed and failing
    /// terminally on routing, and a refreshed/restarted process
    /// drains it.
    fn resolve_main_or_fallback(&self, fallback_agent_id: Option<&str>) -> Option<AgentManifest> {
        let manifest = match self.agents.resolve_main() {
            Ok(manifest) => Some(manifest),
            Err(_) => fallback_agent_id.and_then(|fallback_id| {
                self.agents
                    .registry()
                    .ok()
                    .and_then(|registry| registry.get(fallback_id).cloned())
                    .filter(|manifest| manifest.enabled)
            }),
        }?;
        let provider_id = format!("agent-{}", manifest.id);
        let routable = CapabilityId::parse("agent.run").is_ok_and(|capability| {
            self.snapshot
                .offers_for(&capability)
                .iter()
                .any(|offer| offer.provider_id.as_str() == provider_id)
        });
        routable.then_some(manifest)
    }

    /// Executes one main-agent request through the executor with the
    /// schedule's recorded identity: user principal, root chain,
    /// `schedule` trigger, correlation/idempotency keyed by the
    /// occurrence, and the recorded budget. Shared by the immediate
    /// fire path and queue draining so a drained request runs exactly
    /// as it would have at fire time.
    async fn execute_main_agent(
        &self,
        occurrence_id: &str,
        manifest: &AgentManifest,
        task: &str,
        budget: AgentBudget,
    ) -> Result<(), (ErrorKind, String)> {
        let executor = make_executor(
            &self.store,
            self.host.clone(),
            Some(Arc::clone(&self.agents)),
            Arc::new(DenyApprover) as Arc<dyn Approver>,
            self.snapshot.clone(),
            self.policy.clone(),
        );
        let mut request = veytron_runtime::ExecutionRequest::new(
            uuid::Uuid::now_v7().to_string(),
            format!("schedule:{occurrence_id}"),
            CapabilityId::parse("agent.run")
                .map_err(|error| (ErrorKind::InvalidInput, error.to_string()))?,
            json!({
                "agent": manifest.id,
                "task": task,
                "budget": {
                    "max_tokens": budget.max_tokens,
                    "max_cost_micros": budget.max_cost_micros,
                    "max_steps": u32::try_from(budget.max_steps).unwrap_or(u32::MAX),
                    "max_time_ms": budget.max_wall_time_ms,
                },
            }),
            Principal::user(),
            PrincipalChain::root(),
            TriggerSource::Schedule,
        );
        let provider_id = format!("agent-{}", manifest.id);
        request.constraints.preferred_provider_id =
            veytron_core::ProviderId::new(provider_id.clone()).ok();
        request.constraints.required_provider_id =
            veytron_core::ProviderId::new(provider_id.clone()).ok();
        // Standing authority: creating the schedule was an explicit,
        // OS-re-authenticated user act fixing this exact task, budget
        // and agent (the queue record preserves all three), so it
        // satisfies an `ask` decision for this provider exactly like
        // a registered workflow's approved scope. A `deny` decision
        // is never satisfied, and the inner agent loop still runs
        // under its own manifest/budget/policy checks.
        request.scope_approved = true;
        request.scope_provider_id = Some(provider_id);
        request.deadline = std::time::Duration::from_secs(300);
        request.idempotency_key = Some(format!("schedule:{occurrence_id}"));
        executor
            .execute(
                &self.snapshot,
                &self.policy,
                request,
                CancellationToken::new(),
            )
            .await
            .map(|_| ())
            .map_err(|error| (error.kind, error.message))
    }

    /// Drains the main-agent queue: every queued request still inside
    /// its TTL whose agent (designated main or its recorded explicit
    /// fallback) is available again is claimed atomically and really
    /// executed with its recorded task/budget; the outcome closes the
    /// queue row and the occurrence and is audited. Requests whose
    /// agent is still unavailable stay queued untouched — expiry, not
    /// a silent drop or a fake completion, is their only other exit.
    /// A request another tick claimed or expired first is skipped:
    /// the claim is the exactly-once gate.
    async fn drain_agent_queue(&self, now_ms: i64, report: &mut TickReport) {
        let queued = {
            let Ok(guard) = self.store.lock() else {
                return;
            };
            guard.queued_agent_requests(now_ms).unwrap_or_default()
        };
        for record in queued {
            let Some(manifest) = self.resolve_main_or_fallback(record.fallback_agent_id.as_deref())
            else {
                continue;
            };
            let claimed = {
                let Ok(mut guard) = self.store.lock() else {
                    return;
                };
                guard
                    .claim_agent_request(&record.occurrence_id, now_ms)
                    .unwrap_or(false)
            };
            if !claimed {
                continue;
            }
            self.audit(
                "schedule_agent_queue_claimed",
                &record.occurrence_id,
                &json!({
                    "occurrence_id": record.occurrence_id,
                    "schedule_id": record.schedule_id,
                    "agent_id": manifest.id,
                    "trigger": "schedule",
                }),
            );
            // The recorded budget is authoritative; an unreadable or
            // zero-ceiling budget fails the claimed request explicitly
            // instead of executing unbounded or re-queueing forever.
            let outcome = match serde_json::from_str::<AgentBudget>(&record.budget_json)
                .map_err(|error| {
                    (
                        ErrorKind::InvalidInput,
                        format!("recorded agent budget is unreadable: {error}"),
                    )
                })
                .and_then(|budget| {
                    budget.validate().map_err(|error| {
                        (
                            ErrorKind::InvalidInput,
                            format!("recorded agent budget is invalid: {error}"),
                        )
                    })?;
                    Ok(budget)
                }) {
                Ok(budget) => {
                    self.execute_main_agent(&record.occurrence_id, &manifest, &record.task, budget)
                        .await
                }
                Err(error) => Err(error),
            };
            let (queue_status, occurrence_status, detail) = match &outcome {
                Ok(()) => ("completed", "completed", None),
                Err((kind, message)) => {
                    report.failed.push(record.occurrence_id.clone());
                    let status = if *kind == ErrorKind::AgentUnavailable {
                        "agent_unavailable"
                    } else {
                        "failed"
                    };
                    (
                        "failed",
                        status,
                        Some(format!("{}: {message}", kind.as_str())),
                    )
                }
            };
            let recorded = {
                let Ok(mut guard) = self.store.lock() else {
                    return;
                };
                guard
                    .finish_agent_request(
                        &record.occurrence_id,
                        queue_status,
                        occurrence_status,
                        detail.as_deref(),
                        now_unix_ms(),
                    )
                    .unwrap_or(false)
            };
            if recorded && outcome.is_ok() {
                report.agent_executed.push(record.occurrence_id.clone());
            }
            self.audit(
                "schedule_agent_queue_finished",
                &record.occurrence_id,
                &json!({
                    "occurrence_id": record.occurrence_id,
                    "schedule_id": record.schedule_id,
                    "agent_id": manifest.id,
                    "status": occurrence_status,
                    "detail": detail,
                    "executed": outcome.is_ok(),
                    "recorded": recorded,
                    "trigger": "schedule",
                }),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_scheduled_main_agent(
        &self,
        record: &OccurrenceRecord,
        task: &str,
        budget: AgentBudget,
        on_unavailable: OnUnavailable,
        queue_ttl_seconds: Option<u64>,
        fallback_agent_id: Option<&str>,
        now_ms: i64,
        report: &mut TickReport,
    ) -> Result<OccurrenceOutcome, (ErrorKind, String)> {
        // Zero available main agents queues or fails explicitly;
        // deterministic schedules are unaffected.
        let Some(manifest) = self.resolve_main_or_fallback(fallback_agent_id) else {
            return match on_unavailable {
                OnUnavailable::Fail => Err((
                    ErrorKind::AgentUnavailable,
                    "no main agent designated or available".to_owned(),
                )),
                OnUnavailable::Queue => {
                    let ttl_ms = i64::try_from(queue_ttl_seconds.unwrap_or(0))
                        .unwrap_or(0)
                        .saturating_mul(1000);
                    let expires_at_ms = now_ms.saturating_add(ttl_ms);
                    let budget_json = serde_json::to_string(&budget)
                        .map_err(|error| (ErrorKind::Internal, format!("agent budget: {error}")))?;
                    {
                        let Ok(guard) = self.store.lock() else {
                            return Err((ErrorKind::Internal, "store lock poisoned".into()));
                        };
                        let inserted = guard
                            .enqueue_agent_request(&AgentQueueRecord {
                                occurrence_id: record.occurrence_id.clone(),
                                schedule_id: record.schedule_id.clone(),
                                task: task.to_owned(),
                                budget_json,
                                fallback_agent_id: fallback_agent_id.map(str::to_owned),
                                status: "queued".to_owned(),
                                expires_at_ms,
                            })
                            .map_err(|error| (ErrorKind::Internal, error.to_string()))?;
                        if !inserted {
                            // A duplicate is only a queued outcome when
                            // the existing request really is still
                            // queued; anything else (already executed,
                            // failed, expired) must not be reported as
                            // waiting — and never as success.
                            match guard.agent_queue_record(&record.occurrence_id) {
                                Ok(Some(existing)) if existing.status == "queued" => {}
                                Ok(Some(existing)) => {
                                    return Err((
                                        ErrorKind::Conflict,
                                        format!(
                                            "agent request for {} already {}",
                                            record.occurrence_id, existing.status
                                        ),
                                    ));
                                }
                                Ok(None) => {
                                    return Err((
                                        ErrorKind::Internal,
                                        "agent queue insert was ignored but no request exists"
                                            .to_owned(),
                                    ));
                                }
                                Err(error) => {
                                    return Err((ErrorKind::Internal, error.to_string()));
                                }
                            }
                        }
                    }
                    report.agent_queued.push(record.occurrence_id.clone());
                    Ok(OccurrenceOutcome {
                        status: "queued_agent".to_owned(),
                        detail: Some(format!(
                            "agent_unavailable: queued until the main agent returns \
                             or the queue TTL expires at {expires_at_ms}; not executed"
                        )),
                        terminal: false,
                    })
                }
            };
        };
        self.execute_main_agent(&record.occurrence_id, &manifest, task, budget)
            .await
            .map(|()| OccurrenceOutcome::terminal("completed"))
    }

    async fn run_scheduled_workflow(
        &self,
        schedule: &Schedule,
        record: &OccurrenceRecord,
        workflow_id: &str,
        version: Option<&str>,
        input: &Value,
    ) -> Result<OccurrenceOutcome, (ErrorKind, String)> {
        let workflow = self.load_workflow(workflow_id, version).map_err(|error| {
            // Deleted target: schedule goes broken, never silently runs.
            let mut message = error.to_string();
            if let Some(persist_error) = self.mark_broken(schedule, &message) {
                message = format!("{message}; marking schedule broken failed: {persist_error}");
            }
            (ErrorKind::NotFound, message)
        })?;
        let mut run_input = input.clone();
        // Inject run.date from the scheduled local date when the
        // workflow declares it and the schedule input does not set it.
        if run_input.get("date").is_none()
            && workflow
                .definition
                .run_input_schema
                .get("properties")
                .and_then(|properties| properties.get("date"))
                .is_some()
        {
            let timezone = match &schedule.kind {
                ScheduleKind::Cron { timezone, .. } | ScheduleKind::Once { timezone, .. } => {
                    timezone.clone()
                }
                ScheduleKind::Interval { .. } => "Asia/Tehran".to_owned(),
            };
            if let Ok(date) = local_date(&timezone, record.scheduled_at_ms)
                && let Some(object) = run_input.as_object_mut()
            {
                object.insert("date".to_owned(), Value::String(date));
            }
        }
        let correlation_id = format!("schedule:{}", record.occurrence_id);
        let run = self
            .engine(true)
            .start_run(
                uuid::Uuid::now_v7().to_string(),
                correlation_id,
                workflow,
                run_input,
                TriggerSource::Schedule,
                Some(record.occurrence_id.clone()),
                Some(schedule.id.clone()),
            )
            .await
            .map_err(|error| match error {
                WorkflowError::Journal(message) => (ErrorKind::Conflict, message),
                WorkflowError::Run { kind, message } => (kind, message),
                WorkflowError::Validation(issues) => {
                    (ErrorKind::InvalidInput, format!("{issues:?}"))
                }
            })?;
        match run.state {
            RunState::Succeeded => Ok(OccurrenceOutcome::terminal("completed")),
            RunState::Compensated => Ok(OccurrenceOutcome::terminal("compensated")),
            RunState::Waiting => Ok(OccurrenceOutcome::terminal("waiting")),
            _ => Err((
                ErrorKind::Internal,
                format!("workflow run {} ended {}", run.run_id, run.state.as_str()),
            )),
        }
    }

    async fn run_scheduled_capability(
        &self,
        _schedule: &Schedule,
        record: &OccurrenceRecord,
        capability_id: &str,
        major_version: u64,
        input: &Value,
    ) -> Result<OccurrenceOutcome, (ErrorKind, String)> {
        let parsed = CapabilityId::parse(capability_id)
            .map_err(|error| (ErrorKind::InvalidInput, error.to_string()))?;
        let executor = make_executor(
            &self.store,
            self.host.clone(),
            Some(Arc::clone(&self.agents)),
            Arc::new(DenyApprover) as Arc<dyn Approver>,
            self.snapshot.clone(),
            self.policy.clone(),
        );
        let mut request = veytron_runtime::ExecutionRequest::new(
            uuid::Uuid::now_v7().to_string(),
            format!("schedule:{}", record.occurrence_id),
            parsed,
            input.clone(),
            Principal::user(),
            PrincipalChain::root(),
            TriggerSource::Schedule,
        );
        request.major_version = major_version;
        request.idempotency_key = Some(format!("schedule:{}", record.occurrence_id));
        executor
            .execute(
                &self.snapshot,
                &self.policy,
                request,
                CancellationToken::new(),
            )
            .await
            .map(|_| OccurrenceOutcome::terminal("completed"))
            .map_err(|error| (error.kind, error.message))
    }

    /// Authoring service over this store. With no injected chat, the
    /// real path is used: designated main agent when present, else a
    /// direct `llm.chat` call, else `model_unavailable` while
    /// deterministic workflows keep running.
    #[must_use]
    pub fn authoring(
        &self,
        chat: Option<Arc<dyn LlmChat>>,
    ) -> AuthoringService<StoreWorkflowStore> {
        let chat = chat.or_else(|| {
            let _executor = make_executor(
                &self.store,
                self.host.clone(),
                Some(Arc::clone(&self.agents)),
                Arc::clone(&self.approver),
                self.snapshot.clone(),
                self.policy.clone(),
            );
            Some(self.agents.authoring_chat())
        });
        AuthoringService::new(chat, Arc::new(StoreWorkflowStore(Arc::clone(&self.store))))
    }

    /// Reconciles occurrences claimed before a crash: terminal runs
    /// close their occurrence, occurrences with no run are marked
    /// failed explicitly and never re-fired (exactly-once). Call at
    /// daemon startup under the daemon lock, after resuming runs.
    /// Store failures are reported and audited, never swallowed.
    #[must_use]
    pub fn reconcile_occurrences(&mut self) -> ReconcileReport {
        let mut report = ReconcileReport::default();
        let unfinished = self
            .store
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())
            .and_then(|guard| {
                guard
                    .unfinished_occurrences()
                    .map_err(|error| error.to_string())
            });
        let unfinished = match unfinished {
            Ok(unfinished) => unfinished,
            Err(message) => {
                report.error =
                    Some(self.record_scheduler_failure(now_unix_ms(), "reconcile", &message));
                return report;
            }
        };
        for record in unfinished {
            let run = self
                .store
                .lock()
                .map_err(|_| "store lock poisoned".to_owned())
                .and_then(|guard| {
                    guard
                        .run_for_occurrence(&record.occurrence_id)
                        .map_err(|error| error.to_string())
                });
            let run = match run {
                Ok(run) => run,
                Err(message) => {
                    report.error =
                        Some(self.record_scheduler_failure(now_unix_ms(), "reconcile", &message));
                    continue;
                }
            };
            let (status, detail) = match &run {
                Some(run) if run.state == RunState::Succeeded => {
                    ("completed", "reconciled after restart".to_owned())
                }
                Some(run) if run.state.is_terminal() => (
                    "failed",
                    format!("run ended {}; reconciled after restart", run.state.as_str()),
                ),
                Some(_) => continue,
                None => (
                    "failed",
                    "crash after claim before run creation; not re-fired".to_owned(),
                ),
            };
            let mut queue_closed = false;
            let closed = self
                .store
                .lock()
                .map_err(|_| "store lock poisoned".to_owned())
                .and_then(|mut guard| {
                    guard
                        .update_occurrence(
                            &record.occurrence_id,
                            status,
                            Some(&detail),
                            Some(now_unix_ms()),
                        )
                        .map_err(|error| error.to_string())?;
                    // A main-agent request claimed before the crash
                    // closes with the same outcome instead of staying
                    // `claimed` forever; never re-executed.
                    queue_closed = guard
                        .finish_agent_request(
                            &record.occurrence_id,
                            if status == "completed" {
                                "completed"
                            } else {
                                "failed"
                            },
                            status,
                            Some(&detail),
                            now_unix_ms(),
                        )
                        .unwrap_or(false);
                    Ok(())
                });
            match closed {
                Ok(()) => report.reconciled += 1,
                Err(message) => {
                    report.error =
                        Some(self.record_scheduler_failure(now_unix_ms(), "reconcile", &message));
                }
            }
            if queue_closed {
                self.audit(
                    "schedule_agent_queue_finished",
                    &record.occurrence_id,
                    &json!({
                        "occurrence_id": record.occurrence_id,
                        "schedule_id": record.schedule_id,
                        "status": status,
                        "detail": detail,
                        "executed": status == "completed",
                        "recorded": true,
                        "reconciled": true,
                        "trigger": "schedule",
                    }),
                );
            }
        }
        if report.error.is_none() {
            self.last_audited_failure = None;
        }
        report
    }

    /// Earliest next fire across enabled schedules (daemon sleep bound).
    #[must_use]
    pub fn next_wake_ms(&self) -> Option<i64> {
        let guard = self.store.lock().ok()?;
        guard
            .list_schedules()
            .ok()?
            .iter()
            .filter(|schedule| schedule.state == ScheduleState::Enabled)
            .filter_map(|schedule| {
                schedule.next_fire_at_ms.map(|next| {
                    let probe = Occurrence {
                        occurrence_id: format!("{}@{}", schedule.id, next),
                        scheduled_at_ms: next,
                        local: String::new(),
                        dst: None,
                    };
                    next + schedule.jitter_ms_for(&probe)
                })
            })
            .min()
    }
}

fn workflow_error(error: WorkflowError) -> AppError {
    match error {
        WorkflowError::Validation(issues) => AppError::InvalidInput(format!("{issues:?}")),
        WorkflowError::Run { kind, message } => AppError::Execution { kind, message },
        WorkflowError::Journal(message) => AppError::InvalidInput(message),
    }
}

/// Daily-report workflow definition: activity read -> optional MCP note
/// step -> report generation -> scoped file write with compensation.
#[must_use]
pub fn daily_report_definition(
    report_dir: &str,
    timezone: &str,
    mcp_capability: Option<&str>,
) -> WorkflowDefinition {
    let mut steps = vec![json!({
        "id": "read-sessions", "kind": "capability",
        "capability_id": "activity.session.read", "major_version": 1,
        "input": {"date": {"ref": "run.date"}, "timezone": timezone}
    })];
    let mut generate_input = json!({
        "date": {"ref": "run.date"},
        "sessions": {"ref": "steps.read-sessions.output.sessions"}
    });
    if let Some(capability) = mcp_capability {
        steps.push(json!({
            "id": "mcp-note", "kind": "capability",
            "capability_id": capability, "major_version": 1,
            "input": {"text": {"template": "daily-report {date}",
                               "vars": {"date": {"ref": "run.date"}}}}
        }));
        generate_input["note"] = json!({"ref": "steps.mcp-note.output"});
    }
    steps.push(json!({
        "id": "generate", "kind": "capability",
        "capability_id": "report.daily.generate", "major_version": 1,
        "input": generate_input
    }));
    steps.push(json!({
        "id": "write", "kind": "capability",
        "capability_id": "file.text.write", "major_version": 1,
        "input": {
            "path": {"template": format!("{report_dir}/{{date}}.md"),
                     "vars": {"date": {"ref": "run.date"}}},
            "content": {"ref": "steps.generate.output.markdown"}
        },
        "on_failure": "compensate",
        "compensate": {
            "capability_id": "file.text.delete", "major_version": 1,
            "input": {"path": {"ref": "steps.write.input.path"}},
            "precondition": "created_by_this_step"
        }
    }));
    serde_json::from_value(json!({
        "id": "daily-report",
        "version": "1.0.0",
        "title": "Daily report",
        "run_input_schema": {
            "type": "object",
            "properties": {"date": {"type": "string"}},
            "required": ["date"],
            "additionalProperties": false
        },
        "steps": steps
    }))
    .unwrap_or_else(|_| WorkflowDefinition {
        id: "daily-report".to_owned(),
        version: semver::Version::new(1, 0, 0),
        title: "Daily report".to_owned(),
        run_input_schema: json!({"type": "object"}),
        run_cap_ms: veytron_runtime::DEFAULT_RUN_CAP_MS,
        steps: Vec::new(),
    })
}

/// Daily-report schedule: workdays (Sat-Wed) 18:30 in `timezone`,
/// `run_once` missed policy, `queue` overlap (scheduler.md §9).
#[must_use]
pub fn daily_report_schedule(timezone: &str) -> Schedule {
    Schedule {
        id: "daily-report".to_owned(),
        owner_id: crate::store::LOCAL_OWNER.to_owned(),
        device_id: crate::store::LOCAL_DEVICE.to_owned(),
        kind: ScheduleKind::Cron {
            expression: "30 18 * * 6,0,1,2,3".to_owned(),
            timezone: timezone.to_owned(),
        },
        target: ScheduleTarget::Workflow {
            workflow_id: "daily-report".to_owned(),
            version: None,
            input: json!({}),
        },
        missed_policy: veytron_runtime::MissedPolicy::RunOnce,
        overlap_policy: veytron_runtime::OverlapPolicy::Queue,
        dst_gap_policy: veytron_runtime::DstGapPolicy::Skip,
        dst_fold_policy: veytron_runtime::DstFoldPolicy::First,
        jitter_seconds: 0,
        state: ScheduleState::Enabled,
        next_fire_at_ms: None,
    }
}

/// Serializable summary of a run for CLI output.
#[derive(Debug, Serialize, Deserialize)]
pub struct RunSummary {
    /// Run id.
    pub run_id: String,
    /// Workflow id and pinned version.
    pub workflow: String,
    /// Run state.
    pub state: String,
    /// Correlation id.
    pub correlation_id: String,
    /// Model cost of execution, micro-units (0 when deterministic).
    pub model_cost_micros: u64,
    /// Step states by id.
    pub steps: Vec<Value>,
    /// Report lines.
    pub report: Vec<String>,
}

/// Summarizes a run record.
#[must_use]
pub fn summarize_run(run: &RunRecord) -> RunSummary {
    RunSummary {
        run_id: run.run_id.clone(),
        workflow: format!(
            "{}@{}",
            run.workflow.definition.id, run.workflow.definition.version
        ),
        state: run.state.as_str().to_owned(),
        correlation_id: run.correlation_id.clone(),
        model_cost_micros: run.model_cost_micros,
        steps: run
            .steps
            .values()
            .map(|step| {
                json!({
                    "step_id": step.step_id,
                    "state": step.state.as_str(),
                    "non_deterministic": step.non_deterministic,
                    "error_kind": step.error_kind.map(veytron_core::ErrorKind::as_str),
                    "detail": step.detail,
                })
            })
            .collect(),
        report: run.report.clone(),
    }
}
