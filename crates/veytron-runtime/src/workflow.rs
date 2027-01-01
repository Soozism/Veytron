//! Deterministic workflow engine (docs/03-runtime/workflow.md).
//!
//! Sequential step list with a run journal: typed references between
//! steps, per-step idempotency keys (`run_id:step_id`), stored outputs
//! for crash resume, compensation of succeeded steps only, and
//! registration-time approved sensitive scope. A step whose resolved
//! input deviates from the approved scope asks again through the normal
//! executor approval path; it never silently runs. Compensation and
//! agent steps are scope-checked the same way: compensation binds a
//! pinned provider plus input constraints (untrusted output-fed fields
//! have no approved bound and always ask), and an agent step binds its
//! identity, budget, task template and output schema. `agent = "main"`
//! resolves the designated agent's provider once at run start, journals
//! the pin in the run record, and binds scope approval to that provider;
//! a designation change mid-run cannot move the destination, and no
//! designated main agent fails closed. Any resolved-input field that
//! registration did not record breaks the scope.
//!
//! Only a [`RegisteredWorkflow`] can execute. A draft (see `authoring`)
//! is a different type with no execution path, cannot be scheduled and
//! cannot be triggered by an event.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use veytron_core::{
    CapabilityId, ErrorKind, Idempotency, PrincipalKind, SideEffect, TriggerSource,
};

use crate::policy::{Decision, PolicyEngine, PolicyQuery};
use crate::registry::RegistrySnapshot;
use crate::scheduler::AgentBudget;
use crate::validate::{check_schema, validate};

/// Maximum steps in one sequential definition (workflow.md §9).
pub const MAX_STEPS: usize = 100;
/// Maximum delay step duration in the MVP: one hour.
pub const MAX_DELAY_MS: u64 = 3_600_000;
/// Step output journal cap; larger outputs are blob-referenced by the
/// store layer (hash + handle), never truncated silently.
pub const MAX_JOURNAL_OUTPUT_BYTES: usize = 1024 * 1024;
/// Default whole-run duration cap: 10 minutes.
pub const DEFAULT_RUN_CAP_MS: u64 = 600_000;
/// Maximum whole-run duration cap: 24 hours.
pub const MAX_RUN_CAP_MS: u64 = 86_400_000;

/// Failure policy of one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnFailure {
    /// Run ends `failed` here.
    Stop,
    /// Record and continue; only for `optional` steps.
    Continue,
    /// Compensate succeeded prior steps in reverse order.
    Compensate,
}

/// Comparison operators for condition steps (closed set, no code).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareOp {
    /// Equal (JSON equality).
    Eq,
    /// Not equal.
    Ne,
    /// Greater than (numbers, strings).
    Gt,
    /// Less than.
    Lt,
    /// Greater or equal.
    Gte,
    /// Less or equal.
    Lte,
    /// String/array contains.
    Contains,
    /// Reference exists and is not null.
    Exists,
}

/// Precondition a compensation must satisfy before it may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompensationPrecondition {
    /// Only undo what this step created: the step output must not say
    /// `created: false`, and a hash in the output (`sha256`) is passed
    /// to the compensation input as `expected_sha256` when the
    /// compensation input does not already set it. A pre-existing user
    /// file is therefore never deleted by compensation.
    CreatedByThisStep,
    /// No precondition beyond "step succeeded".
    None,
}

/// Compensation for one step: a named capability with a typed input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Compensation {
    /// Compensation capability id.
    pub capability_id: CapabilityId,
    /// Contract MAJOR version.
    pub major_version: u64,
    /// Input template (may reference `steps.<id>.input.*` / `.output.*`).
    pub input: Value,
    /// Pre-state precondition.
    pub precondition: CompensationPrecondition,
}

/// One workflow step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    /// Unique step id within the definition.
    pub id: String,
    /// Step body.
    #[serde(flatten)]
    pub body: StepBody,
    /// Failure policy.
    #[serde(default = "default_on_failure")]
    pub on_failure: OnFailure,
    /// Optional steps may use `continue`.
    #[serde(default)]
    pub optional: bool,
    /// Compensation for this step's effect, when reversible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compensate: Option<Compensation>,
}

fn default_on_failure() -> OnFailure {
    OnFailure::Stop
}

/// Step bodies. `agent` and `llm.*` capability steps are
/// non-deterministic by construction; the flag is derived, never
/// author-controlled.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepBody {
    /// Invoke a capability through the single execution pipeline.
    Capability {
        /// Capability id (`llm.*` marks the step non-deterministic).
        capability_id: CapabilityId,
        /// Contract MAJOR version; no version ranges.
        major_version: u64,
        /// Input template with typed references.
        input: Value,
    },
    /// Branch on a typed reference with a closed operator set.
    Condition {
        /// Reference such as `steps.read.output.count`.
        reference: String,
        /// Comparison operator.
        op: CompareOp,
        /// Comparison value (ignored for `exists`).
        #[serde(default)]
        value: Value,
        /// Step to jump to when false; `None` ends the run successfully.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip_to: Option<String>,
    },
    /// Pause; journaled so resume continues the same wait.
    Delay {
        /// Delay in milliseconds (<= 1 hour in the MVP).
        delay_ms: u64,
    },
    /// Wait for a durable event with a mandatory deadline.
    WaitEvent {
        /// Event topic.
        topic: String,
        /// Wait deadline in milliseconds from step start.
        deadline_ms: u64,
    },
    /// Invoke a registered agent (`agent.run`) or the designated main
    /// agent (`agent = "main"`, resolved and pinned at run start).
    Agent {
        /// Agent id, or `"main"`.
        agent: String,
        /// Task template.
        task: Value,
        /// Structured output schema; free text never reaches typed refs.
        output_schema: Value,
        /// Mandatory budget.
        budget: AgentBudget,
        /// `fail` (default) or `wait` until `wait_deadline_ms`.
        #[serde(default)]
        on_unavailable: AgentUnavailable,
        /// Wait deadline when `on_unavailable = wait`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_deadline_ms: Option<u64>,
    },
}

/// Agent-step unavailability behaviour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentUnavailable {
    /// Fail with `agent_unavailable` / `model_unavailable`.
    #[default]
    Fail,
    /// Stay `waiting` until the deadline, then fail.
    Wait,
}

impl Step {
    /// Derived non-determinism: agent steps and `llm.*` capability steps.
    #[must_use]
    pub fn non_deterministic(&self) -> bool {
        match &self.body {
            StepBody::Agent { .. } => true,
            StepBody::Capability { capability_id, .. } => {
                capability_id.as_str().starts_with("llm.")
            }
            _ => false,
        }
    }

    /// Capability this step invokes, when it invokes one directly.
    #[must_use]
    pub fn capability_id(&self) -> Option<&CapabilityId> {
        match &self.body {
            StepBody::Capability { capability_id, .. } => Some(capability_id),
            _ => None,
        }
    }
}

/// A workflow definition as authored (draft or registered content).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowDefinition {
    /// Stable workflow id.
    pub id: String,
    /// Definition version (`SemVer`).
    pub version: Version,
    /// Human title.
    pub title: String,
    /// Declared run-input schema (JSON Schema object); run input is
    /// validated against it before any step executes.
    #[serde(default = "empty_schema")]
    pub run_input_schema: Value,
    /// Whole-run duration cap in milliseconds.
    #[serde(default = "default_run_cap")]
    pub run_cap_ms: u64,
    /// Sequential steps.
    pub steps: Vec<Step>,
}

fn empty_schema() -> Value {
    serde_json::json!({"type": "object"})
}
fn default_run_cap() -> u64 {
    DEFAULT_RUN_CAP_MS
}

impl WorkflowDefinition {
    /// True when any step is non-deterministic.
    #[must_use]
    pub fn non_deterministic(&self) -> bool {
        self.steps.iter().any(Step::non_deterministic)
    }
}

/// One constraint of the approved sensitive scope for one step field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScopeConstraint {
    /// Field must equal this exact value.
    Exact {
        /// JSON pointer-ish field path (`$.path`).
        field: String,
        /// Approved value.
        value: Value,
    },
    /// String field must match the approved template shape: fixed
    /// prefix and suffix, and the variable middle must not contain a
    /// path separator or `..` (a date cannot escape the approved
    /// directory).
    Template {
        /// Field path.
        field: String,
        /// Fixed prefix before the first variable.
        prefix: String,
        /// Fixed suffix after the last variable.
        suffix: String,
    },
    /// Field is fed by a typed reference to run input or a prior step;
    /// its value is data, bounded by the step's other constraints and
    /// by policy. Recorded explicitly so the preview shows it.
    Reference {
        /// Field path.
        field: String,
        /// Reference it is fed from.
        reference: String,
    },
    /// Compensation field fed by untrusted data (a prior step's output
    /// or run input) with no approved bound inherited from a
    /// scope-constrained step input. Registration records it so the
    /// preview shows it, but it is never inside the approved scope:
    /// `check_scope` always fails, so the invocation needs fresh
    /// interactive approval (denied unattended) instead of silently
    /// running on tool/MCP-supplied values.
    UnboundedReference {
        /// Field path.
        field: String,
        /// Reference it is fed from.
        reference: String,
    },
}

/// Approved sensitive scope of one step, captured at registration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepScope {
    /// Step id.
    pub step_id: String,
    /// Capability id (or `agent.run` for agent steps).
    pub capability_id: String,
    /// Contract MAJOR version.
    pub major_version: u64,
    /// Side-effect class at registration.
    pub side_effect: SideEffect,
    /// Policy decision at registration for a workflow-run principal.
    pub decision: Decision,
    /// Field constraints the resolved input must satisfy.
    pub constraints: Vec<ScopeConstraint>,
    /// Provider chosen at registration; a different provider at run
    /// time is a deviation and asks again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
}

/// The full approved scope of a registered definition.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ApprovedScope {
    /// Per-step scope for every step that invokes a capability/agent.
    pub steps: Vec<StepScope>,
    /// Per-step compensation scope (provider pinned at registration,
    /// input constraints derived from the compensation template).
    /// `default` so scopes registered before compensation scope
    /// existed still deserialize; an absent entry is fail-closed at
    /// run time (fresh approval, never silent scope approval).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compensations: Vec<StepScope>,
}

impl ApprovedScope {
    /// Scope entry for one step.
    #[must_use]
    pub fn for_step(&self, step_id: &str) -> Option<&StepScope> {
        self.steps.iter().find(|s| s.step_id == step_id)
    }

    /// Compensation scope entry for one step.
    #[must_use]
    pub fn for_compensation(&self, step_id: &str) -> Option<&StepScope> {
        self.compensations.iter().find(|s| s.step_id == step_id)
    }
}

/// A definition that passed validation and user approval. Only this
/// type executes, is scheduled, or is event-triggered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegisteredWorkflow {
    /// The pinned definition content.
    pub definition: WorkflowDefinition,
    /// Sensitive scope approved at registration.
    pub approved_scope: ApprovedScope,
    /// Registration instant, unix milliseconds.
    pub registered_at_ms: i64,
}

/// Structured validation failure; authoring repair loops consume these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    /// Machine-readable code, e.g. `unknown_capability`.
    pub code: String,
    /// Step id when step-scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    /// Human-readable detail.
    pub message: String,
}

impl ValidationIssue {
    fn new(code: &str, step_id: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            step_id: step_id.map(str::to_owned),
            message: message.into(),
        }
    }
}

/// Workflow failures.
#[derive(Debug, Error)]
pub enum WorkflowError {
    /// Definition failed validation; carries every issue found.
    #[error("workflow validation failed: {0:?}")]
    Validation(Vec<ValidationIssue>),
    /// Run-level failure with a normalized kind.
    #[error("{kind}: {message}", kind = .kind.as_str())]
    Run {
        /// Normalized error kind.
        kind: ErrorKind,
        /// Human-readable detail.
        message: String,
    },
    /// Journal/store failure; execution stops rather than guessing.
    #[error("workflow journal failed: {0}")]
    Journal(String),
}

impl WorkflowError {
    fn run(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self::Run {
            kind,
            message: message.into(),
        }
    }
}

/// Collects typed references (`{ref: ...}` / template vars) in a value.
fn collect_refs(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if map.len() == 1
                && let Some(reference) = map.get("ref").and_then(Value::as_str)
            {
                out.push(reference.to_owned());
                return;
            }
            if let Some(vars) = map.get("vars") {
                collect_refs(vars, out);
            }
            for (key, child) in map {
                if key != "vars" {
                    collect_refs(child, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(item, out);
            }
        }
        _ => {}
    }
}

/// Validates a reference target: `run.<field>` or
/// `steps.<earlier-step>.output|input[.<path>]`.
fn validate_reference(
    reference: &str,
    step_id: &str,
    earlier: &BTreeMap<String, usize>,
    issues: &mut Vec<ValidationIssue>,
) {
    let parts: Vec<&str> = reference.split('.').collect();
    match parts.first().copied() {
        Some("run") if parts.len() >= 2 && !parts[1].is_empty() => {}
        Some("steps") if parts.len() >= 3 => {
            if !earlier.contains_key(parts[1]) {
                issues.push(ValidationIssue::new(
                    "invalid_reference",
                    Some(step_id),
                    format!("reference {reference:?} does not name an earlier step"),
                ));
            } else if !matches!(parts[2], "output" | "input") {
                issues.push(ValidationIssue::new(
                    "invalid_reference",
                    Some(step_id),
                    format!("reference {reference:?} must read .output or .input"),
                ));
            }
        }
        _ => issues.push(ValidationIssue::new(
            "invalid_reference",
            Some(step_id),
            format!("reference {reference:?} must start with run. or steps."),
        )),
    }
}

fn offer_for<'a>(
    snapshot: &'a RegistrySnapshot,
    capability_id: &CapabilityId,
    major: u64,
) -> Option<&'a crate::registry::ProviderOffer> {
    snapshot
        .offers_for(capability_id)
        .iter()
        .filter(|offer| offer.descriptor.version.major == major)
        .min_by(|a, b| a.provider_id.cmp(&b.provider_id))
}

/// Validates a definition against the registry and policy and derives
/// the sensitive scope a user would approve. Pure: no execution, no
/// registration. Every issue is returned, not just the first, so an
/// authoring repair loop can fix them in one round.
///
/// # Errors
/// [`WorkflowError::Validation`] with all issues found.
#[allow(clippy::too_many_lines)] // one pass collecting every issue
pub fn validate_definition(
    definition: &WorkflowDefinition,
    snapshot: &RegistrySnapshot,
    policy: &PolicyEngine,
    trigger: TriggerSource,
) -> Result<ApprovedScope, WorkflowError> {
    let mut issues = Vec::new();
    if definition.id.trim().is_empty() || definition.id.trim() != definition.id {
        issues.push(ValidationIssue::new(
            "invalid_id",
            None,
            "workflow id must be non-empty and unpadded",
        ));
    }
    if definition.steps.is_empty() {
        issues.push(ValidationIssue::new(
            "no_steps",
            None,
            "workflow needs at least one step",
        ));
    }
    if definition.steps.len() > MAX_STEPS {
        issues.push(ValidationIssue::new(
            "too_many_steps",
            None,
            format!(
                "{} steps exceeds the {MAX_STEPS} cap",
                definition.steps.len()
            ),
        ));
    }
    if definition.run_cap_ms == 0 || definition.run_cap_ms > MAX_RUN_CAP_MS {
        issues.push(ValidationIssue::new(
            "invalid_run_cap",
            None,
            format!("run_cap_ms must be within 1..={MAX_RUN_CAP_MS}"),
        ));
    }
    if !definition.run_input_schema.is_object() {
        issues.push(ValidationIssue::new(
            "invalid_schema",
            None,
            "run_input_schema must be a JSON Schema object",
        ));
    } else if let Err(reason) = check_schema(&definition.run_input_schema) {
        // Fail closed at registration: unsupported schema keywords are
        // refused, never silently under-validated at run time.
        issues.push(ValidationIssue::new(
            "invalid_schema",
            None,
            format!("run_input_schema unsupported: {reason}"),
        ));
    }

    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut scope = ApprovedScope::default();
    for (index, step) in definition.steps.iter().enumerate() {
        if step.id.trim().is_empty() || seen.contains_key(&step.id) {
            issues.push(ValidationIssue::new(
                "duplicate_step",
                Some(&step.id),
                format!("step id {:?} is empty or duplicated", step.id),
            ));
        }
        if step.on_failure == OnFailure::Continue && !step.optional {
            issues.push(ValidationIssue::new(
                "continue_requires_optional",
                Some(&step.id),
                "on_failure=continue is only allowed for optional steps",
            ));
        }
        let mut refs = Vec::new();
        match &step.body {
            StepBody::Capability {
                capability_id,
                major_version,
                input,
            } => {
                collect_refs(input, &mut refs);
                match offer_for(snapshot, capability_id, *major_version) {
                    None => issues.push(ValidationIssue::new(
                        "unknown_capability",
                        Some(&step.id),
                        format!("no provider offers {capability_id}@{major_version}"),
                    )),
                    Some(offer) => {
                        let decision = policy.evaluate(&PolicyQuery {
                            capability_id,
                            side_effect: offer.descriptor.side_effect,
                            trust_tier: offer.trust_tier,
                            principal: PrincipalKind::WorkflowRun,
                            trigger,
                            now_unix_ms: crate::policy::now_unix_ms(),
                        });
                        if decision == Decision::Deny {
                            issues.push(ValidationIssue::new(
                                "policy_denied",
                                Some(&step.id),
                                format!("policy denies {capability_id} for workflow runs"),
                            ));
                        }
                        scope.steps.push(StepScope {
                            step_id: step.id.clone(),
                            capability_id: capability_id.as_str().to_owned(),
                            major_version: *major_version,
                            side_effect: offer.descriptor.side_effect,
                            decision,
                            constraints: derive_constraints(input),
                            provider_id: Some(offer.provider_id.as_str().to_owned()),
                        });
                    }
                }
            }
            StepBody::Condition {
                reference, skip_to, ..
            } => {
                refs.push(reference.clone());
                if let Some(target) = skip_to
                    && !definition
                        .steps
                        .iter()
                        .skip(index + 1)
                        .any(|later| &later.id == target)
                {
                    issues.push(ValidationIssue::new(
                        "invalid_skip_to",
                        Some(&step.id),
                        format!("skip_to {target:?} is not a later step"),
                    ));
                }
            }
            StepBody::Delay { delay_ms } => {
                if *delay_ms > MAX_DELAY_MS {
                    issues.push(ValidationIssue::new(
                        "delay_too_long",
                        Some(&step.id),
                        format!("delay_ms {delay_ms} exceeds the {MAX_DELAY_MS} cap"),
                    ));
                }
                if *delay_ms > definition.run_cap_ms {
                    issues.push(ValidationIssue::new(
                        "delay_exceeds_run_cap",
                        Some(&step.id),
                        "delay exceeds the whole-run cap",
                    ));
                }
            }
            StepBody::WaitEvent { topic, deadline_ms } => {
                if topic.trim().is_empty() {
                    issues.push(ValidationIssue::new(
                        "invalid_topic",
                        Some(&step.id),
                        "wait_event topic must be non-empty",
                    ));
                }
                if *deadline_ms == 0 {
                    issues.push(ValidationIssue::new(
                        "missing_deadline",
                        Some(&step.id),
                        "wait_event requires a deadline",
                    ));
                }
            }
            StepBody::Agent {
                agent,
                task,
                output_schema,
                budget,
                on_unavailable,
                wait_deadline_ms,
            } => {
                collect_refs(task, &mut refs);
                if agent.trim().is_empty() {
                    issues.push(ValidationIssue::new(
                        "invalid_agent",
                        Some(&step.id),
                        "agent step needs an agent id or \"main\"",
                    ));
                }
                if !output_schema.is_object() {
                    issues.push(ValidationIssue::new(
                        "invalid_schema",
                        Some(&step.id),
                        "agent output_schema must be a JSON Schema object",
                    ));
                } else if let Err(reason) = check_schema(output_schema) {
                    issues.push(ValidationIssue::new(
                        "invalid_schema",
                        Some(&step.id),
                        format!("agent output_schema unsupported: {reason}"),
                    ));
                }
                if let Err(error) = budget.validate() {
                    issues.push(ValidationIssue::new(
                        "invalid_budget",
                        Some(&step.id),
                        error.to_string(),
                    ));
                }
                if *on_unavailable == AgentUnavailable::Wait
                    && wait_deadline_ms.is_none_or(|d| d == 0)
                {
                    issues.push(ValidationIssue::new(
                        "missing_deadline",
                        Some(&step.id),
                        "agent wait requires wait_deadline_ms",
                    ));
                }
                // Agent steps are sensitive scope: identity, budget, the
                // task template and the exact output schema are what
                // registration approves, and the runtime checks the
                // actual invocation (and the definition it came from)
                // against all of them (`agent_scope_verdict`). A named
                // agent pins its provider by the `agent-<id>` convention
                // (agent_loop.rs); `main` cannot pin a concrete provider
                // at registration, so the engine resolves the designated
                // agent at run start, journals that pin, and binds scope
                // approval to it (workflow.md §2).
                scope.steps.push(StepScope {
                    step_id: step.id.clone(),
                    capability_id: "agent.run".to_owned(),
                    major_version: 1,
                    side_effect: SideEffect::External,
                    decision: Decision::Ask,
                    constraints: agent_scope_constraints(agent, task, output_schema, budget),
                    provider_id: (agent != "main").then(|| format!("agent-{agent}")),
                });
            }
        }
        for reference in &refs {
            validate_reference(reference, &step.id, &seen, &mut issues);
        }
        if let Some(compensation) = &step.compensate {
            let mut comp_refs = Vec::new();
            collect_refs(&compensation.input, &mut comp_refs);
            // Compensation may reference its own step's input/output.
            let mut with_self = seen.clone();
            with_self.insert(step.id.clone(), index);
            for reference in &comp_refs {
                validate_reference(reference, &step.id, &with_self, &mut issues);
            }
            match offer_for(
                snapshot,
                &compensation.capability_id,
                compensation.major_version,
            ) {
                None => {
                    issues.push(ValidationIssue::new(
                        "unknown_capability",
                        Some(&step.id),
                        format!(
                            "no provider offers compensation {}@{}",
                            compensation.capability_id, compensation.major_version
                        ),
                    ));
                }
                Some(offer) => {
                    let decision = policy.evaluate(&PolicyQuery {
                        capability_id: &compensation.capability_id,
                        side_effect: offer.descriptor.side_effect,
                        trust_tier: offer.trust_tier,
                        principal: PrincipalKind::WorkflowRun,
                        trigger,
                        now_unix_ms: crate::policy::now_unix_ms(),
                    });
                    if decision == Decision::Deny {
                        issues.push(ValidationIssue::new(
                            "policy_denied",
                            Some(&step.id),
                            format!(
                                "policy denies compensation {} for workflow runs",
                                compensation.capability_id
                            ),
                        ));
                    }
                    // Compensation is sensitive scope exactly like a step:
                    // pin the provider chosen at registration and derive
                    // input constraints, so a run-time compensation fed
                    // by untrusted prior-step output cannot silently run
                    // outside what the user approved.
                    let mut constraints =
                        derive_compensation_constraints(&compensation.input, &definition.steps);
                    // The engine injects `expected_sha256` from the
                    // step output under `created_by_this_step` when the
                    // template does not set it. Record that injected
                    // field explicitly so the unknown-field check in
                    // `check_scope` admits exactly it (and the preview
                    // shows it); its value is verified by the provider
                    // against the file, not by scope.
                    if compensation.precondition == CompensationPrecondition::CreatedByThisStep
                        && compensation.input.get("expected_sha256").is_none()
                    {
                        constraints.push(ScopeConstraint::Reference {
                            field: "$.expected_sha256".to_owned(),
                            reference: format!("steps.{}.output.sha256", step.id),
                        });
                    }
                    scope.compensations.push(StepScope {
                        step_id: step.id.clone(),
                        capability_id: compensation.capability_id.as_str().to_owned(),
                        major_version: compensation.major_version,
                        side_effect: offer.descriptor.side_effect,
                        decision,
                        constraints,
                        provider_id: Some(offer.provider_id.as_str().to_owned()),
                    });
                }
            }
        }
        seen.insert(step.id.clone(), index);
    }
    if issues.is_empty() {
        Ok(scope)
    } else {
        Err(WorkflowError::Validation(issues))
    }
}

/// Derives field constraints from an input template: literals are exact,
/// string templates keep their fixed shape, references are recorded.
fn derive_constraints(input: &Value) -> Vec<ScopeConstraint> {
    let mut out = Vec::new();
    derive_into(input, "$", &mut out);
    out
}

fn derive_into(value: &Value, field: &str, out: &mut Vec<ScopeConstraint>) {
    match value {
        Value::Object(map) => {
            if map.len() == 1
                && let Some(reference) = map.get("ref").and_then(Value::as_str)
            {
                out.push(ScopeConstraint::Reference {
                    field: field.to_owned(),
                    reference: reference.to_owned(),
                });
                return;
            }
            if let Some(template) = map.get("template").and_then(Value::as_str) {
                let (prefix, suffix) = template_shape(template);
                out.push(ScopeConstraint::Template {
                    field: field.to_owned(),
                    prefix,
                    suffix,
                });
                // Record where template variables are fed from, so a
                // definition that re-points a variable at another
                // reference no longer matches its registered scope.
                if let Some(vars) = map.get("vars") {
                    derive_into(vars, &format!("{field}.vars"), out);
                }
                return;
            }
            if map.is_empty() {
                out.push(ScopeConstraint::Exact {
                    field: field.to_owned(),
                    value: value.clone(),
                });
                return;
            }
            for (key, child) in map {
                derive_into(child, &format!("{field}.{key}"), out);
            }
        }
        Value::Array(items) => {
            if items.is_empty() {
                out.push(ScopeConstraint::Exact {
                    field: field.to_owned(),
                    value: value.clone(),
                });
                return;
            }
            for (index, item) in items.iter().enumerate() {
                derive_into(item, &format!("{field}[{index}]"), out);
            }
        }
        scalar => out.push(ScopeConstraint::Exact {
            field: field.to_owned(),
            value: scalar.clone(),
        }),
    }
}

/// Derives compensation input constraints. Literals and templates
/// bound the value directly. A reference to a step's *input* inherits
/// the bound that step's own input template carries (e.g. deleting
/// exactly the templated path the write step was approved for). Any
/// other reference — a prior step's output (untrusted tool/MCP data)
/// or run input — has no approved bound and becomes
/// [`ScopeConstraint::UnboundedReference`], which always needs fresh
/// approval at run time.
fn derive_compensation_constraints(input: &Value, steps: &[Step]) -> Vec<ScopeConstraint> {
    let mut out = Vec::new();
    derive_compensation_into(input, "$", steps, 0, &mut out);
    out
}

fn derive_compensation_into(
    value: &Value,
    field: &str,
    steps: &[Step],
    depth: usize,
    out: &mut Vec<ScopeConstraint>,
) {
    // Input-template references only ever point at earlier steps, so
    // inheritance terminates; the cap is a fail-closed backstop.
    if depth > 32 {
        out.push(ScopeConstraint::UnboundedReference {
            field: field.to_owned(),
            reference: "<reference chain too deep>".to_owned(),
        });
        return;
    }
    match value {
        Value::Object(map) => {
            if map.len() == 1
                && let Some(reference) = map.get("ref").and_then(Value::as_str)
            {
                if let Some(template) = step_input_template(steps, reference) {
                    derive_compensation_into(template, field, steps, depth + 1, out);
                } else {
                    out.push(ScopeConstraint::UnboundedReference {
                        field: field.to_owned(),
                        reference: reference.to_owned(),
                    });
                }
                return;
            }
            if let Some(template) = map.get("template").and_then(Value::as_str) {
                let (prefix, suffix) = template_shape(template);
                out.push(ScopeConstraint::Template {
                    field: field.to_owned(),
                    prefix,
                    suffix,
                });
                if let Some(vars) = map.get("vars") {
                    // Variables are bounded by the template shape
                    // above (no separator/`..` in the middle), so
                    // record their sources as plain references, not
                    // unbounded ones.
                    derive_into(vars, &format!("{field}.vars"), out);
                }
                return;
            }
            if map.is_empty() {
                out.push(ScopeConstraint::Exact {
                    field: field.to_owned(),
                    value: value.clone(),
                });
                return;
            }
            for (key, child) in map {
                derive_compensation_into(child, &format!("{field}.{key}"), steps, depth, out);
            }
        }
        Value::Array(items) => {
            if items.is_empty() {
                out.push(ScopeConstraint::Exact {
                    field: field.to_owned(),
                    value: value.clone(),
                });
                return;
            }
            for (index, item) in items.iter().enumerate() {
                derive_compensation_into(item, &format!("{field}[{index}]"), steps, depth, out);
            }
        }
        scalar => out.push(ScopeConstraint::Exact {
            field: field.to_owned(),
            value: scalar.clone(),
        }),
    }
}

/// For `steps.<id>.input[.<path>]`, the referenced sub-template of that
/// step's capability input; `None` for output/run references and for
/// steps without a capability input template.
fn step_input_template<'a>(steps: &'a [Step], reference: &str) -> Option<&'a Value> {
    let parts: Vec<&str> = reference.split('.').collect();
    if parts.len() < 3 || parts[0] != "steps" || parts[2] != "input" {
        return None;
    }
    let step = steps.iter().find(|candidate| candidate.id == parts[1])?;
    let StepBody::Capability { input, .. } = &step.body else {
        return None;
    };
    let mut current = input;
    for part in &parts[3..] {
        current = match current.get(part) {
            Some(value) => value,
            None => current.get(part.parse::<usize>().ok()?)?,
        };
    }
    Some(current)
}

fn template_shape(template: &str) -> (String, String) {
    let first = template.find('{').unwrap_or(template.len());
    let last_close = template.rfind('}').map_or(0, |i| i + 1);
    (
        template[..first].to_owned(),
        template[last_close..].to_owned(),
    )
}

/// The full constraint set registration approves for one agent step:
/// identity, every budget field, the task template (literals exact,
/// template shape, reference sources) and the exact output schema.
/// The runtime re-derives this from the executing definition and
/// requires an exact match with the registered scope, so a definition
/// that diverged from what was approved — task, schema, identity or
/// budget — is never scope-approved.
fn agent_scope_constraints(
    agent: &str,
    task: &Value,
    output_schema: &Value,
    budget: &AgentBudget,
) -> Vec<ScopeConstraint> {
    let mut constraints = vec![
        ScopeConstraint::Exact {
            field: "$.agent".to_owned(),
            value: Value::String(agent.to_owned()),
        },
        ScopeConstraint::Exact {
            field: "$.budget.max_tokens".to_owned(),
            value: Value::from(budget.max_tokens),
        },
        ScopeConstraint::Exact {
            field: "$.budget.max_cost_micros".to_owned(),
            value: Value::from(budget.max_cost_micros),
        },
        ScopeConstraint::Exact {
            field: "$.budget.max_steps".to_owned(),
            value: Value::from(budget.max_steps),
        },
        ScopeConstraint::Exact {
            field: "$.budget.max_wall_time_ms".to_owned(),
            value: Value::from(budget.max_wall_time_ms),
        },
        ScopeConstraint::Exact {
            field: "$.output_schema".to_owned(),
            value: output_schema.clone(),
        },
        ScopeConstraint::Exact {
            field: "$.non_deterministic".to_owned(),
            value: Value::Bool(true),
        },
    ];
    derive_into(task, "$.task", &mut constraints);
    constraints
}

/// Field path of one scope constraint.
fn constraint_field(constraint: &ScopeConstraint) -> &str {
    match constraint {
        ScopeConstraint::Exact { field, .. }
        | ScopeConstraint::Template { field, .. }
        | ScopeConstraint::Reference { field, .. }
        | ScopeConstraint::UnboundedReference { field, .. } => field,
    }
}

/// True when `path` is a constraint field, an ancestor of one, or
/// inside a constraint whose value is data (a reference-fed field or
/// an exact object/array such as the output schema). Template
/// variable records (`<field>.vars.*`) describe the definition, not
/// the resolved input, so they never admit resolved fields.
fn scope_admits_path(scope: &StepScope, path: &str) -> bool {
    scope.constraints.iter().any(|constraint| {
        let field = constraint_field(constraint);
        if field == path {
            return true;
        }
        // Ancestor of a constraint field (e.g. `$.budget`).
        if field.len() > path.len()
            && field.starts_with(path)
            && matches!(field.as_bytes()[path.len()], b'.' | b'[')
            && !field[path.len()..].starts_with(".vars")
        {
            return true;
        }
        // Descendant of a data-valued constraint field.
        path.len() > field.len()
            && path.starts_with(field)
            && matches!(path.as_bytes()[field.len()], b'.' | b'[')
            && matches!(
                constraint,
                ScopeConstraint::Reference { .. }
                    | ScopeConstraint::UnboundedReference { .. }
                    | ScopeConstraint::Exact { .. }
            )
    })
}

fn reject_unknown_fields(scope: &StepScope, value: &Value, path: &str) -> Result<(), String> {
    if path != "$" && !scope_admits_path(scope, path) {
        return Err(format!(
            "field {path} was not in the registered definition and breaks the approved scope"
        ));
    }
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                reject_unknown_fields(scope, child, &format!("{path}.{key}"))?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                reject_unknown_fields(scope, item, &format!("{path}[{index}]"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Checks a resolved step input against the approved scope. `Ok(())`
/// means the invocation is inside what registration approved; `Err`
/// names the deviation, and the caller must ask for fresh approval.
/// A field registration never recorded is a deviation: extra input
/// cannot ride along inside an approved scope.
///
/// # Errors
/// Message naming the first deviating field.
pub fn check_scope(scope: &StepScope, resolved_input: &Value) -> Result<(), String> {
    reject_unknown_fields(scope, resolved_input, "$")?;
    for constraint in &scope.constraints {
        match constraint {
            ScopeConstraint::Exact { field, value } => {
                let actual = lookup_field(resolved_input, field);
                if actual != Some(value) {
                    return Err(format!(
                        "field {field} deviates from approved value {value}"
                    ));
                }
            }
            ScopeConstraint::Template {
                field,
                prefix,
                suffix,
            } => {
                let Some(Value::String(actual)) = lookup_field(resolved_input, field) else {
                    return Err(format!("field {field} is not a string"));
                };
                let Some(middle) = actual
                    .strip_prefix(prefix.as_str())
                    .and_then(|rest| rest.strip_suffix(suffix.as_str()))
                else {
                    return Err(format!(
                        "field {field} value {actual:?} is outside approved template {prefix}...{suffix}"
                    ));
                };
                if middle.contains('/') || middle.contains('\\') || middle.contains("..") {
                    return Err(format!(
                        "field {field} variable part {middle:?} escapes the approved scope"
                    ));
                }
            }
            ScopeConstraint::Reference { .. } => {}
            ScopeConstraint::UnboundedReference { field, reference } => {
                return Err(format!(
                    "field {field} is fed by {reference} with no approved bound"
                ));
            }
        }
    }
    Ok(())
}

/// Verdict for one invocation against its approved scope: `Ok` carries
/// the pinned provider id to bind scope approval to; `Err` names why
/// the invocation is outside the approved scope and must ask for fresh
/// approval instead of silently running. A missing scope entry
/// (registered before this scope existed) and, when
/// `require_provider`, an unpinned provider are both outside scope:
/// the executor treats `scope_provider_id = None` as "any provider",
/// so an unpinned scope must never approve.
fn scope_verdict(
    scope: Option<&StepScope>,
    capability_id: &str,
    major_version: u64,
    resolved_input: &Value,
    require_provider: bool,
) -> Result<Option<String>, String> {
    let Some(scope) = scope else {
        return Err("no approved scope registered for this invocation".to_owned());
    };
    if scope.capability_id != capability_id || scope.major_version != major_version {
        return Err(format!(
            "approved scope is for {}@{}, not {capability_id}@{major_version}",
            scope.capability_id, scope.major_version
        ));
    }
    if require_provider && scope.provider_id.is_none() {
        return Err("approved scope pins no provider".to_owned());
    }
    check_scope(scope, resolved_input)?;
    Ok(scope.provider_id.clone())
}

/// Scope verdict for one agent-step invocation, recording an explicit
/// report line when it falls outside the approved scope. The
/// registered constraints must match exactly what the executing
/// definition derives (identity, budget, task template, output
/// schema); a legacy scope registered before task/schema binding, or
/// a definition diverged from registration, asks until re-registered.
/// `main` binds to the provider pinned in the run record at run
/// start; without a pin (no designated main agent, or a legacy run
/// journaled before pinning) it fails closed and never approves.
fn agent_scope_verdict(
    run: &mut RunRecord,
    step: &Step,
    agent: &str,
    task: &Value,
    output_schema: &Value,
    budget: &AgentBudget,
    input: &Value,
) -> (bool, Option<String>) {
    let step_scope = run.workflow.approved_scope.for_step(&step.id);
    let expected = agent_scope_constraints(agent, task, output_schema, budget);
    let verdict = match step_scope {
        Some(scope) if scope.constraints != expected => {
            // Name the diverging fields (e.g. `$.task`,
            // `$.output_schema`) so the report shows what changed.
            let mut diverging: Vec<&str> = expected
                .iter()
                .filter(|constraint| !scope.constraints.contains(constraint))
                .map(constraint_field)
                .collect();
            diverging.sort_unstable();
            diverging.dedup();
            Err(format!(
                "approved scope does not bind {} (registered before task/schema scope was enforced, or the definition diverged from registration); re-register the workflow",
                diverging.join(", ")
            ))
        }
        _ if agent == "main" && run.pinned_main_provider_id.is_none() => Err(
            "no main agent was designated at run start, so agent=\"main\" has no pinned provider"
                .to_owned(),
        ),
        _ => scope_verdict(step_scope, "agent.run", 1, input, agent != "main").map(|provider| {
            if agent == "main" {
                run.pinned_main_provider_id.clone()
            } else {
                provider
            }
        }),
    };
    if let Err(reason) = &verdict {
        run.report.push(format!(
            "agent step {} is outside its approved scope ({reason}); fresh approval required",
            step.id
        ));
    }
    (verdict.is_ok(), verdict.ok().flatten())
}

/// Scope verdict for one compensation invocation, recording an
/// explicit report line when it falls outside the approved scope.
/// Compensation runs scope-approved only inside the scope registered
/// for it: pinned provider (enforced by the executor against the
/// resolved provider) and input constraints checked against the
/// actual resolved input. Outside scope — including workflows
/// registered before compensation scope existed, which have no entry —
/// it asks for fresh approval (denied unattended); it never silently
/// approves.
fn compensation_scope_verdict(
    run: &mut RunRecord,
    prior: &Step,
    compensation: &Compensation,
    input: &Value,
) -> (bool, Option<String>) {
    let comp_scope = run.workflow.approved_scope.for_compensation(&prior.id);
    let verdict = scope_verdict(
        comp_scope,
        compensation.capability_id.as_str(),
        compensation.major_version,
        input,
        true,
    );
    if let Err(reason) = &verdict {
        let hint = if comp_scope.is_none() {
            "; re-register the workflow to approve compensation scope"
        } else {
            ""
        };
        run.report.push(format!(
            "compensation for step {} is outside its approved scope ({reason}); fresh approval required{hint}",
            prior.id
        ));
    }
    (verdict.is_ok(), verdict.ok().flatten())
}

fn lookup_field<'a>(value: &'a Value, field: &str) -> Option<&'a Value> {
    let mut current = value;
    let mut rest = field.strip_prefix('$')?;
    while !rest.is_empty() {
        if let Some(stripped) = rest.strip_prefix('.') {
            let end = stripped.find(['.', '[']).unwrap_or(stripped.len());
            current = current.get(&stripped[..end])?;
            rest = &stripped[end..];
        } else {
            let stripped = rest.strip_prefix('[')?;
            let end = stripped.find(']')?;
            let index: usize = stripped[..end].parse().ok()?;
            current = current.get(index)?;
            rest = &stripped[end + 1..];
        }
    }
    Some(current)
}

/// Run lifecycle states (workflow.md §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// Executing.
    Running,
    /// Waiting (approval, event, agent, or user decision on unknown).
    Waiting,
    /// All steps succeeded (or condition exited cleanly).
    Succeeded,
    /// A step failed under `stop`, or compensation was incomplete.
    Failed,
    /// Compensation in progress.
    Compensating,
    /// Prior steps compensated after a failure/denial.
    Compensated,
    /// Cancelled by the user.
    Cancelled,
}

impl RunState {
    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Compensating => "compensating",
            Self::Compensated => "compensated",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parses the wire name.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "running" => Some(Self::Running),
            "waiting" => Some(Self::Waiting),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "compensating" => Some(Self::Compensating),
            "compensated" => Some(Self::Compensated),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// Terminal states never resume.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Compensated | Self::Cancelled
        )
    }
}

/// Step journal states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    /// Intent recorded, outcome not yet known (crash window).
    Intent,
    /// Succeeded; output stored for resume.
    Succeeded,
    /// Failed with a normalized kind.
    Failed,
    /// Outcome unknown; non-idempotent steps stop here for the user.
    Unknown,
    /// Skipped by condition or optional-continue bookkeeping.
    Skipped,
    /// Compensation for this step succeeded.
    Compensated,
    /// Compensation was attempted and failed or was refused.
    CompensationFailed,
}

impl StepState {
    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Intent => "intent",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::Skipped => "skipped",
            Self::Compensated => "compensated",
            Self::CompensationFailed => "compensation_failed",
        }
    }

    /// Parses the wire name.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "intent" => Some(Self::Intent),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "unknown" => Some(Self::Unknown),
            "skipped" => Some(Self::Skipped),
            "compensated" => Some(Self::Compensated),
            "compensation_failed" => Some(Self::CompensationFailed),
            _ => None,
        }
    }
}

/// One journaled step record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepRecord {
    /// Step id.
    pub step_id: String,
    /// Journal state.
    pub state: StepState,
    /// Idempotency key (`run_id:step_id`, compensation appends
    /// `:compensate`).
    pub idempotency_key: String,
    /// Executor execution id, when dispatched.
    pub execution_id: Option<String>,
    /// Resolved input (for compensation references and audit display).
    pub input: Option<Value>,
    /// Stored output for resume (`None` when blob-referenced; the store
    /// resolves the handle before handing the record to the engine).
    pub output: Option<Value>,
    /// Normalized error kind on failure.
    pub error_kind: Option<ErrorKind>,
    /// Human-readable failure / skip reason.
    pub detail: Option<String>,
    /// Derived non-determinism marker.
    pub non_deterministic: bool,
    /// Step start, unix milliseconds.
    pub started_at_ms: i64,
    /// Step finish, unix milliseconds.
    pub finished_at_ms: Option<i64>,
}

/// One journaled run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    /// Run id.
    pub run_id: String,
    /// Correlation id shared by every step execution and audit entry.
    pub correlation_id: String,
    /// Pinned registered definition (version pinned at run start).
    pub workflow: RegisteredWorkflow,
    /// Run input.
    pub input: Value,
    /// Provider of the designated main agent, resolved once at run
    /// start and journaled with the run when any step uses
    /// `agent = "main"`. Scope approval for those steps binds to this
    /// provider, so a designation change mid-run (or on resume)
    /// cannot move the destination. `None` when no step needs it, no
    /// main agent was designated at run start, or the run was
    /// journaled before pinning existed — the last two fail closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_main_provider_id: Option<String>,
    /// What triggered the run.
    pub trigger: TriggerSource,
    /// Scheduler occurrence that created the run, when scheduled.
    pub occurrence_id: Option<String>,
    /// Schedule that created the run, when scheduled.
    pub schedule_id: Option<String>,
    /// Lifecycle state.
    pub state: RunState,
    /// Step records by step id.
    pub steps: BTreeMap<String, StepRecord>,
    /// Model cost of execution in micro-units; zero for deterministic
    /// runs, accumulated from agent/llm steps otherwise.
    pub model_cost_micros: u64,
    /// Final report lines (compensations, unknowns, denials).
    pub report: Vec<String>,
    /// Run start, unix milliseconds.
    pub started_at_ms: i64,
    /// Run finish, unix milliseconds.
    pub finished_at_ms: Option<i64>,
}

/// Durable run journal. Intent is recorded before dispatch; a journal
/// failure stops execution rather than running unrecorded.
pub trait WorkflowJournal: Send + Sync {
    /// Creates a run record. Duplicate `occurrence_id` must fail so a
    /// scheduler occurrence can never create two runs.
    ///
    /// # Errors
    /// Message on failure (including duplicate occurrence).
    fn create_run(&self, run: &RunRecord) -> Result<(), String>;
    /// Loads a run with all step records.
    ///
    /// # Errors
    /// Message on failure.
    fn load_run(&self, run_id: &str) -> Result<Option<RunRecord>, String>;
    /// Persists run state/report/cost/finish.
    ///
    /// # Errors
    /// Message on failure.
    fn update_run(&self, run: &RunRecord) -> Result<(), String>;
    /// Inserts or replaces one step record.
    ///
    /// # Errors
    /// Message on failure.
    fn upsert_step(&self, run_id: &str, step: &StepRecord) -> Result<(), String>;
}

/// In-memory journal (tests, dry runs). The CLI store provides the
/// SQLite implementation with the same semantics.
#[derive(Debug, Default)]
pub struct InMemoryJournal {
    runs: Mutex<BTreeMap<String, RunRecord>>,
}

impl WorkflowJournal for InMemoryJournal {
    fn create_run(&self, run: &RunRecord) -> Result<(), String> {
        let mut runs = self.runs.lock().map_err(|_| "journal lock poisoned")?;
        if runs.contains_key(&run.run_id) {
            return Err(format!("run {} already exists", run.run_id));
        }
        if let Some(occurrence) = &run.occurrence_id
            && runs
                .values()
                .any(|existing| existing.occurrence_id.as_ref() == Some(occurrence))
        {
            return Err(format!("occurrence {occurrence} already has a run"));
        }
        runs.insert(run.run_id.clone(), run.clone());
        Ok(())
    }

    fn load_run(&self, run_id: &str) -> Result<Option<RunRecord>, String> {
        let runs = self.runs.lock().map_err(|_| "journal lock poisoned")?;
        Ok(runs.get(run_id).cloned())
    }

    fn update_run(&self, run: &RunRecord) -> Result<(), String> {
        let mut runs = self.runs.lock().map_err(|_| "journal lock poisoned")?;
        let Some(existing) = runs.get_mut(&run.run_id) else {
            return Err(format!("run {} not found", run.run_id));
        };
        existing.state = run.state;
        existing.model_cost_micros = run.model_cost_micros;
        existing.report.clone_from(&run.report);
        existing.finished_at_ms = run.finished_at_ms;
        Ok(())
    }

    fn upsert_step(&self, run_id: &str, step: &StepRecord) -> Result<(), String> {
        let mut runs = self.runs.lock().map_err(|_| "journal lock poisoned")?;
        let Some(run) = runs.get_mut(run_id) else {
            return Err(format!("run {run_id} not found"));
        };
        run.steps.insert(step.step_id.clone(), step.clone());
        Ok(())
    }
}

/// One capability invocation requested by the engine. The runner routes
/// it through the executor (policy, approval, journal, audit) with a
/// `workflow-run` principal.
#[derive(Debug, Clone)]
pub struct StepInvocation {
    /// Capability to invoke.
    pub capability_id: CapabilityId,
    /// Contract MAJOR version.
    pub major_version: u64,
    /// Resolved input.
    pub input: Value,
    /// Idempotency key for this step attempt (stable across resume).
    pub idempotency_key: String,
    /// True when the resolved input is inside the approved scope, so an
    /// `ask` decision is satisfied by registration approval. A `deny`
    /// is never overridden.
    pub scope_approved: bool,
    /// Provider the approved scope binds to, when known.
    pub scope_provider_id: Option<String>,
    /// Provider this invocation must be routed to, when the step
    /// names its destination: a named agent's provider, or the main
    /// agent provider pinned at run start. Routing must not resolve
    /// `agent = "main"` again at invoke time. `None` for ordinary
    /// capability steps.
    pub pinned_provider_id: Option<String>,
    /// Run correlation id.
    pub correlation_id: String,
    /// Run trigger.
    pub trigger: TriggerSource,
    /// Workflow run id (principal id).
    pub run_id: String,
}

/// Successful step invocation result.
#[derive(Debug, Clone)]
pub struct StepOutput {
    /// Provider output.
    pub output: Value,
    /// Executor execution id.
    pub execution_id: String,
    /// Model cost charged by this invocation, micro-units.
    pub model_cost_micros: u64,
}

/// Failed step invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepFailure {
    /// Normalized kind.
    pub kind: ErrorKind,
    /// Human-readable detail.
    pub message: String,
}

/// Executes capability/agent steps for the engine. Implementations must
/// go through the single executor pipeline; there is no shortcut.
pub trait StepRunner: Send + Sync {
    /// Invokes one capability.
    fn invoke<'a>(
        &'a self,
        invocation: StepInvocation,
    ) -> Pin<Box<dyn Future<Output = Result<StepOutput, StepFailure>> + Send + 'a>>;

    /// Idempotency class of a capability at a MAJOR version, for
    /// unknown-outcome handling. `None` when unregistered.
    fn idempotency_of(&self, capability_id: &CapabilityId, major: u64) -> Option<Idempotency>;

    /// Provider id of the currently designated main agent
    /// (`agent-<id>`), resolved once by the engine at run start and
    /// journaled as the run's pin. `None` — the default — means no
    /// main agent is designated: `agent = "main"` steps then fail
    /// closed instead of running scope-approved on whoever resolves
    /// at invoke time.
    fn resolve_main_provider(&self) -> Option<String> {
        None
    }
}

/// Waits for a durable event (`wait_event` steps). Events at or before
/// `after_ms` must not satisfy the wait.
pub trait EventWaiter: Send + Sync {
    /// Waits up to `deadline_ms` for `topic`; returns the payload.
    fn wait<'a>(
        &'a self,
        topic: &'a str,
        after_ms: i64,
        deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Value>, StepFailure>> + Send + 'a>>;
}

/// Event waiter that never delivers (no event source wired).
#[derive(Debug, Default)]
pub struct NoEventWaiter;

impl EventWaiter for NoEventWaiter {
    fn wait<'a>(
        &'a self,
        _topic: &'a str,
        _after_ms: i64,
        _deadline_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Value>, StepFailure>> + Send + 'a>> {
        Box::pin(async { Ok(None) })
    }
}

/// Clock abstraction so delay/wait/resume are fake-clock testable.
pub trait Clock: Send + Sync {
    /// Current unix milliseconds.
    fn now_ms(&self) -> i64;
    /// Sleeps `ms` (fake clocks advance instantly).
    fn sleep_ms<'a>(&'a self, ms: u64) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// Wall clock.
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    }

    fn sleep_ms<'a>(&'a self, ms: u64) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(tokio::time::sleep(std::time::Duration::from_millis(ms)))
    }
}

/// Resolves typed references and templates against run input and stored
/// step records. A missing value is an error, never an empty string.
///
/// # Errors
/// Message naming the unresolvable reference.
pub fn resolve_value(
    template: &Value,
    run_input: &Value,
    steps: &BTreeMap<String, StepRecord>,
) -> Result<Value, String> {
    match template {
        Value::Object(map) => {
            if map.len() == 1
                && let Some(reference) = map.get("ref").and_then(Value::as_str)
            {
                return resolve_reference(reference, run_input, steps);
            }
            if let Some(text) = map.get("template").and_then(Value::as_str) {
                let vars = map.get("vars").cloned().unwrap_or(Value::Null);
                let resolved_vars = resolve_value(&vars, run_input, steps)?;
                return render_template(text, &resolved_vars).map(Value::String);
            }
            let mut out = serde_json::Map::new();
            for (key, child) in map {
                out.insert(key.clone(), resolve_value(child, run_input, steps)?);
            }
            Ok(Value::Object(out))
        }
        Value::Array(items) => items
            .iter()
            .map(|item| resolve_value(item, run_input, steps))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        scalar => Ok(scalar.clone()),
    }
}

fn resolve_reference(
    reference: &str,
    run_input: &Value,
    steps: &BTreeMap<String, StepRecord>,
) -> Result<Value, String> {
    let parts: Vec<&str> = reference.split('.').collect();
    let (mut current, rest): (Value, &[&str]) = match parts.first().copied() {
        Some("run") => (run_input.clone(), &parts[1..]),
        Some("steps") if parts.len() >= 3 => {
            let record = steps
                .get(parts[1])
                .ok_or_else(|| format!("reference {reference:?}: step has no record"))?;
            let base = match parts[2] {
                "output" => record
                    .output
                    .clone()
                    .ok_or_else(|| format!("reference {reference:?}: step has no output"))?,
                "input" => record
                    .input
                    .clone()
                    .ok_or_else(|| format!("reference {reference:?}: step has no input"))?,
                _ => {
                    return Err(format!(
                        "reference {reference:?} must read .output or .input"
                    ));
                }
            };
            (base, &parts[3..])
        }
        _ => {
            return Err(format!(
                "reference {reference:?} must start with run. or steps."
            ));
        }
    };
    for part in rest {
        current = match current.get(part) {
            Some(value) => value.clone(),
            None => {
                // Numeric path segments index arrays.
                match part.parse::<usize>().ok().and_then(|i| current.get(i)) {
                    Some(value) => value.clone(),
                    None => return Err(format!("reference {reference:?}: missing {part:?}")),
                }
            }
        };
    }
    Ok(current)
}

fn render_template(template: &str, vars: &Value) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('}') else {
            return Err(format!("template {template:?} has an unclosed variable"));
        };
        let name = &rest[open + 1..open + close];
        let value = vars
            .get(name)
            .ok_or_else(|| format!("template variable {name:?} has no value"))?;
        match value {
            Value::String(text) => out.push_str(text),
            Value::Number(number) => out.push_str(&number.to_string()),
            Value::Bool(flag) => out.push_str(&flag.to_string()),
            _ => return Err(format!("template variable {name:?} is not a scalar")),
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn compare(actual: &Value, op: CompareOp, expected: &Value) -> bool {
    match op {
        CompareOp::Eq => actual == expected,
        CompareOp::Ne => actual != expected,
        CompareOp::Exists => !actual.is_null(),
        CompareOp::Contains => match (actual, expected) {
            (Value::String(haystack), Value::String(needle)) => haystack.contains(needle),
            (Value::Array(items), needle) => items.contains(needle),
            _ => false,
        },
        CompareOp::Gt | CompareOp::Gte | CompareOp::Lt | CompareOp::Lte => {
            let ordering = match (actual, expected) {
                (Value::Number(a), Value::Number(b)) => a
                    .as_f64()
                    .zip(b.as_f64())
                    .and_then(|(a, b)| a.partial_cmp(&b)),
                (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
                _ => None,
            };
            matches!(
                (op, ordering),
                (CompareOp::Gt, Some(std::cmp::Ordering::Greater))
                    | (
                        CompareOp::Gte,
                        Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
                    )
                    | (CompareOp::Lt, Some(std::cmp::Ordering::Less))
                    | (
                        CompareOp::Lte,
                        Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
                    )
            )
        }
    }
}

/// The workflow engine over a journal, a step runner, an event waiter
/// and a clock.
pub struct WorkflowEngine<J, R, W, C> {
    journal: std::sync::Arc<J>,
    runner: std::sync::Arc<R>,
    waiter: std::sync::Arc<W>,
    clock: std::sync::Arc<C>,
}

impl<J, R, W, C> WorkflowEngine<J, R, W, C>
where
    J: WorkflowJournal,
    R: StepRunner,
    W: EventWaiter,
    C: Clock,
{
    /// Builds an engine.
    pub fn new(
        journal: std::sync::Arc<J>,
        runner: std::sync::Arc<R>,
        waiter: std::sync::Arc<W>,
        clock: std::sync::Arc<C>,
    ) -> Self {
        Self {
            journal,
            runner,
            waiter,
            clock,
        }
    }

    /// Starts a new run of a registered workflow and executes it.
    /// The definition version is pinned in the journal at creation.
    ///
    /// # Errors
    /// [`WorkflowError`] on validation, journal or run failure. The run
    /// record is journaled in every case after creation.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_run(
        &self,
        run_id: String,
        correlation_id: String,
        workflow: RegisteredWorkflow,
        input: Value,
        trigger: TriggerSource,
        occurrence_id: Option<String>,
        schedule_id: Option<String>,
    ) -> Result<RunRecord, WorkflowError> {
        validate(&workflow.definition.run_input_schema, &input).map_err(|reason| {
            WorkflowError::run(ErrorKind::InvalidInput, format!("run input: {reason}"))
        })?;
        // Pin the designated main agent's provider before the run is
        // journaled: every `agent = "main"` step in this run binds to
        // this provider, whatever the designation does afterwards.
        let needs_main = workflow
            .definition
            .steps
            .iter()
            .any(|step| matches!(&step.body, StepBody::Agent { agent, .. } if agent == "main"));
        let pinned_main_provider_id = needs_main
            .then(|| self.runner.resolve_main_provider())
            .flatten();
        let run = RunRecord {
            run_id,
            correlation_id,
            workflow,
            input,
            pinned_main_provider_id,
            trigger,
            occurrence_id,
            schedule_id,
            state: RunState::Running,
            steps: BTreeMap::new(),
            model_cost_micros: 0,
            report: Vec::new(),
            started_at_ms: self.clock.now_ms(),
            finished_at_ms: None,
        };
        self.journal
            .create_run(&run)
            .map_err(WorkflowError::Journal)?;
        self.execute(run).await
    }

    /// Resumes a journaled run after a crash/restart. Succeeded steps
    /// are not re-executed; their stored outputs feed later references.
    ///
    /// # Errors
    /// [`WorkflowError`] when the run is unknown, terminal, or fails.
    pub async fn resume_run(&self, run_id: &str) -> Result<RunRecord, WorkflowError> {
        let run = self
            .journal
            .load_run(run_id)
            .map_err(WorkflowError::Journal)?
            .ok_or_else(|| WorkflowError::run(ErrorKind::NotFound, format!("run {run_id}")))?;
        if run.state.is_terminal() {
            return Ok(run);
        }
        self.execute(run).await
    }

    async fn execute(&self, mut run: RunRecord) -> Result<RunRecord, WorkflowError> {
        let definition = run.workflow.definition.clone();
        let mut index = 0_usize;
        while index < definition.steps.len() {
            let step = &definition.steps[index];
            if let Some(record) = run.steps.get(&step.id) {
                match record.state {
                    StepState::Succeeded | StepState::Skipped | StepState::Compensated => {
                        index += 1;
                        continue;
                    }
                    StepState::Unknown => {
                        return self.stop_unknown(&mut run, step);
                    }
                    StepState::Intent => {
                        // Crash between intent and outcome. Keyed and
                        // idempotent steps re-execute with the same key;
                        // non-idempotent steps stop for the user.
                        let class = self.step_idempotency(step);
                        if class == Some(Idempotency::NonIdempotent) {
                            let mut record = record.clone();
                            record.state = StepState::Unknown;
                            record.error_kind = Some(ErrorKind::OutcomeUnknown);
                            record.detail = Some(
                                "crash after intent; effect may or may not have happened"
                                    .to_owned(),
                            );
                            self.record_step(&mut run, record)?;
                            return self.stop_unknown(&mut run, step);
                        }
                    }
                    StepState::Failed | StepState::CompensationFailed => {
                        // A recorded failure under stop/compensate already
                        // ended the run; under continue it is final too.
                        index += 1;
                        continue;
                    }
                }
            }
            if self.clock.now_ms() - run.started_at_ms
                > i64::try_from(definition.run_cap_ms).unwrap_or(i64::MAX)
            {
                return self.fail_run(
                    &mut run,
                    step,
                    ErrorKind::Timeout,
                    "whole-run duration cap exceeded",
                );
            }
            match self.execute_step(&mut run, step).await? {
                StepFlow::Next => index += 1,
                StepFlow::JumpTo(target) => {
                    index = definition
                        .steps
                        .iter()
                        .position(|candidate| candidate.id == target)
                        .unwrap_or(definition.steps.len());
                }
                StepFlow::EndRun => return Ok(run),
            }
        }
        run.state = RunState::Succeeded;
        run.finished_at_ms = Some(self.clock.now_ms());
        self.journal
            .update_run(&run)
            .map_err(WorkflowError::Journal)?;
        Ok(run)
    }

    fn step_idempotency(&self, step: &Step) -> Option<Idempotency> {
        match &step.body {
            StepBody::Capability {
                capability_id,
                major_version,
                ..
            } => self.runner.idempotency_of(capability_id, *major_version),
            StepBody::Agent { .. } => Some(Idempotency::Keyed),
            _ => Some(Idempotency::Idempotent),
        }
    }

    fn record_step(&self, run: &mut RunRecord, record: StepRecord) -> Result<(), WorkflowError> {
        self.journal
            .upsert_step(&run.run_id, &record)
            .map_err(WorkflowError::Journal)?;
        run.steps.insert(record.step_id.clone(), record);
        Ok(())
    }

    fn stop_unknown(&self, run: &mut RunRecord, step: &Step) -> Result<RunRecord, WorkflowError> {
        run.state = RunState::Waiting;
        run.report.push(format!(
            "step {} outcome unknown; automatic retry forbidden for non-idempotent work, user decision required",
            step.id
        ));
        self.journal
            .update_run(run)
            .map_err(WorkflowError::Journal)?;
        Ok(run.clone())
    }

    #[allow(clippy::too_many_lines)] // one arm per step kind
    async fn execute_step(
        &self,
        run: &mut RunRecord,
        step: &Step,
    ) -> Result<StepFlow, WorkflowError> {
        let started = self.clock.now_ms();
        let key = format!("{}:{}", run.run_id, step.id);
        let base = StepRecord {
            step_id: step.id.clone(),
            state: StepState::Intent,
            idempotency_key: key.clone(),
            execution_id: None,
            input: None,
            output: None,
            error_kind: None,
            detail: None,
            non_deterministic: step.non_deterministic(),
            started_at_ms: run
                .steps
                .get(&step.id)
                .map_or(started, |record| record.started_at_ms),
            finished_at_ms: None,
        };
        match &step.body {
            StepBody::Condition {
                reference,
                op,
                value,
                skip_to,
            } => {
                let actual = resolve_reference(reference, &run.input, &run.steps);
                let (result, detail) = match &actual {
                    Ok(actual) => (compare(actual, *op, value), None),
                    Err(reason) if *op == CompareOp::Exists => (false, Some(reason.clone())),
                    Err(reason) => {
                        return self
                            .step_failed(run, step, base, ErrorKind::InvalidInput, reason.clone())
                            .await;
                    }
                };
                let mut record = base;
                record.state = StepState::Succeeded;
                record.output = Some(serde_json::json!({"result": result}));
                record.detail = detail;
                record.finished_at_ms = Some(self.clock.now_ms());
                self.record_step(run, record)?;
                if result {
                    Ok(StepFlow::Next)
                } else {
                    let target = skip_to.clone().unwrap_or_default();
                    // Mark jumped-over steps skipped for an honest journal.
                    let definition = run.workflow.definition.clone();
                    let from = definition
                        .steps
                        .iter()
                        .position(|candidate| candidate.id == step.id)
                        .unwrap_or(0);
                    let to = definition
                        .steps
                        .iter()
                        .position(|candidate| candidate.id == target)
                        .unwrap_or(definition.steps.len());
                    for skipped in &definition.steps[from + 1..to] {
                        if !run.steps.contains_key(&skipped.id) {
                            self.record_step(
                                run,
                                StepRecord {
                                    step_id: skipped.id.clone(),
                                    state: StepState::Skipped,
                                    idempotency_key: format!("{}:{}", run.run_id, skipped.id),
                                    execution_id: None,
                                    input: None,
                                    output: None,
                                    error_kind: None,
                                    detail: Some(format!("condition {} was false", step.id)),
                                    non_deterministic: skipped.non_deterministic(),
                                    started_at_ms: self.clock.now_ms(),
                                    finished_at_ms: Some(self.clock.now_ms()),
                                },
                            )?;
                        }
                    }
                    Ok(StepFlow::JumpTo(target))
                }
            }
            StepBody::Delay { delay_ms } => {
                self.record_step(run, base.clone())?;
                let elapsed = self.clock.now_ms() - base.started_at_ms;
                let remaining = i64::try_from(*delay_ms).unwrap_or(i64::MAX) - elapsed;
                if remaining > 0 {
                    self.clock
                        .sleep_ms(u64::try_from(remaining).unwrap_or(0))
                        .await;
                }
                let mut record = base;
                record.state = StepState::Succeeded;
                record.output = Some(serde_json::json!({"delayed_ms": delay_ms}));
                record.finished_at_ms = Some(self.clock.now_ms());
                self.record_step(run, record)?;
                Ok(StepFlow::Next)
            }
            StepBody::WaitEvent { topic, deadline_ms } => {
                self.record_step(run, base.clone())?;
                let elapsed = self.clock.now_ms() - base.started_at_ms;
                let remaining = i64::try_from(*deadline_ms).unwrap_or(i64::MAX) - elapsed;
                if remaining <= 0 {
                    return self
                        .step_failed(
                            run,
                            step,
                            base,
                            ErrorKind::Timeout,
                            format!("wait_event {topic} deadline exceeded"),
                        )
                        .await;
                }
                match self
                    .waiter
                    .wait(
                        topic,
                        base.started_at_ms,
                        u64::try_from(remaining).unwrap_or(0),
                    )
                    .await
                {
                    Ok(Some(payload)) => {
                        let mut record = base;
                        record.state = StepState::Succeeded;
                        record.output = Some(payload);
                        record.finished_at_ms = Some(self.clock.now_ms());
                        self.record_step(run, record)?;
                        Ok(StepFlow::Next)
                    }
                    Ok(None) => {
                        self.step_failed(
                            run,
                            step,
                            base,
                            ErrorKind::Timeout,
                            format!("wait_event {topic} timed out"),
                        )
                        .await
                    }
                    Err(failure) => {
                        self.step_failed(run, step, base, failure.kind, failure.message)
                            .await
                    }
                }
            }
            StepBody::Capability {
                capability_id,
                major_version,
                input,
            } => {
                let resolved = match resolve_value(input, &run.input, &run.steps) {
                    Ok(resolved) => resolved,
                    Err(reason) => {
                        return self
                            .step_failed(run, step, base, ErrorKind::InvalidInput, reason)
                            .await;
                    }
                };
                let verdict = scope_verdict(
                    run.workflow.approved_scope.for_step(&step.id),
                    capability_id.as_str(),
                    *major_version,
                    &resolved,
                    true,
                );
                let scope_approved = verdict.is_ok();
                let scope_provider_id = verdict.ok().flatten();
                let mut intent = base.clone();
                intent.input = Some(resolved.clone());
                self.record_step(run, intent)?;
                let invocation = StepInvocation {
                    capability_id: capability_id.clone(),
                    major_version: *major_version,
                    input: resolved,
                    idempotency_key: key,
                    scope_approved,
                    scope_provider_id,
                    pinned_provider_id: None,
                    correlation_id: run.correlation_id.clone(),
                    trigger: run.trigger,
                    run_id: run.run_id.clone(),
                };
                match self.runner.invoke(invocation).await {
                    Ok(output) => {
                        run.model_cost_micros += output.model_cost_micros;
                        let mut record = base;
                        record.state = StepState::Succeeded;
                        record.execution_id = Some(output.execution_id);
                        record.input = run.steps.get(&step.id).and_then(|r| r.input.clone());
                        record.output = Some(output.output);
                        record.finished_at_ms = Some(self.clock.now_ms());
                        self.record_step(run, record)?;
                        self.journal
                            .update_run(run)
                            .map_err(WorkflowError::Journal)?;
                        Ok(StepFlow::Next)
                    }
                    Err(failure) => {
                        self.step_failed(run, step, base, failure.kind, failure.message)
                            .await
                    }
                }
            }
            StepBody::Agent {
                agent,
                task,
                output_schema,
                budget,
                ..
            } => {
                let resolved_task = match resolve_value(task, &run.input, &run.steps) {
                    Ok(resolved) => resolved,
                    Err(reason) => {
                        return self
                            .step_failed(run, step, base, ErrorKind::InvalidInput, reason)
                            .await;
                    }
                };
                let agent_capability = CapabilityId::parse("agent.run")
                    .map_err(|e| WorkflowError::run(ErrorKind::Internal, e.to_string()))?;
                let input = serde_json::json!({
                    "agent": agent,
                    "task": resolved_task,
                    "output_schema": output_schema,
                    "budget": budget,
                    "non_deterministic": true,
                });
                let (scope_approved, scope_provider_id) =
                    agent_scope_verdict(run, step, agent, task, output_schema, budget, &input);
                // Fail closed without a destination: `main` with no
                // provider pinned at run start (none designated, or a
                // legacy journal) never reaches the runner, so it can
                // neither run scope-approved nor be re-resolved to
                // whoever is designated now.
                let pinned_provider_id = if agent == "main" {
                    run.pinned_main_provider_id.clone()
                } else {
                    Some(format!("agent-{agent}"))
                };
                let Some(pinned_provider_id) = pinned_provider_id else {
                    return self
                        .step_failed(
                            run,
                            step,
                            base,
                            ErrorKind::AgentUnavailable,
                            "agent=\"main\" but no main agent was designated at run start"
                                .to_owned(),
                        )
                        .await;
                };
                let mut intent = base.clone();
                intent.input = Some(input.clone());
                self.record_step(run, intent)?;
                let invocation = StepInvocation {
                    capability_id: agent_capability,
                    major_version: 1,
                    input,
                    idempotency_key: key,
                    scope_approved,
                    scope_provider_id,
                    pinned_provider_id: Some(pinned_provider_id),
                    correlation_id: run.correlation_id.clone(),
                    trigger: run.trigger,
                    run_id: run.run_id.clone(),
                };
                match self.runner.invoke(invocation).await {
                    Ok(output) => {
                        if let Err(reason) = validate(output_schema, &output.output) {
                            return self
                                .step_failed(
                                    run,
                                    step,
                                    base,
                                    ErrorKind::InvalidOutput,
                                    format!("agent output violates schema: {reason}"),
                                )
                                .await;
                        }
                        run.model_cost_micros += output.model_cost_micros;
                        let mut record = base;
                        record.state = StepState::Succeeded;
                        record.execution_id = Some(output.execution_id);
                        record.input = run.steps.get(&step.id).and_then(|r| r.input.clone());
                        record.output = Some(output.output);
                        record.finished_at_ms = Some(self.clock.now_ms());
                        self.record_step(run, record)?;
                        self.journal
                            .update_run(run)
                            .map_err(WorkflowError::Journal)?;
                        Ok(StepFlow::Next)
                    }
                    Err(failure) => {
                        self.step_failed(run, step, base, failure.kind, failure.message)
                            .await
                    }
                }
            }
        }
    }

    async fn step_failed(
        &self,
        run: &mut RunRecord,
        step: &Step,
        base: StepRecord,
        kind: ErrorKind,
        message: String,
    ) -> Result<StepFlow, WorkflowError> {
        let mut record = base;
        record.state = if kind == ErrorKind::OutcomeUnknown {
            StepState::Unknown
        } else {
            StepState::Failed
        };
        record.error_kind = Some(kind);
        record.detail = Some(message.clone());
        record.input = run
            .steps
            .get(&step.id)
            .and_then(|existing| existing.input.clone())
            .or(record.input);
        record.finished_at_ms = Some(self.clock.now_ms());
        self.record_step(run, record)?;
        if kind == ErrorKind::OutcomeUnknown
            && self.step_idempotency(step) == Some(Idempotency::NonIdempotent)
        {
            return self.stop_unknown(run, step).map(|_| StepFlow::EndRun);
        }
        let approval_denied = matches!(kind, ErrorKind::ApprovalRequired | ErrorKind::PolicyDenied);
        match step.on_failure {
            OnFailure::Continue if step.optional && !approval_denied => Ok(StepFlow::Next),
            OnFailure::Compensate => self.compensate(run, step, kind, &message).await,
            OnFailure::Stop | OnFailure::Continue => {
                if approval_denied {
                    // Denial stops with no new side effects; prior
                    // succeeded steps are compensated when they declared
                    // compensation, and reported either way.
                    self.compensate(run, step, kind, &message).await
                } else {
                    self.fail_run(run, step, kind, &message)
                        .map(|_| StepFlow::EndRun)
                }
            }
        }
    }

    fn fail_run(
        &self,
        run: &mut RunRecord,
        step: &Step,
        kind: ErrorKind,
        message: &str,
    ) -> Result<RunRecord, WorkflowError> {
        run.state = RunState::Failed;
        run.finished_at_ms = Some(self.clock.now_ms());
        run.report.push(format!(
            "step {} failed ({}): {message}",
            step.id,
            kind.as_str()
        ));
        for prior in run.workflow.definition.steps.clone() {
            if prior.id == step.id {
                break;
            }
            if let Some(record) = run.steps.get(&prior.id)
                && record.state == StepState::Succeeded
            {
                run.report.push(format!(
                    "prior step {} succeeded and was not compensated",
                    prior.id
                ));
            }
        }
        self.journal
            .update_run(run)
            .map_err(WorkflowError::Journal)?;
        Ok(run.clone())
    }

    /// Compensates succeeded prior steps in reverse order. Only
    /// succeeded steps with a declared compensation run; preconditions
    /// are checked against the stored output first.
    async fn compensate(
        &self,
        run: &mut RunRecord,
        failed_step: &Step,
        kind: ErrorKind,
        message: &str,
    ) -> Result<StepFlow, WorkflowError> {
        run.state = RunState::Compensating;
        self.journal
            .update_run(run)
            .map_err(WorkflowError::Journal)?;
        let definition = run.workflow.definition.clone();
        let failed_index = definition
            .steps
            .iter()
            .position(|candidate| candidate.id == failed_step.id)
            .unwrap_or(definition.steps.len());
        let mut compensated_any = false;
        let mut incomplete = false;
        for prior in definition.steps[..failed_index].iter().rev() {
            let Some(record) = run.steps.get(&prior.id).cloned() else {
                continue;
            };
            if record.state != StepState::Succeeded {
                continue;
            }
            let Some(compensation) = &prior.compensate else {
                run.report.push(format!(
                    "prior step {} succeeded; no compensation declared, effect remains",
                    prior.id
                ));
                continue;
            };
            if compensation.precondition == CompensationPrecondition::CreatedByThisStep
                && record
                    .output
                    .as_ref()
                    .and_then(|output| output.get("created"))
                    == Some(&Value::Bool(false))
            {
                run.report.push(format!(
                    "compensation for step {} refused: step did not create the resource (pre-existing user data is never removed)",
                    prior.id
                ));
                continue;
            }
            let mut input = match resolve_value(&compensation.input, &run.input, &run.steps) {
                Ok(input) => input,
                Err(reason) => {
                    incomplete = true;
                    run.report.push(format!(
                        "compensation for step {} could not resolve input: {reason}",
                        prior.id
                    ));
                    continue;
                }
            };
            if compensation.precondition == CompensationPrecondition::CreatedByThisStep
                && let Some(hash) = record
                    .output
                    .as_ref()
                    .and_then(|output| output.get("sha256"))
                    .cloned()
                && let Some(object) = input.as_object_mut()
                && !object.contains_key("expected_sha256")
            {
                object.insert("expected_sha256".to_owned(), hash);
            }
            let (scope_approved, scope_provider_id) =
                compensation_scope_verdict(run, prior, compensation, &input);
            let invocation = StepInvocation {
                capability_id: compensation.capability_id.clone(),
                major_version: compensation.major_version,
                input,
                idempotency_key: format!("{}:{}:compensate", run.run_id, prior.id),
                scope_approved,
                scope_provider_id,
                pinned_provider_id: None,
                correlation_id: run.correlation_id.clone(),
                trigger: run.trigger,
                run_id: run.run_id.clone(),
            };
            match self.runner.invoke(invocation).await {
                Ok(_) => {
                    compensated_any = true;
                    let mut updated = record;
                    updated.state = StepState::Compensated;
                    updated.detail = Some("compensated".to_owned());
                    self.record_step(run, updated)?;
                    run.report.push(format!("step {} compensated", prior.id));
                }
                Err(failure) => {
                    incomplete = true;
                    let mut updated = record;
                    updated.state = StepState::CompensationFailed;
                    updated.detail = Some(failure.message.clone());
                    self.record_step(run, updated)?;
                    run.report.push(format!(
                        "compensation for step {} failed ({}): {}; compensation incomplete",
                        prior.id,
                        failure.kind.as_str(),
                        failure.message
                    ));
                }
            }
        }
        run.report.push(format!(
            "step {} failed ({}): {message}",
            failed_step.id,
            kind.as_str()
        ));
        run.state = if incomplete {
            RunState::Failed
        } else if compensated_any {
            RunState::Compensated
        } else {
            RunState::Failed
        };
        run.finished_at_ms = Some(self.clock.now_ms());
        self.journal
            .update_run(run)
            .map_err(WorkflowError::Journal)?;
        Ok(StepFlow::EndRun)
    }
}

enum StepFlow {
    Next,
    JumpTo(String),
    EndRun,
}

/// What signals a workflow instance to run. Triggers only signal;
/// they never execute steps themselves. Time is one trigger among
/// others: one-shot, scheduled, event-driven, loop and streaming
/// workflows are one architecture with different triggers (#132).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkflowTrigger {
    /// Run only when the user asks.
    Manual,
    /// Run every `interval_ms` (clock trigger).
    Interval {
        /// Milliseconds between runs (minimum 1000).
        interval_ms: u64,
    },
    /// Run when an event on `topic` arrives.
    Event {
        /// Event topic to listen on.
        topic: String,
    },
    /// Continuous loop: rerun after `pause_ms` until stopped or
    /// `max_iterations` reached (0 = until stopped).
    Loop {
        /// Pause between iterations in milliseconds.
        pause_ms: u64,
        /// Iteration cap; 0 means until stopped.
        max_iterations: u64,
    },
    /// Streaming data on `topic`: fires with the latest unseen
    /// item only; older queued items are dropped (backpressure
    /// policy for live data such as frames or sensor readings).
    Stream {
        /// Stream topic to consume.
        topic: String,
    },
}

impl WorkflowTrigger {
    /// Validates trigger parameters.
    ///
    /// # Errors
    /// Message naming the invalid parameter.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Manual | Self::Loop { .. } => Ok(()),
            Self::Interval { interval_ms } if *interval_ms >= 1000 => Ok(()),
            Self::Interval { .. } => Err("interval_ms must be at least 1000".into()),
            Self::Event { topic } | Self::Stream { topic } if !topic.trim().is_empty() => Ok(()),
            Self::Event { .. } | Self::Stream { .. } => Err("event topic must not be empty".into()),
        }
    }
}

/// One live instance of a workflow template. The template is shared;
/// variables, state, trigger and grants belong to the instance, so
/// e.g. a git-pull template can have one instance per repo/branch
/// with its own repo name, local path and branch (#132).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowInstance {
    /// Stable instance id.
    pub instance_id: String,
    /// Template workflow id.
    pub workflow_id: String,
    /// Template version.
    pub version: String,
    /// Per-instance variables (fixed at creation). Secrets are never
    /// variables; they reference keychain names only.
    pub variables: Value,
    /// Persistent state kept between runs.
    pub state: Value,
    /// What signals this instance.
    pub trigger: WorkflowTrigger,
    /// `active` or `stopped`.
    pub status: String,
    /// Resource cap: maximum runs per hour (0 = no cap beyond trigger).
    pub max_runs_per_hour: u64,
    /// Runs completed so far.
    pub run_count: u64,
    /// Last run start, unix ms.
    pub last_run_at_ms: Option<i64>,
}
