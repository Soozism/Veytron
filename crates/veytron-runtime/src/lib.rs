//! Runtime logic for Veytron: registry snapshots, execution journal
//! semantics and the tamper-evident audit hash chain.
//!
//! Infrastructure (SQLite, process host, MCP) lives behind traits in
//! later phases; this crate depends only on `veytron-core`.

#![forbid(unsafe_code)]

mod audit;
mod journal;
mod registry;

pub use audit::{AuditEntry, AuditError, GENESIS_HASH, verify_chain};
pub use journal::{ExecutionOutcome, ExecutionState, JournalRecord};
pub use registry::{ProviderOffer, Registry, RegistrySnapshot};
