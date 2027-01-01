//! Execution journal semantics: write-ahead intent, then outcome.
//!
//! An intent record is committed (synchronous=FULL) before dispatch. If
//! the daemon dies before the outcome is recorded, recovery marks the
//! execution `unknown` — never a fabricated success — and non-idempotent
//! work is not silently retried.

use serde::{Deserialize, Serialize};
use veytron_core::{CapabilityId, ErrorKind, Principal, TriggerSource};

/// Lifecycle state of one journaled execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionState {
    /// Intent recorded, dispatch not yet confirmed.
    Intent,
    /// Running.
    Running,
    /// Finished successfully.
    Succeeded,
    /// Finished with a normalized error.
    Failed,
    /// Outcome unknown after crash/timeout; needs user resolution for
    /// non-idempotent capabilities.
    Unknown,
    /// Cancelled by caller or runtime.
    Cancelled,
}

impl ExecutionState {
    /// Terminal states never transition again.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Unknown | Self::Cancelled
        )
    }

    /// State recovery assigns to a non-terminal record found at startup.
    #[must_use]
    pub const fn recovered(self) -> Self {
        if self.is_terminal() {
            self
        } else {
            Self::Unknown
        }
    }
}

/// Final outcome attached to a journal record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionOutcome {
    /// Terminal state.
    pub state: ExecutionState,
    /// Normalized error kind when failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ErrorKind>,
    /// Hash of the output payload (payload itself may be blob-referenced).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_hash: Option<String>,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
}

/// One execution journal record (intent plus optional outcome).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalRecord {
    /// Execution id (`UUIDv7` string).
    pub execution_id: String,
    /// Correlation id of the whole chain.
    pub correlation_id: String,
    /// Capability that was invoked.
    pub capability_id: CapabilityId,
    /// Authenticated caller.
    pub principal: Principal,
    /// What triggered the invocation.
    pub trigger: TriggerSource,
    /// Hash of the canonical input (never the raw secret-bearing input).
    pub input_hash: String,
    /// Current state.
    pub state: ExecutionState,
    /// Outcome once terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ExecutionOutcome>,
    /// Creation time, unix milliseconds.
    pub created_at_unix_ms: i64,
}
