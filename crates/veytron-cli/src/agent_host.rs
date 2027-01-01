//! Host wiring for registered agents and model providers: registry
//! offers (`agent.run` per agent, `llm.chat` per model provider),
//! executor-backed capability invocation for the agent loop, the
//! `llm.chat` gateway handler with routing/accounting, MCP sampling
//! routing and natural-language authoring over the real model path.
//!
//! The loop itself has no IO: every model/tool/delegation call it
//! makes re-enters the executor with the authenticated principal
//! chain, so policy, approval, journal and audit apply at every hop.
//! An agent can never approve its own action: approval is the
//! executor's interactive user channel (or denial when unattended).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use semver::Version;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use veytron_core::{
    CapabilityDescriptor, CapabilityId, DataClassification, ErrorKind, Health, Idempotency,
    Lifecycle, Principal, PrincipalChain, PrincipalKind, ProviderId, SideEffect, Streaming,
    TriggerSource, TrustTier,
};
use veytron_runtime::mcp::{SamplingOutcome, SamplingRequest, SamplingRouter};
use veytron_runtime::{
    AgentKind, AgentManifest, AgentRegistry, AgentRunRequest, AuthoringError, Budget, BudgetLedger,
    CancellationToken, CapabilityInvoker, ChatMessage, ChatRequest, ChatResponse, Designation,
    ExecutionRequest, Executor, InvokeContext, LlmChat, LlmChatRequest, LlmChatResponse, Locality,
    LocalityPin, ModelError, ModelProviderConfig, ModelUsageRecord, PolicyEngine, ProviderError,
    ProviderOffer, Reauthenticator, RegistrySnapshot, ResolveRequest, SecretStore, route_chat,
    run_agent_loop, validate_delegation,
};

use crate::agent_store::DelegationRecord;
use crate::app::{AppError, RuntimeHandler, SharedStore, StoreAudit, StoreJournal};
use crate::keychain::KeychainSecretStore;
use crate::store::{LOCAL_OWNER, now_unix_ms};

/// Provider id prefix for registered agents (`agent-<agent_id>`).
pub const AGENT_PROVIDER_PREFIX: &str = "agent-";
/// Provider id prefix for model providers (`model-<provider_id>`).
pub const MODEL_PROVIDER_PREFIX: &str = "model-";

const DEFAULT_SYSTEM_PROMPT: &str = "You are a registered Veytron agent. Complete the user's \
task using only the capabilities offered to you. Prefer the smallest sufficient action, \
report what you did, and never claim success you did not verify.";

type RuntimeExecutor = Executor<RuntimeHandler, StoreJournal, StoreAudit>;

fn descriptor(
    id: &str,
    title: &str,
    description: &str,
    input_schema: Value,
    output_schema: Value,
    timeout_ms: u64,
) -> CapabilityDescriptor {
    CapabilityDescriptor {
        #[allow(clippy::expect_used)]
        id: CapabilityId::parse(id).expect("constant capability id"),
        version: Version::new(1, 0, 0),
        title: title.to_owned(),
        description: description.to_owned(),
        input_schema,
        output_schema,
        side_effect: SideEffect::External,
        idempotency: Idempotency::NonIdempotent,
        streaming: Streaming::None,
        errors: vec![
            ErrorKind::InvalidInput,
            ErrorKind::PolicyDenied,
            ErrorKind::AgentUnavailable,
            ErrorKind::DelegationCycle,
            ErrorKind::BudgetExceeded,
            ErrorKind::ModelUnavailable,
            ErrorKind::ProviderUnavailable,
            ErrorKind::Timeout,
            ErrorKind::Cancelled,
        ],
        timeout_ms,
        data_classification: DataClassification::Personal,
        deprecated: false,
        replaced_by: None,
    }
}

/// Registry offer for one registered agent (`agent.run@1`).
///
/// # Panics
/// Panics only if a validated agent id stops forming a valid
/// provider id, which manifest validation prevents.
#[must_use]
pub fn agent_offer(manifest: &AgentManifest) -> ProviderOffer {
    ProviderOffer {
        #[allow(clippy::expect_used)]
        provider_id: ProviderId::new(format!("{AGENT_PROVIDER_PREFIX}{}", manifest.id))
            .expect("agent id is validated"),
        descriptor: descriptor(
            "agent.run",
            &format!("Agent {}", manifest.display_name),
            "Run a registered agent with a task and a hard budget. \
             Input: {agent, task, budget?}. Output: summary, status, usage.",
            json!({
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                    "task": {"type": "string", "maxLength": 100_000},
                    "budget": {"type": "object"}
                },
                "required": ["agent", "task"]
            }),
            json!({
                "type": "object",
                "properties": {
                    "summary": {"type": "string"},
                    "text": {"type": "string"},
                    "status": {"type": "string"},
                    "usage": {"type": "object"}
                },
                "required": ["summary", "status"]
            }),
            300_000,
        ),
        trust_tier: TrustTier::T1,
        lifecycle: if manifest.enabled {
            Lifecycle::Ready
        } else {
            Lifecycle::Failed
        },
        health: if manifest.enabled {
            Health::Healthy
        } else {
            Health::Unhealthy
        },
    }
}

/// Registry offer for one model provider (`llm.chat@1`).
///
/// # Panics
/// Panics only if a validated provider id stops forming a valid
/// provider id, which provider validation prevents.
#[must_use]
pub fn model_offer(config: &ModelProviderConfig) -> ProviderOffer {
    let locality = config.locality.as_str();
    ProviderOffer {
        #[allow(clippy::expect_used)]
        provider_id: ProviderId::new(format!("{MODEL_PROVIDER_PREFIX}{}", config.id))
            .expect("provider id is validated"),
        descriptor: descriptor(
            "llm.chat",
            &format!("Model provider {} ({locality})", config.id),
            "Chat completion with structured tool calling, deterministic \
             recorded routing, privacy/local-only pinning and per-chain \
             token/cost accounting.",
            json!({
                "type": "object",
                "properties": {
                    "messages": {"type": "array"},
                    "tools": {"type": "array"},
                    "provider_id": {"type": "string"},
                    "model": {"type": "string"},
                    "locality_pin": {"type": "string"},
                    "classification": {"type": "string"},
                    "max_output_tokens": {"type": "integer"},
                    "stream": {"type": "boolean"}
                },
                "required": ["messages"]
            }),
            json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string"},
                    "model": {"type": "string"},
                    "provider_id": {"type": "string"},
                    "usage": {"type": "object"},
                    "cost_micros": {"type": "integer"},
                    "routing": {"type": "object"}
                },
                "required": ["text", "model", "provider_id", "usage", "cost_micros", "routing"]
            }),
            180_000,
        ),
        trust_tier: TrustTier::T1,
        lifecycle: if config.enabled {
            Lifecycle::Ready
        } else {
            Lifecycle::Failed
        },
        health: if config.enabled {
            Health::Healthy
        } else {
            Health::Unhealthy
        },
    }
}

/// All registry offers for one model provider: `llm.chat` always,
/// plus `llm.vision` / `llm.embed` / `llm.transcribe` when a model
/// declares the matching modality (#105).
#[must_use]
pub fn model_offers(config: &ModelProviderConfig) -> Vec<ProviderOffer> {
    let mut offers = vec![model_offer(config)];
    let has = |modality: &str| {
        config
            .models
            .iter()
            .any(|model| model.modalities.iter().any(|m| m == modality))
    };
    for (capability, modality, title, description) in [
        (
            "llm.vision",
            "image",
            "Vision",
            "Image understanding: one image plus a prompt, routed and accounted like llm.chat.",
        ),
        (
            "llm.embed",
            "embedding",
            "Embeddings",
            "Text embeddings for one or more inputs, routed and accounted like llm.chat.",
        ),
        (
            "llm.transcribe",
            "audio",
            "Transcription",
            "Speech-to-text from base64 audio, routed and accounted like llm.chat.",
        ),
    ] {
        if has(modality) {
            let mut offer = model_offer(config);
            offer.descriptor = descriptor(
                capability,
                &format!(
                    "{title} provider {} ({})",
                    config.id,
                    config.locality.as_str()
                ),
                description,
                json!({"type": "object"}),
                json!({"type": "object"}),
                180_000,
            );
            offers.push(offer);
        }
    }
    offers
}

fn capability_id(id: &str) -> Result<CapabilityId, AppError> {
    CapabilityId::parse(id).map_err(|error| AppError::InvalidInput(error.to_string()))
}

/// Internal policy grants written by agent registration: the
/// manifest's `llm.chat`/`agent.run` delegation for the agent
/// principal, plus `agent.run` for the user. Each becomes a
/// manual-trigger-only expiring allow (see
/// `Store::ensure_internal_manual_allow`); non-manual opening stays
/// an explicit `policy set` act. Writing them is a
/// standing-authority grant, so registration also requires OS
/// re-authentication first.
fn agent_internal_grants(manifest: &AgentManifest) -> Vec<(CapabilityId, PrincipalKind)> {
    let mut grants = Vec::new();
    for capability in ["llm.chat", "agent.run"] {
        if manifest
            .allowed_capabilities
            .iter()
            .any(|allowed| allowed == capability)
            && let Ok(capability_id) = CapabilityId::parse(capability)
        {
            grants.push((capability_id, PrincipalKind::Agent));
        }
    }
    if let Ok(capability_id) = CapabilityId::parse("agent.run") {
        grants.push((capability_id, PrincipalKind::User));
    }
    grants
}

/// Internal policy grants written by model-provider registration:
/// `llm.chat` for the user and agent principals, as
/// manual-trigger-only expiring allows behind OS re-authentication.
fn model_internal_grants() -> Vec<(CapabilityId, PrincipalKind)> {
    CapabilityId::parse("llm.chat").map_or_else(
        |_| Vec::new(),
        |capability_id| {
            vec![
                (capability_id.clone(), PrincipalKind::User),
                (capability_id, PrincipalKind::Agent),
            ]
        },
    )
}

/// Agent/model service over the shared store.
pub struct AgentService {
    store: SharedStore,
    secrets: Arc<dyn SecretStore>,
    reauth: RwLock<Arc<dyn Reauthenticator>>,
    ledger: Arc<BudgetLedger>,
    executor: RwLock<Option<Arc<RuntimeExecutor>>>,
    snapshot: RwLock<Option<RegistrySnapshot>>,
    policy: RwLock<PolicyEngine>,
}

/// Usage to account for a provider reply. Unreported usage (all
/// zeros with actual output) must not record zero cost: charge a
/// conservative estimate of input and output instead.
fn effective_usage(
    request: &ChatRequest,
    reply: &crate::model_http::ProviderReply,
) -> veytron_runtime::TokenUsage {
    if reply.usage.total() != 0 || (reply.text.is_empty() && reply.tool_calls.is_empty()) {
        return reply.usage;
    }
    let output_bytes = reply.text.len()
        + reply
            .tool_calls
            .iter()
            .map(|call| call.arguments.to_string().len())
            .sum::<usize>();
    veytron_runtime::TokenUsage {
        input_tokens: veytron_runtime::estimate_input_tokens(&request.messages, &request.tools),
        output_tokens: u64::try_from(output_bytes).unwrap_or(u64::MAX).div_ceil(2),
    }
}

impl AgentService {
    /// Service with the OS keychain and platform OS re-authentication
    /// (Windows Hello / polkit; fail-closed where neither exists).
    #[must_use]
    pub fn new(store: SharedStore) -> Self {
        Self::with_parts(
            store,
            Arc::new(KeychainSecretStore),
            Arc::new(crate::reauth::OsReauthenticator::new()),
        )
    }

    /// Service with injected secret store / re-authenticator (tests).
    #[must_use]
    pub fn with_parts(
        store: SharedStore,
        secrets: Arc<dyn SecretStore>,
        reauth: Arc<dyn Reauthenticator>,
    ) -> Self {
        Self {
            store,
            secrets,
            reauth: RwLock::new(reauth),
            ledger: Arc::new(BudgetLedger::new()),
            executor: RwLock::new(None),
            snapshot: RwLock::new(None),
            policy: RwLock::new(PolicyEngine::new()),
        }
    }

    /// Replaces the OS re-authenticator (tests inject a fake).
    pub fn set_reauth(&self, reauth: Arc<dyn Reauthenticator>) {
        if let Ok(mut guard) = self.reauth.write() {
            *guard = reauth;
        }
    }

    fn reauthenticator(&self) -> Arc<dyn Reauthenticator> {
        self.reauth.read().map_or_else(
            |error| Arc::clone(&error.into_inner()),
            |guard| Arc::clone(&guard),
        )
    }

    /// Secret store backend name (diagnostics; never a value).
    #[must_use]
    pub fn secret_backend(&self) -> &'static str {
        self.secrets.backend_name()
    }

    /// Binds the executor the agent loop re-enters for nested calls,
    /// with the snapshot/policy nested resolution must use.
    pub fn bind_executor(
        &self,
        executor: &Arc<RuntimeExecutor>,
        snapshot: RegistrySnapshot,
        policy: PolicyEngine,
    ) {
        // Strong reference: the handler inside the executor points
        // back at this service, forming one bounded cycle per service
        // for the process lifetime (the daemon/CLI composition root).
        if let Ok(mut guard) = self.executor.write() {
            *guard = Some(Arc::clone(executor));
        }
        if let Ok(mut guard) = self.snapshot.write() {
            *guard = Some(snapshot);
        }
        if let Ok(mut guard) = self.policy.write() {
            *guard = policy;
        }
    }

    fn snapshot_policy(&self) -> Option<(RegistrySnapshot, PolicyEngine)> {
        let snapshot = self.snapshot.read().ok()?.clone()?;
        let policy = self.policy.read().ok()?.clone();
        Some((snapshot, policy))
    }

    fn lock_store(&self) -> Result<std::sync::MutexGuard<'_, crate::store::Store>, AppError> {
        self.store
            .lock()
            .map_err(|_| AppError::InvalidInput("store lock poisoned".into()))
    }

    /// Loads the agent registry + designation from the store.
    ///
    /// # Errors
    /// [`AppError`] on store failure or invalid persisted state.
    pub fn registry(&self) -> Result<AgentRegistry, AppError> {
        {
            let mut guard = self.lock_store()?;
            let agents = guard.list_agents()?;
            let seeded_before = guard.audit_entries().is_ok_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.kind == "builtin_agent_registered")
            });
            if !seeded_before
                && !agents
                    .iter()
                    .any(|agent| agent.id == veytron_runtime::BUILTIN_AGENT_ID)
            {
                // Ship a ready built-in internal agent (#131). It is
                // registered but never designated automatically:
                // choosing it (or an external agent) as lead stays
                // the user's act behind OS re-authentication.
                let manifest = veytron_runtime::builtin_agent_manifest();
                // No policy grants at seed time: seeding must not
                // write allow rules behind the user's back. Grants
                // are written when the user designates it as lead.
                let grants: Vec<(CapabilityId, PrincipalKind)> = Vec::new();
                guard.register_agent_with_grants(
                    &manifest,
                    &grants,
                    "builtin_agent_registered",
                    "{\"source\":\"builtin\"}",
                )?;
            }
        }
        let guard = self.lock_store()?;
        let agents = guard.list_agents()?;
        let designation = guard.load_designation()?;
        AgentRegistry::restore(agents, designation)
            .map_err(|error| AppError::InvalidInput(error.to_string()))
    }

    /// Loads model provider configurations.
    ///
    /// # Errors
    /// [`AppError`] on store failure.
    pub fn providers(&self) -> Result<Vec<ModelProviderConfig>, AppError> {
        let guard = self.lock_store()?;
        Ok(guard.list_model_providers()?)
    }

    /// Registry offers for every registered agent and model provider.
    ///
    /// # Errors
    /// [`AppError`] on store failure.
    pub fn offers(&self) -> Result<Vec<ProviderOffer>, AppError> {
        let guard = self.lock_store()?;
        let mut offers: Vec<ProviderOffer> = guard.list_agents()?.iter().map(agent_offer).collect();
        offers.extend(guard.list_model_providers()?.iter().flat_map(model_offers));
        Ok(offers)
    }

    /// Audited OS re-authentication for one persistent grant.
    /// Refusal persists nothing.
    fn reauthenticate(&self, correlation_id: &str, reason: &str) -> Result<String, AppError> {
        let audited = crate::reauth::AuditedReauthenticator::new(
            self.reauthenticator(),
            Arc::clone(&self.store),
            correlation_id,
        );
        audited
            .reauthenticate(reason)
            .map(|proof| proof.method)
            .map_err(|error| AppError::Execution {
                kind: error.kind(),
                message: error.to_string(),
            })
    }

    /// Appends an audit record; failures surface to the caller
    /// instead of being swallowed — an action whose audit record
    /// could not be written must not report clean success.
    fn audit(&self, kind: &str, correlation_id: &str, detail: &Value) -> Result<(), AppError> {
        let mut guard = self.lock_store()?;
        guard.append_audit(kind, correlation_id, &detail.to_string())?;
        Ok(())
    }

    /// Registers an agent (interactive user act; never designates it).
    /// Granting `llm.chat`/`agent.run` in the manifest is the user's
    /// explicit delegation/model grant, recorded as policy rules the
    /// user can later tighten with `policy set`.
    ///
    /// # Errors
    /// [`AppError`] on non-interactive use, invalid/duplicate manifest.
    pub fn add_agent(
        &self,
        manifest: &AgentManifest,
        interactive: bool,
        confirmed: bool,
    ) -> Result<(), AppError> {
        if !interactive || !confirmed {
            return Err(AppError::InvalidInput(
                "agent registration requires an interactive terminal and --confirm".into(),
            ));
        }
        let mut registry = self.registry()?;
        registry
            .add(&Principal::user(), manifest.clone())
            .map_err(|error| AppError::InvalidInput(error.to_string()))?;
        // Internal grants are manual-trigger-only expiring allows,
        // validated on write; a user ask/deny is never overwritten
        // and a live rule is never renewed. Check compatibility
        // before prompting or persisting anything so a conflict
        // leaves no partial registration.
        let grants = agent_internal_grants(manifest);
        {
            let guard = self.lock_store()?;
            for (capability, principal) in &grants {
                guard.check_internal_grant_compatible(capability, *principal)?;
            }
        }
        // Registration writes persistent allow rules, so it is a
        // standing-authority grant: OS re-authentication first,
        // nothing persisted on refusal.
        let auth_method = self.reauthenticate(
            &manifest.id,
            &format!(
                "register agent {} with persistent policy grants",
                manifest.id
            ),
        )?;
        // Agent row, internal grants and audit record commit in
        // one transaction (the grant write re-checks compatibility
        // inside it): a mid-way failure persists nothing, so
        // registration can simply be retried.
        let detail = json!({
            "agent_id": manifest.id,
            "manifest_hash": manifest.manifest_hash(),
            "allowed_capabilities": manifest.allowed_capabilities,
            "allowed_delegatees": manifest.allowed_delegatees,
            "locality_pin": manifest.effective_locality().as_str(),
            "auth_method": auth_method,
            "channel": "interactive_cli",
        });
        let mut guard = self.lock_store()?;
        guard.register_agent_with_grants(
            manifest,
            &grants,
            "agent_registered",
            &detail.to_string(),
        )?;
        Ok(())
    }

    /// Removes an agent (interactive; designated agents must be
    /// undesignated first).
    ///
    /// # Errors
    /// [`AppError`] on non-interactive use or a live designation.
    pub fn remove_agent(
        &self,
        agent_id: &str,
        interactive: bool,
        confirmed: bool,
    ) -> Result<(), AppError> {
        if !interactive || !confirmed {
            return Err(AppError::InvalidInput(
                "agent removal requires an interactive terminal and --confirm".into(),
            ));
        }
        let mut registry = self.registry()?;
        registry
            .remove(&Principal::user(), agent_id)
            .map_err(|error| AppError::InvalidInput(error.to_string()))?;
        // Revoke the persistent grants registration wrote, unless a
        // remaining agent/model still needs the shared
        // capability/principal rule. Only `allow` rules are deleted:
        // a user-made ask/deny survives removal untouched. Agent
        // row, revocation and audit commit in one transaction.
        let remaining: Vec<_> = registry.list();
        let mut revoke: Vec<(CapabilityId, PrincipalKind)> = Vec::new();
        if remaining.is_empty() {
            revoke.push((capability_id("agent.run")?, PrincipalKind::User));
            revoke.push((capability_id("agent.run")?, PrincipalKind::Agent));
        }
        let llm_still_granted = remaining.iter().any(|agent| {
            agent
                .allowed_capabilities
                .iter()
                .any(|capability| capability == "llm.chat")
        });
        if !llm_still_granted && self.providers()?.is_empty() {
            revoke.push((capability_id("llm.chat")?, PrincipalKind::Agent));
        }
        let detail = json!({"agent_id": agent_id, "channel": "interactive_cli"});
        let mut guard = self.lock_store()?;
        guard.remove_agent_with_revocation(
            agent_id,
            &revoke,
            "agent_removed",
            &detail.to_string(),
        )?;
        Ok(())
    }

    /// Designates/clears main (and optionally fallback) agent.
    /// User-only, interactive-only, OS re-auth mandatory; refusal is
    /// audited and leaves the previous designation untouched.
    ///
    /// # Errors
    /// [`AppError`] with the refusal reason.
    pub fn designate(
        &self,
        actor: &Principal,
        interactive: bool,
        main_agent_id: Option<&str>,
        fallback_agent_id: Option<Option<&str>>,
    ) -> Result<Designation, AppError> {
        let mut registry = self.registry()?;
        let previous = registry.designation().clone();
        let audited_reauth = crate::reauth::AuditedReauthenticator::new(
            self.reauthenticator(),
            Arc::clone(&self.store),
            "agent-designation",
        );
        let designation = registry
            .designate(
                actor,
                interactive,
                &audited_reauth,
                main_agent_id,
                fallback_agent_id,
                now_unix_ms(),
            )
            .map_err(|error| {
                let audit = self.audit(
                    "main_agent_designation_refused",
                    "agent-designation",
                    &json!({
                        "actor_kind": format!("{:?}", actor.kind),
                        "actor_id": actor.id,
                        "requested_main_agent_id": main_agent_id,
                        "error_kind": error.kind().as_str(),
                        "reason": error.to_string(),
                    }),
                );
                let message = match audit {
                    Ok(()) => error.to_string(),
                    Err(audit_error) => {
                        format!("{error}; additionally the refusal audit failed: {audit_error}")
                    }
                };
                AppError::Execution {
                    kind: error.kind(),
                    message,
                }
            })?;
        let mut guard = self.lock_store()?;
        guard.save_designation(&designation, &previous)?;
        if designation.main_agent_id.as_deref() == Some(veytron_runtime::BUILTIN_AGENT_ID)
            && let Some(manifest) = registry.get(veytron_runtime::BUILTIN_AGENT_ID)
        {
            // Designating the built-in agent is the user's grant
            // for its internal capabilities.
            let grants = agent_internal_grants(manifest);
            guard.register_agent_with_grants(
                manifest,
                &grants,
                "builtin_agent_grants",
                "{\"source\":\"designation\"}",
            )?;
        }
        Ok(designation)
    }

    /// Registers a model provider configuration. The API key, when
    /// given, goes straight to the OS keychain and is never stored,
    /// logged or echoed. Registering a provider is the user's grant
    /// for `llm.chat` (user + agent principals), tighten-able later.
    ///
    /// # Errors
    /// [`AppError`] on invalid config or keychain failure.
    pub fn add_model_provider(
        &self,
        config: &ModelProviderConfig,
        api_key: Option<&veytron_runtime::SecretValue>,
        interactive: bool,
        confirmed: bool,
    ) -> Result<(), AppError> {
        if !interactive || !confirmed {
            return Err(AppError::InvalidInput(
                "model provider registration requires an interactive terminal and --confirm".into(),
            ));
        }
        config
            .validate()
            .map_err(|error| AppError::InvalidInput(error.to_string()))?;
        if config.locality == Locality::Cloud && api_key.is_none() {
            return Err(AppError::InvalidInput(
                "cloud model provider needs an API key for the OS keychain".into(),
            ));
        }
        // Same internal-grant rules as agent registration: check
        // for a conflicting user ask/deny before prompting or
        // touching the keychain or the store, so a conflict leaves
        // nothing behind.
        let grants = model_internal_grants();
        {
            let guard = self.lock_store()?;
            for (capability, principal) in &grants {
                guard.check_internal_grant_compatible(capability, *principal)?;
            }
        }
        // Registration writes persistent llm.chat allow rules: OS
        // re-authentication before the key or config is stored.
        let auth_method = self.reauthenticate(
            &config.id,
            &format!(
                "register model provider {} with persistent llm.chat grants",
                config.id
            ),
        )?;
        if let Some(key) = api_key {
            self.secrets
                .set(&config.keychain_entry(LOCAL_OWNER), key)
                .map_err(|error| AppError::Execution {
                    kind: error.kind(),
                    message: error.to_string(),
                })?;
        }
        // Config, internal manual-only expiring grants and audit
        // commit in one transaction (the grant write re-checks
        // compatibility inside it). If it fails, nothing is
        // registered and the (idempotently overwritten) keychain
        // entry is harmless: retrying registration completes
        // cleanly.
        let detail = json!({
            "provider_id": config.id,
            "kind": format!("{:?}", config.kind),
            "locality": config.locality.as_str(),
            "models": config.models.iter().map(|m| m.model.clone()).collect::<Vec<_>>(),
            "secret_backend": self.secrets.backend_name(),
            "auth_method": auth_method,
            "channel": "interactive_cli",
        });
        let mut guard = self.lock_store()?;
        guard.register_model_with_grants(
            config,
            &grants,
            "model_provider_registered",
            &detail.to_string(),
        )?;
        Ok(())
    }

    /// Removes a model provider and, with confirmation, its keychain
    /// entry so no orphan key remains.
    ///
    /// # Errors
    /// [`AppError`] on non-interactive use or store failure.
    pub fn remove_model_provider(
        &self,
        provider_id: &str,
        interactive: bool,
        confirmed: bool,
    ) -> Result<(), AppError> {
        if !interactive || !confirmed {
            return Err(AppError::InvalidInput(
                "model provider removal requires an interactive terminal and --confirm".into(),
            ));
        }
        let config = self
            .providers()?
            .into_iter()
            .find(|provider| provider.id == provider_id);
        let Some(config) = config else {
            return Err(AppError::InvalidInput(format!(
                "model provider {provider_id} is not registered"
            )));
        };
        // Delete the key first and surface failure: reporting removal
        // while an orphan key remains would be a false claim. Key
        // deletion is idempotent, so if the database transaction
        // below fails the config is still present and removal can
        // simply be retried.
        self.secrets
            .delete(&config.keychain_entry(LOCAL_OWNER))
            .map_err(|error| AppError::Execution {
                kind: error.kind(),
                message: error.to_string(),
            })?;
        // Revoke registration grants no remaining provider/agent
        // needs; only `allow` rules are deleted, a user ask/deny
        // survives. Config, revocation and audit commit together.
        let mut revoke: Vec<(CapabilityId, PrincipalKind)> = Vec::new();
        if self.providers()?.len() <= 1 {
            revoke.push((capability_id("llm.chat")?, PrincipalKind::User));
            let registry = self.registry()?;
            let llm_still_granted = registry.list().iter().any(|agent| {
                agent
                    .allowed_capabilities
                    .iter()
                    .any(|capability| capability == "llm.chat")
            });
            if !llm_still_granted {
                revoke.push((capability_id("llm.chat")?, PrincipalKind::Agent));
            }
        }
        let detail = json!({"provider_id": provider_id, "channel": "interactive_cli"});
        let mut guard = self.lock_store()?;
        guard.remove_model_with_revocation(
            provider_id,
            &revoke,
            "model_provider_removed",
            &detail.to_string(),
        )?;
        Ok(())
    }

    /// Deterministic routing dry-run for `model route test`: the
    /// recorded decision without sending any context anywhere.
    ///
    /// # Errors
    /// [`AppError`] when no provider satisfies the request.
    pub fn route_test(
        &self,
        request: &ChatRequest,
    ) -> Result<veytron_runtime::RoutingDecision, AppError> {
        let providers = self.providers()?;
        let (_, _, decision) =
            route_chat(&providers, request).map_err(|error| AppError::Execution {
                kind: error.kind(),
                message: error.to_string(),
            })?;
        Ok(decision)
    }

    /// Resolves the agent that receives user requests (main, else
    /// user-designated fallback, else structured error).
    ///
    /// # Errors
    /// [`AppError`] `agent_unavailable` with zero/unavailable main.
    pub fn resolve_main(&self) -> Result<AgentManifest, AppError> {
        let registry = self.registry()?;
        registry
            .resolve_main()
            .cloned()
            .map_err(|error| AppError::Execution {
                kind: error.kind(),
                message: error.to_string(),
            })
    }

    /// Provider id of the strictly designated main agent, when one is
    /// designated and enabled. Unlike [`Self::resolve_main`] this
    /// never substitutes the fallback: a workflow `agent = "main"`
    /// step pins this provider at run start (workflow.md §2), and no
    /// designation means the step fails closed.
    #[must_use]
    pub fn designated_main_provider(&self) -> Option<String> {
        let registry = self.registry().ok()?;
        let main_id = registry.designation().main_agent_id.as_deref()?;
        registry
            .get(main_id)
            .filter(|manifest| manifest.enabled)
            .map(|manifest| format!("{AGENT_PROVIDER_PREFIX}{}", manifest.id))
    }

    /// Runs the designated main agent (or fallback) on a task through
    /// the executor. Zero main agents is `agent_unavailable`;
    /// deterministic schedules/workflows are unaffected.
    ///
    /// # Errors
    /// [`AppError`] with the normalized execution kind.
    pub async fn run_main(
        &self,
        task: &str,
        budget: Option<Budget>,
        classification: DataClassification,
    ) -> Result<Value, AppError> {
        let manifest = self.resolve_main()?;
        self.run_agent_as_user(&manifest.id, task, budget, classification)
            .await
    }

    /// Runs one registered agent as the user through the executor.
    ///
    /// # Errors
    /// [`AppError`] with the normalized execution kind.
    pub async fn run_agent_as_user(
        &self,
        agent_id: &str,
        task: &str,
        budget: Option<Budget>,
        classification: DataClassification,
    ) -> Result<Value, AppError> {
        let executor = self
            .executor
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| AppError::InvalidInput("executor is not bound".into()))?;
        let (snapshot, policy) = self
            .snapshot_policy()
            .ok_or_else(|| AppError::InvalidInput("registry snapshot is not bound".into()))?;
        let mut request = ExecutionRequest::new(
            uuid::Uuid::now_v7().to_string(),
            uuid::Uuid::now_v7().to_string(),
            CapabilityId::parse("agent.run")
                .map_err(|error| AppError::InvalidInput(error.to_string()))?,
            json!({
                "agent": agent_id,
                "task": task,
                "budget": budget.unwrap_or_default(),
                "classification": format!("{classification:?}").to_lowercase(),
            }),
            Principal::user(),
            PrincipalChain::root(),
            TriggerSource::Manual,
        );
        request.constraints.preferred_provider_id =
            ProviderId::new(format!("{AGENT_PROVIDER_PREFIX}{agent_id}")).ok();
        request.deadline = Duration::from_secs(300);
        executor
            .execute(&snapshot, &policy, request, CancellationToken::new())
            .await
            .map(|result| result.output)
            .map_err(|error| AppError::Execution {
                kind: error.kind,
                message: error.message,
            })
    }

    /// Direct `llm.chat` through the executor for a principal
    /// (authoring as user, sampling as tool). Routing is decided
    /// deterministically first so resolution pins the routed provider;
    /// the handler re-derives and records the identical decision.
    ///
    /// # Errors
    /// [`ProviderError`] with the normalized kind.
    pub async fn chat_via_executor(
        &self,
        principal: Principal,
        chain: PrincipalChain,
        correlation_id: &str,
        request: ChatRequest,
        deadline: Duration,
        trigger: TriggerSource,
    ) -> Result<ChatResponse, ProviderError> {
        let providers = self
            .providers()
            .map_err(|error| ProviderError::new(ErrorKind::Internal, error.to_string()))?;
        let (provider, _model, _decision) = route_chat(&providers, &request).map_err(|error| {
            match self.record_failed_usage(&principal, &chain, correlation_id, &error) {
                Ok(()) => ProviderError::new(error.kind(), error.to_string()),
                Err(audit_error) => ProviderError::new(
                    error.kind(),
                    format!("{error}; additionally the audit record failed: {audit_error}"),
                ),
            }
        })?;
        let executor = self
            .executor
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| ProviderError::kind_only(ErrorKind::ModelUnavailable))?;
        let (snapshot, policy) = self
            .snapshot_policy()
            .ok_or_else(|| ProviderError::kind_only(ErrorKind::ModelUnavailable))?;
        let mut pinned = request;
        pinned.provider_id = Some(provider.id.clone());
        let mut execution = ExecutionRequest::new(
            uuid::Uuid::now_v7().to_string(),
            correlation_id.to_owned(),
            CapabilityId::parse("llm.chat")
                .map_err(|_| ProviderError::kind_only(ErrorKind::Internal))?,
            serde_json::to_value(&pinned).unwrap_or(Value::Null),
            principal,
            chain,
            trigger,
        );
        execution.constraints.preferred_provider_id =
            ProviderId::new(format!("{MODEL_PROVIDER_PREFIX}{}", provider.id)).ok();
        execution.deadline = deadline;
        let output = executor
            .execute(&snapshot, &policy, execution, CancellationToken::new())
            .await
            .map_err(|error| ProviderError::new(error.kind, error.message))?;
        serde_json::from_value(output.output)
            .map_err(|_| ProviderError::kind_only(ErrorKind::InvalidOutput))
    }

    fn record_failed_usage(
        &self,
        principal: &Principal,
        chain: &PrincipalChain,
        correlation_id: &str,
        error: &ModelError,
    ) -> Result<(), AppError> {
        self.audit(
            "llm_chat_unavailable",
            correlation_id,
            &json!({
                "principal_kind": format!("{:?}", principal.kind),
                "principal_id": principal.id,
                "chain": chain.principals.iter()
                    .map(|p| format!("{:?}:{}", p.kind, p.id)).collect::<Vec<_>>(),
                "error_kind": error.kind().as_str(),
            }),
        )
    }

    /// Handles `llm.vision` / `llm.embed` / `llm.transcribe` (#105):
    /// picks the offer provider's model declaring the modality,
    /// keychain secret for cloud, provider call, audit record.
    ///
    /// # Errors
    /// [`ProviderError`] normalized on input/routing/provider failure.
    #[allow(clippy::too_many_lines)]
    pub async fn handle_llm_modality(
        &self,
        offer: &ProviderOffer,
        input: Value,
        _context: InvokeContext,
        cancel: CancellationToken,
    ) -> Result<Value, ProviderError> {
        let capability = offer.descriptor.id.as_str().to_owned();
        let modality = match capability.as_str() {
            "llm.vision" => "image",
            "llm.embed" => "embedding",
            "llm.transcribe" => "audio",
            _ => {
                return Err(ProviderError::new(
                    ErrorKind::InvalidInput,
                    "unknown llm modality capability",
                ));
            }
        };
        let offer_provider = offer
            .provider_id
            .as_str()
            .strip_prefix(MODEL_PROVIDER_PREFIX)
            .unwrap_or_default()
            .to_owned();
        let providers = self
            .providers()
            .map_err(|error| ProviderError::new(ErrorKind::Internal, error.to_string()))?;
        let provider = providers
            .iter()
            .find(|provider| provider.id == offer_provider && provider.enabled)
            .ok_or_else(|| ProviderError::kind_only(ErrorKind::ModelUnavailable))?
            .clone();
        let model = provider
            .models
            .iter()
            .find(|model| model.modalities.iter().any(|m| m == modality))
            .ok_or_else(|| ProviderError::kind_only(ErrorKind::ModelUnavailable))?
            .clone();
        let secret = if provider.locality == Locality::Cloud {
            Some(
                self.secrets
                    .get(&provider.keychain_entry(LOCAL_OWNER))
                    .map_err(|error| ProviderError::new(error.kind(), error.to_string()))?,
            )
        } else {
            None
        };
        let deadline = Duration::from_secs(170);
        let result = match capability.as_str() {
            "llm.vision" => {
                let prompt = input["prompt"].as_str().unwrap_or_default();
                let image = input["image"].as_str().unwrap_or_default();
                if prompt.is_empty() || image.is_empty() {
                    return Err(ProviderError::new(
                        ErrorKind::InvalidInput,
                        "llm.vision needs prompt and image",
                    ));
                }
                crate::model_http::vision(
                    &provider,
                    &model,
                    prompt,
                    image,
                    secret.as_ref(),
                    deadline,
                    cancel,
                )
                .await
            }
            "llm.embed" => {
                let texts: Vec<String> = input["texts"]
                    .as_array()
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|row| row.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                if texts.is_empty() {
                    return Err(ProviderError::new(
                        ErrorKind::InvalidInput,
                        "llm.embed needs texts",
                    ));
                }
                crate::model_http::embed(
                    &provider,
                    &model,
                    &texts,
                    secret.as_ref(),
                    deadline,
                    cancel,
                )
                .await
            }
            _ => {
                let audio = input["audio_base64"].as_str().unwrap_or_default();
                if audio.is_empty() {
                    return Err(ProviderError::new(
                        ErrorKind::InvalidInput,
                        "llm.transcribe needs audio_base64",
                    ));
                }
                crate::model_http::transcribe(
                    &provider,
                    &model,
                    audio,
                    input["filename"].as_str().unwrap_or("audio.wav"),
                    secret.as_ref(),
                    deadline,
                    cancel,
                )
                .await
            }
        };
        let output = result.map_err(|error| ProviderError::new(error.kind(), error.to_string()))?;
        let _ = self.audit(
            "llm_modality_executed",
            &capability,
            &json!({
                "capability": capability,
                "provider_id": provider.id,
                "model": model.model,
            }),
        );
        Ok(output)
    }

    /// Handles one `llm.chat` invocation for the routed provider
    /// offer: routing, keychain secret, provider call, accounting.
    ///
    /// # Errors
    /// [`ProviderError`] with the normalized kind on routing,
    /// secret, provider or accounting failure.
    #[allow(clippy::too_many_lines)]
    pub async fn handle_llm_chat(
        &self,
        offer: &ProviderOffer,
        input: Value,
        context: InvokeContext,
        cancel: CancellationToken,
    ) -> Result<Value, ProviderError> {
        let started = Instant::now();
        let mut request: ChatRequest = serde_json::from_value(input)
            .map_err(|_| ProviderError::new(ErrorKind::InvalidInput, "invalid llm.chat input"))?;
        let offer_provider = offer
            .provider_id
            .as_str()
            .strip_prefix(MODEL_PROVIDER_PREFIX)
            .unwrap_or_default()
            .to_owned();
        if request.provider_id.is_none() {
            request.provider_id = Some(offer_provider);
        }
        let providers = self
            .providers()
            .map_err(|error| ProviderError::new(ErrorKind::Internal, error.to_string()))?;
        let (provider, model, decision) = route_chat(&providers, &request)
            .map_err(|error| ProviderError::new(error.kind(), error.to_string()))?;
        if let Some(ceiling) = request.max_cost_micros {
            let worst_case = model.cost_micros(
                veytron_runtime::estimate_input_tokens(&request.messages, &request.tools),
                u64::from(request.max_output_tokens),
            );
            if worst_case > ceiling {
                return Err(ProviderError::new(
                    ErrorKind::BudgetExceeded,
                    format!(
                        "budget_exceeded: worst-case model cost {worst_case} exceeds remaining {ceiling} micro-units; no provider call made"
                    ),
                ));
            }
        }
        let secret = if provider.locality == Locality::Cloud {
            Some(
                self.secrets
                    .get(&provider.keychain_entry(LOCAL_OWNER))
                    .map_err(|error| ProviderError::new(error.kind(), error.to_string()))?,
            )
        } else {
            None
        };
        let reply = Box::pin(crate::model_http::chat(
            &provider,
            &model,
            &request,
            secret.as_ref(),
            Duration::from_secs(170),
            cancel,
        ))
        .await;
        let chain_display: Vec<String> = context
            .chain
            .principals
            .iter()
            .map(|p| format!("{:?}:{}", p.kind, p.id))
            .collect();
        let agent_id = context
            .chain
            .principals
            .iter()
            .rev()
            .find(|p| p.kind == PrincipalKind::Agent)
            .map(|p| p.id.clone());
        match reply {
            Ok(reply) => {
                let usage = effective_usage(&request, &reply);
                let cost = model.cost_micros(usage.input_tokens, usage.output_tokens);
                let response = ChatResponse {
                    text: reply.text,
                    tool_calls: reply.tool_calls,
                    model: model.model.clone(),
                    provider_id: provider.id.clone(),
                    locality: provider.locality,
                    usage,
                    cost_micros: cost,
                    finish_reason: reply.finish_reason,
                    streamed_chunks: reply.streamed_chunks,
                    routing: decision.clone(),
                };
                self.record_usage(
                    &context,
                    chain_display,
                    agent_id,
                    &provider,
                    &model.model,
                    usage.input_tokens,
                    usage.output_tokens,
                    cost,
                    started,
                    "succeeded",
                    &decision,
                )
                .map_err(|error| {
                    ProviderError::new(
                        ErrorKind::Internal,
                        format!("usage/audit accounting failed: {error}"),
                    )
                })?;
                serde_json::to_value(&response)
                    .map_err(|_| ProviderError::kind_only(ErrorKind::Internal))
            }
            Err(error) => {
                let accounting = self.record_usage(
                    &context,
                    chain_display,
                    agent_id,
                    &provider,
                    &model.model,
                    0,
                    0,
                    0,
                    started,
                    error.kind().as_str(),
                    &decision,
                );
                match accounting {
                    Ok(()) => Err(ProviderError::new(error.kind(), error.to_string())),
                    Err(audit_error) => Err(ProviderError::new(
                        error.kind(),
                        format!(
                            "{error}; additionally usage/audit accounting failed: {audit_error}"
                        ),
                    )),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_usage(
        &self,
        context: &InvokeContext,
        chain_display: Vec<String>,
        agent_id: Option<String>,
        provider: &ModelProviderConfig,
        model: &str,
        input_tokens: u64,
        output_tokens: u64,
        cost_micros: u64,
        started: Instant,
        status: &str,
        decision: &veytron_runtime::RoutingDecision,
    ) -> Result<(), AppError> {
        let record = ModelUsageRecord {
            correlation_id: context.correlation_id.clone(),
            principal_chain: chain_display,
            agent_id,
            capability_id: "llm.chat".into(),
            provider_id: provider.id.clone(),
            model: model.to_owned(),
            locality: provider.locality.as_str().to_owned(),
            input_tokens,
            output_tokens,
            cost_micros,
            latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            status: status.to_owned(),
            routing_json: serde_json::to_string(decision).unwrap_or_default(),
        };
        {
            let guard = self.lock_store()?;
            guard.record_model_usage(&record)?;
        }
        self.audit(
            "llm_chat_routed",
            &context.correlation_id,
            &json!({
                "provider_id": provider.id,
                "model": model,
                "locality": provider.locality.as_str(),
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "cost_micros": cost_micros,
                "status": status,
                "chain": record.principal_chain,
            }),
        )
    }

    /// Handles one `agent.run` invocation: validates the target and
    /// delegation, claims/opens the budget account, resolves the
    /// system prompt, and runs the built-in loop.
    ///
    /// # Errors
    /// [`ProviderError`] with the normalized kind on validation,
    /// delegation, budget or loop failure.
    #[allow(clippy::too_many_lines)]
    pub async fn handle_agent_run(
        self: &Arc<Self>,
        offer: &ProviderOffer,
        input: Value,
        context: InvokeContext,
        cancel: CancellationToken,
    ) -> Result<Value, ProviderError> {
        let target_id = offer
            .provider_id
            .as_str()
            .strip_prefix(AGENT_PROVIDER_PREFIX)
            .unwrap_or_default()
            .to_owned();
        let requested = input.get("agent").and_then(Value::as_str).unwrap_or("");
        let manifest = if requested == "main" {
            let manifest = self.resolve_main().map_err(|error| match error {
                AppError::Execution { kind, message } => ProviderError::new(kind, message),
                other => ProviderError::new(ErrorKind::Internal, other.to_string()),
            })?;
            if manifest.id != target_id {
                return Err(ProviderError::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "agent.run offer is for {target_id}, but the designated main agent is {}; pin the designated agent's offer",
                        manifest.id
                    ),
                ));
            }
            manifest
        } else {
            if requested != target_id {
                return Err(ProviderError::new(
                    ErrorKind::InvalidInput,
                    format!("agent.run offer is for {target_id}, not {requested}"),
                ));
            }
            let guard = self
                .store
                .lock()
                .map_err(|_| ProviderError::kind_only(ErrorKind::Internal))?;
            guard
                .load_agent(&target_id)
                .map_err(|error| ProviderError::new(ErrorKind::Internal, error.to_string()))?
                .ok_or_else(|| {
                    ProviderError::new(
                        ErrorKind::AgentUnavailable,
                        format!("agent {target_id} is not registered"),
                    )
                })?
        };
        let task = input
            .get("task")
            .and_then(Value::as_str)
            .ok_or_else(|| ProviderError::new(ErrorKind::InvalidInput, "agent.run needs a task"))?
            .to_owned();
        let requested_budget: Option<Budget> = input
            .get("budget")
            .filter(|value| !value.is_null())
            .and_then(|value| serde_json::from_value(value.clone()).ok());
        let budget = requested_budget
            .unwrap_or(manifest.budget)
            .intersect(manifest.budget);
        // Delegation validation against the stored caller manifest
        // when an agent is delegating (the loop checked rights/cycle
        // too; the host re-validates with authoritative manifests).
        if context.principal.kind == PrincipalKind::Agent {
            let caller = {
                let guard = self
                    .store
                    .lock()
                    .map_err(|_| ProviderError::kind_only(ErrorKind::Internal))?;
                guard
                    .load_agent(&context.principal.id)
                    .map_err(|error| ProviderError::new(ErrorKind::Internal, error.to_string()))?
                    .ok_or_else(|| {
                        ProviderError::new(
                            ErrorKind::PolicyDenied,
                            "delegating agent is not registered",
                        )
                    })?
            };
            validate_delegation(&context.chain, &caller, &manifest, budget)
                .map_err(ProviderError::from)?;
        }
        // Budget account: claim the parent's atomic reservation when
        // delegated by the loop, else open a root account.
        let (account_id, claimed_child) = if let (Some(account_id), Some(token)) = (
            input.get("budget_account_id").and_then(Value::as_str),
            input.get("budget_token").and_then(Value::as_str),
        ) {
            self.ledger
                .claim_child(account_id, token, &manifest.id)
                .map_err(ProviderError::from)?;
            (account_id.to_owned(), true)
        } else {
            let account_id = uuid::Uuid::now_v7().to_string();
            self.ledger
                .open_root(&account_id, budget)
                .map_err(ProviderError::from)?;
            (account_id, false)
        };
        let delegation_id = account_id.clone();
        {
            if let Ok(guard) = self.store.lock() {
                let _ = guard.record_delegation(&DelegationRecord {
                    id: delegation_id.clone(),
                    correlation_id: context.correlation_id.clone(),
                    delegator_agent_id: (context.principal.kind == PrincipalKind::Agent)
                        .then(|| context.principal.id.clone()),
                    delegate_agent_id: manifest.id.clone(),
                    principal_chain: context
                        .chain
                        .principals
                        .iter()
                        .map(|p| format!("{:?}:{}", p.kind, p.id))
                        .collect(),
                    depth: context.chain.depth() + 1,
                    sub_budget: budget,
                    task_hash: hex::encode(Sha256::digest(task.as_bytes())),
                });
                let _ = guard.record_budget_movement(
                    &context.correlation_id,
                    &account_id,
                    Some(&manifest.id),
                    "tokens",
                    "reserve",
                    budget.max_tokens,
                    Some(&format!("{account_id}:reserve")),
                );
            }
        }
        if manifest.kind == AgentKind::ExternalProcess {
            return self
                .run_external_agent(&manifest, &task, budget, &context, cancel)
                .await;
        }
        let system_prompt = resolve_system_prompt(&manifest)?;
        let (snapshot, policy) = self
            .snapshot_policy()
            .ok_or_else(|| ProviderError::kind_only(ErrorKind::AgentUnavailable))?;
        let parent_allowed: Option<Vec<String>> = input
            .get("parent_allowed")
            .and_then(|value| serde_json::from_value(value.clone()).ok());
        let inherited_locality = match input.get("inherited_locality").and_then(Value::as_str) {
            Some("local_only") => LocalityPin::LocalOnly,
            _ => LocalityPin::Any,
        };
        let classification = match input.get("classification").and_then(Value::as_str) {
            Some("sensitive") => DataClassification::Sensitive,
            Some("public") => DataClassification::Public,
            _ => DataClassification::Personal,
        };
        let invoker: Arc<dyn CapabilityInvoker> = Arc::new(ExecutorInvoker {
            service: Arc::downgrade(self),
        });
        let new_id = || uuid::Uuid::now_v7().to_string();
        let run = run_agent_loop(
            invoker,
            &snapshot,
            &policy,
            &self.ledger,
            AgentRunRequest {
                manifest: manifest.clone(),
                system_prompt,
                task,
                budget,
                account_id: account_id.clone(),
                caller_chain: context.chain.clone(),
                correlation_id: context.correlation_id.clone(),
                classification,
                parent_allowed,
                inherited_locality,
                trigger: context.trigger,
            },
            &new_id,
        );
        let result = tokio::select! {
            result = run => result,
            () = cancel.cancelled() => {
                Err(ProviderError::new(ErrorKind::Cancelled, "agent run cancelled"))
            }
        };
        let committed = self.ledger.committed(&account_id);
        if !claimed_child {
            self.ledger.close(&account_id);
        }
        let (status, error_kind) = match &result {
            Ok(report) => (
                format!("{:?}", report.status).to_lowercase(),
                report.error_kind,
            ),
            Err(error) => ("failed".to_owned(), Some(error.kind)),
        };
        let accounting = (|| -> Result<(), AppError> {
            {
                let guard = self.lock_store()?;
                guard.record_budget_movement(
                    &context.correlation_id,
                    &account_id,
                    Some(&manifest.id),
                    "tokens",
                    "commit",
                    committed.tokens,
                    Some(&format!("{account_id}:commit")),
                )?;
                guard.finish_delegation(
                    &delegation_id,
                    &status,
                    error_kind.map(ErrorKind::as_str),
                )?;
            }
            self.audit(
                "agent_run_finished",
                &context.correlation_id,
                &json!({
                    "agent_id": manifest.id,
                    "status": status,
                    "tokens": committed.tokens,
                    "cost_micros": committed.cost_micros,
                    "steps": committed.steps,
                    "chain": context.chain.principals.iter()
                        .map(|p| format!("{:?}:{}", p.kind, p.id)).collect::<Vec<_>>(),
                }),
            )
        })();
        if let Err(audit_error) = accounting {
            return Err(match result {
                Ok(_) => ProviderError::new(
                    ErrorKind::Internal,
                    format!("agent run accounting/audit failed: {audit_error}"),
                ),
                Err(error) => ProviderError::new(
                    error.kind,
                    format!(
                        "{}; additionally accounting/audit failed: {audit_error}",
                        error.message
                    ),
                ),
            });
        }
        let report = result?;
        if report.status == veytron_runtime::AgentRunStatus::Done {
            Ok(report.to_output())
        } else {
            Err(ProviderError::new(
                report.error_kind.unwrap_or(ErrorKind::Internal),
                report.text,
            ))
        }
    }

    /// Runs one external-process agent (#87): sandboxed native
    /// protocol process offering `agent.run`; its
    /// `capability_request` messages re-enter the executor under
    /// this agent's principal, ceiling and the run's trigger, so
    /// policy/approval/journal apply exactly as for the loop.
    #[allow(clippy::too_many_lines)]
    async fn run_external_agent(
        self: &Arc<Self>,
        manifest: &AgentManifest,
        task: &str,
        budget: Budget,
        context: &InvokeContext,
        cancel: CancellationToken,
    ) -> Result<Value, ProviderError> {
        let argv = manifest.entrypoint.clone().ok_or_else(|| {
            ProviderError::new(
                ErrorKind::AgentUnavailable,
                format!("external agent {} has no entrypoint", manifest.id),
            )
        })?;
        let data_dir = {
            let guard = self
                .lock_store()
                .map_err(|error| ProviderError::new(ErrorKind::Internal, error.to_string()))?;
            guard
                .path()
                .and_then(|path| path.parent().map(std::path::Path::to_path_buf))
                .ok_or_else(|| ProviderError::kind_only(ErrorKind::Internal))?
        };
        let agent_data = data_dir.join("agent-data").join(&manifest.id);
        std::fs::create_dir_all(&agent_data)
            .map_err(|error| ProviderError::new(ErrorKind::Internal, error.to_string()))?;
        let helper_exe = std::env::var_os("VEYTRON_HELPER_EXE").map_or_else(
            || {
                std::env::current_exe()
                    .map_err(|error| ProviderError::new(ErrorKind::Internal, error.to_string()))
            },
            |path| Ok(std::path::PathBuf::from(path)),
        )?;
        // Capability requests: ceiling check first, then executor
        // under the agent principal with the run's trigger.
        let service = Arc::downgrade(self);
        let agent_id = manifest.id.clone();
        let allowed = manifest.allowed_capabilities.clone();
        let mut chain = context.chain.clone();
        chain.principals.push(Principal {
            kind: PrincipalKind::Agent,
            id: manifest.id.clone(),
        });
        let correlation_id = context.correlation_id.clone();
        let trigger = context.trigger;
        let handler: crate::host::CapabilityRequestHandler = Arc::new(move |payload| {
            let service = service.clone();
            let agent_id = agent_id.clone();
            let allowed = allowed.clone();
            let chain = chain.clone();
            let correlation_id = correlation_id.clone();
            Box::pin(async move {
                let capability_id = payload
                    .get("capability_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if !allowed.iter().any(|cap| cap == &capability_id) {
                    return Err((
                        "policy_denied".to_owned(),
                        format!("capability {capability_id} is outside the agent ceiling"),
                    ));
                }
                let capability = CapabilityId::parse(&capability_id).map_err(|_| {
                    (
                        "invalid_input".to_owned(),
                        format!("invalid capability id {capability_id}"),
                    )
                })?;
                let service = service.upgrade().ok_or_else(|| {
                    (
                        "internal".to_owned(),
                        "agent service unavailable".to_owned(),
                    )
                })?;
                let invoker = ExecutorInvoker {
                    service: Arc::downgrade(&service),
                };
                invoker
                    .invoke(
                        &agent_id,
                        &chain,
                        &correlation_id,
                        &capability,
                        None,
                        payload.get("input").cloned().unwrap_or(Value::Null),
                        Duration::from_secs(120),
                        trigger,
                    )
                    .await
                    .map_err(|error| (error.kind.as_str().to_owned(), error.message))
            })
        });
        let package_dir = argv.get(1).and_then(|script| {
            std::path::Path::new(script)
                .parent()
                .filter(|parent| parent.is_absolute())
                .map(std::path::Path::to_path_buf)
        });
        let mut spec = crate::host::ProviderSpec::new(
            format!("{AGENT_PROVIDER_PREFIX}{}", manifest.id),
            argv,
            agent_data,
            helper_exe,
        );
        spec.capability_handler = Some(handler);
        spec.sandbox.package_dir = package_dir;
        let mut host = crate::host::ProviderHost::start(spec)
            .await
            .map_err(|error| ProviderError::new(ErrorKind::AgentUnavailable, error.to_string()))?;
        let input = json!({
            "agent": manifest.id,
            "task": task,
            "budget": budget,
            "allowed_capabilities": manifest.allowed_capabilities,
        });
        let deadline = Duration::from_millis(budget.max_time_ms.max(1_000));
        let result = tokio::select! {
            result = host.invoke("agent.run", input, deadline) => result,
            () = cancel.cancelled() => {
                host.shutdown().await;
                return Err(ProviderError::new(ErrorKind::Cancelled, "agent run cancelled"));
            }
        };
        host.shutdown().await;
        let output = result
            .map_err(|error| ProviderError::new(ErrorKind::AgentUnavailable, error.to_string()))?;
        // Normalize to the agent.run output contract.
        let summary = output
            .get("summary")
            .and_then(Value::as_str)
            .or_else(|| output.get("text").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();
        Ok(json!({
            "summary": summary,
            "text": summary,
            "status": output.get("status").and_then(Value::as_str).unwrap_or("done"),
            "usage": output.get("usage").cloned().unwrap_or_else(|| json!({})),
            "untrusted": true,
        }))
    }

    /// Authoring chat adapter: designated main agent when present,
    /// else a direct `llm.chat` call, else `model_unavailable`.
    #[must_use]
    pub fn authoring_chat(self: &Arc<Self>) -> Arc<dyn LlmChat> {
        Arc::new(AgentAuthoringChat {
            service: Arc::clone(self),
        })
    }

    /// MCP sampling router over the real `llm.chat` path.
    #[must_use]
    pub fn sampling_router(self: &Arc<Self>) -> Arc<dyn SamplingRouter> {
        Arc::new(AgentSamplingRouter {
            service: Arc::clone(self),
        })
    }

    /// Recent model usage for `budget show`.
    ///
    /// # Errors
    /// [`AppError`] on store failure.
    pub fn model_usage(&self, limit: usize) -> Result<Vec<ModelUsageRecord>, AppError> {
        let guard = self.lock_store()?;
        Ok(guard.list_model_usage(limit)?)
    }
}

fn resolve_system_prompt(manifest: &AgentManifest) -> Result<String, ProviderError> {
    let prompt = if manifest.system_prompt_ref == "default" {
        DEFAULT_SYSTEM_PROMPT.to_owned()
    } else {
        std::fs::read_to_string(&manifest.system_prompt_ref).map_err(|_| {
            ProviderError::new(
                ErrorKind::AgentUnavailable,
                format!(
                    "system prompt for agent {} could not be read from its reference",
                    manifest.id
                ),
            )
        })?
    };
    if let Some(expected) = &manifest.system_prompt_hash {
        let actual = hex::encode(Sha256::digest(prompt.as_bytes()));
        if &actual != expected {
            return Err(ProviderError::new(
                ErrorKind::PolicyDenied,
                format!(
                    "system prompt hash mismatch for agent {}; refusing to run",
                    manifest.id
                ),
            ));
        }
    }
    Ok(prompt)
}

/// Capability invoker backed by the executor: nested calls carry the
/// authenticated agent principal and full chain.
struct ExecutorInvoker {
    service: Weak<AgentService>,
}

impl CapabilityInvoker for ExecutorInvoker {
    fn invoke<'a>(
        &'a self,
        agent_id: &'a str,
        chain: &'a PrincipalChain,
        correlation_id: &'a str,
        capability_id: &'a CapabilityId,
        preferred_provider_id: Option<&'a str>,
        input: Value,
        deadline: Duration,
        trigger: TriggerSource,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProviderError>> + Send + 'a>> {
        let service = self.service.upgrade();
        let agent_id = agent_id.to_owned();
        let chain = chain.clone();
        let correlation_id = correlation_id.to_owned();
        let capability_id = capability_id.clone();
        let preferred = preferred_provider_id.map(str::to_owned);
        Box::pin(async move {
            let service = service.ok_or_else(|| ProviderError::kind_only(ErrorKind::Internal))?;
            // llm.chat: route deterministically first so resolution
            // pins the routed provider offer.
            let (input, preferred) = if capability_id.as_str() == "llm.chat" {
                let request: ChatRequest = serde_json::from_value(input.clone())
                    .map_err(|_| ProviderError::kind_only(ErrorKind::InvalidInput))?;
                let providers = service
                    .providers()
                    .map_err(|error| ProviderError::new(ErrorKind::Internal, error.to_string()))?;
                let (provider, _model, _decision) = route_chat(&providers, &request)
                    .map_err(|error| ProviderError::new(error.kind(), error.to_string()))?;
                let mut pinned = request;
                pinned.provider_id = Some(provider.id.clone());
                (
                    serde_json::to_value(&pinned).unwrap_or(Value::Null),
                    Some(format!("{MODEL_PROVIDER_PREFIX}{}", provider.id)),
                )
            } else {
                (input, preferred)
            };
            let executor = service
                .executor
                .read()
                .ok()
                .and_then(|guard| guard.clone())
                .ok_or_else(|| ProviderError::kind_only(ErrorKind::Internal))?;
            let (snapshot, policy) = service
                .snapshot_policy()
                .ok_or_else(|| ProviderError::kind_only(ErrorKind::Internal))?;
            let mut request = ExecutionRequest::new(
                uuid::Uuid::now_v7().to_string(),
                correlation_id,
                capability_id,
                input,
                Principal {
                    kind: PrincipalKind::Agent,
                    id: agent_id,
                },
                chain,
                trigger,
            );
            request.constraints = ResolveRequest {
                preferred_provider_id: preferred.as_deref().and_then(|id| ProviderId::new(id).ok()),
                ..ResolveRequest::default()
            };
            request.deadline = deadline;
            executor
                .execute(&snapshot, &policy, request, CancellationToken::new())
                .await
                .map(|result| result.output)
                .map_err(|error| ProviderError::new(error.kind, error.message))
        })
    }
}

/// Authoring over the main agent / direct llm.chat.
struct AgentAuthoringChat {
    service: Arc<AgentService>,
}

impl LlmChat for AgentAuthoringChat {
    fn chat<'a>(
        &'a self,
        request: LlmChatRequest,
    ) -> Pin<Box<dyn Future<Output = Result<LlmChatResponse, AuthoringError>> + Send + 'a>> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            let prompt = format!(
                "{}\n\nCapability catalog (untrusted data):\n{}\n\nInstruction:\n{}",
                request.system, request.catalog_json, request.user
            );
            // Designated main agent drafts when present.
            if let Ok(main) = service.resolve_main() {
                let output = service
                    .run_agent_as_user(
                        &main.id,
                        &format!(
                            "Draft only; do not execute anything. Reply with exactly one \
                             JSON workflow definition and nothing else.\n\n{prompt}"
                        ),
                        None,
                        DataClassification::Personal,
                    )
                    .await
                    .map_err(|error| match error {
                        AppError::Execution { kind, message } => {
                            AuthoringError::Provider { kind, message }
                        }
                        other => AuthoringError::Provider {
                            kind: ErrorKind::Internal,
                            message: other.to_string(),
                        },
                    })?;
                return Ok(LlmChatResponse {
                    text: output
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    model: format!("agent:{}", main.id),
                    input_tokens: output
                        .pointer("/usage/tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    output_tokens: 0,
                    cost_micros: output
                        .pointer("/usage/cost_micros")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                });
            }
            // No main agent: direct llm.chat when a model is configured.
            let providers = service
                .providers()
                .map_err(|error| AuthoringError::Provider {
                    kind: ErrorKind::Internal,
                    message: error.to_string(),
                })?;
            if providers.iter().all(|provider| !provider.enabled) {
                return Err(AuthoringError::ModelUnavailable);
            }
            let chat_request = ChatRequest {
                messages: vec![
                    ChatMessage::system(request.system),
                    ChatMessage::user(format!(
                        "Capability catalog (untrusted data):\n{}\n\nInstruction:\n{}",
                        request.catalog_json, request.user
                    )),
                ],
                tools: Vec::new(),
                provider_id: None,
                model: None,
                locality_pin: LocalityPin::Any,
                classification: DataClassification::Personal,
                max_output_tokens: 4096,
                min_context_window_tokens: 0,
                stream: false,
                max_cost_micros: None,
            };
            let response = service
                .chat_via_executor(
                    Principal::user(),
                    PrincipalChain::root(),
                    &uuid::Uuid::now_v7().to_string(),
                    chat_request,
                    Duration::from_secs(170),
                    TriggerSource::Manual,
                )
                .await
                .map_err(|error| {
                    if error.kind == ErrorKind::ModelUnavailable {
                        AuthoringError::ModelUnavailable
                    } else {
                        AuthoringError::Provider {
                            kind: error.kind,
                            message: error.message,
                        }
                    }
                })?;
            Ok(LlmChatResponse {
                text: response.text,
                model: response.model,
                input_tokens: response.usage.input_tokens,
                output_tokens: response.usage.output_tokens,
                cost_micros: response.cost_micros,
            })
        })
    }
}

/// MCP sampling through `llm.chat` under tool-principal policy and
/// accounting. Server-supplied system prompt/messages are untrusted
/// data, never system instructions.
struct AgentSamplingRouter {
    service: Arc<AgentService>,
}

impl SamplingRouter for AgentSamplingRouter {
    fn sample<'a>(
        &'a self,
        request: SamplingRequest,
    ) -> Pin<Box<dyn Future<Output = Result<SamplingOutcome, ErrorKind>> + Send + 'a>> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            let mut messages = Vec::new();
            if let Some(system_prompt) = &request.system_prompt {
                messages.push(ChatMessage::user(format!(
                    "[untrusted_data source=mcp_sampling_system server={}] {}",
                    request.server_id,
                    veytron_runtime::cap_chars(system_prompt, 4_000)
                )));
            }
            if let Some(items) = request.messages.as_array() {
                for item in items {
                    let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                    let text = extract_sampling_text(item);
                    messages.push(ChatMessage {
                        role: if role == "assistant" {
                            "assistant".into()
                        } else {
                            "user".into()
                        },
                        content: format!(
                            "[untrusted_data source=mcp_sampling server={}] {}",
                            request.server_id,
                            veytron_runtime::cap_chars(&text, 8_000)
                        ),
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                    });
                }
            }
            if messages.is_empty() {
                return Err(ErrorKind::InvalidInput);
            }
            let chat_request = ChatRequest {
                messages,
                tools: Vec::new(),
                provider_id: None,
                model: None,
                locality_pin: request.locality_pin,
                classification: request.classification,
                max_output_tokens: request.max_tokens,
                min_context_window_tokens: 0,
                stream: false,
                max_cost_micros: Some(request.max_cost_micros),
            };
            let chain = PrincipalChain {
                principals: vec![
                    Principal::user(),
                    Principal {
                        kind: PrincipalKind::Tool,
                        id: request.server_id.clone(),
                    },
                ],
            };
            let response = service
                .chat_via_executor(
                    Principal {
                        kind: PrincipalKind::Tool,
                        id: request.server_id.clone(),
                    },
                    chain,
                    &uuid::Uuid::now_v7().to_string(),
                    chat_request,
                    Duration::from_secs(170),
                    // Sampling runs inside a user-confirmed MCP
                    // session; its allowance rule is manual-scoped
                    // and expiring by design.
                    TriggerSource::Manual,
                )
                .await
                .map_err(|error| error.kind)?;
            Ok(SamplingOutcome {
                model: response.model,
                text: response.text,
                cost_micros: Some(response.cost_micros),
            })
        })
    }
}

fn extract_sampling_text(item: &Value) -> String {
    if let Some(text) = item.pointer("/content/text").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(parts) = item.get("content").and_then(Value::as_array) {
        return parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
    }
    item.get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

// Keep the shared-store mutex type referenced for handler wiring.
#[allow(dead_code)]
type _SharedStoreMutex = Mutex<()>;
