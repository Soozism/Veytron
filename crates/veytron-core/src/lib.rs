//! Pure domain types and contracts for Veytron.
//!
//! This crate has no IO, no async and no dependency on any other workspace
//! crate (docs/08-engineering/repository-and-crates.md §3.1). It defines the
//! capability contract, principal/trigger model, error catalog kinds and the
//! provider lifecycle/health state machines.

#![forbid(unsafe_code)]

mod capability;
mod error;
mod ids;
mod principal;
mod state;

pub use capability::{
    CapabilityDescriptor, DataClassification, Idempotency, SideEffect, Streaming, TrustTier,
};
pub use error::{DomainError, ErrorKind};
pub use ids::{AgentId, CapabilityId, ProviderId, RequestId, ToolId};
pub use principal::{Principal, PrincipalChain, PrincipalKind, TriggerSource};
pub use state::{Health, Lifecycle, LifecycleEvent};
