//! Strongly typed identifiers.
//!
//! [`CapabilityId`] is validated against the naming contract in
//! docs/02-domain/capability-contract.md §2: dot-separated lowercase
//! segments, at least two, last segment a verb from the closed list.
//! Two documented exceptions: `llm.vision`, and the `mcp.*` namespace
//! (docs/04-integration/mcp-adapter.md §3), whose last segment is the
//! external tool or resource name and cannot be forced into the verb
//! list without renaming the provider's contract.

use serde::{Deserialize, Serialize};
use std::fmt;

use crate::DomainError;

/// Verbs allowed as the last segment of a capability id (closed list).
const VERBS: &[&str] = &[
    "read",
    "write",
    "delete",
    "send",
    "start",
    "stop",
    "list",
    "get",
    "create",
    "update",
    "generate",
    "run",
    "chat",
    "embed",
    "transcribe",
];

/// A validated capability identifier such as `activity.session.read`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CapabilityId(String);

impl CapabilityId {
    /// Parses and validates a capability id.
    ///
    /// # Errors
    /// Returns [`DomainError::InvalidCapabilityId`] when the id violates the
    /// naming contract.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let segments: Vec<&str> = raw.split('.').collect();
        if segments.len() < 2 {
            return Err(DomainError::InvalidCapabilityId(raw.to_owned()));
        }
        for segment in &segments {
            let mut chars = segment.chars();
            let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase());
            let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            if !first_ok || !rest_ok {
                return Err(DomainError::InvalidCapabilityId(raw.to_owned()));
            }
        }
        let last = segments[segments.len() - 1];
        let mcp_namespace = segments.len() >= 3 && segments[0] == "mcp";
        if raw != "llm.vision" && !mcp_namespace && !VERBS.contains(&last) {
            return Err(DomainError::InvalidCapabilityId(raw.to_owned()));
        }
        Ok(Self(raw.to_owned()))
    }

    /// Returns the id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True for reserved system namespaces (`agent.*`, `llm.*`, `veytron.*`)
    /// that tools may provide but never redefine.
    #[must_use]
    pub fn is_reserved(&self) -> bool {
        self.0.starts_with("agent.") || self.0.starts_with("llm.") || self.0.starts_with("veytron.")
    }
}

impl fmt::Display for CapabilityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for CapabilityId {
    type Error = DomainError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<CapabilityId> for String {
    fn from(value: CapabilityId) -> Self {
        value.0
    }
}

macro_rules! string_id {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Creates the id, rejecting empty or whitespace-padded values.
            ///
            /// # Errors
            /// Returns [`DomainError::InvalidId`] for empty/whitespace input.
            pub fn new(raw: impl Into<String>) -> Result<Self, DomainError> {
                let raw = raw.into();
                if raw.trim().is_empty() || raw.trim() != raw {
                    return Err(DomainError::InvalidId(raw));
                }
                Ok(Self(raw))
            }

            /// Returns the id as a string slice.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_id!(ToolId, "Identifier of an installed tool package.");
string_id!(ProviderId, "Identifier of a capability provider instance.");
string_id!(AgentId, "Identifier of a user-registered agent.");
string_id!(
    RequestId,
    "Identifier correlating one invocation end to end."
);

macro_rules! string_id_serde {
    ($name:ident) => {
        impl TryFrom<String> for $name {
            type Error = DomainError;
            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }
        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}
string_id_serde!(ToolId);
string_id_serde!(ProviderId);
string_id_serde!(AgentId);
string_id_serde!(RequestId);
