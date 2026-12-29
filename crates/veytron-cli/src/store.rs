//! SQLite store: versioned migrations, execution journal and audit chain.
//!
//! Durability contract (docs/05-data/storage.md): WAL mode;
//! `synchronous=FULL` so audit/offset/journal-intent commits survive power
//! loss; every user-data table carries `owner_id`/`device_id` from day one.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;
use veytron_core::{CapabilityId, PrincipalKind, ProviderId, SideEffect, TriggerSource};
use veytron_runtime::{
    AuditEntry, Decision, GENESIS_HASH, MAX_NON_MANUAL_ALLOW_MS, PolicyEngine, PolicyRule,
    ProviderOffer, Registry, validate_rule_registration,
};

/// Default single-user owner id until sync exists.
pub const LOCAL_OWNER: &str = "local-owner";
/// Default single-device id until sync exists.
pub const LOCAL_DEVICE: &str = "local-device";

/// Store failures.
#[derive(Debug, Error)]
pub enum StoreError {
    /// Underlying SQLite failure.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// Outcome state is not a terminal state.
    #[error("invalid outcome state: {0}")]
    InvalidOutcome(String),
    /// Outcome rejected: unknown execution or already terminal
    /// (terminal states, including `unknown`, are immutable).
    #[error("outcome rejected for execution {0}: not found or already terminal")]
    OutcomeRejected(String),
    /// A durable-event offset fell behind the retained horizon; the
    /// subscriber must explicitly reset instead of silently losing events.
    #[error(
        "offset_expired: subscriber {subscriber} topic {topic} publisher {publisher_id} offset {offset_seq} is behind retained horizon {retained_from_seq}"
    )]
    OffsetExpired {
        /// Subscriber whose offset expired.
        subscriber: String,
        /// Topic of the expired offset.
        topic: String,
        /// Publisher of the expired offset.
        publisher_id: String,
        /// Stored offset sequence.
        offset_seq: i64,
        /// First sequence still retained.
        retained_from_seq: i64,
    },
    /// A migration failed; the database is left at the previous version.
    #[error("migration {version} failed: {source}")]
    Migration {
        /// Migration version that failed.
        version: i64,
        /// Underlying error.
        source: rusqlite::Error,
    },
    /// An internal registration grant conflicts with an existing
    /// user rule (`ask`/`deny`) that must never be silently
    /// overwritten or loosened.
    #[error("policy rule conflict: {0}")]
    PolicyRuleConflict(String),
    /// Signed audit checkpointing failed after an append; the append
    /// is reported failed (fail-closed) rather than left unanchored.
    #[error("audit checkpoint failed: {0}")]
    Checkpoint(String),
    /// A stored record cannot be decoded; readers fail closed
    /// instead of acting on a partial interpretation.
    #[error("corrupt record: {0}")]
    Corrupt(String),
}

/// Outcome of [`Store::ensure_internal_manual_allow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InternalGrant {
    /// A new manual-only expiring `allow` was written.
    Created,
    /// A still-valid existing rule was left exactly as it was; its
    /// lifetime is never renewed by registration or execution.
    KeptExisting,
}

/// Ordered schema migrations. Append-only: never edit a shipped migration.
const MIGRATIONS: &[(i64, &str)] = &[
    (
        13,
        "CREATE TABLE workflow_instances (
            instance_id TEXT PRIMARY KEY,
            workflow_id TEXT NOT NULL,
            version TEXT NOT NULL,
            instance_json TEXT NOT NULL,
            status TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE INDEX idx_instances_status ON workflow_instances(status);",
    ),
    (
        12,
        "CREATE TABLE remote_mcp_servers (
            server_id TEXT PRIMARY KEY,
            url TEXT NOT NULL,
            authorization_endpoint TEXT,
            token_endpoint TEXT,
            client_id TEXT,
            created_at_unix_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );",
    ),
    (
        11,
        "CREATE TABLE facts (
            id TEXT PRIMARY KEY,
            subject TEXT NOT NULL,
            predicate TEXT NOT NULL,
            object TEXT NOT NULL,
            source TEXT NOT NULL,
            asserted_by TEXT NOT NULL,
            asserted_by_agent_id TEXT,
            scope TEXT NOT NULL,
            asserted_at_unix_ms INTEGER NOT NULL,
            confidence REAL NOT NULL,
            status TEXT NOT NULL,
            evidence_ref TEXT,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE INDEX facts_scope_status ON facts(scope, status);",
    ),
    (
        10,
        "CREATE TABLE native_tools (
            tool_id TEXT PRIMARY KEY,
            version TEXT NOT NULL,
            install_dir TEXT NOT NULL,
            public_key_hex TEXT NOT NULL,
            manifest_json TEXT NOT NULL,
            created_at_unix_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );",
    ),
    (
        9,
        "CREATE TABLE mcp_servers (
            server_id TEXT PRIMARY KEY,
            argv_json TEXT NOT NULL,
            schemes_json TEXT NOT NULL,
            path_grants_json TEXT NOT NULL,
            secret_env_json TEXT NOT NULL,
            sampling_max_tokens INTEGER,
            sampling_local_only INTEGER NOT NULL DEFAULT 0,
            sampling_max_requests INTEGER,
            sampling_max_cost_micros INTEGER,
            created_at_unix_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );",
    ),
    (
        8,
        "CREATE TABLE audit_checkpoints (
            id INTEGER PRIMARY KEY,
            seq INTEGER NOT NULL,
            head_hash TEXT NOT NULL,
            entry_count INTEGER NOT NULL,
            created_at_unix_ms INTEGER NOT NULL,
            public_key_hex TEXT NOT NULL,
            signature_hex TEXT NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE INDEX idx_audit_checkpoints_seq ON audit_checkpoints(seq);",
    ),
    (
        7,
        "CREATE TABLE local_path_grants (
            path TEXT PRIMARY KEY,
            write INTEGER NOT NULL DEFAULT 0,
            created_at_unix_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );",
    ),
    (
        6,
        "ALTER TABLE policy_rules ADD COLUMN created_at_unix_ms INTEGER;
        ALTER TABLE policy_rules ADD COLUMN expires_at_unix_ms INTEGER;
        ALTER TABLE policy_rules ADD COLUMN trigger_scope TEXT;",
    ),
    (
        5,
        "ALTER TABLE agent_designation ADD COLUMN auth_method TEXT;
        ALTER TABLE agent_designation ADD COLUMN version INTEGER NOT NULL DEFAULT 0;
        CREATE TABLE model_providers (
            provider_id TEXT PRIMARY KEY,
            config_json TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            created_at_unix_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE TABLE model_usage (
            id INTEGER PRIMARY KEY,
            correlation_id TEXT NOT NULL,
            principal_chain_json TEXT NOT NULL,
            agent_id TEXT,
            capability_id TEXT NOT NULL,
            provider_id TEXT NOT NULL,
            model TEXT NOT NULL,
            locality TEXT NOT NULL,
            input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            cost_micros INTEGER NOT NULL,
            latency_ms INTEGER NOT NULL,
            status TEXT NOT NULL,
            routing_json TEXT NOT NULL,
            created_at_unix_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE INDEX idx_model_usage_correlation ON model_usage(correlation_id);
        CREATE TABLE agent_delegations (
            id TEXT PRIMARY KEY,
            correlation_id TEXT NOT NULL,
            delegator_agent_id TEXT,
            delegate_agent_id TEXT NOT NULL,
            principal_chain_json TEXT NOT NULL,
            depth INTEGER NOT NULL CHECK (depth <= 3),
            sub_budget_json TEXT NOT NULL,
            task_hash TEXT NOT NULL,
            status TEXT NOT NULL,
            error_kind TEXT,
            started_at_ms INTEGER NOT NULL,
            finished_at_ms INTEGER,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE TABLE budget_ledger (
            id INTEGER PRIMARY KEY,
            correlation_id TEXT NOT NULL,
            account_id TEXT NOT NULL,
            agent_id TEXT,
            resource TEXT NOT NULL,
            movement TEXT NOT NULL,
            amount INTEGER NOT NULL,
            idempotency_key TEXT UNIQUE,
            created_at_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );",
    ),
    (
        4,
        "ALTER TABLE execution_journal ADD COLUMN idempotency_key TEXT;
        CREATE INDEX idx_journal_idempotency ON execution_journal(idempotency_key);
        CREATE TABLE schedules (
            schedule_id TEXT PRIMARY KEY,
            definition_json TEXT NOT NULL,
            state TEXT NOT NULL,
            next_fire_at_ms INTEGER,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE TABLE schedule_occurrences (
            occurrence_id TEXT PRIMARY KEY,
            schedule_id TEXT NOT NULL,
            scheduled_at_ms INTEGER NOT NULL,
            status TEXT NOT NULL,
            missed INTEGER NOT NULL DEFAULT 0,
            dst_mark TEXT,
            jitter_ms INTEGER NOT NULL DEFAULT 0,
            detail TEXT,
            created_at_ms INTEGER NOT NULL,
            finished_at_ms INTEGER,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE INDEX idx_occurrences_schedule ON schedule_occurrences(schedule_id, scheduled_at_ms);
        CREATE TABLE workflows (
            workflow_id TEXT NOT NULL,
            version TEXT NOT NULL,
            registered_json TEXT NOT NULL,
            registered_at_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            PRIMARY KEY (workflow_id, version)
        );
        CREATE TABLE workflow_drafts (
            draft_id TEXT PRIMARY KEY,
            draft_json TEXT NOT NULL,
            state TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE TABLE workflow_runs (
            run_id TEXT PRIMARY KEY,
            correlation_id TEXT NOT NULL,
            workflow_id TEXT NOT NULL,
            version TEXT NOT NULL,
            run_json TEXT NOT NULL,
            state TEXT NOT NULL,
            trigger_source TEXT NOT NULL,
            occurrence_id TEXT UNIQUE,
            schedule_id TEXT,
            model_cost_micros INTEGER NOT NULL DEFAULT 0,
            started_at_ms INTEGER NOT NULL,
            finished_at_ms INTEGER,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE INDEX idx_runs_state ON workflow_runs(state);
        CREATE TABLE workflow_steps (
            run_id TEXT NOT NULL,
            step_id TEXT NOT NULL,
            state TEXT NOT NULL,
            idempotency_key TEXT NOT NULL,
            step_json TEXT NOT NULL,
            output_blob BLOB,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            PRIMARY KEY (run_id, step_id)
        );
        CREATE TABLE agent_queue (
            occurrence_id TEXT PRIMARY KEY,
            schedule_id TEXT NOT NULL,
            task TEXT NOT NULL,
            budget_json TEXT NOT NULL,
            fallback_agent_id TEXT,
            status TEXT NOT NULL,
            expires_at_ms INTEGER NOT NULL,
            created_at_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );",
    ),
    (
        3,
        "CREATE TABLE events (
            event_id TEXT PRIMARY KEY,
            topic TEXT NOT NULL,
            publisher_id TEXT NOT NULL,
            publisher_epoch TEXT NOT NULL,
            publisher_seq INTEGER NOT NULL,
            occurred_at_ms INTEGER NOT NULL,
            received_at_ms INTEGER NOT NULL,
            correlation_id TEXT,
            payload_json TEXT NOT NULL,
            payload_hash TEXT NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            UNIQUE (publisher_id, publisher_epoch, publisher_seq)
        );
        CREATE INDEX idx_events_topic_publisher
            ON events(topic, publisher_id, publisher_epoch, publisher_seq);
        CREATE INDEX idx_events_received ON events(received_at_ms);
        CREATE TABLE event_offsets (
            subscriber TEXT NOT NULL,
            topic TEXT NOT NULL,
            publisher_id TEXT NOT NULL,
            offset_seq INTEGER NOT NULL DEFAULT 0,
            failures INTEGER NOT NULL DEFAULT 0,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            PRIMARY KEY (subscriber, topic, publisher_id)
        );
        CREATE TABLE event_dead_letters (
            id INTEGER PRIMARY KEY,
            subscriber TEXT NOT NULL,
            topic TEXT NOT NULL,
            publisher_id TEXT NOT NULL,
            publisher_epoch TEXT,
            publisher_seq INTEGER NOT NULL,
            event_id TEXT,
            reason TEXT NOT NULL,
            failed_at_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE TABLE event_retention (
            topic TEXT NOT NULL,
            publisher_id TEXT NOT NULL,
            publisher_epoch TEXT NOT NULL,
            purged_through_seq INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            PRIMARY KEY (topic, publisher_id, publisher_epoch)
        );
        CREATE TABLE activity_sessions (
            id INTEGER PRIMARY KEY,
            app TEXT NOT NULL,
            title TEXT,
            started_at_ms INTEGER NOT NULL,
            ended_at_ms INTEGER NOT NULL,
            duration_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE INDEX idx_activity_ended ON activity_sessions(ended_at_ms);",
    ),
    (
        2,
        "CREATE TABLE registry_offers (
            provider_id TEXT NOT NULL,
            capability_id TEXT NOT NULL,
            descriptor_json TEXT NOT NULL,
            trust_tier TEXT NOT NULL,
            lifecycle TEXT NOT NULL,
            health TEXT NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            PRIMARY KEY (provider_id, capability_id)
        );
        CREATE TABLE registry_meta (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            registry_version INTEGER NOT NULL DEFAULT 0,
            policy_version INTEGER NOT NULL DEFAULT 0,
            grant_version INTEGER NOT NULL DEFAULT 0,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        INSERT INTO registry_meta(id, owner_id, device_id)
            VALUES (1, 'local-owner', 'local-device');
        CREATE TABLE policy_rules (
            capability_id TEXT NOT NULL,
            principal_kind TEXT NOT NULL,
            decision TEXT NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL,
            PRIMARY KEY (capability_id, principal_kind)
        );
        ALTER TABLE execution_journal ADD COLUMN provider_id TEXT;
        ALTER TABLE execution_journal ADD COLUMN registry_version INTEGER;
        ALTER TABLE execution_journal ADD COLUMN resolution_json TEXT;
        ALTER TABLE execution_journal ADD COLUMN policy_decision TEXT;
        ALTER TABLE execution_journal ADD COLUMN principal_chain_json TEXT;",
    ),
    (
        1,
        "CREATE TABLE execution_journal (
            execution_id TEXT PRIMARY KEY,
            correlation_id TEXT NOT NULL,
            capability_id TEXT NOT NULL,
            principal_kind TEXT NOT NULL,
            principal_id TEXT NOT NULL,
            trigger_source TEXT NOT NULL,
            input_hash TEXT NOT NULL,
            state TEXT NOT NULL,
            error_kind TEXT,
            output_hash TEXT,
            duration_ms INTEGER,
            created_at_unix_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE INDEX idx_journal_correlation ON execution_journal(correlation_id);
        CREATE INDEX idx_journal_state ON execution_journal(state);
        CREATE TABLE audit_log (
            seq INTEGER PRIMARY KEY,
            at_unix_ms INTEGER NOT NULL,
            kind TEXT NOT NULL,
            correlation_id TEXT NOT NULL,
            detail_json TEXT NOT NULL,
            prev_hash TEXT NOT NULL,
            hash TEXT NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE TABLE agents (
            agent_id TEXT PRIMARY KEY,
            display_name TEXT NOT NULL,
            manifest_json TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            created_at_unix_ms INTEGER NOT NULL,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );
        CREATE TABLE agent_designation (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            main_agent_id TEXT,
            fallback_agent_id TEXT,
            designated_at_unix_ms INTEGER,
            owner_id TEXT NOT NULL,
            device_id TEXT NOT NULL
        );",
    ),
];

/// One persistently registered MCP server (#83). Secret *values*
/// never live here: `secret_env` holds environment variable names
/// whose values are read from the OS keychain at spawn time under
/// `mcp:<server_id>:<NAME>` entries.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct McpServerRecord {
    /// Stable server install id.
    pub server_id: String,
    /// Exact argv, no shell.
    pub argv: Vec<String>,
    /// Approved resource URI schemes.
    pub schemes: Vec<String>,
    /// Read-only filesystem grants.
    pub path_grants: Vec<std::path::PathBuf>,
    /// Environment names delivered from the keychain at spawn.
    pub secret_env: Vec<String>,
    /// Sampling output-token cap; `None` denies sampling.
    pub sampling_max_tokens: Option<u32>,
    /// Sampling restricted to local models.
    pub sampling_local_only: bool,
    /// Sampling request cap per session.
    pub sampling_max_requests: Option<u32>,
    /// Sampling cost cap in micro-units.
    pub sampling_max_cost_micros: Option<u64>,
}

/// One registered remote MCP server (#109). Tokens are never in
/// this record: they live in the OS keychain under
/// `mcp-remote:<server_id>:access` / `:refresh`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteMcpRecord {
    /// Stable server id.
    pub server_id: String,
    /// Streamable-HTTP endpoint URL (https, loopback http allowed).
    pub url: String,
    /// OAuth authorization endpoint, when OAuth is used.
    pub authorization_endpoint: Option<String>,
    /// OAuth token endpoint, when OAuth is used.
    pub token_endpoint: Option<String>,
    /// OAuth client id (public client, PKCE).
    pub client_id: Option<String>,
}

/// One installed native tool package (#82). The public key pinned
/// at install re-verifies the installed tree on every load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeToolRecord {
    /// Stable tool id.
    pub tool_id: String,
    /// Installed version.
    pub version: String,
    /// Read-only install directory.
    pub install_dir: std::path::PathBuf,
    /// Pinned Ed25519 public key (hex).
    pub public_key_hex: String,
    /// Verified manifest JSON as installed.
    pub manifest_json: String,
}

/// The SQLite-backed store. One writer connection; callers serialize
/// access (writer-actor facade arrives with the executor phase).
pub struct Store {
    pub(crate) conn: Connection,
    /// Database path when file-backed; its parent is the data
    /// directory holding the audit checkpoint key/anchor. `None`
    /// for in-memory stores (no checkpointing).
    path: Option<std::path::PathBuf>,
}

impl Store {
    /// Opens (creating if needed) the store at `path` and runs migrations.
    ///
    /// # Errors
    /// [`StoreError`] when the database cannot be opened or migrated.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        Self::from_connection(conn, Some(path.to_path_buf()))
    }

    /// Database path when file-backed.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Opens an in-memory store (tests).
    ///
    /// # Errors
    /// [`StoreError`] when initialization fails.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, None)
    }

    fn from_connection(
        conn: Connection,
        path: Option<std::path::PathBuf>,
    ) -> Result<Self, StoreError> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let mut store = Self { conn, path };
        store.migrate()?;
        Ok(store)
    }

    /// Applies pending migrations in order, each in its own transaction.
    /// Re-running is a no-op.
    ///
    /// # Errors
    /// [`StoreError::Migration`] naming the failed version.
    pub fn migrate(&mut self) -> Result<(), StoreError> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at_unix_ms INTEGER NOT NULL
            );",
        )?;
        let mut ordered: Vec<&(i64, &str)> = MIGRATIONS.iter().collect();
        ordered.sort_by_key(|(version, _)| *version);
        for (version, sql) in ordered {
            let applied: Option<i64> = self
                .conn
                .query_row(
                    "SELECT version FROM schema_migrations WHERE version = ?1",
                    params![version],
                    |row| row.get(0),
                )
                .optional()?;
            if applied.is_some() {
                continue;
            }
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)
                .map_err(|source| StoreError::Migration {
                    version: *version,
                    source,
                })?;
            tx.execute(
                "INSERT INTO schema_migrations(version, applied_at_unix_ms) VALUES (?1, ?2)",
                params![version, now_unix_ms()],
            )?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Current schema version (highest applied migration, 0 when none).
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn schema_version(&self) -> Result<i64, StoreError> {
        let version: Option<i64> =
            self.conn
                .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                    row.get(0)
                })?;
        Ok(version.unwrap_or(0))
    }

    /// Records execution intent before dispatch (write-ahead).
    ///
    /// # Errors
    /// [`StoreError`] on insert failure (including duplicate execution id).
    pub fn record_intent(&self, record: &IntentRecord<'_>) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO execution_journal(
                execution_id, correlation_id, capability_id, principal_kind,
                principal_id, trigger_source, input_hash, state,
                created_at_unix_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'intent', ?8, ?9, ?10)",
            params![
                record.execution_id,
                record.correlation_id,
                record.capability_id,
                record.principal_kind,
                record.principal_id,
                record.trigger_source,
                record.input_hash,
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// Records the terminal outcome of an execution.
    ///
    /// # Errors
    /// [`StoreError`] on update failure.
    pub fn record_outcome(
        &self,
        execution_id: &str,
        state: &str,
        error_kind: Option<&str>,
        output_hash: Option<&str>,
        duration_ms: u64,
    ) -> Result<(), StoreError> {
        if !matches!(state, "succeeded" | "failed" | "unknown" | "cancelled") {
            return Err(StoreError::InvalidOutcome(state.to_owned()));
        }
        let changed = self.conn.execute(
            "UPDATE execution_journal
             SET state = ?2, error_kind = ?3, output_hash = ?4, duration_ms = ?5
             WHERE execution_id = ?1 AND state IN ('intent', 'running')",
            params![
                execution_id,
                state,
                error_kind,
                output_hash,
                i64::try_from(duration_ms).unwrap_or(i64::MAX),
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::OutcomeRejected(execution_id.to_owned()));
        }
        Ok(())
    }

    /// Marks every non-terminal execution `unknown`. Run at daemon startup:
    /// intent without outcome after a crash is never a fabricated success.
    /// Returns how many records were recovered.
    ///
    /// # Errors
    /// [`StoreError`] on update failure.
    pub fn recover_unknown(&self) -> Result<usize, StoreError> {
        let changed = self.conn.execute(
            "UPDATE execution_journal SET state = 'unknown'
             WHERE state IN ('intent', 'running')",
            [],
        )?;
        Ok(changed)
    }

    /// Appends an audit entry chained onto the current head.
    ///
    /// # Errors
    /// [`StoreError`] on insert failure.
    pub fn append_audit(
        &mut self,
        kind: &str,
        correlation_id: &str,
        detail_json: &str,
    ) -> Result<AuditEntry, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let entry = append_audit_tx(&tx, kind, correlation_id, detail_json)?;
        tx.commit()?;
        // Anchor the new head outside the database before reporting
        // success, so tail truncation of even this entry is detected
        // by `audit verify`. A checkpoint failure fails the append
        // (fail-closed); the entry itself is committed and a later
        // checkpoint covers it, but the caller must not proceed as
        // if the action were anchored.
        if let Some(data_dir) = self.data_dir() {
            crate::audit_checkpoint::checkpoint_now(self, &data_dir)
                .map_err(|e| StoreError::Checkpoint(e.to_string()))?;
        }
        Ok(entry)
    }

    /// Data directory (database parent) for file-backed stores.
    #[must_use]
    pub fn data_dir(&self) -> Option<std::path::PathBuf> {
        self.path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    }

    /// Checkpoints the current audit head (defined checkpoint points
    /// after transactional audit writes that bypass
    /// [`Store::append_audit`]). No-op for in-memory stores.
    ///
    /// # Errors
    /// [`StoreError::Checkpoint`] when signing/anchoring fails.
    pub fn checkpoint_audit(&self) -> Result<(), StoreError> {
        match self.data_dir() {
            Some(data_dir) => crate::audit_checkpoint::checkpoint_now(self, &data_dir)
                .map(|_| ())
                .map_err(|e| StoreError::Checkpoint(e.to_string())),
            None => Ok(()),
        }
    }

    /// Reads the full audit chain in sequence order.
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn audit_entries(&self) -> Result<Vec<AuditEntry>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, at_unix_ms, kind, correlation_id, detail_json, prev_hash, hash
             FROM audit_log ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(AuditEntry {
                seq: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                at_unix_ms: row.get(1)?,
                kind: row.get(2)?,
                correlation_id: row.get(3)?,
                detail_json: row.get(4)?,
                prev_hash: row.get(5)?,
                hash: row.get(6)?,
            })
        })?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// Latest audit entry of one kind, if any.
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn latest_audit_entry(&self, kind: &str) -> Result<Option<AuditEntry>, StoreError> {
        let entry = self
            .conn
            .query_row(
                "SELECT seq, at_unix_ms, kind, correlation_id, detail_json, prev_hash, hash
                 FROM audit_log WHERE kind = ?1 ORDER BY seq DESC LIMIT 1",
                params![kind],
                |row| {
                    Ok(AuditEntry {
                        seq: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
                        at_unix_ms: row.get(1)?,
                        kind: row.get(2)?,
                        correlation_id: row.get(3)?,
                        detail_json: row.get(4)?,
                        prev_hash: row.get(5)?,
                        hash: row.get(6)?,
                    })
                },
            )
            .optional()?;
        Ok(entry)
    }

    /// Records intent with resolution and policy inputs for replay.
    ///
    /// # Errors
    /// [`StoreError`] on insert failure.
    pub fn record_intent_full(&self, record: &IntentRecord<'_>) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO execution_journal(
                execution_id, correlation_id, capability_id, principal_kind,
                principal_id, trigger_source, input_hash, state,
                created_at_unix_ms, owner_id, device_id, provider_id,
                registry_version, resolution_json, policy_decision,
                principal_chain_json, idempotency_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'intent', ?8, ?9, ?10,
                     ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                record.execution_id,
                record.correlation_id,
                record.capability_id,
                record.principal_kind,
                record.principal_id,
                record.trigger_source,
                record.input_hash,
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
                record.provider_id,
                record.registry_version,
                record.resolution_json,
                record.policy_decision,
                record.principal_chain_json,
                record.idempotency_key,
            ],
        )?;
        Ok(())
    }

    /// Persists one registry offer and bumps the registry version in the
    /// same transaction (write-through: SQLite first, snapshot after).
    /// Returns the new registry version.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn upsert_offer(&mut self, offer: &ProviderOffer) -> Result<u64, StoreError> {
        let descriptor_json = serde_json::to_string(&offer.descriptor)
            .map_err(|e| StoreError::InvalidOutcome(e.to_string()))?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO registry_offers(provider_id, capability_id, descriptor_json,
                trust_tier, lifecycle, health, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(provider_id, capability_id) DO UPDATE SET
                descriptor_json = excluded.descriptor_json,
                trust_tier = excluded.trust_tier,
                lifecycle = excluded.lifecycle,
                health = excluded.health",
            params![
                offer.provider_id.as_str(),
                offer.descriptor.id.as_str(),
                descriptor_json,
                format!("{:?}", offer.trust_tier).to_lowercase(),
                offer.lifecycle.as_str(),
                format!("{:?}", offer.health).to_lowercase(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        tx.execute(
            "UPDATE registry_meta SET registry_version = registry_version + 1 WHERE id = 1",
            [],
        )?;
        let version: i64 = tx.query_row(
            "SELECT registry_version FROM registry_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(u64::try_from(version).unwrap_or(0))
    }

    /// Rebuilds the in-memory registry from SQLite (startup path).
    ///
    /// # Errors
    /// [`StoreError`] on read or descriptor parse failure.
    pub fn load_registry(&self) -> Result<Registry, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT provider_id, descriptor_json, trust_tier, lifecycle, health
             FROM registry_offers ORDER BY capability_id, provider_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut offers = Vec::new();
        for row in rows {
            let (provider_id, descriptor_json, trust, lifecycle, health) = row?;
            let descriptor = serde_json::from_str(&descriptor_json)
                .map_err(|e| StoreError::InvalidOutcome(e.to_string()))?;
            let offer = ProviderOffer {
                provider_id: ProviderId::new(provider_id)
                    .map_err(|e| StoreError::InvalidOutcome(e.to_string()))?,
                descriptor,
                trust_tier: parse_trust(&trust),
                lifecycle: parse_lifecycle(&lifecycle),
                health: parse_health(&health),
            };
            offers.push(offer);
        }
        Registry::restore(self.registry_version()?, offers)
            .map_err(|e| StoreError::InvalidOutcome(e.to_string()))
    }

    /// Persisted registry version.
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn registry_version(&self) -> Result<u64, StoreError> {
        let version: i64 = self.conn.query_row(
            "SELECT registry_version FROM registry_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(version).unwrap_or(0))
    }

    /// Persists a policy override and bumps the policy version atomically.
    /// Returns the new policy version.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn set_policy_rule(&mut self, rule: &PolicyRule) -> Result<u64, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version = upsert_policy_rule_tx(&tx, rule)?;
        tx.commit()?;
        Ok(version)
    }

    /// Persists a policy override and its audit record in one
    /// transaction: if the audit append fails, the rule change is
    /// rolled back too, so a grant can never exist without its audit
    /// record (and vice versa). `detail_json` receives the new
    /// policy version. Returns the new policy version.
    ///
    /// # Errors
    /// [`StoreError`] on write failure; nothing is persisted then.
    pub fn set_policy_rule_with_audit(
        &mut self,
        rule: &PolicyRule,
        audit_kind: &str,
        correlation_id: &str,
        detail_json: impl FnOnce(u64) -> String,
    ) -> Result<u64, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version = upsert_policy_rule_tx(&tx, rule)?;
        append_audit_tx(&tx, audit_kind, correlation_id, &detail_json(version))?;
        tx.commit()?;
        Ok(version)
    }

    /// Checks, without writing, that an internal registration grant
    /// for this pair would not have to overwrite a user `ask`/`deny`.
    /// Registration paths call this before persisting anything else
    /// so a conflict fails before partial state exists.
    ///
    /// # Errors
    /// [`StoreError::PolicyRuleConflict`] when an `ask`/`deny` rule
    /// exists; [`StoreError`] on read failure.
    pub fn check_internal_grant_compatible(
        &self,
        capability_id: &CapabilityId,
        principal: PrincipalKind,
    ) -> Result<(), StoreError> {
        match self.policy_rule(capability_id, principal)? {
            Some(rule) if rule.decision != Decision::Allow => Err(conflict_error(&rule)),
            _ => Ok(()),
        }
    }

    /// Ensures the internal registration grant for an external
    /// capability (`agent.run`/`llm.chat`): a manual-trigger-only
    /// `allow` expiring after at most 90 days, validated by
    /// [`validate_rule_registration`] without double confirmation
    /// because the scope never reaches non-manual triggers; opening
    /// those stays an explicit `policy set` act.
    ///
    /// A still-valid existing rule is left exactly as it is — its
    /// lifetime is never renewed by re-registration or execution.
    /// An existing `ask`/`deny` is never overwritten or loosened:
    /// that is a [`StoreError::PolicyRuleConflict`] the caller must
    /// surface. Only an absent, expired, or future-dated `allow`
    /// is (re)written.
    ///
    /// # Errors
    /// [`StoreError::PolicyRuleConflict`] on a user `ask`/`deny`;
    /// [`StoreError`] on validation or write failure.
    pub fn ensure_internal_manual_allow(
        &mut self,
        capability_id: &CapabilityId,
        principal: PrincipalKind,
        now_unix_ms: i64,
    ) -> Result<InternalGrant, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = ensure_internal_manual_allow_tx(&tx, capability_id, principal, now_unix_ms)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Ensures a schedule-trigger internal allow for an external
    /// capability, widening a live manual-only allow to also cover
    /// `Schedule`. Called only from schedule creation, which is
    /// confirm + OS re-authentication gated: the user explicitly
    /// authorizes unattended execution. A user `ask`/`deny` is
    /// never overwritten.
    ///
    /// # Errors
    /// [`StoreError::PolicyRuleConflict`] on a user `ask`/`deny`;
    /// [`StoreError`] on write failure.
    pub fn ensure_internal_schedule_allow(
        &mut self,
        capability_id: &CapabilityId,
        principal: PrincipalKind,
        now_unix_ms: i64,
    ) -> Result<InternalGrant, StoreError> {
        let existing = self.policy_rule(capability_id, principal)?;
        if let Some(rule) = &existing {
            if rule.decision != Decision::Allow {
                return Err(conflict_error(rule));
            }
            if !rule.is_expired(now_unix_ms) {
                let covers = rule
                    .triggers
                    .as_ref()
                    .is_none_or(|triggers| triggers.contains(&TriggerSource::Schedule));
                if covers {
                    return Ok(InternalGrant::KeptExisting);
                }
                let mut widened = rule.clone();
                let mut triggers = widened.triggers.take().unwrap_or_default();
                triggers.push(TriggerSource::Schedule);
                widened.triggers = Some(triggers);
                let tx = self
                    .conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                upsert_policy_rule_tx(&tx, &widened)?;
                tx.commit()?;
                return Ok(InternalGrant::Created);
            }
        }
        let mut rule = PolicyRule::expiring_allow(
            capability_id.clone(),
            principal,
            now_unix_ms,
            MAX_NON_MANUAL_ALLOW_MS,
        );
        rule.triggers = Some(vec![TriggerSource::Manual, TriggerSource::Schedule]);
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        upsert_policy_rule_tx(&tx, &rule)?;
        tx.commit()?;
        Ok(InternalGrant::Created)
    }

    /// [`Store::ensure_internal_manual_allow`] plus its audit record
    /// in the same transaction: an audit failure rolls the grant
    /// back, so no unaudited grant is left behind.
    ///
    /// # Errors
    /// As [`Store::ensure_internal_manual_allow`], plus audit write
    /// failure (nothing persisted then).
    pub fn ensure_internal_manual_allow_with_audit(
        &mut self,
        capability_id: &CapabilityId,
        principal: PrincipalKind,
        now_unix_ms: i64,
        audit_kind: &str,
        correlation_id: &str,
        detail_json: &str,
    ) -> Result<InternalGrant, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = ensure_internal_manual_allow_tx(&tx, capability_id, principal, now_unix_ms)?;
        append_audit_tx(&tx, audit_kind, correlation_id, detail_json)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// One persisted policy rule, if present.
    ///
    /// # Errors
    /// [`StoreError`] on read failure or an unparseable stored rule
    /// (unknown trigger names fail closed instead of widening).
    pub fn policy_rule(
        &self,
        capability_id: &CapabilityId,
        principal: PrincipalKind,
    ) -> Result<Option<PolicyRule>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT decision, created_at_unix_ms, expires_at_unix_ms, trigger_scope
                 FROM policy_rules WHERE capability_id = ?1 AND principal_kind = ?2",
                params![capability_id.as_str(), principal_kind_name(principal)],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(decision, created, expires, trigger_scope)| {
            Ok(PolicyRule {
                capability_id: capability_id.clone(),
                principal,
                decision: parse_decision(&decision),
                created_at_unix_ms: created,
                expires_at_unix_ms: expires,
                triggers: parse_trigger_scope(trigger_scope)?,
            })
        })
        .transpose()
    }

    /// Restores `previous` (or removes the rule when `previous` is
    /// `None`) only if the currently stored rule is still exactly
    /// `expected` — decision, creation, expiry and trigger scope —
    /// the value this caller wrote. If the user changed the rule
    /// meanwhile (e.g. set a fresh `deny`), their rule is left
    /// untouched and `false` is returned. The restore and its
    /// audit record commit together.
    ///
    /// # Errors
    /// [`StoreError`] on write failure; nothing changes then.
    pub fn restore_policy_rule_if_unchanged(
        &mut self,
        expected: &PolicyRule,
        previous: Option<&PolicyRule>,
        audit_kind: &str,
        correlation_id: &str,
        detail_json: &str,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = tx
            .query_row(
                "SELECT decision, created_at_unix_ms, expires_at_unix_ms, trigger_scope
                 FROM policy_rules WHERE capability_id = ?1 AND principal_kind = ?2",
                params![
                    expected.capability_id.as_str(),
                    principal_kind_name(expected.principal)
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?
            .map(|(decision, created, expires, trigger_scope)| {
                Ok::<PolicyRule, StoreError>(PolicyRule {
                    capability_id: expected.capability_id.clone(),
                    principal: expected.principal,
                    decision: parse_decision(&decision),
                    created_at_unix_ms: created,
                    expires_at_unix_ms: expires,
                    triggers: parse_trigger_scope(trigger_scope)?,
                })
            })
            .transpose()?;
        if current.as_ref() != Some(expected) {
            return Ok(false);
        }
        match previous {
            Some(rule) => {
                upsert_policy_rule_tx(&tx, rule)?;
            }
            None => {
                delete_policy_rule_tx(&tx, &expected.capability_id, expected.principal)?;
            }
        }
        append_audit_tx(&tx, audit_kind, correlation_id, detail_json)?;
        tx.commit()?;
        Ok(true)
    }

    /// Loads the policy engine (default matrix plus persisted overrides).
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn load_policy(&self) -> Result<PolicyEngine, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT capability_id, principal_kind, decision, created_at_unix_ms,
                    expires_at_unix_ms, trigger_scope FROM policy_rules
             ORDER BY capability_id, principal_kind",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut rules = Vec::new();
        for row in rows {
            let (capability_id, principal, decision, created, expires, trigger_scope) = row?;
            rules.push(PolicyRule {
                capability_id: CapabilityId::parse(&capability_id)
                    .map_err(|e| StoreError::InvalidOutcome(e.to_string()))?,
                principal: parse_principal_kind(&principal),
                decision: parse_decision(&decision),
                created_at_unix_ms: created,
                expires_at_unix_ms: expires,
                triggers: parse_trigger_scope(trigger_scope)?,
            });
        }
        let (policy_version, grant_version): (i64, i64) = self.conn.query_row(
            "SELECT policy_version, grant_version FROM registry_meta WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(PolicyEngine::restore(
            u64::try_from(policy_version).unwrap_or(0),
            u64::try_from(grant_version).unwrap_or(0),
            &rules,
        ))
    }

    /// Persists one local-provider path grant and its audit record
    /// in a single transaction: if the audit insert fails, the
    /// grant rolls back with it — a grant never stands unaudited.
    /// `detail_json` receives the new grant version. Returns it.
    ///
    /// # Errors
    /// [`StoreError`] on write failure (grant not persisted).
    pub fn add_local_path_grant_with_audit(
        &mut self,
        grant: &crate::host::PathGrant,
        kind: &str,
        correlation_id: &str,
        detail_json: impl FnOnce(u64) -> String,
    ) -> Result<u64, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version = Self::add_local_path_grant_tx(&tx, grant)?;
        append_audit_tx(&tx, kind, correlation_id, &detail_json(version))?;
        tx.commit()?;
        Ok(version)
    }

    /// Removes one local-provider path grant and its audit record
    /// in a single transaction. Returns whether a grant was
    /// removed; an audit failure rolls the removal back and is
    /// surfaced, never swallowed.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn remove_local_path_grant_with_audit(
        &mut self,
        path: &Path,
        kind: &str,
        correlation_id: &str,
        detail_json: &str,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let removed = Self::remove_local_path_grant_tx(&tx, path)?;
        if removed {
            append_audit_tx(&tx, kind, correlation_id, detail_json)?;
        }
        tx.commit()?;
        Ok(removed)
    }

    fn add_local_path_grant_tx(
        tx: &rusqlite::Transaction<'_>,
        grant: &crate::host::PathGrant,
    ) -> Result<u64, StoreError> {
        tx.execute(
            "INSERT INTO local_path_grants(path, write, created_at_unix_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(path) DO UPDATE SET write = excluded.write",
            params![
                normalize_grant_path(&grant.path).to_string_lossy(),
                i64::from(grant.write),
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        tx.execute(
            "UPDATE registry_meta SET grant_version = grant_version + 1 WHERE id = 1",
            [],
        )?;
        let version: i64 = tx.query_row(
            "SELECT grant_version FROM registry_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(version).unwrap_or(0))
    }

    fn remove_local_path_grant_tx(
        tx: &rusqlite::Transaction<'_>,
        path: &Path,
    ) -> Result<bool, StoreError> {
        let removed = tx.execute(
            "DELETE FROM local_path_grants WHERE path = ?1",
            params![normalize_grant_path(path).to_string_lossy()],
        )?;
        if removed > 0 {
            tx.execute(
                "UPDATE registry_meta SET grant_version = grant_version + 1 WHERE id = 1",
                [],
            )?;
        }
        Ok(removed > 0)
    }

    /// Persists one local-provider path grant and bumps the grant
    /// version atomically (policy doc §4: a grant change applies from
    /// the next execution and the previous version stays in audit).
    /// Re-granting the same path updates its write flag. Returns the
    /// new grant version. Callers gate widening behind interactive
    /// confirmation and OS re-authentication; the store only records.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn add_local_path_grant(
        &mut self,
        grant: &crate::host::PathGrant,
    ) -> Result<u64, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version = Self::add_local_path_grant_tx(&tx, grant)?;
        tx.commit()?;
        Ok(version)
    }

    /// Registers (or replaces) one MCP server with its audit record
    /// in a single transaction: a persistent grant never stands
    /// unaudited. Callers gate registration behind interactive
    /// confirmation and OS re-authentication.
    ///
    /// # Errors
    /// [`StoreError`] on write failure (registration not persisted).
    pub fn register_mcp_server_with_audit(
        &mut self,
        record: &McpServerRecord,
        detail_json: &str,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO mcp_servers(server_id, argv_json, schemes_json, path_grants_json,
                secret_env_json, sampling_max_tokens, sampling_local_only,
                sampling_max_requests, sampling_max_cost_micros, created_at_unix_ms,
                owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(server_id) DO UPDATE SET
                argv_json = excluded.argv_json,
                schemes_json = excluded.schemes_json,
                path_grants_json = excluded.path_grants_json,
                secret_env_json = excluded.secret_env_json,
                sampling_max_tokens = excluded.sampling_max_tokens,
                sampling_local_only = excluded.sampling_local_only,
                sampling_max_requests = excluded.sampling_max_requests,
                sampling_max_cost_micros = excluded.sampling_max_cost_micros",
            params![
                record.server_id,
                serde_json::to_string(&record.argv).unwrap_or_default(),
                serde_json::to_string(&record.schemes).unwrap_or_default(),
                serde_json::to_string(&record.path_grants).unwrap_or_default(),
                serde_json::to_string(&record.secret_env).unwrap_or_default(),
                record.sampling_max_tokens.map(i64::from),
                i64::from(record.sampling_local_only),
                record.sampling_max_requests.map(i64::from),
                record
                    .sampling_max_cost_micros
                    .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        append_audit_tx(&tx, "mcp_server_registered", &record.server_id, detail_json)?;
        tx.commit()?;
        Ok(())
    }

    /// One registered MCP server by id.
    ///
    /// # Errors
    /// [`StoreError`] on read failure or a corrupt record (fail
    /// closed: a corrupt registration never spawns anything).
    pub fn mcp_server(&self, server_id: &str) -> Result<Option<McpServerRecord>, StoreError> {
        let row = self.conn.query_row(
            "SELECT argv_json, schemes_json, path_grants_json, secret_env_json,
                    sampling_max_tokens, sampling_local_only, sampling_max_requests,
                    sampling_max_cost_micros
             FROM mcp_servers WHERE server_id = ?1",
            params![server_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                ))
            },
        );
        match row {
            Ok((argv, schemes, grants, secret_env, tokens, local, requests, cost)) => {
                fn parse<T: serde::de::DeserializeOwned>(
                    server_id: &str,
                    text: &str,
                ) -> Result<T, StoreError> {
                    serde_json::from_str(text).map_err(|error| {
                        StoreError::Corrupt(format!("mcp server {server_id}: {error}"))
                    })
                }
                Ok(Some(McpServerRecord {
                    server_id: server_id.to_owned(),
                    argv: parse(server_id, &argv)?,
                    schemes: parse(server_id, &schemes)?,
                    path_grants: parse(server_id, &grants)?,
                    secret_env: parse(server_id, &secret_env)?,
                    sampling_max_tokens: tokens.and_then(|v| u32::try_from(v).ok()),
                    sampling_local_only: local != 0,
                    sampling_max_requests: requests.and_then(|v| u32::try_from(v).ok()),
                    sampling_max_cost_micros: cost.and_then(|v| u64::try_from(v).ok()),
                }))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Every registered MCP server, ordered by id.
    ///
    /// # Errors
    /// [`StoreError`] on read failure or a corrupt record.
    pub fn mcp_servers(&self) -> Result<Vec<McpServerRecord>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT server_id FROM mcp_servers ORDER BY server_id")?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut records = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(record) = self.mcp_server(&id)? {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Registers one remote MCP server with its audit record in a
    /// single transaction (#109).
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn register_remote_mcp_with_audit(
        &mut self,
        record: &RemoteMcpRecord,
        detail_json: &str,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO remote_mcp_servers(server_id, url, authorization_endpoint,
                token_endpoint, client_id, created_at_unix_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(server_id) DO UPDATE SET
                url = excluded.url,
                authorization_endpoint = excluded.authorization_endpoint,
                token_endpoint = excluded.token_endpoint,
                client_id = excluded.client_id",
            params![
                record.server_id,
                record.url,
                record.authorization_endpoint,
                record.token_endpoint,
                record.client_id,
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        append_audit_tx(&tx, "remote_mcp_registered", &record.server_id, detail_json)?;
        tx.commit()?;
        Ok(())
    }

    /// Every registered remote MCP server, ordered by id.
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn remote_mcp_servers(&self) -> Result<Vec<RemoteMcpRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT server_id, url, authorization_endpoint, token_endpoint, client_id
             FROM remote_mcp_servers ORDER BY server_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(RemoteMcpRecord {
                server_id: row.get(0)?,
                url: row.get(1)?,
                authorization_endpoint: row.get(2)?,
                token_endpoint: row.get(3)?,
                client_id: row.get(4)?,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    /// Removes one MCP registration with its audit record. Returns
    /// whether a registration was removed. Tightening needs no
    /// re-authentication.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn remove_mcp_server_with_audit(&mut self, server_id: &str) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM mcp_servers WHERE server_id = ?1",
            params![server_id],
        )?;
        if removed > 0 {
            append_audit_tx(&tx, "mcp_server_removed", server_id, "{}")?;
        }
        tx.commit()?;
        Ok(removed > 0)
    }

    /// Registers one installed native tool with its audit record in
    /// a single transaction.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn register_native_tool_with_audit(
        &mut self,
        record: &NativeToolRecord,
        detail_json: &str,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO native_tools(tool_id, version, install_dir, public_key_hex,
                manifest_json, created_at_unix_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(tool_id) DO UPDATE SET
                version = excluded.version,
                install_dir = excluded.install_dir,
                public_key_hex = excluded.public_key_hex,
                manifest_json = excluded.manifest_json",
            params![
                record.tool_id,
                record.version,
                record.install_dir.to_string_lossy(),
                record.public_key_hex,
                record.manifest_json,
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        append_audit_tx(&tx, "native_tool_installed", &record.tool_id, detail_json)?;
        tx.commit()?;
        Ok(())
    }

    /// One installed native tool by id.
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn native_tool(&self, tool_id: &str) -> Result<Option<NativeToolRecord>, StoreError> {
        let row = self.conn.query_row(
            "SELECT version, install_dir, public_key_hex, manifest_json
             FROM native_tools WHERE tool_id = ?1",
            params![tool_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        );
        match row {
            Ok((version, install_dir, public_key_hex, manifest_json)) => {
                Ok(Some(NativeToolRecord {
                    tool_id: tool_id.to_owned(),
                    version,
                    install_dir: std::path::PathBuf::from(install_dir),
                    public_key_hex,
                    manifest_json,
                }))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Every installed native tool, ordered by id.
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn native_tools(&self) -> Result<Vec<NativeToolRecord>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT tool_id FROM native_tools ORDER BY tool_id")?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut records = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(record) = self.native_tool(&id)? {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Removes one native tool registration with audit. Returns
    /// whether one was removed; the caller deletes the install tree.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn remove_native_tool_with_audit(&mut self, tool_id: &str) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM native_tools WHERE tool_id = ?1",
            params![tool_id],
        )?;
        if removed > 0 {
            append_audit_tx(&tx, "native_tool_removed", tool_id, "{}")?;
        }
        tx.commit()?;
        Ok(removed > 0)
    }

    /// Removes one local-provider path grant, bumping the grant
    /// version when a row actually went away. Returns whether a
    /// grant was removed. Tightening needs no re-authentication, so
    /// the user can always lock a path back down.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn remove_local_path_grant(&mut self, path: &Path) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let removed = Self::remove_local_path_grant_tx(&tx, path)?;
        tx.commit()?;
        Ok(removed)
    }

    /// All persisted local-provider path grants, ordered by path.
    /// Empty means every `file.*` call is denied (fail-closed).
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn list_local_path_grants(&self) -> Result<Vec<crate::host::PathGrant>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, write FROM local_path_grants ORDER BY path")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut grants = Vec::new();
        for row in rows {
            let (path, write) = row?;
            grants.push(crate::host::PathGrant {
                path: std::path::PathBuf::from(path),
                write: write != 0,
            });
        }
        Ok(grants)
    }

    /// Deletes one persisted policy rule and bumps the policy version.
    /// Returns whether a rule existed.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn delete_policy_rule(
        &mut self,
        capability_id: &CapabilityId,
        principal: PrincipalKind,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM policy_rules WHERE capability_id = ?1 AND principal_kind = ?2",
            params![capability_id.as_str(), principal_kind_name(principal)],
        )?;
        if removed > 0 {
            tx.execute(
                "UPDATE registry_meta SET policy_version = policy_version + 1 WHERE id = 1",
                [],
            )?;
        }
        tx.commit()?;
        Ok(removed > 0)
    }

    /// Deletes a persisted policy rule only when it is an `allow`
    /// (the shape registration grants write). A user-made `ask` or
    /// `deny` is never deleted or loosened by revocation. Returns
    /// whether an allow rule was removed.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn delete_policy_rule_if_allow(
        &mut self,
        capability_id: &CapabilityId,
        principal: PrincipalKind,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let removed = delete_allow_policy_rule_tx(&tx, capability_id, principal)?;
        tx.commit()?;
        Ok(removed)
    }

    /// Deletes one persisted `allow` policy rule (a standing grant)
    /// and its audit record in one transaction. `ask`/`deny` rules
    /// are not grants: deleting one would widen authority, so they
    /// are refused here and must go through `policy set`. Returns
    /// the new policy version, or `None` when no such grant exists.
    ///
    /// # Errors
    /// [`StoreError::PolicyRuleConflict`] when a non-`allow` rule
    /// exists for the pair; [`StoreError`] on write failure (nothing
    /// persisted then).
    pub fn delete_policy_grant_with_audit(
        &mut self,
        capability_id: &CapabilityId,
        principal: PrincipalKind,
        audit_kind: &str,
        correlation_id: &str,
        detail_json: impl FnOnce(u64) -> String,
    ) -> Result<Option<u64>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let decision: Option<String> = tx
            .query_row(
                "SELECT decision FROM policy_rules
                 WHERE capability_id = ?1 AND principal_kind = ?2",
                params![capability_id.as_str(), principal_kind_name(principal)],
                |row| row.get(0),
            )
            .optional()?;
        match decision.as_deref() {
            None => return Ok(None),
            Some("allow") => {}
            Some(other) => {
                return Err(StoreError::PolicyRuleConflict(format!(
                    "rule for {} ({}) is {other}, not a grant;                      change it explicitly with policy set",
                    capability_id.as_str(),
                    principal_kind_name(principal),
                )));
            }
        }
        delete_policy_rule_tx(&tx, capability_id, principal)?;
        let version: i64 = tx.query_row(
            "SELECT policy_version FROM registry_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        let version = u64::try_from(version).unwrap_or(0);
        append_audit_tx(&tx, audit_kind, correlation_id, &detail_json(version))?;
        tx.commit()?;
        Ok(Some(version))
    }

    /// Recent execution-journal rows, newest first, optionally
    /// filtered by capability, state, and creation time. Input is
    /// only ever the stored hash; raw input never enters the journal.
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn list_journal(
        &self,
        limit: usize,
        capability_id: Option<&str>,
        state: Option<&str>,
        since_unix_ms: Option<i64>,
    ) -> Result<Vec<JournalRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT execution_id, correlation_id, capability_id, principal_kind,
                    principal_id, trigger_source, input_hash, state, error_kind,
                    output_hash, duration_ms, created_at_unix_ms, provider_id,
                    policy_decision
             FROM execution_journal
             WHERE (?1 IS NULL OR capability_id = ?1)
               AND (?2 IS NULL OR state = ?2)
               AND (?3 IS NULL OR created_at_unix_ms >= ?3)
             ORDER BY created_at_unix_ms DESC, execution_id DESC
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                capability_id,
                state,
                since_unix_ms,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |row| {
                Ok(JournalRow {
                    execution_id: row.get(0)?,
                    correlation_id: row.get(1)?,
                    capability_id: row.get(2)?,
                    principal_kind: row.get(3)?,
                    principal_id: row.get(4)?,
                    trigger_source: row.get(5)?,
                    input_hash: row.get(6)?,
                    state: row.get(7)?,
                    error_kind: row.get(8)?,
                    output_hash: row.get(9)?,
                    duration_ms: row.get(10)?,
                    created_at_unix_ms: row.get(11)?,
                    provider_id: row.get(12)?,
                    policy_decision: row.get(13)?,
                })
            },
        )?;
        let mut journal = Vec::new();
        for row in rows {
            journal.push(row?);
        }
        Ok(journal)
    }

    /// Counts journal records in a given state.
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn journal_count(&self, state: &str) -> Result<i64, StoreError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM execution_journal WHERE state = ?1",
            params![state],
            |row| row.get(0),
        )?;
        Ok(count)
    }
}

/// Lexical normalization for grant paths as store keys: trailing
/// separators and `.` components are dropped, so adding
/// `/data/reports/` and removing `/data/reports` name the same
/// grant. `..` is left untouched here — the grant gate refuses it
/// on add, and a removal spelling with `..` simply matches nothing
/// (reported as no such grant) rather than resolving through
/// symlinks.
#[must_use]
pub fn normalize_grant_path(path: &Path) -> std::path::PathBuf {
    let mut normalized = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(".");
    }
    normalized
}

/// One execution-journal row as listed by `veytron journal list`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct JournalRow {
    /// Execution id.
    pub execution_id: String,
    /// Chain correlation id.
    pub correlation_id: String,
    /// Capability invoked.
    pub capability_id: String,
    /// Principal kind wire name.
    pub principal_kind: String,
    /// Principal id.
    pub principal_id: String,
    /// Trigger wire name.
    pub trigger_source: String,
    /// Hash of canonical input (never raw input).
    pub input_hash: String,
    /// Lifecycle state wire name.
    pub state: String,
    /// Normalized error kind when failed.
    pub error_kind: Option<String>,
    /// Hash of the output payload when finished.
    pub output_hash: Option<String>,
    /// Wall-clock duration in milliseconds when finished.
    pub duration_ms: Option<i64>,
    /// Creation time, unix milliseconds.
    pub created_at_unix_ms: i64,
    /// Provider chosen by the resolver, when recorded.
    pub provider_id: Option<String>,
    /// Policy decision wire name, when recorded.
    pub policy_decision: Option<String>,
}

/// Fields of a write-ahead intent record.
#[derive(Debug, Clone)]
pub struct IntentRecord<'a> {
    /// Execution id.
    pub execution_id: &'a str,
    /// Chain correlation id.
    pub correlation_id: &'a str,
    /// Capability id string.
    pub capability_id: &'a str,
    /// Principal kind wire name.
    pub principal_kind: &'a str,
    /// Principal id.
    pub principal_id: &'a str,
    /// Trigger wire name.
    pub trigger_source: &'a str,
    /// Hash of canonical input.
    pub input_hash: &'a str,
    /// Provider chosen by the resolver.
    pub provider_id: Option<&'a str>,
    /// Registry version resolved against.
    pub registry_version: Option<i64>,
    /// Serialized resolution inputs for replay.
    pub resolution_json: Option<&'a str>,
    /// Policy decision wire name.
    pub policy_decision: Option<&'a str>,
    /// Serialized principal chain.
    pub principal_chain_json: Option<&'a str>,
    /// Idempotency key of the invocation, when present.
    pub idempotency_key: Option<&'a str>,
}

fn principal_kind_name(kind: PrincipalKind) -> &'static str {
    match kind {
        PrincipalKind::User => "user",
        PrincipalKind::Agent => "agent",
        PrincipalKind::WorkflowRun => "workflow-run",
        PrincipalKind::Tool => "tool",
    }
}

fn parse_principal_kind(raw: &str) -> PrincipalKind {
    match raw {
        "agent" => PrincipalKind::Agent,
        "workflow-run" => PrincipalKind::WorkflowRun,
        "tool" => PrincipalKind::Tool,
        _ => PrincipalKind::User,
    }
}

fn trigger_name(trigger: veytron_core::TriggerSource) -> &'static str {
    match trigger {
        veytron_core::TriggerSource::Manual => "manual",
        veytron_core::TriggerSource::Schedule => "schedule",
        veytron_core::TriggerSource::Event => "event",
    }
}

fn parse_trigger(raw: &str) -> Option<TriggerSource> {
    match raw {
        "manual" => Some(TriggerSource::Manual),
        "schedule" => Some(TriggerSource::Schedule),
        "event" => Some(TriggerSource::Event),
        _ => None,
    }
}

/// Parses a stored trigger scope. An unknown trigger name fails
/// closed with an error instead of silently becoming `manual`,
/// which would widen a stored rule to manual invocation.
fn parse_trigger_scope(scope: Option<String>) -> Result<Option<Vec<TriggerSource>>, StoreError> {
    scope
        .map(|scope| {
            scope
                .split(',')
                .filter(|name| !name.is_empty())
                .map(|name| {
                    parse_trigger(name).ok_or_else(|| {
                        StoreError::InvalidOutcome(format!(
                            "unknown trigger {name:?} in stored policy rule"
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()
}

fn conflict_error(rule: &PolicyRule) -> StoreError {
    StoreError::PolicyRuleConflict(format!(
        "existing {} rule for {} ({}) is not overwritten by registration; \
         change it explicitly with policy set",
        rule.decision.as_str(),
        rule.capability_id.as_str(),
        principal_kind_name(rule.principal),
    ))
}

/// Upserts one policy rule and bumps the policy version inside `tx`.
fn upsert_policy_rule_tx(
    tx: &rusqlite::Transaction<'_>,
    rule: &PolicyRule,
) -> Result<u64, StoreError> {
    tx.execute(
        "INSERT INTO policy_rules(capability_id, principal_kind, decision, owner_id, device_id,
            created_at_unix_ms, expires_at_unix_ms, trigger_scope)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(capability_id, principal_kind) DO UPDATE SET
            decision = excluded.decision,
            created_at_unix_ms = excluded.created_at_unix_ms,
            expires_at_unix_ms = excluded.expires_at_unix_ms,
            trigger_scope = excluded.trigger_scope",
        params![
            rule.capability_id.as_str(),
            principal_kind_name(rule.principal),
            rule.decision.as_str(),
            LOCAL_OWNER,
            LOCAL_DEVICE,
            rule.created_at_unix_ms,
            rule.expires_at_unix_ms,
            rule.triggers.as_ref().map(|triggers| {
                triggers
                    .iter()
                    .map(|trigger| trigger_name(*trigger))
                    .collect::<Vec<_>>()
                    .join(",")
            }),
        ],
    )?;
    tx.execute(
        "UPDATE registry_meta SET policy_version = policy_version + 1 WHERE id = 1",
        [],
    )?;
    let version: i64 = tx.query_row(
        "SELECT policy_version FROM registry_meta WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(version).unwrap_or(0))
}

/// Body of [`Store::ensure_internal_manual_allow`] inside `tx`, so
/// the check and the write are atomic against other writers.
pub(crate) fn ensure_internal_manual_allow_tx(
    tx: &rusqlite::Transaction<'_>,
    capability_id: &CapabilityId,
    principal: PrincipalKind,
    now_unix_ms: i64,
) -> Result<InternalGrant, StoreError> {
    let existing = tx
        .query_row(
            "SELECT decision, created_at_unix_ms, expires_at_unix_ms, trigger_scope
             FROM policy_rules WHERE capability_id = ?1 AND principal_kind = ?2",
            params![capability_id.as_str(), principal_kind_name(principal)],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?
        .map(|(decision, created, expires, trigger_scope)| {
            Ok::<PolicyRule, StoreError>(PolicyRule {
                capability_id: capability_id.clone(),
                principal,
                decision: parse_decision(&decision),
                created_at_unix_ms: created,
                expires_at_unix_ms: expires,
                triggers: parse_trigger_scope(trigger_scope)?,
            })
        })
        .transpose()?;
    if let Some(rule) = &existing {
        if rule.decision != Decision::Allow {
            return Err(conflict_error(rule));
        }
        let future_dated = rule
            .created_at_unix_ms
            .is_some_and(|created| created > now_unix_ms);
        if !future_dated && !rule.is_expired(now_unix_ms) {
            // Still valid (whatever its scope/expiry): registration
            // and execution never renew or reshape a live rule.
            return Ok(InternalGrant::KeptExisting);
        }
    }
    let mut rule = PolicyRule::expiring_allow(
        capability_id.clone(),
        principal,
        now_unix_ms,
        MAX_NON_MANUAL_ALLOW_MS,
    );
    rule.triggers = Some(vec![TriggerSource::Manual]);
    validate_rule_registration(&rule, SideEffect::External, false, now_unix_ms)
        .map_err(StoreError::PolicyRuleConflict)?;
    upsert_policy_rule_tx(tx, &rule)?;
    Ok(InternalGrant::Created)
}

/// Appends one audit entry inside an existing transaction, extending
/// the same hash chain as [`Store::append_audit`], so a state change
/// and its audit record commit or roll back together.
pub(crate) fn append_audit_tx(
    tx: &rusqlite::Transaction<'_>,
    kind: &str,
    correlation_id: &str,
    detail_json: &str,
) -> Result<AuditEntry, StoreError> {
    let head: Option<(i64, String)> = tx
        .query_row(
            "SELECT seq, hash FROM audit_log ORDER BY seq DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (seq, prev_hash) = match head {
        Some((seq, hash)) => (u64::try_from(seq).unwrap_or(0) + 1, hash),
        None => (1, GENESIS_HASH.to_owned()),
    };
    let entry = AuditEntry::new(
        seq,
        now_unix_ms(),
        kind.to_owned(),
        correlation_id.to_owned(),
        detail_json.to_owned(),
        prev_hash,
    );
    tx.execute(
        "INSERT INTO audit_log(seq, at_unix_ms, kind, correlation_id,
            detail_json, prev_hash, hash, owner_id, device_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            i64::try_from(entry.seq).unwrap_or(i64::MAX),
            entry.at_unix_ms,
            entry.kind,
            entry.correlation_id,
            entry.detail_json,
            entry.prev_hash,
            entry.hash,
            LOCAL_OWNER,
            LOCAL_DEVICE,
        ],
    )?;
    Ok(entry)
}

fn parse_decision(raw: &str) -> Decision {
    match raw {
        "allow" => Decision::Allow,
        "deny" => Decision::Deny,
        _ => Decision::Ask,
    }
}

fn parse_trust(raw: &str) -> veytron_core::TrustTier {
    match raw {
        "t0" => veytron_core::TrustTier::T0,
        "t1" => veytron_core::TrustTier::T1,
        "t2" => veytron_core::TrustTier::T2,
        _ => veytron_core::TrustTier::T3,
    }
}

fn parse_lifecycle(raw: &str) -> veytron_core::Lifecycle {
    match raw {
        "starting" => veytron_core::Lifecycle::Starting,
        "ready" => veytron_core::Lifecycle::Ready,
        "stopping" => veytron_core::Lifecycle::Stopping,
        "failed" => veytron_core::Lifecycle::Failed,
        "quarantined" => veytron_core::Lifecycle::Quarantined,
        _ => veytron_core::Lifecycle::Stopped,
    }
}

fn parse_health(raw: &str) -> veytron_core::Health {
    match raw {
        "degraded" => veytron_core::Health::Degraded,
        "unhealthy" => veytron_core::Health::Unhealthy,
        _ => veytron_core::Health::Healthy,
    }
}

/// Current unix time in milliseconds.
#[must_use]
pub fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Deletes one policy rule inside `tx`, bumping the policy version
/// when a row was removed. Returns whether a rule existed.
pub(crate) fn delete_policy_rule_tx(
    tx: &rusqlite::Transaction<'_>,
    capability_id: &CapabilityId,
    principal: PrincipalKind,
) -> Result<bool, StoreError> {
    let removed = tx.execute(
        "DELETE FROM policy_rules WHERE capability_id = ?1 AND principal_kind = ?2",
        params![capability_id.as_str(), principal_kind_name(principal)],
    )?;
    if removed > 0 {
        tx.execute(
            "UPDATE registry_meta SET policy_version = policy_version + 1 WHERE id = 1",
            [],
        )?;
    }
    Ok(removed > 0)
}

/// Deletes one policy rule inside `tx` only when it is an `allow`;
/// a user `ask`/`deny` survives revocation untouched.
pub(crate) fn delete_allow_policy_rule_tx(
    tx: &rusqlite::Transaction<'_>,
    capability_id: &CapabilityId,
    principal: PrincipalKind,
) -> Result<bool, StoreError> {
    let removed = tx.execute(
        "DELETE FROM policy_rules
         WHERE capability_id = ?1 AND principal_kind = ?2 AND decision = 'allow'",
        params![capability_id.as_str(), principal_kind_name(principal)],
    )?;
    if removed > 0 {
        tx.execute(
            "UPDATE registry_meta SET policy_version = policy_version + 1 WHERE id = 1",
            [],
        )?;
    }
    Ok(removed > 0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use veytron_core::TrustTier;
    use veytron_runtime::PolicyQuery;

    const NOW: i64 = 1_800_000_000_000;
    const DAY_MS: i64 = 24 * 60 * 60 * 1000;

    fn cap(id: &str) -> CapabilityId {
        CapabilityId::parse(id).unwrap()
    }

    #[test]
    fn migration_from_schema5_with_data_preserves_rows_and_adds_grants() {
        // Build a schema-5 database with real rows, as an installed
        // pre-grants build would have left it, then open it through
        // the normal path: migrations 6 (policy columns) and 7
        // (path grants) must apply, data must survive, and the
        // grants table starts empty (fail-closed).
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at_unix_ms INTEGER NOT NULL
            );",
        )
        .unwrap();
        let mut ordered: Vec<&(i64, &str)> = MIGRATIONS
            .iter()
            .filter(|(version, _)| *version <= 5)
            .collect();
        ordered.sort_by_key(|(version, _)| *version);
        for (version, sql) in ordered {
            conn.execute_batch(sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version, applied_at_unix_ms) VALUES (?1, 1)",
                params![version],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO policy_rules(capability_id, principal_kind, decision, owner_id, device_id)
             VALUES ('file.text.write', 'workflow-run', 'ask', ?1, ?2)",
            params![LOCAL_OWNER, LOCAL_DEVICE],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workflows(workflow_id, version, registered_json, registered_at_ms, owner_id, device_id)
             VALUES ('daily-report', '1.0.0', '{}', 1, ?1, ?2)",
            params![LOCAL_OWNER, LOCAL_DEVICE],
        )
        .unwrap();
        conn.execute(
            "UPDATE registry_meta SET grant_version = 7 WHERE id = 1",
            [],
        )
        .unwrap();

        let mut store = Store::from_connection(conn, None).unwrap();
        assert_eq!(store.schema_version().unwrap(), 12);
        // Pre-existing data survived the migration.
        let policy = store.load_policy().unwrap();
        assert_eq!(policy.rules().len(), 1);
        let workflow_rows: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM workflows", [], |row| row.get(0))
            .unwrap();
        assert_eq!(workflow_rows, 1);
        // No grant is minted by migration; adding one works and
        // continues the grant version sequence.
        assert_eq!(store.list_local_path_grants().unwrap().len(), 0);
        let version = store
            .add_local_path_grant(&crate::host::PathGrant {
                path: std::path::PathBuf::from("/data/reports"),
                write: true,
            })
            .unwrap();
        assert_eq!(version, 8);
        assert_eq!(store.list_local_path_grants().unwrap().len(), 1);
        // Reopening/migrating again is a no-op.
        store.migrate().unwrap();
        assert_eq!(store.schema_version().unwrap(), 12);
    }

    #[test]
    fn grant_add_and_audit_are_atomic() {
        let mut store = Store::open_in_memory().unwrap();
        // Force the audit insert to fail inside the transaction.
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_grant_audit
                 BEFORE INSERT ON audit_log
                 WHEN NEW.kind = 'local_path_grant_added'
                 BEGIN SELECT RAISE(ABORT, 'audit boom'); END;",
            )
            .unwrap();
        let grant = crate::host::PathGrant {
            path: std::path::PathBuf::from("/data/reports"),
            write: true,
        };
        let result = store.add_local_path_grant_with_audit(
            &grant,
            "local_path_grant_added",
            "cli",
            |version| format!("{{\"grant_version\":{version}}}"),
        );
        assert!(result.is_err(), "audit failure must surface");
        assert!(
            store.list_local_path_grants().unwrap().is_empty(),
            "audit failure must not leave the grant standing"
        );

        // Removal is atomic the same way: audit failure keeps the
        // grant and surfaces the error instead of swallowing it.
        store
            .conn
            .execute_batch("DROP TRIGGER fail_grant_audit;")
            .unwrap();
        store
            .add_local_path_grant_with_audit(&grant, "local_path_grant_added", "cli", |_| {
                "{}".to_owned()
            })
            .unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_remove_audit
                 BEFORE INSERT ON audit_log
                 WHEN NEW.kind = 'local_path_grant_removed'
                 BEGIN SELECT RAISE(ABORT, 'audit boom'); END;",
            )
            .unwrap();
        let result = store.remove_local_path_grant_with_audit(
            &grant.path,
            "local_path_grant_removed",
            "cli",
            "{}",
        );
        assert!(result.is_err());
        assert_eq!(
            store.list_local_path_grants().unwrap().len(),
            1,
            "failed audit rolls the removal back"
        );
    }

    #[test]
    fn grant_remove_normalizes_trailing_slash_and_reports_absence() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .add_local_path_grant(&crate::host::PathGrant {
                path: std::path::PathBuf::from("/data/reports/"),
                write: true,
            })
            .unwrap();
        // Stored normalized; removal without the slash matches.
        assert_eq!(
            store.list_local_path_grants().unwrap()[0].path,
            std::path::PathBuf::from("/data/reports")
        );
        assert!(
            store
                .remove_local_path_grant(Path::new("/data/reports"))
                .unwrap()
        );
        assert_eq!(store.list_local_path_grants().unwrap().len(), 0);
        // Absence is reported (false), never a silent success.
        assert!(
            !store
                .remove_local_path_grant(Path::new("/data/reports/"))
                .unwrap()
        );
        assert_eq!(
            normalize_grant_path(Path::new("/data/./reports//")),
            std::path::PathBuf::from("/data/reports")
        );
        assert_eq!(
            normalize_grant_path(Path::new("/")),
            std::path::PathBuf::from("/")
        );
    }

    #[test]
    fn migration_from_v5_database_with_legacy_policy_rule() {
        // Build a schema-version-5 database exactly as the old code
        // left it: migrations 1..=5 applied, a legacy policy rule
        // with no expiry/trigger columns yet.
        let dir = std::env::temp_dir().join(format!("veytron-v5-migration-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("veytron.db");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (
                    version INTEGER PRIMARY KEY,
                    applied_at_unix_ms INTEGER NOT NULL
                );",
            )
            .unwrap();
            let mut ordered: Vec<&(i64, &str)> =
                MIGRATIONS.iter().filter(|(v, _)| *v <= 5).collect();
            ordered.sort_by_key(|(version, _)| *version);
            for (version, sql) in ordered {
                conn.execute_batch(sql).unwrap();
                conn.execute(
                    "INSERT INTO schema_migrations(version, applied_at_unix_ms)
                     VALUES (?1, ?2)",
                    params![version, NOW],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO policy_rules(capability_id, principal_kind, decision,
                    owner_id, device_id)
                 VALUES ('llm.chat', 'agent', 'allow', ?1, ?2)",
                params![LOCAL_OWNER, LOCAL_DEVICE],
            )
            .unwrap();
        }
        // Opening migrates through v6 to v7; the legacy rule survives with
        // unknown creation/expiry/scope...
        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), 12);
        let policy = store.load_policy().unwrap();
        assert_eq!(policy.rules().len(), 1);
        let rule = &policy.rules()[0];
        assert_eq!(rule.decision, Decision::Allow);
        assert_eq!(rule.created_at_unix_ms, None);
        assert_eq!(rule.expires_at_unix_ms, None);
        assert_eq!(rule.triggers, None);
        // ...but it can no longer open an external capability to
        // non-manual triggers: no proven <=90-day expiry, fail closed.
        let capability_id = cap("llm.chat");
        let scheduled = policy.evaluate(&PolicyQuery {
            capability_id: &capability_id,
            side_effect: SideEffect::External,
            trust_tier: TrustTier::T0,
            principal: PrincipalKind::Agent,
            trigger: TriggerSource::Schedule,
            now_unix_ms: NOW,
        });
        assert_eq!(scheduled, Decision::Ask, "legacy allow fails closed");
        let manual = policy.evaluate(&PolicyQuery {
            capability_id: &capability_id,
            side_effect: SideEffect::External,
            trust_tier: TrustTier::T0,
            principal: PrincipalKind::Agent,
            trigger: TriggerSource::Manual,
            now_unix_ms: NOW,
        });
        assert_eq!(manual, Decision::Allow, "manual use keeps the legacy rule");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_trigger_in_stored_rule_fails_closed() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute(
                "INSERT INTO policy_rules(capability_id, principal_kind, decision,
                    owner_id, device_id, trigger_scope)
                 VALUES ('llm.chat', 'user', 'allow', ?1, ?2, 'bogus')",
                params![LOCAL_OWNER, LOCAL_DEVICE],
            )
            .unwrap();
        let error = store.load_policy().expect_err("unknown trigger must error");
        assert!(
            error.to_string().contains("unknown trigger"),
            "not silently manual: {error}"
        );
        assert!(
            store
                .policy_rule(&cap("llm.chat"), PrincipalKind::User)
                .is_err()
        );
    }

    #[test]
    fn internal_grant_never_overwrites_user_deny_or_ask() {
        for decision in [Decision::Deny, Decision::Ask] {
            let mut store = Store::open_in_memory().unwrap();
            store
                .set_policy_rule(&PolicyRule::new(
                    cap("llm.chat"),
                    PrincipalKind::Agent,
                    decision,
                ))
                .unwrap();
            let error = store
                .ensure_internal_manual_allow(&cap("llm.chat"), PrincipalKind::Agent, NOW)
                .expect_err("user tightening must block the internal grant");
            assert!(
                matches!(error, StoreError::PolicyRuleConflict(_)),
                "{error}"
            );
            let kept = store
                .policy_rule(&cap("llm.chat"), PrincipalKind::Agent)
                .unwrap()
                .unwrap();
            assert_eq!(kept.decision, decision, "rule untouched");
            assert!(
                store
                    .check_internal_grant_compatible(&cap("llm.chat"), PrincipalKind::Agent)
                    .is_err()
            );
        }
    }

    #[test]
    fn internal_grant_is_manual_only_expiring_and_never_renewed() {
        let mut store = Store::open_in_memory().unwrap();
        let outcome = store
            .ensure_internal_manual_allow(&cap("agent.run"), PrincipalKind::User, NOW)
            .unwrap();
        assert_eq!(outcome, InternalGrant::Created);
        let rule = store
            .policy_rule(&cap("agent.run"), PrincipalKind::User)
            .unwrap()
            .unwrap();
        assert_eq!(rule.decision, Decision::Allow);
        assert_eq!(rule.triggers, Some(vec![TriggerSource::Manual]));
        assert_eq!(rule.created_at_unix_ms, Some(NOW));
        assert_eq!(rule.expires_at_unix_ms, Some(NOW + MAX_NON_MANUAL_ALLOW_MS));
        validate_rule_registration(&rule, SideEffect::External, false, NOW).unwrap();
        let version = store.load_policy().unwrap().version();
        // Re-registration/execution a month later keeps the exact
        // same rule: no lifetime renewal, no version bump.
        let outcome = store
            .ensure_internal_manual_allow(&cap("agent.run"), PrincipalKind::User, NOW + 30 * DAY_MS)
            .unwrap();
        assert_eq!(outcome, InternalGrant::KeptExisting);
        let kept = store
            .policy_rule(&cap("agent.run"), PrincipalKind::User)
            .unwrap()
            .unwrap();
        assert_eq!(kept, rule, "live rule untouched");
        assert_eq!(store.load_policy().unwrap().version(), version);
        // After expiry a fresh explicit registration may re-grant.
        let outcome = store
            .ensure_internal_manual_allow(
                &cap("agent.run"),
                PrincipalKind::User,
                NOW + MAX_NON_MANUAL_ALLOW_MS + DAY_MS,
            )
            .unwrap();
        assert_eq!(outcome, InternalGrant::Created);
    }

    #[test]
    fn policy_rule_and_audit_commit_or_roll_back_together() {
        let mut store = Store::open_in_memory().unwrap();
        // Break the audit table so the audit append must fail.
        store.conn.execute_batch("DROP TABLE audit_log;").unwrap();
        let rule = PolicyRule::new(cap("llm.chat"), PrincipalKind::User, Decision::Allow);
        assert!(
            store
                .set_policy_rule_with_audit(&rule, "policy_rule_changed", "cli", |_| {
                    "{}".to_owned()
                })
                .is_err(),
            "audit failure surfaces"
        );
        assert_eq!(
            store
                .policy_rule(&cap("llm.chat"), PrincipalKind::User)
                .unwrap(),
            None,
            "no unaudited grant left behind"
        );
        // Same for the internal sampling-style grant.
        assert!(
            store
                .ensure_internal_manual_allow_with_audit(
                    &cap("llm.chat"),
                    PrincipalKind::Tool,
                    NOW,
                    "mcp_sampling_allowed",
                    "server",
                    "{}",
                )
                .is_err()
        );
        assert_eq!(
            store
                .policy_rule(&cap("llm.chat"), PrincipalKind::Tool)
                .unwrap(),
            None
        );
    }

    #[test]
    fn audited_policy_rule_writes_both_records() {
        let mut store = Store::open_in_memory().unwrap();
        let rule = PolicyRule::new(cap("llm.chat"), PrincipalKind::User, Decision::Deny);
        let version = store
            .set_policy_rule_with_audit(&rule, "policy_rule_changed", "cli", |version| {
                format!("{{\"policy_version\":{version}}}")
            })
            .unwrap();
        assert_eq!(version, 1);
        let entries = store.audit_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, "policy_rule_changed");
        assert!(entries[0].detail_json.contains("\"policy_version\":1"));
    }
}
