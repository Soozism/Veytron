//! Authenticated principal vs trigger source, and the delegation chain.

use serde::{Deserialize, Serialize};

/// Who is calling, authenticated by the runtime. Policy applies to the
/// principal together with the trigger source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PrincipalKind {
    /// The user, via an interactive channel.
    User,
    /// A registered agent (including the user-designated main agent).
    Agent,
    /// A running deterministic workflow.
    WorkflowRun,
    /// A tool calling back into the runtime.
    Tool,
}

/// What started the invocation; not an identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerSource {
    /// Direct manual request.
    Manual,
    /// A schedule fired.
    Schedule,
    /// An event was delivered.
    Event,
}

/// An authenticated caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    /// Principal class.
    pub kind: PrincipalKind,
    /// Stable id within the class (agent id, workflow run id, ...).
    pub id: String,
}

impl Principal {
    /// The local user principal.
    #[must_use]
    pub fn user() -> Self {
        Self {
            kind: PrincipalKind::User,
            id: "local-user".to_owned(),
        }
    }
}

/// Ordered chain from the user down to the current caller,
/// e.g. `user -> main agent -> sub-agent`. Recorded in the journal for
/// audit and cost attribution; never trusted from a provider's claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalChain {
    /// Principals from root (user) to current caller.
    pub principals: Vec<Principal>,
}

/// Maximum delegation depth (docs/02-domain/capability-contract.md §11.1).
pub const MAX_DELEGATION_DEPTH: usize = 3;

impl PrincipalChain {
    /// Starts a chain rooted at the user.
    #[must_use]
    pub fn root() -> Self {
        Self {
            principals: vec![Principal::user()],
        }
    }

    /// Delegation depth: number of agent hops below the root.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.principals
            .iter()
            .filter(|p| p.kind == PrincipalKind::Agent)
            .count()
    }

    /// True when delegating to `agent_id` would cycle or exceed the depth cap.
    #[must_use]
    pub fn would_cycle_or_exceed(&self, agent_id: &str) -> bool {
        self.depth() >= MAX_DELEGATION_DEPTH
            || self
                .principals
                .iter()
                .any(|p| p.kind == PrincipalKind::Agent && p.id == agent_id)
    }
}
