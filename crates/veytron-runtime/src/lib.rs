//! Runtime logic for Veytron: registry snapshots, execution journal
//! semantics and the tamper-evident audit hash chain.
//!
//! Infrastructure (SQLite, process host, MCP) lives behind traits in
//! later phases; this crate depends only on `veytron-core`.

#![forbid(unsafe_code)]

mod audit;
mod builtins;
mod catalog;
mod executor;
mod journal;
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
    IntentEntry, JournalSink, ProviderHandler, queue_priority,
};
pub use policy::{
    ApprovalBinding, Decision, PolicyEngine, PolicyQuery, PolicyRule, canonical_json,
    default_decision, payload_hash,
};
pub use validate::validate;
