//! Domain errors and the normalized error catalog kinds
//! (docs/02-domain/capability-contract.md §8, docs/10-reference/error-catalog.md).

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors raised by pure domain validation.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DomainError {
    /// Capability id violates the naming contract.
    #[error("invalid capability id: {0}")]
    InvalidCapabilityId(String),
    /// Generic identifier is empty or whitespace-padded.
    #[error("invalid id: {0:?}")]
    InvalidId(String),
    /// Descriptor field violates the contract.
    #[error("invalid descriptor: {0}")]
    InvalidDescriptor(String),
    /// State machine transition is not allowed.
    #[error("invalid transition from {from} via {event}")]
    InvalidTransition {
        /// State the machine was in.
        from: &'static str,
        /// Event that was rejected.
        event: &'static str,
    },
}

/// Normalized error kind every provider maps its failures onto.
///
/// `retryable` is derived by the runtime from this table plus the
/// capability's idempotency class; providers never declare it themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Input does not match schema or domain rules.
    InvalidInput,
    /// Requested resource does not exist.
    NotFound,
    /// OS or external service refused.
    PermissionDenied,
    /// Policy layer rejected the execution.
    PolicyDenied,
    /// User approval was required and did not arrive.
    ApprovalRequired,
    /// Provider not ready or protocol unsupported.
    Unavailable,
    /// Deadline passed.
    Timeout,
    /// Caller or runtime cancelled.
    Cancelled,
    /// State conflict; needs fresh input, never auto-retried.
    Conflict,
    /// Provider or external rate limit.
    RateLimited,
    /// CPU/memory/time/queue cap reached.
    ResourceExhausted,
    /// Requested MAJOR version has no provider.
    IncompatibleVersion,
    /// Unexpected provider failure.
    Internal,
    /// Target agent disabled, unhealthy, quarantined or no main agent.
    AgentUnavailable,
    /// Delegation chain cycles or depth cap (3) exceeded.
    DelegationCycle,
    /// Token/cost/step/time budget exhausted.
    BudgetExceeded,
    /// No `llm.*` provider matches the requested traits.
    ModelUnavailable,
    /// Provider tool reported an error (masked detail accompanies it).
    ToolError,
    /// Request was sent but its effect is unknown (timeout/disconnect).
    OutcomeUnknown,
    /// Provider is not reachable; nothing was sent.
    ProviderUnavailable,
    /// Peer protocol version is outside the pinned supported set.
    ProtocolUnsupported,
    /// Provider concurrency and queue capacity are exhausted.
    Overloaded,
    /// Provider output violated its declared schema or size limits.
    InvalidOutput,
}

impl ErrorKind {
    /// Stable wire name of the kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::NotFound => "not_found",
            Self::PermissionDenied => "permission_denied",
            Self::PolicyDenied => "policy_denied",
            Self::ApprovalRequired => "approval_required",
            Self::Unavailable => "unavailable",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Conflict => "conflict",
            Self::RateLimited => "rate_limited",
            Self::ResourceExhausted => "resource_exhausted",
            Self::IncompatibleVersion => "incompatible_version",
            Self::Internal => "internal",
            Self::AgentUnavailable => "agent_unavailable",
            Self::DelegationCycle => "delegation_cycle",
            Self::BudgetExceeded => "budget_exceeded",
            Self::ModelUnavailable => "model_unavailable",
            Self::ToolError => "tool_error",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::ProtocolUnsupported => "protocol_unsupported",
            Self::Overloaded => "overloaded",
            Self::InvalidOutput => "invalid_output",
        }
    }
}
