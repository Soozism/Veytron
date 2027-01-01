//! Registered agents, main-agent designation, delegation budgets
//! (docs/03-runtime/agent.md, ADR 0011, issues #20/#24).
//!
//! There is no built-in core agent: an agent exists only because the
//! user registered a manifest, and at most one registered agent is the
//! user-designated main agent. Designation is a runtime record, never a
//! manifest claim, and changing it requires an interactive user channel
//! plus OS re-authentication. Zero main agents is a normal state in
//! which the deterministic runtime is fully functional.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use veytron_core::{
    CapabilityId, ErrorKind, Principal, PrincipalChain, PrincipalKind, TriggerSource,
};

use crate::policy::{Decision, PolicyEngine, PolicyQuery};
use crate::registry::RegistrySnapshot;

/// Global delegation depth cap (agent.md §4): user -> main -> sub -> sub.
pub const MAX_DELEGATION_DEPTH: usize = 3;
/// Default parallel delegation cap (agent.md §5).
pub const DEFAULT_MAX_PARALLEL: u8 = 4;
/// Hard cap on capability steps in one agent request (agent.md §5).
pub const MAX_AGENT_STEPS: u32 = 20;
/// Hard cap on one agent request's wall time (agent.md §5).
pub const MAX_AGENT_TIME_MS: u64 = 300_000;
/// Default token budget for one agent request (agent.md §5).
pub const DEFAULT_TOKEN_BUDGET: u64 = 100_000;

/// Locality pin: whether model calls may leave this device.
/// Intersection only ever tightens: a sub-agent inherits the stricter
/// pin of its chain and can never loosen it (config-and-secrets §2.2).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LocalityPin {
    /// Cloud or local providers may be routed to.
    #[default]
    Any,
    /// Only providers on this device (loopback) may be routed to.
    LocalOnly,
}

impl LocalityPin {
    /// Stricter of two pins.
    #[must_use]
    pub fn intersect(self, other: Self) -> Self {
        self.max(other)
    }

    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::LocalOnly => "local_only",
        }
    }
}

/// Hard budget caps for one agent run or one delegation sub-budget.
/// Cost is integer micro-units of the account currency, never float.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// Maximum model tokens (input + output).
    pub max_tokens: u64,
    /// Maximum model cost, micro-units.
    pub max_cost_micros: u64,
    /// Maximum capability steps.
    pub max_steps: u32,
    /// Wall-clock cap in milliseconds.
    pub max_time_ms: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_tokens: DEFAULT_TOKEN_BUDGET,
            max_cost_micros: 1_000_000,
            max_steps: MAX_AGENT_STEPS,
            max_time_ms: MAX_AGENT_TIME_MS,
        }
    }
}

impl Budget {
    /// Component-wise minimum: a sub-budget never exceeds either cap.
    #[must_use]
    pub fn intersect(self, other: Self) -> Self {
        Self {
            max_tokens: self.max_tokens.min(other.max_tokens),
            max_cost_micros: self.max_cost_micros.min(other.max_cost_micros),
            max_steps: self.max_steps.min(other.max_steps),
            max_time_ms: self.max_time_ms.min(other.max_time_ms),
        }
    }

    fn validate(&self) -> Result<(), AgentError> {
        if self.max_tokens == 0 || self.max_steps == 0 || self.max_time_ms == 0 {
            return Err(AgentError::InvalidManifest(
                "budget tokens/steps/time must be > 0".into(),
            ));
        }
        if self.max_steps > MAX_AGENT_STEPS {
            return Err(AgentError::InvalidManifest(format!(
                "budget max_steps exceeds hard cap {MAX_AGENT_STEPS}"
            )));
        }
        if self.max_time_ms > MAX_AGENT_TIME_MS {
            return Err(AgentError::InvalidManifest(format!(
                "budget max_time_ms exceeds hard cap {MAX_AGENT_TIME_MS}"
            )));
        }
        Ok(())
    }
}

/// How a registered agent executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    /// Runtime built-in loop over the registered definition (#21).
    BuiltinLoop,
    /// Separate sandboxed process over the native protocol (#87):
    /// the process offers `agent.run` and may send
    /// `capability_request` messages, which the host routes through
    /// the executor under this agent's principal and ceiling.
    ExternalProcess,
}

/// Model binding of an agent: a pinned provider/model, or routing
/// constraints for `llm.chat`. A binding never bypasses policy,
/// locality or budget filters at call time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelBinding {
    /// Pinned model provider id, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// Pinned model name, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Locality pin for this agent's model calls.
    #[serde(default)]
    pub locality: LocalityPin,
}

impl Default for ModelBinding {
    fn default() -> Self {
        Self {
            provider_id: None,
            model: None,
            locality: LocalityPin::Any,
        }
    }
}

/// Delegation rights declared by an agent manifest. The user grants
/// these at registration; an agent cannot widen its own rights.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationRights {
    /// Whether this agent may delegate at all.
    pub can_delegate: bool,
    /// Maximum delegation depth this agent may reach (global cap 3).
    pub max_depth: u8,
    /// Maximum parallel delegations.
    pub max_parallel: u8,
}

impl Default for DelegationRights {
    fn default() -> Self {
        Self {
            can_delegate: false,
            max_depth: 0,
            max_parallel: DEFAULT_MAX_PARALLEL,
        }
    }
}

/// A user-registered agent definition. Deliberately has no main-agent
/// field: designation is a separate user-only runtime record, and a
/// manifest claiming it is rejected by [`parse_agent_manifest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentManifest {
    /// Stable unique agent id (`[a-z0-9][a-z0-9_-]*`).
    pub id: String,
    /// Human display name (untrusted data in model context).
    pub display_name: String,
    /// Execution kind.
    pub kind: AgentKind,
    /// Model binding or routing constraints.
    #[serde(default)]
    pub model_binding: ModelBinding,
    /// Reference to the system prompt (`default` or a file path); the
    /// prompt text itself is never inside the manifest.
    pub system_prompt_ref: String,
    /// SHA-256 hex pin of the system prompt, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_hash: Option<String>,
    /// Capability ceiling for this agent; policy may only narrow it.
    pub allowed_capabilities: Vec<String>,
    /// Agent ids this agent may delegate to (empty = none, even when
    /// `delegation.can_delegate` is true).
    #[serde(default)]
    pub allowed_delegatees: Vec<String>,
    /// Hard budget caps for one run.
    pub budget: Budget,
    /// Delegation rights.
    #[serde(default)]
    pub delegation: DelegationRights,
    /// Locality pin applied to every model call in this agent's chain.
    #[serde(default)]
    pub locality_pin: LocalityPin,
    /// Whether the agent is enabled for selection.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Entrypoint argv for `ExternalProcess` agents, executed
    /// without a shell in the sandbox. Required for external
    /// agents, refused for built-in loop agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
}

const fn default_true() -> bool {
    true
}

/// Manifest keys that claim authority no manifest may claim.
const FORBIDDEN_MANIFEST_KEYS: &[&str] = &[
    "main",
    "is_main",
    "is_main_agent",
    "main_agent",
    "main_agent_id",
    "fallback_agent_id",
    "designation",
    "policy",
    "grants",
    "api_key",
    "secret",
];

impl AgentManifest {
    /// Validates manifest invariants that need no IO.
    ///
    /// # Errors
    /// [`AgentError::InvalidManifest`] on the first violation.
    pub fn validate(&self) -> Result<(), AgentError> {
        if !valid_agent_id(&self.id) {
            return Err(AgentError::InvalidManifest(format!(
                "agent id {:?} must match [a-z0-9][a-z0-9_-]*",
                self.id
            )));
        }
        if self.display_name.trim().is_empty() || self.display_name.chars().count() > 200 {
            return Err(AgentError::InvalidManifest(
                "display_name must be 1..=200 chars".into(),
            ));
        }
        if self.system_prompt_ref.trim().is_empty() {
            return Err(AgentError::InvalidManifest(
                "system_prompt_ref must be non-empty".into(),
            ));
        }
        if let Some(hash) = &self.system_prompt_hash
            && (hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(AgentError::InvalidManifest(
                "system_prompt_hash must be SHA-256 hex".into(),
            ));
        }
        for capability in &self.allowed_capabilities {
            CapabilityId::parse(capability).map_err(|_| {
                AgentError::InvalidManifest(format!("invalid allowed capability {capability:?}"))
            })?;
            // Reserved namespaces other than the two governed entry
            // points can never be granted to an agent.
            if capability.starts_with("veytron.")
                || (capability.starts_with("agent.") && capability != "agent.run")
                || (capability.starts_with("llm.") && capability != "llm.chat")
            {
                return Err(AgentError::InvalidManifest(format!(
                    "capability {capability} cannot be granted to an agent"
                )));
            }
        }
        if self.allowed_capabilities.iter().any(|c| c == "agent.run")
            && !self.delegation.can_delegate
        {
            return Err(AgentError::InvalidManifest(
                "agent.run in allowed_capabilities requires delegation.can_delegate".into(),
            ));
        }
        for delegatee in &self.allowed_delegatees {
            if !valid_agent_id(delegatee) || delegatee == &self.id {
                return Err(AgentError::InvalidManifest(format!(
                    "invalid delegatee {delegatee:?}"
                )));
            }
        }
        if usize::from(self.delegation.max_depth) > MAX_DELEGATION_DEPTH {
            return Err(AgentError::InvalidManifest(format!(
                "delegation max_depth exceeds global cap {MAX_DELEGATION_DEPTH}"
            )));
        }
        if self.delegation.can_delegate
            && (self.delegation.max_depth == 0 || self.delegation.max_parallel == 0)
        {
            return Err(AgentError::InvalidManifest(
                "delegating agent needs max_depth >= 1 and max_parallel >= 1".into(),
            ));
        }
        if self.delegation.max_parallel > 16 {
            return Err(AgentError::InvalidManifest(
                "delegation max_parallel exceeds 16".into(),
            ));
        }
        match (self.kind, &self.entrypoint) {
            (AgentKind::ExternalProcess, Some(argv)) if !argv.is_empty() && !argv[0].is_empty() => {
            }
            (AgentKind::ExternalProcess, _) => {
                return Err(AgentError::InvalidManifest(
                    "external agent requires a non-empty entrypoint argv".into(),
                ));
            }
            (AgentKind::BuiltinLoop, Some(_)) => {
                return Err(AgentError::InvalidManifest(
                    "built-in loop agent must not declare an entrypoint".into(),
                ));
            }
            (AgentKind::BuiltinLoop, None) => {}
        }
        self.budget.validate()
    }

    /// Effective locality pin: manifest pin intersected with binding.
    #[must_use]
    pub fn effective_locality(&self) -> LocalityPin {
        self.locality_pin.intersect(self.model_binding.locality)
    }

    /// SHA-256 hex of the canonical manifest JSON (registration pin).
    #[must_use]
    pub fn manifest_hash(&self) -> String {
        let canonical = serde_json::to_string(self).unwrap_or_default();
        hex::encode(Sha256::digest(canonical.as_bytes()))
    }
}

/// True for a well-formed agent id.
#[must_use]
pub fn valid_agent_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Parses and validates an agent manifest from JSON, rejecting any
/// main-agent/designation/policy/secret claim before deserialization.
///
/// # Errors
/// [`AgentError::InvalidManifest`] for forbidden keys, unknown fields
/// or invariant violations.
pub fn parse_agent_manifest(value: &Value) -> Result<AgentManifest, AgentError> {
    let object = value.as_object().ok_or_else(|| {
        AgentError::InvalidManifest("agent manifest must be a JSON object".into())
    })?;
    for key in object.keys() {
        if FORBIDDEN_MANIFEST_KEYS.contains(&key.as_str()) {
            return Err(AgentError::InvalidManifest(format!(
                "manifest key {key:?} claims authority only the user holds; \
                 main-agent designation is a user-only runtime record"
            )));
        }
    }
    let manifest: AgentManifest = serde_json::from_value(value.clone())
        .map_err(|e| AgentError::InvalidManifest(e.to_string()))?;
    manifest.validate()?;
    Ok(manifest)
}

/// Agent registry / designation failures with normalized kinds.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AgentError {
    /// Manifest failed validation.
    #[error("invalid_input: {0}")]
    InvalidManifest(String),
    /// No agent with that id is registered.
    #[error("not_found: agent {0} is not registered")]
    NotFound(String),
    /// An agent with that id already exists.
    #[error("conflict: agent {0} is already registered")]
    AlreadyExists(String),
    /// Only the user, interactively, may do this.
    #[error("policy_denied: {0}")]
    PolicyDenied(String),
    /// OS re-authentication was required and did not succeed. This is
    /// reported honestly; a TTY prompt is never presented as OS
    /// re-authentication.
    #[error("permission_denied: OS re-authentication required: {0}")]
    ReauthRequired(String),
    /// No main agent is designated.
    #[error("agent_unavailable: no main agent designated")]
    MainNotDesignated,
    /// Designated agent (and fallback, when set) is unavailable.
    #[error("agent_unavailable: {0}")]
    Unavailable(String),
    /// Delegation would cycle.
    #[error("delegation_cycle: agent {0} is already in the principal chain")]
    DelegationCycle(String),
    /// Delegation depth cap reached.
    #[error("delegation_depth_exceeded: depth cap {MAX_DELEGATION_DEPTH} reached")]
    DepthExceeded,
    /// Budget exhausted; no further calls may be made.
    #[error("budget_exceeded: {0}")]
    BudgetExceeded(String),
}

impl AgentError {
    /// Normalized error kind.
    #[must_use]
    pub const fn kind(&self) -> ErrorKind {
        match self {
            Self::InvalidManifest(_) => ErrorKind::InvalidInput,
            Self::NotFound(_) => ErrorKind::NotFound,
            Self::AlreadyExists(_) => ErrorKind::Conflict,
            Self::PolicyDenied(_) => ErrorKind::PolicyDenied,
            Self::ReauthRequired(_) => ErrorKind::PermissionDenied,
            Self::MainNotDesignated | Self::Unavailable(_) => ErrorKind::AgentUnavailable,
            Self::DelegationCycle(_) | Self::DepthExceeded => ErrorKind::DelegationCycle,
            Self::BudgetExceeded(_) => ErrorKind::BudgetExceeded,
        }
    }
}

/// Proof that OS re-authentication succeeded, produced only by a real
/// platform authenticator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReauthProof {
    /// Platform method that verified the user (e.g. `windows_hello`).
    pub method: String,
    /// Verification instant, unix milliseconds.
    pub verified_at_ms: i64,
}

/// OS re-authentication channel. Implementations must invoke the
/// platform mechanism (Windows Hello / Touch ID / PAM); returning a
/// proof without one would silently downgrade designation security.
pub trait Reauthenticator: Send + Sync {
    /// Stable method name recorded in audit entries for attempts made
    /// through this authenticator (e.g. `windows_hello`, `polkit`).
    fn method_name(&self) -> &'static str {
        "os_reauth"
    }

    /// Re-authenticates the user for `reason`.
    ///
    /// # Errors
    /// [`AgentError::ReauthRequired`] when unavailable or refused.
    fn reauthenticate(&self, reason: &str) -> Result<ReauthProof, AgentError>;
}

/// Authenticator for builds/platforms without an OS re-auth
/// integration: designation fails closed with an honest error rather
/// than treating a terminal prompt as re-authentication.
#[derive(Debug, Default)]
pub struct UnavailableReauthenticator;

impl Reauthenticator for UnavailableReauthenticator {
    fn method_name(&self) -> &'static str {
        "unavailable"
    }

    fn reauthenticate(&self, reason: &str) -> Result<ReauthProof, AgentError> {
        Err(AgentError::ReauthRequired(format!(
            "no OS re-authentication integration in this build ({reason}); \
             designation is refused instead of being downgraded"
        )))
    }
}

/// Actions no agent may ever perform, however it was designated.
/// Enforced in runtime code, not by asking the model (agent.md §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForbiddenAgentAction {
    /// Designate itself or another agent as main/fallback.
    DesignateMain,
    /// Change policy rules or grants.
    ChangePolicy,
    /// Register a workflow (drafting one for user approval is allowed).
    RegisterWorkflow,
    /// Approve its own or a sub-agent's action.
    SelfApprove,
    /// Register or widen an agent manifest.
    RegisterAgent,
}

/// Guards a user-only action against non-user principals.
///
/// # Errors
/// [`AgentError::PolicyDenied`] for agent/tool/workflow principals.
pub fn guard_user_only(
    principal: &Principal,
    action: ForbiddenAgentAction,
) -> Result<(), AgentError> {
    if principal.kind == PrincipalKind::User {
        return Ok(());
    }
    Err(AgentError::PolicyDenied(format!(
        "principal {:?}:{} may not {action:?}; only the user may",
        principal.kind, principal.id
    )))
}

/// Main/fallback designation record (zero or one main agent).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Designation {
    /// Designated main agent id, when set.
    pub main_agent_id: Option<String>,
    /// User-designated fallback, used only while main is unavailable;
    /// it never becomes main and inherits no main-agent grants.
    pub fallback_agent_id: Option<String>,
    /// Monotonic version, incremented on every change.
    pub version: u64,
    /// Last change instant, unix milliseconds.
    pub designated_at_ms: Option<i64>,
    /// OS re-auth method of the last change.
    pub auth_method: Option<String>,
}

/// In-memory agent registry plus designation. Persistence lives in the
/// CLI store; every mutation here is mirrored there in one transaction
/// with its audit record.
#[derive(Debug, Default)]
pub struct AgentRegistry {
    agents: BTreeMap<String, AgentManifest>,
    designation: Designation,
}

impl AgentRegistry {
    /// Empty registry: no agents, no main agent. The deterministic
    /// runtime is fully functional in this state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Restores persisted agents and designation.
    ///
    /// # Errors
    /// [`AgentError`] when a persisted manifest no longer validates or
    /// the designation references an unknown agent.
    pub fn restore(
        agents: Vec<AgentManifest>,
        designation: Designation,
    ) -> Result<Self, AgentError> {
        let mut registry = Self::new();
        for manifest in agents {
            manifest.validate()?;
            registry.agents.insert(manifest.id.clone(), manifest);
        }
        for referenced in [
            designation.main_agent_id.as_deref(),
            designation.fallback_agent_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !registry.agents.contains_key(referenced) {
                return Err(AgentError::NotFound(referenced.to_owned()));
            }
        }
        registry.designation = designation;
        Ok(registry)
    }

    /// Registers an agent. Registration never designates it as main.
    /// Only the user may register agents.
    ///
    /// # Errors
    /// [`AgentError`] on invalid manifest, duplicate id or non-user
    /// principal.
    pub fn add(&mut self, actor: &Principal, manifest: AgentManifest) -> Result<(), AgentError> {
        guard_user_only(actor, ForbiddenAgentAction::RegisterAgent)?;
        manifest.validate()?;
        if self.agents.contains_key(&manifest.id) {
            return Err(AgentError::AlreadyExists(manifest.id.clone()));
        }
        self.agents.insert(manifest.id.clone(), manifest);
        Ok(())
    }

    /// Removes an agent. A designated main/fallback agent must be
    /// undesignated first, so removal never silently changes who
    /// receives user requests (registry-catalog-resolver §3).
    ///
    /// # Errors
    /// [`AgentError`] on unknown id, non-user principal, or a live
    /// designation referencing the agent.
    pub fn remove(&mut self, actor: &Principal, agent_id: &str) -> Result<(), AgentError> {
        guard_user_only(actor, ForbiddenAgentAction::RegisterAgent)?;
        if self.designation.main_agent_id.as_deref() == Some(agent_id)
            || self.designation.fallback_agent_id.as_deref() == Some(agent_id)
        {
            return Err(AgentError::PolicyDenied(format!(
                "agent {agent_id} is designated main/fallback; remove the designation first"
            )));
        }
        self.agents
            .remove(agent_id)
            .map(|_| ())
            .ok_or_else(|| AgentError::NotFound(agent_id.to_owned()))
    }

    /// One registered agent, when present.
    #[must_use]
    pub fn get(&self, agent_id: &str) -> Option<&AgentManifest> {
        self.agents.get(agent_id)
    }

    /// All registered agents in id order.
    #[must_use]
    pub fn list(&self) -> Vec<&AgentManifest> {
        self.agents.values().collect()
    }

    /// Current designation.
    #[must_use]
    pub const fn designation(&self) -> &Designation {
        &self.designation
    }

    /// Designates (or clears, with `None`) the main agent and,
    /// optionally, the fallback. User-only, interactive-only, and OS
    /// re-authentication is mandatory: without a successful proof the
    /// designation is refused and unchanged. The target must be a
    /// registered, enabled agent; fallback must differ from main.
    ///
    /// # Errors
    /// [`AgentError::PolicyDenied`] for non-user/non-interactive
    /// attempts, [`AgentError::ReauthRequired`] without re-auth.
    #[allow(clippy::too_many_arguments)]
    pub fn designate(
        &mut self,
        actor: &Principal,
        interactive: bool,
        reauth: &dyn Reauthenticator,
        main_agent_id: Option<&str>,
        fallback_agent_id: Option<Option<&str>>,
        now_ms: i64,
    ) -> Result<Designation, AgentError> {
        guard_user_only(actor, ForbiddenAgentAction::DesignateMain)?;
        if !interactive {
            return Err(AgentError::PolicyDenied(
                "main-agent designation requires an interactive user channel".into(),
            ));
        }
        let fallback = match fallback_agent_id {
            Some(value) => value.map(str::to_owned),
            None => self.designation.fallback_agent_id.clone(),
        };
        if let Some(main) = main_agent_id {
            self.require_enabled(main)?;
        }
        if let Some(fallback_id) = &fallback {
            self.require_enabled(fallback_id)?;
            if main_agent_id == Some(fallback_id.as_str()) {
                return Err(AgentError::InvalidManifest(
                    "fallback agent must differ from the main agent".into(),
                ));
            }
        }
        // Re-auth is checked last, immediately before the change, and
        // a failure leaves the previous designation untouched.
        let proof = reauth.reauthenticate("designate main agent")?;
        self.designation = Designation {
            main_agent_id: main_agent_id.map(str::to_owned),
            fallback_agent_id: fallback,
            version: self.designation.version + 1,
            designated_at_ms: Some(now_ms),
            auth_method: Some(proof.method),
        };
        Ok(self.designation.clone())
    }

    fn require_enabled(&self, agent_id: &str) -> Result<(), AgentError> {
        match self.agents.get(agent_id) {
            None => Err(AgentError::NotFound(agent_id.to_owned())),
            Some(manifest) if !manifest.enabled => Err(AgentError::Unavailable(format!(
                "agent {agent_id} is disabled and cannot be designated"
            ))),
            Some(_) => Ok(()),
        }
    }

    /// Resolves who receives a user request: the designated main
    /// agent when enabled, else the user-designated fallback, else a
    /// structured error. Never substitutes an undesignated agent.
    ///
    /// # Errors
    /// [`AgentError::MainNotDesignated`] with zero main agents;
    /// [`AgentError::Unavailable`] when main and fallback are down.
    pub fn resolve_main(&self) -> Result<&AgentManifest, AgentError> {
        let Some(main_id) = &self.designation.main_agent_id else {
            return Err(AgentError::MainNotDesignated);
        };
        if let Some(main) = self.agents.get(main_id).filter(|m| m.enabled) {
            return Ok(main);
        }
        if let Some(fallback_id) = &self.designation.fallback_agent_id
            && let Some(fallback) = self.agents.get(fallback_id).filter(|m| m.enabled)
        {
            return Ok(fallback);
        }
        Err(AgentError::Unavailable(format!(
            "main agent {main_id} is unavailable and no enabled fallback is designated"
        )))
    }
}

/// One capability as visible to one agent: policy-filtered, with the
/// schema the model needs for structured tool calling. A capability
/// policy denies for agents is absent, not merely marked.
#[derive(Debug, Clone, Serialize)]
pub struct AgentToolView {
    /// Capability id.
    pub capability_id: String,
    /// Provider that would be preferred for this capability.
    pub provider_id: String,
    /// Title (untrusted data).
    pub title: String,
    /// Description (untrusted data, capped by the descriptor contract).
    pub description: String,
    /// Input JSON Schema.
    pub input_schema: Value,
    /// Side-effect class wire name.
    pub side_effect: String,
    /// Policy decision for an agent principal (`allow` or `ask`).
    pub decision: Decision,
}

/// Builds the catalog view for one agent: intersection of its manifest
/// ceiling, the parent's ceiling (delegation), and policy. `agent.run`
/// appears only when the agent may delegate, and its description names
/// only the delegatees in its rights.
#[must_use]
pub fn agent_tool_view(
    snapshot: &RegistrySnapshot,
    policy: &PolicyEngine,
    manifest: &AgentManifest,
    parent_allowed: Option<&[String]>,
) -> Vec<AgentToolView> {
    let mut seen = std::collections::BTreeSet::new();
    let mut view = Vec::new();
    for offer in snapshot.all_offers() {
        let capability = offer.descriptor.id.as_str();
        if !manifest
            .allowed_capabilities
            .iter()
            .any(|c| c == capability)
        {
            continue;
        }
        if let Some(parent) = parent_allowed
            && !parent.iter().any(|c| c == capability)
        {
            continue;
        }
        if capability == "agent.run"
            && (!manifest.delegation.can_delegate || manifest.allowed_delegatees.is_empty())
        {
            continue;
        }
        let decision = policy.evaluate(&PolicyQuery {
            capability_id: &offer.descriptor.id,
            side_effect: offer.descriptor.side_effect,
            trust_tier: offer.trust_tier,
            principal: PrincipalKind::Agent,
            trigger: TriggerSource::Manual,
            now_unix_ms: crate::policy::now_unix_ms(),
        });
        if decision == Decision::Deny {
            continue;
        }
        if !seen.insert(capability.to_owned()) {
            continue;
        }
        let description = if capability == "agent.run" {
            format!(
                "Delegate a task to one of these registered agents: {}. \
                 Input: {{\"agent\": id, \"task\": string, \"budget\": \
                 {{max_tokens, max_cost_micros, max_steps, max_time_ms}}}}.",
                manifest.allowed_delegatees.join(", ")
            )
        } else {
            offer.descriptor.description.clone()
        };
        view.push(AgentToolView {
            capability_id: capability.to_owned(),
            provider_id: offer.provider_id.as_str().to_owned(),
            title: offer.descriptor.title.clone(),
            description,
            input_schema: offer.descriptor.input_schema.clone(),
            side_effect: format!("{:?}", offer.descriptor.side_effect).to_lowercase(),
            decision,
        });
    }
    view.sort_by(|a, b| a.capability_id.cmp(&b.capability_id));
    view
}

/// Validates one delegation before any budget is reserved: rights,
/// delegatee list, cycle, depth, and sub-budget against the target's
/// manifest caps. Policy intersection is applied by the caller when
/// building the sub-agent's tool view and by the executor per call.
///
/// # Errors
/// [`AgentError::DelegationCycle`], [`AgentError::DepthExceeded`],
/// [`AgentError::PolicyDenied`] or [`AgentError::BudgetExceeded`].
pub fn validate_delegation(
    chain: &PrincipalChain,
    caller: &AgentManifest,
    target: &AgentManifest,
    sub_budget: Budget,
) -> Result<(), AgentError> {
    if !caller.delegation.can_delegate {
        return Err(AgentError::PolicyDenied(format!(
            "agent {} has no delegation grant",
            caller.id
        )));
    }
    if !caller.allowed_delegatees.iter().any(|d| d == &target.id) {
        return Err(AgentError::PolicyDenied(format!(
            "agent {} may not delegate to {}",
            caller.id, target.id
        )));
    }
    if chain
        .principals
        .iter()
        .any(|p| p.kind == PrincipalKind::Agent && p.id == target.id)
    {
        return Err(AgentError::DelegationCycle(target.id.clone()));
    }
    let depth = chain.depth() + 1;
    if depth > MAX_DELEGATION_DEPTH || depth > usize::from(caller.delegation.max_depth) {
        return Err(AgentError::DepthExceeded);
    }
    if !target.enabled {
        return Err(AgentError::Unavailable(format!(
            "agent {} is disabled",
            target.id
        )));
    }
    if sub_budget.max_tokens > target.budget.max_tokens
        || sub_budget.max_cost_micros > target.budget.max_cost_micros
        || sub_budget.max_steps > target.budget.max_steps
        || sub_budget.max_time_ms > target.budget.max_time_ms
    {
        return Err(AgentError::BudgetExceeded(format!(
            "sub-budget exceeds target agent {} manifest caps",
            target.id
        )));
    }
    Ok(())
}

/// Usage settled against a budget account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Model tokens consumed.
    pub tokens: u64,
    /// Model cost consumed, micro-units.
    pub cost_micros: u64,
    /// Capability steps consumed.
    pub steps: u32,
}

#[derive(Debug)]
struct Account {
    caps: Budget,
    reserved: Usage,
    committed: Usage,
    parent: Option<String>,
    active_children: usize,
    /// Single-use delegation token expected by the target run.
    token: Option<String>,
    target_agent: Option<String>,
}

/// Atomic budget ledger: every reservation is taken under one lock, so
/// parallel delegations can never jointly overspend the parent.
/// Reservations are pessimistic (upper bound before the call) and
/// settled with actual usage afterwards; the unused remainder returns
/// to the parent. Accounts are identified by unguessable ids chosen by
/// the host; a child account additionally carries a single-use token
/// the delegated run must present.
#[derive(Debug, Default)]
pub struct BudgetLedger {
    accounts: Mutex<BTreeMap<String, Account>>,
}

impl BudgetLedger {
    /// Empty ledger.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Account>> {
        self.accounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Opens a root account for one agent run.
    ///
    /// # Errors
    /// [`AgentError::BudgetExceeded`] when the id is already in use.
    pub fn open_root(&self, account_id: &str, caps: Budget) -> Result<(), AgentError> {
        let mut accounts = self.lock();
        if accounts.contains_key(account_id) {
            return Err(AgentError::BudgetExceeded(
                "budget account id already in use".into(),
            ));
        }
        accounts.insert(
            account_id.to_owned(),
            Account {
                caps,
                reserved: Usage::default(),
                committed: Usage::default(),
                parent: None,
                active_children: 0,
                token: None,
                target_agent: None,
            },
        );
        Ok(())
    }

    /// Atomically carves a sub-budget from the parent: the child's
    /// full caps are reserved against the parent before the delegated
    /// run starts, and the parallel delegation cap is enforced in the
    /// same critical section.
    ///
    /// # Errors
    /// [`AgentError::BudgetExceeded`] when the parent cannot cover the
    /// sub-budget or the parallel cap is reached.
    #[allow(clippy::too_many_arguments)]
    pub fn reserve_child(
        &self,
        parent_id: &str,
        child_id: &str,
        token: &str,
        target_agent: &str,
        sub_budget: Budget,
        max_parallel: usize,
    ) -> Result<(), AgentError> {
        let mut accounts = self.lock();
        if accounts.contains_key(child_id) {
            return Err(AgentError::BudgetExceeded(
                "budget account id already in use".into(),
            ));
        }
        let parent = accounts
            .get_mut(parent_id)
            .ok_or_else(|| AgentError::BudgetExceeded("parent budget account not found".into()))?;
        if parent.active_children >= max_parallel {
            return Err(AgentError::BudgetExceeded(format!(
                "parallel delegation cap {max_parallel} reached"
            )));
        }
        reserve(parent, usage_of(sub_budget))?;
        parent.active_children += 1;
        accounts.insert(
            child_id.to_owned(),
            Account {
                caps: sub_budget,
                reserved: Usage::default(),
                committed: Usage::default(),
                parent: Some(parent_id.to_owned()),
                active_children: 0,
                token: Some(token.to_owned()),
                target_agent: Some(target_agent.to_owned()),
            },
        );
        Ok(())
    }

    /// Claims a reserved child account for the delegated run: the
    /// single-use token and target agent must match the reservation.
    ///
    /// # Errors
    /// [`AgentError::PolicyDenied`] on token/target mismatch or reuse.
    pub fn claim_child(
        &self,
        child_id: &str,
        token: &str,
        target_agent: &str,
    ) -> Result<Budget, AgentError> {
        let mut accounts = self.lock();
        let account = accounts
            .get_mut(child_id)
            .ok_or_else(|| AgentError::PolicyDenied("unknown budget reservation".into()))?;
        if account.token.as_deref() != Some(token)
            || account.target_agent.as_deref() != Some(target_agent)
        {
            return Err(AgentError::PolicyDenied(
                "budget reservation token does not match this delegation".into(),
            ));
        }
        account.token = None;
        Ok(account.caps)
    }

    /// Pessimistically reserves usage before a model/tool call.
    ///
    /// # Errors
    /// [`AgentError::BudgetExceeded`] when caps would be exceeded; the
    /// caller must make no further calls on this account.
    pub fn reserve(&self, account_id: &str, usage: Usage) -> Result<(), AgentError> {
        let mut accounts = self.lock();
        let account = accounts
            .get_mut(account_id)
            .ok_or_else(|| AgentError::BudgetExceeded("budget account not found".into()))?;
        reserve(account, usage)
    }

    /// Settles a reservation with actual usage: commits the actual
    /// amount and releases the unused remainder of the reservation.
    pub fn settle(&self, account_id: &str, reserved: Usage, actual: Usage) {
        let mut accounts = self.lock();
        if let Some(account) = accounts.get_mut(account_id) {
            account.reserved.tokens = account.reserved.tokens.saturating_sub(reserved.tokens);
            account.reserved.cost_micros = account
                .reserved
                .cost_micros
                .saturating_sub(reserved.cost_micros);
            account.reserved.steps = account.reserved.steps.saturating_sub(reserved.steps);
            account.committed.tokens = account.committed.tokens.saturating_add(actual.tokens);
            account.committed.cost_micros = account
                .committed
                .cost_micros
                .saturating_add(actual.cost_micros);
            account.committed.steps = account.committed.steps.saturating_add(actual.steps);
        }
    }

    /// Closes an account, returning its committed usage. For a child,
    /// the parent's reservation is settled with the child's actual
    /// usage and the parallel slot is freed, atomically.
    pub fn close(&self, account_id: &str) -> Usage {
        let mut accounts = self.lock();
        let Some(account) = accounts.remove(account_id) else {
            return Usage::default();
        };
        if let Some(parent_id) = &account.parent
            && let Some(parent) = accounts.get_mut(parent_id)
        {
            parent.active_children = parent.active_children.saturating_sub(1);
            // The parent reserved the child's full caps; settle with
            // actual usage so the remainder returns to the parent.
            let reserved = usage_of(account.caps);
            parent.reserved.tokens = parent.reserved.tokens.saturating_sub(reserved.tokens);
            parent.reserved.cost_micros = parent
                .reserved
                .cost_micros
                .saturating_sub(reserved.cost_micros);
            parent.reserved.steps = parent.reserved.steps.saturating_sub(reserved.steps);
            parent.committed.tokens = parent
                .committed
                .tokens
                .saturating_add(account.committed.tokens);
            parent.committed.cost_micros = parent
                .committed
                .cost_micros
                .saturating_add(account.committed.cost_micros);
            parent.committed.steps = parent
                .committed
                .steps
                .saturating_add(account.committed.steps);
        }
        account.committed
    }

    /// Remaining headroom of an account (caps - reserved - committed).
    #[must_use]
    pub fn remaining(&self, account_id: &str) -> Option<Budget> {
        let accounts = self.lock();
        accounts.get(account_id).map(|account| Budget {
            max_tokens: account
                .caps
                .max_tokens
                .saturating_sub(account.reserved.tokens)
                .saturating_sub(account.committed.tokens),
            max_cost_micros: account
                .caps
                .max_cost_micros
                .saturating_sub(account.reserved.cost_micros)
                .saturating_sub(account.committed.cost_micros),
            max_steps: account
                .caps
                .max_steps
                .saturating_sub(account.reserved.steps)
                .saturating_sub(account.committed.steps),
            max_time_ms: account.caps.max_time_ms,
        })
    }

    /// Committed usage of an account so far.
    #[must_use]
    pub fn committed(&self, account_id: &str) -> Usage {
        self.lock()
            .get(account_id)
            .map_or_else(Usage::default, |a| a.committed)
    }
}

fn usage_of(budget: Budget) -> Usage {
    Usage {
        tokens: budget.max_tokens,
        cost_micros: budget.max_cost_micros,
        steps: budget.max_steps,
    }
}

fn reserve(account: &mut Account, usage: Usage) -> Result<(), AgentError> {
    let tokens = account
        .reserved
        .tokens
        .saturating_add(account.committed.tokens)
        .saturating_add(usage.tokens);
    let cost = account
        .reserved
        .cost_micros
        .saturating_add(account.committed.cost_micros)
        .saturating_add(usage.cost_micros);
    let steps = account
        .reserved
        .steps
        .saturating_add(account.committed.steps)
        .saturating_add(usage.steps);
    if tokens > account.caps.max_tokens
        || cost > account.caps.max_cost_micros
        || steps > account.caps.max_steps
    {
        return Err(AgentError::BudgetExceeded(format!(
            "budget exceeded (tokens {tokens}/{}, cost_micros {cost}/{}, steps {steps}/{})",
            account.caps.max_tokens, account.caps.max_cost_micros, account.caps.max_steps
        )));
    }
    account.reserved.tokens += usage.tokens;
    account.reserved.cost_micros += usage.cost_micros;
    account.reserved.steps += usage.steps;
    Ok(())
}

/// Id of the ready built-in internal agent shipped with Veytron.
/// The user may designate it as lead, or designate an external
/// agent instead (#131).
pub const BUILTIN_AGENT_ID: &str = "veytron";

/// Manifest of the built-in internal agent: internal loop, model
/// routed from registered providers, delegation allowed to agents
/// the user adds to `allowed_delegatees`.
#[must_use]
pub fn builtin_agent_manifest() -> AgentManifest {
    AgentManifest {
        id: BUILTIN_AGENT_ID.into(),
        display_name: "Veytron".into(),
        kind: AgentKind::BuiltinLoop,
        model_binding: ModelBinding::default(),
        system_prompt_ref: "default".into(),
        system_prompt_hash: None,
        allowed_capabilities: vec!["llm.chat".into(), "agent.run".into()],
        allowed_delegatees: Vec::new(),
        budget: Budget::default(),
        delegation: DelegationRights {
            can_delegate: true,
            max_depth: 2,
            max_parallel: 3,
        },
        locality_pin: LocalityPin::default(),
        enabled: true,
        entrypoint: None,
    }
}
