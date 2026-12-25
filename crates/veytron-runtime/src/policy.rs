//! Policy engine: allow/ask/deny by side-effect class and principal
//! (docs/03-runtime/policy-approval-audit.md §2-§3).
//!
//! Policy is separate from the capability contract: a tool never decides
//! its own permission. Decisions compose by intersection — every layer
//! may only tighten, never loosen another layer's `deny` or `ask`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use veytron_core::{
    CapabilityId, PrincipalChain, PrincipalKind, ProviderId, SideEffect, TriggerSource, TrustTier,
};

/// One policy decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Execute without asking.
    Allow,
    /// Execute only with hash-bound interactive user approval.
    Ask,
    /// Never execute; approval cannot override, only a rule change can.
    Deny,
}

impl Decision {
    /// Intersection of two decisions: the stricter one wins.
    #[must_use]
    pub fn intersect(self, other: Self) -> Self {
        self.max(other)
    }

    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

/// Inputs to one policy evaluation. The principal is authenticated by the
/// runtime channel, never claimed by the request.
#[derive(Debug, Clone)]
pub struct PolicyQuery<'a> {
    /// Capability being invoked.
    pub capability_id: &'a CapabilityId,
    /// Declared side-effect class of the chosen offer.
    pub side_effect: SideEffect,
    /// Trust tier of the chosen provider.
    pub trust_tier: TrustTier,
    /// Authenticated caller class.
    pub principal: PrincipalKind,
    /// What started the invocation.
    pub trigger: TriggerSource,
}

/// A user rule overriding the default matrix for one capability and
/// principal class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    /// Capability the rule applies to.
    pub capability_id: CapabilityId,
    /// Principal class the rule applies to.
    pub principal: PrincipalKind,
    /// Decision replacing the matrix cell.
    pub decision: Decision,
}

/// The policy engine: default matrix plus user overrides, versioned so
/// approvals can bind to the exact policy they were granted under.
#[derive(Debug, Clone, Default)]
pub struct PolicyEngine {
    rules: BTreeMap<(String, PrincipalKind), Decision>,
    version: u64,
    grant_version: u64,
}

impl PolicyEngine {
    /// Engine with only the default matrix.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Restores persisted rules at their persisted versions.
    #[must_use]
    pub fn restore(version: u64, grant_version: u64, rules: &[PolicyRule]) -> Self {
        let mut engine = Self::new();
        for rule in rules {
            engine.rules.insert(
                (rule.capability_id.as_str().to_owned(), rule.principal),
                rule.decision,
            );
        }
        engine.version = version;
        engine.grant_version = grant_version;
        engine
    }

    /// Current policy version; increments on every rule change.
    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Current grant version; increments when grants change.
    #[must_use]
    pub const fn grant_version(&self) -> u64 {
        self.grant_version
    }

    /// Records a grant change, invalidating earlier approvals.
    pub fn bump_grant_version(&mut self) {
        self.grant_version += 1;
    }

    /// Installs or replaces a user override. Returns the new version.
    pub fn set_rule(&mut self, rule: &PolicyRule) -> u64 {
        self.rules.insert(
            (rule.capability_id.as_str().to_owned(), rule.principal),
            rule.decision,
        );
        self.version += 1;
        self.version
    }

    /// All user overrides, in deterministic order.
    #[must_use]
    pub fn rules(&self) -> Vec<PolicyRule> {
        self.rules
            .iter()
            .filter_map(|((cap, principal), decision)| {
                CapabilityId::parse(cap)
                    .ok()
                    .map(|capability_id| PolicyRule {
                        capability_id,
                        principal: *principal,
                        decision: *decision,
                    })
            })
            .collect()
    }

    /// Evaluates the policy for one invocation.
    #[must_use]
    pub fn evaluate(&self, query: &PolicyQuery<'_>) -> Decision {
        if let Some(decision) = self
            .rules
            .get(&(query.capability_id.as_str().to_owned(), query.principal))
        {
            return *decision;
        }
        let mut decision = default_decision(query.side_effect, query.principal, query.trigger);
        // Unsigned providers are one step stricter, except pure computation.
        if query.trust_tier == TrustTier::T3
            && query.side_effect != SideEffect::None
            && decision == Decision::Allow
        {
            decision = Decision::Ask;
        }
        decision
    }
}

/// Default matrix (docs/03-runtime/policy-approval-audit.md §2). The agent
/// column is identical for the main agent and sub-agents: coordination
/// role grants no looser cell.
#[must_use]
pub fn default_decision(
    side_effect: SideEffect,
    principal: PrincipalKind,
    trigger: TriggerSource,
) -> Decision {
    use Decision::{Allow, Ask, Deny};
    use PrincipalKind::{Agent, Tool, User, WorkflowRun};
    use SideEffect::{Destructive, External, None as NoEffect, Read, Write};
    match (side_effect, principal) {
        (NoEffect, _) | (Read, User | WorkflowRun) => Allow,
        (Write, User) if trigger == TriggerSource::Manual => Allow,
        (External | Destructive, Tool) => Deny,
        (Destructive, User | WorkflowRun) if trigger != TriggerSource::Manual => {
            // Scheduled/event destructive work by user or workflow is denied
            // unless a workflow definition was approved with scoped inputs.
            if principal == WorkflowRun { Ask } else { Deny }
        }
        (Read, Agent | Tool) | (Write | External | Destructive, _) => Ask,
    }
}

/// Everything an approval is bound to. Changing any field — a different
/// input, provider, chain, grant or policy version — requires fresh
/// approval; an approval never authorizes a different invocation.
#[derive(Debug, Clone)]
pub struct ApprovalBinding<'a> {
    /// Capability being approved.
    pub capability_id: &'a CapabilityId,
    /// Provider chosen by the resolver.
    pub provider_id: &'a ProviderId,
    /// Canonical JSON of the exact input.
    pub canonical_input: &'a str,
    /// Full principal chain, root to caller.
    pub chain: &'a PrincipalChain,
    /// Grant version at decision time.
    pub grant_version: u64,
    /// Policy version at decision time.
    pub policy_version: u64,
}

impl ApprovalBinding<'_> {
    /// Length-prefixed SHA-256 over every bound field.
    #[must_use]
    pub fn hash(&self) -> String {
        let mut hasher = Sha256::new();
        let mut field = |bytes: &[u8]| {
            hasher.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_be_bytes());
            hasher.update(bytes);
        };
        field(self.capability_id.as_str().as_bytes());
        field(self.provider_id.as_str().as_bytes());
        field(self.canonical_input.as_bytes());
        for principal in &self.chain.principals {
            field(format!("{:?}:{}", principal.kind, principal.id).as_bytes());
        }
        field(&self.grant_version.to_be_bytes());
        field(&self.policy_version.to_be_bytes());
        hex::encode(hasher.finalize())
    }
}

/// Canonical JSON text of a value (object keys sorted), for hashing and
/// journal records. Raw input itself is never journaled.
#[must_use]
pub fn canonical_json(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

/// SHA-256 hex of a canonical payload.
#[must_use]
pub fn payload_hash(canonical: &str) -> String {
    hex::encode(Sha256::digest(canonical.as_bytes()))
}
