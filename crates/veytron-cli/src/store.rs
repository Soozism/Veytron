//! SQLite store: versioned migrations, execution journal and audit chain.
//!
//! Durability contract (docs/05-data/storage.md): WAL mode;
//! `synchronous=FULL` so audit/offset/journal-intent commits survive power
//! loss; every user-data table carries `owner_id`/`device_id` from day one.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;
use veytron_runtime::{AuditEntry, GENESIS_HASH};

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
    /// A migration failed; the database is left at the previous version.
    #[error("migration {version} failed: {source}")]
    Migration {
        /// Migration version that failed.
        version: i64,
        /// Underlying error.
        source: rusqlite::Error,
    },
}

/// Ordered schema migrations. Append-only: never edit a shipped migration.
const MIGRATIONS: &[(i64, &str)] = &[(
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
)];

/// The SQLite-backed store. One writer connection; callers serialize
/// access (writer-actor facade arrives with the executor phase).
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens (creating if needed) the store at `path` and runs migrations.
    ///
    /// # Errors
    /// [`StoreError`] when the database cannot be opened or migrated.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    /// Opens an in-memory store (tests).
    ///
    /// # Errors
    /// [`StoreError`] when initialization fails.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self, StoreError> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let mut store = Self { conn };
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
        for (version, sql) in MIGRATIONS {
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
        tx.commit()?;
        Ok(entry)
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
}

/// Current unix time in milliseconds.
#[must_use]
pub fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
