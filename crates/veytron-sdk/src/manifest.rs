//! Manifest types for external tools and user-registered agents.
//!
//! Note there is deliberately no "is main agent" field: main-agent
//! designation is a runtime record set only by the user, and a manifest
//! claiming it is rejected at validation time in the runtime.

use serde::{Deserialize, Serialize};

/// Budget caps for an agent or a delegation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetCaps {
    /// Maximum model tokens.
    pub max_tokens: u64,
    /// Maximum cost in minor currency units (never float money).
    pub max_cost_minor: u64,
    /// ISO 4217 currency code for `max_cost_minor`.
    pub currency: String,
    /// Maximum tool/agent steps.
    pub max_steps: u32,
    /// Wall-clock cap in milliseconds.
    pub max_time_ms: u64,
}

/// Delegation rights declared by an agent manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationRights {
    /// Whether this agent may delegate at all.
    pub may_delegate: bool,
    /// Maximum delegation depth this agent may reach (global cap is 3).
    pub max_depth: u8,
    /// Maximum parallel delegations.
    pub max_parallel: u8,
}

/// A user-registered agent definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentManifest {
    /// Stable agent id.
    pub id: String,
    /// Human display name.
    pub display_name: String,
    /// Model binding: capability id such as `llm.chat`, or a pinned
    /// provider offer id. Routing/policy still apply at call time.
    pub model_binding: String,
    /// Reference (path or blob handle) to the system prompt, hash-pinned
    /// by the runtime at registration.
    pub system_prompt_ref: String,
    /// Capability ids this agent may call; policy intersection still applies.
    pub allowed_capabilities: Vec<String>,
    /// Hard budget caps for one run.
    pub budget: BudgetCaps,
    /// Delegation rights.
    pub delegation: DelegationRights,
}

/// An external tool package definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolManifest {
    /// Stable tool id.
    pub id: String,
    /// Tool version (`SemVer` string).
    pub version: String,
    /// Capability ids this tool offers.
    pub capabilities: Vec<String>,
    /// Entry point command argv; executed without a shell.
    pub entrypoint: Vec<String>,
}
