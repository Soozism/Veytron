//! Runtime logic for Veytron: registry snapshots, execution journal
//! semantics and the tamper-evident audit hash chain.
//!
//! Infrastructure (SQLite, process host) lives in the CLI crate; the
//! MCP adapter (`mcp`) translates stdio MCP servers into registry
//! providers executed through the same pipeline as built-ins.

#![forbid(unsafe_code)]

mod audit;
mod authoring;
mod builtins;
mod catalog;
mod executor;
mod journal;
pub mod mcp;
mod policy;
mod registry;
mod scheduler;
mod validate;
mod workflow;

pub use audit::{AuditEntry, AuditError, GENESIS_HASH, verify_chain};
pub use journal::{ExecutionOutcome, ExecutionState, JournalRecord};
pub use registry::{ProviderOffer, Registry, RegistrySnapshot};

pub use builtins::{BUILTIN_PROVIDER_ID, builtin_offers, invoke_builtin, is_builtin};
pub use catalog::{
    CandidateScore, Catalog, CatalogEntry, Resolution, ResolveError, ResolveRequest, resolve,
};
pub use executor::{
    APPROVAL_TIMEOUT, ApprovalRequest, Approver, AuditSink, CancellationToken, DEFAULT_DEADLINE,
    DenyApprover, ExecutionError, ExecutionQueue, ExecutionRequest, ExecutionResult, Executor,
    IntentEntry, JournalSink, ProviderError, ProviderHandler, queue_priority,
};
pub use policy::{
    ApprovalBinding, Decision, PolicyEngine, PolicyQuery, PolicyRule, canonical_json,
    default_decision, payload_hash,
};
pub use validate::validate;

pub use authoring::{
    AuthoringCost, AuthoringError, AuthoringService, DraftPreview, DraftState, LlmChat,
    LlmChatRequest, LlmChatResponse, MAX_REPAIR_ATTEMPTS, PreviewStep, WorkflowDraft,
    WorkflowStore, build_preview, diff_definitions,
};
pub use scheduler::{
    AgentBudget, CronExpr, DstFoldPolicy, DstGapPolicy, DstMark, MAX_JITTER_SECONDS, MAX_PARALLEL,
    MISSED_RUN_CAP, MissedPlan, MissedPolicy, Occurrence, OnUnavailable, OverlapDecision,
    OverlapPolicy, Schedule, ScheduleError, ScheduleKind, ScheduleState, ScheduleTarget,
    clock_jump_ms, local_date, local_date_range_ms, overlap_decision, parse_timezone, plan_missed,
};
pub use workflow::{
    AgentUnavailable, ApprovedScope, Clock, CompareOp, Compensation, CompensationPrecondition,
    DEFAULT_RUN_CAP_MS, EventWaiter, InMemoryJournal, MAX_DELAY_MS, MAX_JOURNAL_OUTPUT_BYTES,
    MAX_RUN_CAP_MS, MAX_STEPS, NoEventWaiter, OnFailure, RegisteredWorkflow, RunRecord, RunState,
    ScopeConstraint, Step, StepBody, StepFailure, StepInvocation, StepOutput, StepRecord,
    StepRunner, StepScope, StepState, SystemClock, ValidationIssue, WorkflowDefinition,
    WorkflowEngine, WorkflowError, WorkflowJournal, check_scope, resolve_value,
    validate_definition,
};
