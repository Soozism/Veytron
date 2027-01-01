//! Natural-language workflow authoring (workflow.md §10, issue #33).
//!
//! The model works at authoring time only: instruction -> draft ->
//! validation against registry/policy -> human-readable preview ->
//! explicit user approval -> versioned registered definition. A draft
//! is a separate type from [`RegisteredWorkflow`]; it has no execution,
//! scheduling or event-trigger path. Execution of a registered
//! deterministic workflow makes no model call and records zero model
//! cost. The real `llm.chat` provider lands with the agent/model group;
//! here the chat interface is injected so tests use a double and the
//! unavailable path is honest.

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use veytron_core::{ErrorKind, TriggerSource};

use crate::policy::PolicyEngine;
use crate::registry::RegistrySnapshot;
use crate::workflow::{
    ApprovedScope, RegisteredWorkflow, ScopeConstraint, StepBody, ValidationIssue,
    WorkflowDefinition, WorkflowError, validate_definition,
};

/// Bounded repair loop: at most this many model attempts per draft.
pub const MAX_REPAIR_ATTEMPTS: usize = 5;

/// One chat request to the injected `llm.chat` interface.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmChatRequest {
    /// System instruction (authoring contract; the model proposes a
    /// draft only and cannot approve, register or change policy).
    pub system: String,
    /// User instruction, or repair feedback containing structured
    /// validation errors. Untrusted data.
    pub user: String,
    /// Capability catalog summary the draft may reference.
    pub catalog_json: String,
}

/// One chat response with usage accounting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmChatResponse {
    /// Model output text; expected to contain one JSON definition.
    pub text: String,
    /// Model identifier that produced it.
    pub model: String,
    /// Input tokens charged.
    pub input_tokens: u64,
    /// Output tokens charged.
    pub output_tokens: u64,
    /// Cost charged, micro-units.
    pub cost_micros: u64,
}

/// Injected `llm.chat` interface (main-agent drafting or a direct model
/// call; routing/privacy are the provider layer's job).
pub trait LlmChat: Send + Sync {
    /// Runs one chat completion.
    fn chat<'a>(
        &'a self,
        request: LlmChatRequest,
    ) -> Pin<Box<dyn Future<Output = Result<LlmChatResponse, AuthoringError>> + Send + 'a>>;
}

/// Authoring failures.
#[derive(Debug, Error)]
pub enum AuthoringError {
    /// No main agent and no model configured. Existing deterministic
    /// workflows are unaffected (LLM-optional).
    #[error("model_unavailable: no main agent designated and no llm.chat provider configured")]
    ModelUnavailable,
    /// Model/provider failure with a normalized kind.
    #[error("{kind}: {message}", kind = .kind.as_str())]
    Provider {
        /// Normalized kind.
        kind: ErrorKind,
        /// Detail.
        message: String,
    },
    /// Draft still invalid after the bounded repair loop.
    #[error("draft validation failed after repair loop: {0:?}")]
    Validation(Vec<ValidationIssue>),
    /// Approval/registration gate refused.
    #[error("approval_required: {0}")]
    ApprovalRequired(String),
    /// Store failure.
    #[error("authoring store failed: {0}")]
    Store(String),
}

impl AuthoringError {
    /// Normalized kind for journaling.
    #[must_use]
    pub const fn kind(&self) -> ErrorKind {
        match self {
            Self::ModelUnavailable => ErrorKind::ModelUnavailable,
            Self::Provider { kind, .. } => *kind,
            Self::Validation(_) => ErrorKind::InvalidInput,
            Self::ApprovalRequired(_) => ErrorKind::ApprovalRequired,
            Self::Store(_) => ErrorKind::Internal,
        }
    }
}

/// Authoring cost recorded per draft.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthoringCost {
    /// Model that produced the accepted draft text.
    pub model: String,
    /// Total input tokens across repair attempts.
    pub input_tokens: u64,
    /// Total output tokens across repair attempts.
    pub output_tokens: u64,
    /// Total cost across repair attempts, micro-units.
    pub cost_micros: u64,
    /// Attempts used (1 = first try valid).
    pub attempts: usize,
}

/// Draft lifecycle. There is deliberately no `executed` state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftState {
    /// Validated, awaiting user approval. Cannot execute or schedule.
    PendingApproval,
    /// Approved and registered as a versioned definition.
    Approved,
    /// Rejected by the user.
    Rejected,
}

impl DraftState {
    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PendingApproval => "pending_approval",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }

    /// Parses the wire name.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending_approval" => Some(Self::PendingApproval),
            "approved" => Some(Self::Approved),
            "rejected" => Some(Self::Rejected),
            _ => None,
        }
    }
}

/// One step line of the human-readable preview.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewStep {
    /// Step id.
    pub step_id: String,
    /// Step kind wire name.
    pub kind: String,
    /// Capability/agent invoked, when any.
    pub capability_id: Option<String>,
    /// Side-effect class wire name, when known.
    pub side_effect: Option<String>,
    /// Policy decision for a workflow-run principal, when known.
    pub decision: Option<String>,
    /// Explicit non-determinism marker (`agent` / `llm.*` steps).
    pub non_deterministic: bool,
    /// Human-readable summary line.
    pub summary: String,
}

/// Human-readable draft preview: steps, triggers, side effects,
/// sensitive scope and non-deterministic markers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftPreview {
    /// Workflow id.
    pub workflow_id: String,
    /// Proposed version.
    pub version: String,
    /// Title.
    pub title: String,
    /// True when any step is non-deterministic.
    pub non_deterministic: bool,
    /// Per-step preview lines.
    pub steps: Vec<PreviewStep>,
    /// Sensitive scope the user is being asked to approve.
    pub sensitive_scope: ApprovedScope,
    /// Diff lines against the base version for edits (empty for new).
    pub diff: Vec<String>,
    /// Plain-text rendering for CLI display.
    pub text: String,
}

/// A validated draft awaiting approval. Not executable, not schedulable,
/// not event-triggerable: those APIs accept [`RegisteredWorkflow`] or a
/// registered workflow id only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowDraft {
    /// Draft id.
    pub draft_id: String,
    /// Natural-language instruction that produced it.
    pub instruction: String,
    /// Proposed definition.
    pub definition: WorkflowDefinition,
    /// Preview shown to the user.
    pub preview: DraftPreview,
    /// Authoring cost.
    pub cost: AuthoringCost,
    /// Lifecycle state.
    pub state: DraftState,
    /// Base workflow id for edits.
    pub base_workflow_id: Option<String>,
    /// Base version for edits; the running version is unchanged until
    /// the new draft is approved.
    pub base_version: Option<String>,
    /// Creation instant, unix milliseconds.
    pub created_at_ms: i64,
}

/// Persistence for drafts and registered definitions.
pub trait WorkflowStore: Send + Sync {
    /// Stores a draft.
    ///
    /// # Errors
    /// Message on failure.
    fn save_draft(&self, draft: &WorkflowDraft) -> Result<(), String>;
    /// Loads a draft.
    ///
    /// # Errors
    /// Message on failure.
    fn load_draft(&self, draft_id: &str) -> Result<Option<WorkflowDraft>, String>;
    /// Updates draft state.
    ///
    /// # Errors
    /// Message on failure.
    fn set_draft_state(&self, draft_id: &str, state: DraftState) -> Result<(), String>;
    /// Registers an approved definition version. Registering the same
    /// id+version twice must fail (versions are immutable).
    ///
    /// # Errors
    /// Message on failure.
    fn register(&self, workflow: &RegisteredWorkflow) -> Result<(), String>;
    /// Loads a registered definition (latest when `version` is `None`).
    ///
    /// # Errors
    /// Message on failure.
    fn load_registered(
        &self,
        workflow_id: &str,
        version: Option<&str>,
    ) -> Result<Option<RegisteredWorkflow>, String>;
    /// Lists registered definitions (latest version per id).
    ///
    /// # Errors
    /// Message on failure.
    fn list_registered(&self) -> Result<Vec<RegisteredWorkflow>, String>;
}

const SYSTEM_PROMPT: &str = "You draft Veytron workflow definitions. Reply with exactly one JSON object, no prose, matching: {id, version, title, run_input_schema:{type:object}, run_cap_ms, steps:[...]}. Step fields by kind: capability: {id, kind:\"capability\", capability_id, major_version:1, input:{...}}; condition: {id, kind:\"condition\", reference:\"steps.<earlier-id>.output.<field>\", op:\"gt|lt|eq|ne|exists\", value, skip_to:\"<later-step-id>\"} (reference is required and must be a string; skip_to must name a later step or be omitted to end); delay: {id, kind:\"delay\", delay_ms}; wait_event: {id, kind:\"wait_event\", topic, deadline_ms}; agent: {id, kind:\"agent\", agent, task, output_schema, budget:{max_tokens,max_cost_micros,max_steps,max_wall_time_ms}}. Optional per step: on_failure, optional. Reference run input as {\"ref\":\"run.<field>\"} and earlier outputs as {\"ref\":\"steps.<id>.output.<field>\"}; templates as {\"template\":\"...{name}...\",\"vars\":{...}}. Capability ids end in a verb and must come from the catalog exactly. Example step list: [{\"id\":\"read\",\"kind\":\"capability\",\"capability_id\":\"activity.session.read\",\"major_version\":1,\"input\":{}},{\"id\":\"has-data\",\"kind\":\"condition\",\"reference\":\"steps.read.output.count\",\"op\":\"gt\",\"value\":0,\"skip_to\":\"report\"},{\"id\":\"report\",\"kind\":\"capability\",\"capability_id\":\"report.daily.generate\",\"major_version\":1,\"input\":{}}]. You only propose a draft: you cannot approve, register, execute, or change policy.";

/// Builds the preview for a validated definition.
#[must_use]
pub fn build_preview(
    definition: &WorkflowDefinition,
    scope: &ApprovedScope,
    base: Option<&WorkflowDefinition>,
) -> DraftPreview {
    let mut steps = Vec::new();
    let mut lines = vec![
        format!(
            "workflow {} v{} — {}",
            definition.id, definition.version, definition.title
        ),
        format!(
            "deterministic: {}",
            if definition.non_deterministic() {
                "NO (contains agent/llm steps, marked below)"
            } else {
                "yes (no model call during execution)"
            }
        ),
    ];
    for step in &definition.steps {
        let (kind, capability_id, summary) = match &step.body {
            StepBody::Capability {
                capability_id,
                major_version,
                ..
            } => (
                "capability",
                Some(capability_id.as_str().to_owned()),
                format!("call {capability_id}@{major_version}"),
            ),
            StepBody::Condition { reference, .. } => {
                ("condition", None, format!("branch on {reference}"))
            }
            StepBody::Delay { delay_ms } => ("delay", None, format!("wait {delay_ms} ms")),
            StepBody::WaitEvent { topic, .. } => {
                ("wait_event", None, format!("wait for event {topic}"))
            }
            StepBody::Agent { agent, budget, .. } => (
                "agent",
                Some("agent.run".to_owned()),
                format!(
                    "agent {agent} (budget {} tokens, {} micro-units cost, {} steps, {} ms wall) [NON-DETERMINISTIC]",
                    budget.max_tokens,
                    budget.max_cost_micros,
                    budget.max_steps,
                    budget.max_wall_time_ms
                ),
            ),
        };
        let step_scope = scope.for_step(&step.id);
        let side_effect = step_scope.map(|s| format!("{:?}", s.side_effect).to_lowercase());
        let decision = step_scope.map(|s| s.decision.as_str().to_owned());
        let marker = if step.non_deterministic() {
            " [NON-DETERMINISTIC]"
        } else {
            ""
        };
        lines.push(format!(
            "- {} ({kind}): {summary}; side effect {}, policy {}{marker}",
            step.id,
            side_effect.as_deref().unwrap_or("none"),
            decision.as_deref().unwrap_or("allow"),
        ));
        if let Some(compensation) = &step.compensate {
            // The user approves the compensation's input and bounds,
            // not just its capability name: show the input template,
            // the pinned provider, side effect/policy, and every
            // scope constraint the run-time input must satisfy.
            let comp_scope = scope.for_compensation(&step.id);
            let provider = comp_scope
                .and_then(|s| s.provider_id.as_deref())
                .unwrap_or("unpinned (will ask at run time)");
            let comp_side_effect = comp_scope.map_or_else(
                || "unknown".to_owned(),
                |s| format!("{:?}", s.side_effect).to_lowercase(),
            );
            let comp_decision = comp_scope.map_or("ask", |s| s.decision.as_str());
            let bounds = comp_scope.map_or_else(
                || "no approved scope (will ask at run time)".to_owned(),
                |s| {
                    if s.constraints.is_empty() {
                        "no input constraints".to_owned()
                    } else {
                        s.constraints
                            .iter()
                            .map(render_constraint)
                            .collect::<Vec<_>>()
                            .join("; ")
                    }
                },
            );
            lines.push(format!(
                "  compensation: {}@{} via provider {provider}; side effect {comp_side_effect}, policy {comp_decision}; precondition {:?}; input {}; scope: {bounds}",
                compensation.capability_id,
                compensation.major_version,
                compensation.precondition,
                serde_json::to_string(&compensation.input).unwrap_or_default(),
            ));
        }
        steps.push(PreviewStep {
            step_id: step.id.clone(),
            kind: kind.to_owned(),
            capability_id,
            side_effect,
            decision,
            non_deterministic: step.non_deterministic(),
            summary,
        });
    }
    let diff = base.map_or_else(Vec::new, |base| diff_definitions(base, definition));
    if !diff.is_empty() {
        lines.push("changes from current version:".to_owned());
        for line in &diff {
            lines.push(format!("  {line}"));
        }
    }
    DraftPreview {
        workflow_id: definition.id.clone(),
        version: definition.version.to_string(),
        title: definition.title.clone(),
        non_deterministic: definition.non_deterministic(),
        steps,
        sensitive_scope: scope.clone(),
        diff,
        text: lines.join("\n"),
    }
}

/// One scope constraint as a preview line fragment.
fn render_constraint(constraint: &ScopeConstraint) -> String {
    match constraint {
        ScopeConstraint::Exact { field, value } => format!("{field} = {value}"),
        ScopeConstraint::Template {
            field,
            prefix,
            suffix,
        } => format!("{field} within {prefix}...{suffix}"),
        ScopeConstraint::Reference { field, reference } => {
            format!("{field} from {reference}")
        }
        ScopeConstraint::UnboundedReference { field, reference } => {
            format!("{field} from {reference} (no approved bound; will ask at run time)")
        }
    }
}

/// Step-level diff between two definition versions.
#[must_use]
pub fn diff_definitions(old: &WorkflowDefinition, new: &WorkflowDefinition) -> Vec<String> {
    let mut diff = Vec::new();
    if old.version != new.version {
        diff.push(format!("version {} -> {}", old.version, new.version));
    }
    if old.title != new.title {
        diff.push(format!("title {:?} -> {:?}", old.title, new.title));
    }
    for step in &new.steps {
        match old.steps.iter().find(|candidate| candidate.id == step.id) {
            None => diff.push(format!("+ step {}", step.id)),
            Some(previous) if previous != step => {
                diff.push(format!("~ step {} changed", step.id));
            }
            _ => {}
        }
    }
    for step in &old.steps {
        if !new.steps.iter().any(|candidate| candidate.id == step.id) {
            diff.push(format!("- step {}", step.id));
        }
    }
    diff
}

fn extract_definition(text: &str) -> Result<WorkflowDefinition, Vec<ValidationIssue>> {
    let trimmed = text.trim();
    let json_text = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map_or(trimmed, |rest| rest.trim().trim_end_matches("```").trim());
    serde_json::from_str::<WorkflowDefinition>(json_text).map_err(|error| {
        vec![ValidationIssue {
            code: "invalid_definition_json".to_owned(),
            step_id: None,
            message: error.to_string(),
        }]
    })
}

/// Authoring service over an optional injected chat interface and a
/// workflow store. With no chat interface, authoring reports
/// `model_unavailable` and deterministic workflows keep running.
pub struct AuthoringService<S> {
    chat: Option<std::sync::Arc<dyn LlmChat>>,
    store: std::sync::Arc<S>,
}

impl<S: WorkflowStore> AuthoringService<S> {
    /// Builds the service; `chat: None` is the no-model state.
    pub fn new(chat: Option<std::sync::Arc<dyn LlmChat>>, store: std::sync::Arc<S>) -> Self {
        Self { chat, store }
    }

    /// Turns a natural-language instruction into a validated draft.
    /// Validation failures feed a bounded repair loop with structured
    /// errors. The draft is stored `pending_approval` and never runs.
    ///
    /// # Errors
    /// [`AuthoringError::ModelUnavailable`] with no model;
    /// [`AuthoringError::Validation`] when repair is exhausted.
    pub async fn create_draft(
        &self,
        draft_id: String,
        instruction: &str,
        base: Option<&RegisteredWorkflow>,
        snapshot: &RegistrySnapshot,
        policy: &PolicyEngine,
        now_ms: i64,
    ) -> Result<WorkflowDraft, AuthoringError> {
        let Some(chat) = &self.chat else {
            return Err(AuthoringError::ModelUnavailable);
        };
        if instruction.trim().is_empty() {
            return Err(AuthoringError::Validation(vec![ValidationIssue {
                code: "empty_instruction".to_owned(),
                step_id: None,
                message: "instruction must be non-empty".to_owned(),
            }]));
        }
        let catalog_json = catalog_summary(snapshot);
        let mut cost = AuthoringCost::default();
        let mut feedback: Option<String> = None;
        let mut previous_draft = String::new();
        let mut last_issues: Vec<ValidationIssue> = Vec::new();
        for attempt in 1..=MAX_REPAIR_ATTEMPTS {
            let user = match &feedback {
                None => match base {
                    Some(base) => format!(
                        "Edit this workflow. Current definition: {}\nInstruction: {instruction}",
                        serde_json::to_string(&base.definition).unwrap_or_default()
                    ),
                    None => instruction.to_owned(),
                },
                Some(errors) => format!(
                    "Your previous draft was rejected with structured errors: {errors}\nPrevious draft: {previous_draft}\nFix every error, keep everything else, and reply with the corrected JSON definition only. Original instruction: {instruction}"
                ),
            };
            let response = chat
                .chat(LlmChatRequest {
                    system: SYSTEM_PROMPT.to_owned(),
                    user,
                    catalog_json: catalog_json.clone(),
                })
                .await?;
            cost.model.clone_from(&response.model);
            cost.input_tokens += response.input_tokens;
            cost.output_tokens += response.output_tokens;
            cost.cost_micros += response.cost_micros;
            cost.attempts = attempt;
            previous_draft.clone_from(&response.text);
            let definition = match extract_definition(&response.text) {
                Ok(definition) => definition,
                Err(issues) => {
                    feedback = Some(serde_json::to_string(&issues).unwrap_or_default());
                    last_issues = issues;
                    continue;
                }
            };
            if let Some(base) = base
                && definition.version <= base.definition.version
            {
                let issues = vec![ValidationIssue {
                    code: "version_not_bumped".to_owned(),
                    step_id: None,
                    message: format!(
                        "edit version {} must be greater than current {}",
                        definition.version, base.definition.version
                    ),
                }];
                feedback = Some(serde_json::to_string(&issues).unwrap_or_default());
                last_issues = issues;
                continue;
            }
            match validate_definition(&definition, snapshot, policy, TriggerSource::Schedule) {
                Ok(scope) => {
                    let preview = build_preview(
                        &definition,
                        &scope,
                        base.map(|registered| &registered.definition),
                    );
                    let draft = WorkflowDraft {
                        draft_id,
                        instruction: instruction.to_owned(),
                        definition,
                        preview,
                        cost,
                        state: DraftState::PendingApproval,
                        base_workflow_id: base.map(|b| b.definition.id.clone()),
                        base_version: base.map(|b| b.definition.version.to_string()),
                        created_at_ms: now_ms,
                    };
                    self.store
                        .save_draft(&draft)
                        .map_err(AuthoringError::Store)?;
                    return Ok(draft);
                }
                Err(WorkflowError::Validation(issues)) => {
                    feedback = Some(serde_json::to_string(&issues).unwrap_or_default());
                    last_issues = issues;
                }
                Err(other) => {
                    return Err(AuthoringError::Provider {
                        kind: ErrorKind::Internal,
                        message: other.to_string(),
                    });
                }
            }
        }
        Err(AuthoringError::Validation(last_issues))
    }

    /// Approves a pending draft through an interactive user channel and
    /// registers it as a versioned definition with its approved scope.
    /// `interactive` must come from a real user interaction; a model or
    /// agent can never satisfy this gate.
    ///
    /// # Errors
    /// [`AuthoringError::ApprovalRequired`] when not interactive or the
    /// draft is not pending; store errors otherwise.
    pub fn approve_draft(
        &self,
        draft_id: &str,
        interactive: bool,
        snapshot: &RegistrySnapshot,
        policy: &PolicyEngine,
        now_ms: i64,
    ) -> Result<RegisteredWorkflow, AuthoringError> {
        if !interactive {
            return Err(AuthoringError::ApprovalRequired(
                "draft approval requires an interactive user channel".to_owned(),
            ));
        }
        let draft = self
            .store
            .load_draft(draft_id)
            .map_err(AuthoringError::Store)?
            .ok_or_else(|| AuthoringError::Store(format!("draft {draft_id} not found")))?;
        if draft.state != DraftState::PendingApproval {
            return Err(AuthoringError::ApprovalRequired(format!(
                "draft {draft_id} is {}, not pending approval",
                draft.state.as_str()
            )));
        }
        // Re-validate at approval time: the registry/policy may have
        // changed since drafting, and approval must bind to current
        // reality, not the preview's snapshot.
        let scope =
            validate_definition(&draft.definition, snapshot, policy, TriggerSource::Schedule)
                .map_err(|error| match error {
                    WorkflowError::Validation(issues) => AuthoringError::Validation(issues),
                    other => AuthoringError::Provider {
                        kind: ErrorKind::Internal,
                        message: other.to_string(),
                    },
                })?;
        let registered = RegisteredWorkflow {
            definition: draft.definition.clone(),
            approved_scope: scope,
            registered_at_ms: now_ms,
        };
        self.store
            .register(&registered)
            .map_err(AuthoringError::Store)?;
        self.store
            .set_draft_state(draft_id, DraftState::Approved)
            .map_err(AuthoringError::Store)?;
        Ok(registered)
    }

    /// Rejects a pending draft (interactive only).
    ///
    /// # Errors
    /// [`AuthoringError::ApprovalRequired`] when not interactive.
    pub fn reject_draft(&self, draft_id: &str, interactive: bool) -> Result<(), AuthoringError> {
        if !interactive {
            return Err(AuthoringError::ApprovalRequired(
                "draft rejection requires an interactive user channel".to_owned(),
            ));
        }
        self.store
            .set_draft_state(draft_id, DraftState::Rejected)
            .map_err(AuthoringError::Store)
    }
}

fn catalog_summary(snapshot: &RegistrySnapshot) -> String {
    let entries: Vec<Value> = snapshot
        .all_offers()
        .map(|offer| {
            serde_json::json!({
                "capability_id": offer.descriptor.id.as_str(),
                "major_version": offer.descriptor.version.major,
                "title": offer.descriptor.title,
                "side_effect": format!("{:?}", offer.descriptor.side_effect).to_lowercase(),
                "input_schema": offer.descriptor.input_schema,
                "output_schema": offer.descriptor.output_schema,
            })
        })
        .collect();
    serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_owned())
}
