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
    /// Evaluation time (unix milliseconds); rule expiry is judged
    /// against this, never against a caller-claimed time.
    pub now_unix_ms: i64,
}

/// Maximum lifetime of an `allow` rule that opens a destructive or
/// external capability to non-manual triggers: 90 days
/// (docs/03-runtime/policy-approval-audit.md §2).
pub const MAX_NON_MANUAL_ALLOW_MS: i64 = 90 * 24 * 60 * 60 * 1000;

/// Current wall-clock time in unix milliseconds.
#[must_use]
pub fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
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
    /// When the rule was registered (unix milliseconds), when known.
    /// Required to prove the 90-day bound for non-manual destructive /
    /// external `allow` rules; legacy rules without it fail closed
    /// for that case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_unix_ms: Option<i64>,
    /// When the rule stops applying (unix milliseconds). `None` means
    /// no expiry, which is only permitted outside the destructive /
    /// external non-manual case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<i64>,
    /// Trigger scope: `None` applies to every trigger, `Some(list)`
    /// only to the listed triggers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triggers: Option<Vec<TriggerSource>>,
}

impl PolicyRule {
    /// A rule with no expiry and every-trigger scope. Registration of
    /// a destructive/external `allow` in this shape is rejected by
    /// [`validate_rule_registration`]; evaluation also fails closed.
    #[must_use]
    pub fn new(capability_id: CapabilityId, principal: PrincipalKind, decision: Decision) -> Self {
        Self {
            capability_id,
            principal,
            decision,
            created_at_unix_ms: None,
            expires_at_unix_ms: None,
            triggers: None,
        }
    }

    /// An `allow` grant expiring `lifetime_ms` after `now_unix_ms`,
    /// for persistent grants written by registration paths.
    #[must_use]
    pub fn expiring_allow(
        capability_id: CapabilityId,
        principal: PrincipalKind,
        now_unix_ms: i64,
        lifetime_ms: i64,
    ) -> Self {
        Self {
            capability_id,
            principal,
            decision: Decision::Allow,
            created_at_unix_ms: Some(now_unix_ms),
            expires_at_unix_ms: Some(now_unix_ms.saturating_add(lifetime_ms)),
            triggers: None,
        }
    }

    /// Whether the rule's trigger scope includes `trigger`.
    #[must_use]
    pub fn covers_trigger(&self, trigger: TriggerSource) -> bool {
        self.triggers
            .as_ref()
            .is_none_or(|triggers| triggers.contains(&trigger))
    }

    /// Whether the scope reaches beyond manual invocation.
    #[must_use]
    pub fn covers_non_manual(&self) -> bool {
        self.triggers.as_ref().is_none_or(|triggers| {
            triggers
                .iter()
                .any(|trigger| *trigger != TriggerSource::Manual)
        })
    }

    /// Whether the rule has expired at `now_unix_ms`.
    #[must_use]
    pub fn is_expired(&self, now_unix_ms: i64) -> bool {
        self.expires_at_unix_ms
            .is_some_and(|expires| expires <= now_unix_ms)
    }
}

/// Validates a rule before registration. Opening a destructive or
/// external capability to non-manual triggers with `allow` requires
/// double confirmation and an expiry of at most 90 days
/// (docs/03-runtime/policy-approval-audit.md §2); malformed rules
/// (empty trigger scope, expiry in the past) are also rejected so a
/// bad rule is never persisted.
///
/// # Errors
/// A human-readable reason the rule must not be registered.
pub fn validate_rule_registration(
    rule: &PolicyRule,
    side_effect: SideEffect,
    double_confirmed: bool,
    now_unix_ms: i64,
) -> Result<(), String> {
    if rule.triggers.as_ref().is_some_and(Vec::is_empty) {
        return Err("policy rule trigger scope must not be empty".to_owned());
    }
    if rule
        .created_at_unix_ms
        .is_some_and(|created| created > now_unix_ms)
    {
        return Err("policy rule creation time is in the future".to_owned());
    }
    if let (Some(created), Some(expires)) = (rule.created_at_unix_ms, rule.expires_at_unix_ms)
        && expires <= created
    {
        return Err("policy rule expiry is not after its creation time".to_owned());
    }
    if rule.is_expired(now_unix_ms) {
        return Err("policy rule expiry is in the past".to_owned());
    }
    let opens_destructive_or_external = rule.decision == Decision::Allow
        && matches!(side_effect, SideEffect::Destructive | SideEffect::External)
        && rule.covers_non_manual();
    if opens_destructive_or_external {
        if !double_confirmed {
            return Err(
                "opening a destructive/external capability to non-manual triggers \
                 requires double confirmation"
                    .to_owned(),
            );
        }
        if !proven_bounded_lifetime(rule, now_unix_ms) {
            return Err(
                "opening a destructive/external capability to non-manual triggers \
                 requires an expiry of at most 90 days"
                    .to_owned(),
            );
        }
    }
    Ok(())
}

/// The policy engine: default matrix plus user overrides, versioned so
/// approvals can bind to the exact policy they were granted under.
#[derive(Debug, Clone, Default)]
pub struct PolicyEngine {
    rules: BTreeMap<(String, PrincipalKind), PolicyRule>,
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
                rule.clone(),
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
            rule.clone(),
        );
        self.version += 1;
        self.version
    }

    /// All user overrides, in deterministic order.
    #[must_use]
    pub fn rules(&self) -> Vec<PolicyRule> {
        self.rules.values().cloned().collect()
    }

    /// Removes the rule for one capability/principal pair, if present.
    /// Returns the new version, or `None` when no rule existed.
    pub fn remove_rule(
        &mut self,
        capability_id: &CapabilityId,
        principal: PrincipalKind,
    ) -> Option<u64> {
        self.rules
            .remove(&(capability_id.as_str().to_owned(), principal))?;
        self.version += 1;
        Some(self.version)
    }

    /// Evaluates the policy for one invocation.
    #[must_use]
    pub fn evaluate(&self, query: &PolicyQuery<'_>) -> Decision {
        if let Some(rule) = self
            .rules
            .get(&(query.capability_id.as_str().to_owned(), query.principal))
            && rule_applies(rule, query)
        {
            return tighten(rule.decision, query);
        }
        tighten(
            default_decision(query.side_effect, query.principal, query.trigger),
            query,
        )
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

/// Whether a stored rule may decide this invocation. Expired rules,
/// out-of-scope triggers, and legacy non-manual destructive/external
/// `allow` rules without a proven <=90-day expiry never apply; the
/// default matrix decides instead (fail closed).
fn rule_applies(rule: &PolicyRule, query: &PolicyQuery<'_>) -> bool {
    if rule.is_expired(query.now_unix_ms) || !rule.covers_trigger(query.trigger) {
        return false;
    }
    if rule.decision == Decision::Allow
        && matches!(
            query.side_effect,
            SideEffect::Destructive | SideEffect::External
        )
        && query.trigger != TriggerSource::Manual
    {
        return proven_bounded_lifetime(rule, query.now_unix_ms);
    }
    true
}

/// Whether the rule proves a lifetime of at most
/// [`MAX_NON_MANUAL_ALLOW_MS`]: both timestamps present, creation not
/// in the future relative to `now_unix_ms`, and the span computed
/// with checked arithmetic so extreme stored values (e.g. created at
/// `i64::MIN`, expiring at `i64::MAX`) fail closed instead of
/// overflowing into a small or negative span.
fn proven_bounded_lifetime(rule: &PolicyRule, now_unix_ms: i64) -> bool {
    match (rule.created_at_unix_ms, rule.expires_at_unix_ms) {
        (Some(created), Some(expires)) => {
            created <= now_unix_ms
                && expires
                    .checked_sub(created)
                    .is_some_and(|span| span > 0 && span <= MAX_NON_MANUAL_ALLOW_MS)
        }
        _ => false,
    }
}

/// Tightening that no stored rule can bypass: unsigned (T3) providers
/// are one step stricter, except pure computation
/// (docs/03-runtime/policy-approval-audit.md §2).
fn tighten(decision: Decision, query: &PolicyQuery<'_>) -> Decision {
    if query.trust_tier == TrustTier::T3
        && query.side_effect != SideEffect::None
        && decision == Decision::Allow
    {
        Decision::Ask
    } else {
        decision
    }
}
