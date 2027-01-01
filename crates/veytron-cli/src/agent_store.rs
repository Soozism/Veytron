//! SQLite persistence for registered agents, main-agent designation,
//! model providers and model/delegation accounting (migration 5).
//!
//! Designation changes and their audit record commit in one
//! transaction (storage.md §3.1): there is no state in which the main
//! agent changed but the audit trail did not. API keys are never in
//! this store — only the non-secret provider configuration and the
//! keychain entry name it references.

use rusqlite::{OptionalExtension, params};
use serde_json::json;
use veytron_core::{CapabilityId, PrincipalKind};
use veytron_runtime::{AgentManifest, Budget, Designation, ModelProviderConfig, ModelUsageRecord};

use crate::store::{
    LOCAL_DEVICE, LOCAL_OWNER, Store, StoreError, append_audit_tx, delete_allow_policy_rule_tx,
    ensure_internal_manual_allow_tx, now_unix_ms,
};

fn json_error(error: &serde_json::Error) -> StoreError {
    StoreError::InvalidOutcome(error.to_string())
}

/// One delegation accounting row.
#[derive(Debug, Clone)]
pub struct DelegationRecord {
    /// Delegation id (budget account id).
    pub id: String,
    /// Correlation id of the whole request.
    pub correlation_id: String,
    /// Delegating agent, when the caller was an agent.
    pub delegator_agent_id: Option<String>,
    /// Delegated agent.
    pub delegate_agent_id: String,
    /// Principal chain display, root to delegator.
    pub principal_chain: Vec<String>,
    /// Delegation depth (<= 3, enforced by a CHECK constraint too).
    pub depth: usize,
    /// Sub-budget carved from the parent.
    pub sub_budget: Budget,
    /// SHA-256 hex of the task text (task itself is not stored).
    pub task_hash: String,
}

impl Store {
    /// Inserts or replaces one registered agent manifest.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn upsert_agent(&self, manifest: &AgentManifest) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO agents(agent_id, display_name, manifest_json, enabled,
                created_at_unix_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(agent_id) DO UPDATE SET
                display_name = excluded.display_name,
                manifest_json = excluded.manifest_json,
                enabled = excluded.enabled",
            params![
                manifest.id,
                manifest.display_name,
                serde_json::to_string(manifest).map_err(|e| json_error(&e))?,
                i64::from(manifest.enabled),
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// Loads all registered agents in id order.
    ///
    /// # Errors
    /// [`StoreError`] on query or manifest decode failure.
    pub fn list_agents(&self) -> Result<Vec<AgentManifest>, StoreError> {
        let mut statement = self
            .conn
            .prepare("SELECT manifest_json FROM agents ORDER BY agent_id")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut agents = Vec::new();
        for row in rows {
            agents.push(serde_json::from_str(&row?).map_err(|e| json_error(&e))?);
        }
        Ok(agents)
    }

    /// Loads one registered agent.
    ///
    /// # Errors
    /// [`StoreError`] on query or manifest decode failure.
    pub fn load_agent(&self, agent_id: &str) -> Result<Option<AgentManifest>, StoreError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT manifest_json FROM agents WHERE agent_id = ?1",
                params![agent_id],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|text| serde_json::from_str(&text).map_err(|e| json_error(&e)))
            .transpose()
    }

    /// Deletes one registered agent; returns whether a row existed.
    /// Designation references are guarded by the registry layer.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn delete_agent(&self, agent_id: &str) -> Result<bool, StoreError> {
        let changed = self
            .conn
            .execute("DELETE FROM agents WHERE agent_id = ?1", params![agent_id])?;
        Ok(changed > 0)
    }

    /// Loads the designation record (zero main agents by default).
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn load_designation(&self) -> Result<Designation, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT main_agent_id, fallback_agent_id, designated_at_unix_ms,
                        auth_method, version
                 FROM agent_designation WHERE id = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map_or_else(
            Designation::default,
            |(main, fallback, at, method, version)| Designation {
                main_agent_id: main,
                fallback_agent_id: fallback,
                version: u64::try_from(version).unwrap_or(0),
                designated_at_ms: at,
                auth_method: method,
            },
        ))
    }

    /// Persists a designation change and its audit record in one
    /// transaction, guarded by the expected previous version so a
    /// concurrent change conflicts instead of being overwritten.
    ///
    /// # Errors
    /// [`StoreError::InvalidOutcome`] on version conflict.
    pub fn save_designation(
        &mut self,
        designation: &Designation,
        previous: &Designation,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current_version: Option<i64> = tx
            .query_row(
                "SELECT version FROM agent_designation WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let expected = i64::try_from(previous.version).unwrap_or(i64::MAX);
        if current_version.unwrap_or(0) != expected {
            return Err(StoreError::InvalidOutcome(
                "designation version conflict: reload and retry".into(),
            ));
        }
        tx.execute(
            "INSERT INTO agent_designation(id, main_agent_id, fallback_agent_id,
                designated_at_unix_ms, auth_method, version, owner_id, device_id)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                main_agent_id = excluded.main_agent_id,
                fallback_agent_id = excluded.fallback_agent_id,
                designated_at_unix_ms = excluded.designated_at_unix_ms,
                auth_method = excluded.auth_method,
                version = excluded.version",
            params![
                designation.main_agent_id,
                designation.fallback_agent_id,
                designation.designated_at_ms,
                designation.auth_method,
                i64::try_from(designation.version).unwrap_or(i64::MAX),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        append_audit_tx(
            &tx,
            "main_agent_designation_changed",
            "agent-designation",
            &json!({
                "previous_main_agent_id": previous.main_agent_id,
                "main_agent_id": designation.main_agent_id,
                "previous_fallback_agent_id": previous.fallback_agent_id,
                "fallback_agent_id": designation.fallback_agent_id,
                "channel": "interactive_cli",
                "auth_method": designation.auth_method,
                "version": designation.version,
            })
            .to_string(),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Inserts or replaces one model provider configuration
    /// (non-secret; the key stays in the keychain).
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn upsert_model_provider(&self, config: &ModelProviderConfig) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO model_providers(provider_id, config_json, enabled,
                created_at_unix_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(provider_id) DO UPDATE SET
                config_json = excluded.config_json,
                enabled = excluded.enabled",
            params![
                config.id,
                serde_json::to_string(config).map_err(|e| json_error(&e))?,
                i64::from(config.enabled),
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// Loads all model provider configurations in id order.
    ///
    /// # Errors
    /// [`StoreError`] on query or decode failure.
    pub fn list_model_providers(&self) -> Result<Vec<ModelProviderConfig>, StoreError> {
        let mut statement = self
            .conn
            .prepare("SELECT config_json FROM model_providers ORDER BY provider_id")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut providers = Vec::new();
        for row in rows {
            providers.push(serde_json::from_str(&row?).map_err(|e| json_error(&e))?);
        }
        Ok(providers)
    }

    /// Deletes one model provider configuration.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn delete_model_provider(&self, provider_id: &str) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "DELETE FROM model_providers WHERE provider_id = ?1",
            params![provider_id],
        )?;
        Ok(changed > 0)
    }

    /// Deletes persisted agent/model registry offers whose provider is
    /// no longer registered, so a removed agent/model cannot be
    /// resolved from a stale offer.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn prune_agent_model_offers(&self, keep_provider_ids: &[String]) -> Result<(), StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT provider_id, capability_id FROM registry_offers
             WHERE provider_id LIKE 'agent-%' OR provider_id LIKE 'model-%'",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut stale = Vec::new();
        for row in rows {
            let (provider_id, capability_id) = row?;
            if !keep_provider_ids.contains(&provider_id) {
                stale.push((provider_id, capability_id));
            }
        }
        drop(statement);
        let pruned = !stale.is_empty();
        for (provider_id, capability_id) in stale {
            self.conn.execute(
                "DELETE FROM registry_offers WHERE provider_id = ?1 AND capability_id = ?2",
                params![provider_id, capability_id],
            )?;
        }
        if pruned {
            // A removal is a registry change: bump the version so
            // snapshots before/after are distinguishable.
            self.conn.execute(
                "UPDATE registry_meta SET registry_version = registry_version + 1 WHERE id = 1",
                [],
            )?;
        }
        Ok(())
    }

    /// Records one `llm.chat` accounting row (provider, model,
    /// tokens, cost, chain, routing inputs; never prompt content).
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn record_model_usage(&self, record: &ModelUsageRecord) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO model_usage(correlation_id, principal_chain_json, agent_id,
                capability_id, provider_id, model, locality, input_tokens,
                output_tokens, cost_micros, latency_ms, status, routing_json,
                created_at_unix_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                record.correlation_id,
                serde_json::to_string(&record.principal_chain).map_err(|e| json_error(&e))?,
                record.agent_id,
                record.capability_id,
                record.provider_id,
                record.model,
                record.locality,
                i64::try_from(record.input_tokens).unwrap_or(i64::MAX),
                i64::try_from(record.output_tokens).unwrap_or(i64::MAX),
                i64::try_from(record.cost_micros).unwrap_or(i64::MAX),
                i64::try_from(record.latency_ms).unwrap_or(i64::MAX),
                record.status,
                record.routing_json,
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// Recent model usage rows, newest first.
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn list_model_usage(&self, limit: usize) -> Result<Vec<ModelUsageRecord>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT correlation_id, principal_chain_json, agent_id, capability_id,
                    provider_id, model, locality, input_tokens, output_tokens,
                    cost_micros, latency_ms, status, routing_json
             FROM model_usage ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![i64::try_from(limit).unwrap_or(100)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, String>(11)?,
                row.get::<_, String>(12)?,
            ))
        })?;
        let mut records = Vec::new();
        for row in rows {
            let (
                correlation_id,
                chain_json,
                agent_id,
                capability_id,
                provider_id,
                model,
                locality,
                input_tokens,
                output_tokens,
                cost_micros,
                latency_ms,
                status,
                routing_json,
            ) = row?;
            records.push(ModelUsageRecord {
                correlation_id,
                principal_chain: serde_json::from_str(&chain_json).map_err(|e| json_error(&e))?,
                agent_id,
                capability_id,
                provider_id,
                model,
                locality,
                input_tokens: u64::try_from(input_tokens).unwrap_or(0),
                output_tokens: u64::try_from(output_tokens).unwrap_or(0),
                cost_micros: u64::try_from(cost_micros).unwrap_or(0),
                latency_ms: u64::try_from(latency_ms).unwrap_or(0),
                status,
                routing_json,
            });
        }
        Ok(records)
    }

    /// Records a delegation before it starts.
    ///
    /// # Errors
    /// [`StoreError`] on write failure (including depth > 3).
    pub fn record_delegation(&self, record: &DelegationRecord) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO agent_delegations(id, correlation_id,
                delegator_agent_id, delegate_agent_id, principal_chain_json, depth,
                sub_budget_json, task_hash, status, started_at_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'running', ?9, ?10, ?11)",
            params![
                record.id,
                record.correlation_id,
                record.delegator_agent_id,
                record.delegate_agent_id,
                serde_json::to_string(&record.principal_chain).map_err(|e| json_error(&e))?,
                i64::try_from(record.depth).unwrap_or(i64::MAX),
                serde_json::to_string(&record.sub_budget).map_err(|e| json_error(&e))?,
                record.task_hash,
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// Closes a delegation record with its outcome.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn finish_delegation(
        &self,
        id: &str,
        status: &str,
        error_kind: Option<&str>,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE agent_delegations SET status = ?2, error_kind = ?3,
                finished_at_ms = ?4 WHERE id = ?1",
            params![id, status, error_kind, now_unix_ms()],
        )?;
        Ok(())
    }

    /// Records one budget ledger movement (reserve/commit/release).
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    #[allow(clippy::too_many_arguments)]
    pub fn record_budget_movement(
        &self,
        correlation_id: &str,
        account_id: &str,
        agent_id: Option<&str>,
        resource: &str,
        movement: &str,
        amount: u64,
        idempotency_key: Option<&str>,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO budget_ledger(correlation_id, account_id, agent_id,
                resource, movement, amount, idempotency_key, created_at_ms,
                owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                correlation_id,
                account_id,
                agent_id,
                resource,
                movement,
                i64::try_from(amount).unwrap_or(i64::MAX),
                idempotency_key,
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }
    /// Registers an agent, its internal manual-trigger-only
    /// expiring `allow` grants and the audit record in one
    /// transaction: a failure anywhere (including a user
    /// `ask`/`deny` the grants must not overwrite) leaves no
    /// partial registration, so the caller can simply retry.
    ///
    /// # Errors
    /// [`StoreError`] on write failure; nothing is persisted then.
    pub fn register_agent_with_grants(
        &mut self,
        manifest: &AgentManifest,
        grants: &[(CapabilityId, PrincipalKind)],
        audit_kind: &str,
        audit_detail_json: &str,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO agents(agent_id, display_name, manifest_json, enabled,
                created_at_unix_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(agent_id) DO UPDATE SET
                display_name = excluded.display_name,
                manifest_json = excluded.manifest_json,
                enabled = excluded.enabled",
            params![
                manifest.id,
                manifest.display_name,
                serde_json::to_string(manifest).map_err(|e| json_error(&e))?,
                i64::from(manifest.enabled),
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        for (capability_id, principal) in grants {
            ensure_internal_manual_allow_tx(&tx, capability_id, *principal, now_unix_ms())?;
        }
        append_audit_tx(&tx, audit_kind, &manifest.id, audit_detail_json)?;
        tx.commit()?;
        Ok(())
    }

    /// Removes an agent, revokes the listed registration grants
    /// (only `allow` rules; a user `ask`/`deny` survives) and writes
    /// the audit record in one transaction.
    ///
    /// # Errors
    /// [`StoreError`] on write failure; nothing changes then and
    /// removal can be retried.
    pub fn remove_agent_with_revocation(
        &mut self,
        agent_id: &str,
        revoke: &[(CapabilityId, PrincipalKind)],
        audit_kind: &str,
        audit_detail_json: &str,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM agents WHERE agent_id = ?1", params![agent_id])?;
        for (capability_id, principal) in revoke {
            delete_allow_policy_rule_tx(&tx, capability_id, *principal)?;
        }
        append_audit_tx(&tx, audit_kind, agent_id, audit_detail_json)?;
        tx.commit()?;
        Ok(())
    }

    /// Registers a model provider, its internal manual-trigger-only
    /// expiring `allow` grants and the audit record in one
    /// transaction (the API key itself stays in the keychain,
    /// written by the caller before this). A user `ask`/`deny` the
    /// grants must not overwrite rolls everything back.
    ///
    /// # Errors
    /// [`StoreError`] on write failure; nothing is persisted then.
    pub fn register_model_with_grants(
        &mut self,
        config: &ModelProviderConfig,
        grants: &[(CapabilityId, PrincipalKind)],
        audit_kind: &str,
        audit_detail_json: &str,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO model_providers(provider_id, config_json, enabled,
                created_at_unix_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(provider_id) DO UPDATE SET
                config_json = excluded.config_json,
                enabled = excluded.enabled",
            params![
                config.id,
                serde_json::to_string(config).map_err(|e| json_error(&e))?,
                i64::from(config.enabled),
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        for (capability_id, principal) in grants {
            ensure_internal_manual_allow_tx(&tx, capability_id, *principal, now_unix_ms())?;
        }
        append_audit_tx(&tx, audit_kind, &config.id, audit_detail_json)?;
        tx.commit()?;
        Ok(())
    }

    /// Removes a model provider, revokes the listed registration
    /// grants (only `allow` rules) and writes the audit record in
    /// one transaction. The caller deletes the (idempotent)
    /// keychain entry first, so a failure here leaves the config in
    /// place and removal can simply be retried.
    ///
    /// # Errors
    /// [`StoreError`] on write failure; nothing changes then.
    pub fn remove_model_with_revocation(
        &mut self,
        provider_id: &str,
        revoke: &[(CapabilityId, PrincipalKind)],
        audit_kind: &str,
        audit_detail_json: &str,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM model_providers WHERE provider_id = ?1",
            params![provider_id],
        )?;
        for (capability_id, principal) in revoke {
            delete_allow_policy_rule_tx(&tx, capability_id, *principal)?;
        }
        append_audit_tx(&tx, audit_kind, provider_id, audit_detail_json)?;
        tx.commit()?;
        Ok(())
    }
}
