//! Runtime logic for Veytron: registry snapshots, execution journal
//! semantics and the tamper-evident audit hash chain.
//!
//! Infrastructure (SQLite, process host) lives in the CLI crate; the
//! MCP adapter (`mcp`) translates stdio MCP servers into registry
//! providers executed through the same pipeline as built-ins.

#![forbid(unsafe_code)]

mod agent;
mod agent_loop;
mod audit;
mod authoring;
mod builtins;
mod catalog;
mod executor;
mod journal;
pub mod mcp;
mod model;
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
    IntentEntry, InvokeContext, JournalSink, ProviderError, ProviderHandler,
    approval_input_summary, approval_target_summary, queue_priority, sanitize_for_terminal,
};
pub use policy::{
    ApprovalBinding, Decision, MAX_NON_MANUAL_ALLOW_MS, PolicyEngine, PolicyQuery, PolicyRule,
    canonical_json, default_decision, now_unix_ms, payload_hash, validate_rule_registration,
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
    WorkflowEngine, WorkflowError, WorkflowInstance, WorkflowJournal, WorkflowTrigger, check_scope,
    resolve_value, validate_definition,
};

pub use agent::{
    AgentError, AgentKind, AgentManifest, AgentRegistry, AgentToolView, BUILTIN_AGENT_ID, Budget,
    BudgetLedger, DEFAULT_MAX_PARALLEL, DEFAULT_TOKEN_BUDGET, DelegationRights, Designation,
    ForbiddenAgentAction, LocalityPin, MAX_AGENT_STEPS, MAX_AGENT_TIME_MS, MAX_DELEGATION_DEPTH,
    ModelBinding, ReauthProof, Reauthenticator, UnavailableReauthenticator, Usage, agent_tool_view,
    builtin_agent_manifest, guard_user_only, parse_agent_manifest, valid_agent_id,
    validate_delegation,
};
pub use agent_loop::{
    AgentAction, AgentRunReport, AgentRunRequest, AgentRunStatus, CapabilityInvoker,
    MAX_EXTERNAL_CONTENT_CHARS, MAX_PARALLEL_CALLS, MAX_REPEATED_CALLS, cap_chars, run_agent_loop,
    strip_secret_fields,
};
pub use model::{
    ChatMessage, ChatRequest, ChatResponse, InMemorySecretStore, LatencyClass, Locality,
    MCP_PRESETS, McpPreset, ModelError, ModelProviderConfig, ModelProviderKind, ModelTrait,
    ModelUsageRecord, PROVIDER_PRESETS, ProviderPreset, RoutingCandidate, RoutingDecision,
    SecretStore, SecretValue, TokenUsage, ToolCall, ToolSpec, estimate_input_tokens,
    estimate_text_tokens, is_loopback_host, route_chat, url_host,
};
