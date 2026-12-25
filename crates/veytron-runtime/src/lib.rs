//! Runtime logic for Veytron: registry snapshots, execution journal
//! semantics and the tamper-evident audit hash chain.
//!
//! Infrastructure (SQLite, process host) lives in the CLI crate; the
//! MCP adapter (`mcp`) translates stdio MCP servers into registry
//! providers executed through the same pipeline as built-ins.

#![forbid(unsafe_code)]

mod audit;
mod builtins;
mod catalog;
mod executor;
mod journal;
pub mod mcp;
mod policy;
mod registry;
mod validate;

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
