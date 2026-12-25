//! The capability contract (docs/02-domain/capability-contract.md §4-§7).

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::{CapabilityId, DomainError, ErrorKind};

/// Side-effect class; severity order is linear
/// `none < read < write < external < destructive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffect {
    /// Pure computation, no external state read.
    None,
    /// Reads state without changing it.
    Read,
    /// Reversible local state change.
    Write,
    /// Effect outside the user's machine.
    External,
    /// Irreversible deletion or change.
    Destructive,
}

/// Whether repeating an invocation is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Idempotency {
    /// Repetition with same input has no extra effect; auto-retry allowed.
    Idempotent,
    /// Safe with a unique key; runtime generates and reuses it on retry.
    Keyed,
    /// Repetition may double the effect; auto-retry forbidden.
    NonIdempotent,
}

impl Idempotency {
    /// True when the runtime may retry automatically after an ambiguous
    /// failure (timeout/unavailable).
    #[must_use]
    pub const fn allows_auto_retry(self) -> bool {
        matches!(self, Self::Idempotent | Self::Keyed)
    }
}

/// Streaming mode of a capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Streaming {
    /// Single request, single result.
    None,
    /// Provider sends progress/result messages, then a final message.
    Server,
    /// Both sides send messages.
    Bidirectional,
}

/// Classification of input/output data; basis for policy and cloud routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataClassification {
    /// Safe to share.
    Public,
    /// Personal data of the user.
    Personal,
    /// Sensitive data; never routed to cloud model providers.
    Sensitive,
}

/// Trust tier of a provider offer, assigned by the runtime from signature
/// and install source; a tool cannot declare its own tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum TrustTier {
    /// Built-in shipped with the core; allowlist only, no IO/network.
    T0,
    /// Official, signed with the project key.
    T1,
    /// Third-party signed and hash-pinned.
    T2,
    /// Unsigned or manually installed locally.
    T3,
}

/// A versioned capability contract as declared by a provider.
///
/// Published contracts are immutable; a correction is a new version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilityDescriptor {
    /// Capability identifier.
    pub id: CapabilityId,
    /// Contract version (`SemVer`).
    pub version: Version,
    /// Short human title, English, at most 200 chars. Untrusted data.
    pub title: String,
    /// Behaviour description, at most 2000 chars. Untrusted data.
    pub description: String,
    /// JSON Schema (Draft 2020-12) of the input.
    pub input_schema: serde_json::Value,
    /// JSON Schema (Draft 2020-12) of the successful output.
    pub output_schema: serde_json::Value,
    /// Most severe side effect of this capability.
    pub side_effect: SideEffect,
    /// Repetition safety.
    pub idempotency: Idempotency,
    /// Streaming mode.
    pub streaming: Streaming,
    /// Subset of the error catalog this capability may return.
    pub errors: Vec<ErrorKind>,
    /// Default execution cap in milliseconds; callers may ask for less.
    pub timeout_ms: u64,
    /// Data classification of input and output.
    pub data_classification: DataClassification,
    /// Whether this contract version is deprecated.
    #[serde(default)]
    pub deprecated: bool,
    /// Replacement `id@MAJOR`; required when `deprecated` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<String>,
}

impl CapabilityDescriptor {
    /// Validates contract invariants that do not need IO.
    ///
    /// # Errors
    /// Returns [`DomainError::InvalidDescriptor`] on the first violation.
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.title.chars().count() > 200 {
            return Err(DomainError::InvalidDescriptor(
                "title exceeds 200 chars".into(),
            ));
        }
        if self.description.chars().count() > 2000 {
            return Err(DomainError::InvalidDescriptor(
                "description exceeds 2000 chars".into(),
            ));
        }
        if self.timeout_ms == 0 {
            return Err(DomainError::InvalidDescriptor(
                "timeout_ms must be > 0".into(),
            ));
        }
        if !self.input_schema.is_object() || !self.output_schema.is_object() {
            return Err(DomainError::InvalidDescriptor(
                "input_schema and output_schema must be JSON objects".into(),
            ));
        }
        if self.deprecated && self.replaced_by.is_none() {
            return Err(DomainError::InvalidDescriptor(
                "deprecated descriptor requires replaced_by".into(),
            ));
        }
        Ok(())
    }
}
