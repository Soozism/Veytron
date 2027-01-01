//! SQLite persistence for schedules, occurrences, workflow definitions,
//! drafts, runs and the main-agent queue (migration 4).
//!
//! The exactly-once core: claiming occurrences inserts the fire records
//! and advances `next_fire_at` in one `synchronous=FULL` transaction,
//! guarded by the expected previous `next_fire_at`. A crash either
//! leaves the occurrence recorded (and the run's unique `occurrence_id`
//! prevents a second run) or not recorded at all.

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use veytron_runtime::{
    DraftState, MAX_JOURNAL_OUTPUT_BYTES, RegisteredWorkflow, RunRecord, RunState, Schedule,
    ScheduleState, StepRecord, WorkflowDraft, WorkflowInstance, WorkflowJournal, WorkflowStore,
};

use crate::app::SharedStore;
use crate::store::{LOCAL_DEVICE, LOCAL_OWNER, Store, StoreError, now_unix_ms};

/// One schedule occurrence fire/skip record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OccurrenceRecord {
    /// `schedule_id@scheduled_at_ms`.
    pub occurrence_id: String,
    /// Owning schedule.
    pub schedule_id: String,
    /// Scheduled instant, unix milliseconds.
    pub scheduled_at_ms: i64,
    /// `fired` | `completed` | `failed` | `skipped` | `overlap_skipped` |
    /// `queued` | `agent_unavailable` | `queued_agent` (non-terminal:
    /// waiting in the main-agent queue, not executed) | `expired`.
    pub status: String,
    /// True when this was a catch-up for a missed occurrence.
    pub missed: bool,
    /// DST mark wire name, when adjusted.
    pub dst_mark: Option<String>,
    /// Jitter delay applied, milliseconds.
    pub jitter_ms: i64,
    /// Human-readable detail (skip reason, error kind, ...).
    pub detail: Option<String>,
    /// Record creation, unix milliseconds.
    pub created_at_ms: i64,
    /// Finish instant, unix milliseconds.
    pub finished_at_ms: Option<i64>,
}

/// One queued main-agent request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentQueueRecord {
    /// Occurrence that created the request (idempotency identity).
    pub occurrence_id: String,
    /// Owning schedule.
    pub schedule_id: String,
    /// Task text (data, not a system instruction).
    pub task: String,
    /// Budget JSON.
    pub budget_json: String,
    /// Explicit fallback agent, when the user named one.
    pub fallback_agent_id: Option<String>,
    /// queued | claimed | completed | failed | expired. Only
    /// `completed` means the request actually executed; `claimed` is
    /// the atomic exactly-once gate between `queued` and execution.
    pub status: String,
    /// Expiry instant, unix milliseconds.
    pub expires_at_ms: i64,
}

fn json_error(error: &serde_json::Error) -> StoreError {
    StoreError::InvalidOutcome(error.to_string())
}

impl Store {
    /// Inserts or replaces a schedule definition.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn upsert_schedule(&self, schedule: &Schedule) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO schedules(schedule_id, definition_json, state, next_fire_at_ms,
                owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(schedule_id) DO UPDATE SET
                definition_json = excluded.definition_json,
                state = excluded.state,
                next_fire_at_ms = excluded.next_fire_at_ms",
            params![
                schedule.id,
                serde_json::to_string(schedule).map_err(|e| json_error(&e))?,
                schedule.state.as_str(),
                schedule.next_fire_at_ms,
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// Loads one schedule.
    ///
    /// # Errors
    /// [`StoreError`] on read/parse failure.
    pub fn load_schedule(&self, schedule_id: &str) -> Result<Option<Schedule>, StoreError> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT definition_json FROM schedules WHERE schedule_id = ?1",
                params![schedule_id],
                |row| row.get(0),
            )
            .optional()?;
        json.map(|text| serde_json::from_str(&text).map_err(|e| json_error(&e)))
            .transpose()
    }

    /// Lists all schedules in id order.
    ///
    /// # Errors
    /// [`StoreError`] on read/parse failure.
    pub fn list_schedules(&self) -> Result<Vec<Schedule>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT definition_json FROM schedules ORDER BY schedule_id")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut schedules = Vec::new();
        for row in rows {
            schedules.push(serde_json::from_str(&row?).map_err(|e| json_error(&e))?);
        }
        Ok(schedules)
    }

    /// Deletes a schedule definition. Occurrence history remains.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn delete_schedule(&self, schedule_id: &str) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "DELETE FROM schedules WHERE schedule_id = ?1",
            params![schedule_id],
        )?;
        Ok(changed > 0)
    }

    /// Atomically claims occurrences: inserts every record and advances
    /// the schedule's `next_fire_at`/state in one transaction, only when
    /// the stored `next_fire_at` still equals `expected_next_fire_at_ms`
    /// (optimistic guard against a concurrent tick). Returns `None`
    /// when another tick already claimed this window — the caller must
    /// not fire anything. On success returns the occurrence ids that
    /// were newly inserted; only those may fire.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn claim_occurrences(
        &mut self,
        schedule_id: &str,
        expected_next_fire_at_ms: Option<i64>,
        records: &[OccurrenceRecord],
        new_next_fire_at_ms: Option<i64>,
        new_state: ScheduleState,
        updated_definition: &Schedule,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<Option<i64>> = tx
            .query_row(
                "SELECT next_fire_at_ms FROM schedules WHERE schedule_id = ?1",
                params![schedule_id],
                |row| row.get(0),
            )
            .optional()?;
        match current {
            None => return Ok(None),
            Some(stored) if stored != expected_next_fire_at_ms => return Ok(None),
            Some(_) => {}
        }
        let mut inserted = Vec::new();
        for record in records {
            // INSERT OR IGNORE: an already-recorded occurrence is never
            // re-fired; identity is the primary key.
            let changed = tx.execute(
                "INSERT OR IGNORE INTO schedule_occurrences(occurrence_id, schedule_id,
                    scheduled_at_ms, status, missed, dst_mark, jitter_ms, detail,
                    created_at_ms, finished_at_ms, owner_id, device_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    record.occurrence_id,
                    record.schedule_id,
                    record.scheduled_at_ms,
                    record.status,
                    i64::from(record.missed),
                    record.dst_mark,
                    record.jitter_ms,
                    record.detail,
                    record.created_at_ms,
                    record.finished_at_ms,
                    LOCAL_OWNER,
                    LOCAL_DEVICE,
                ],
            )?;
            if changed > 0 {
                inserted.push(record.occurrence_id.clone());
            }
        }
        tx.execute(
            "UPDATE schedules SET definition_json = ?2, state = ?3, next_fire_at_ms = ?4
             WHERE schedule_id = ?1",
            params![
                schedule_id,
                serde_json::to_string(updated_definition).map_err(|e| json_error(&e))?,
                new_state.as_str(),
                new_next_fire_at_ms,
            ],
        )?;
        tx.commit()?;
        Ok(Some(inserted))
    }

    /// Occurrences claimed (`fired`) but never finished — crash window
    /// reconciliation input.
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn unfinished_occurrences(&self) -> Result<Vec<OccurrenceRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT occurrence_id, schedule_id, scheduled_at_ms, status, missed, dst_mark,
                    jitter_ms, detail, created_at_ms, finished_at_ms
             FROM schedule_occurrences WHERE status = 'fired'
             ORDER BY scheduled_at_ms",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(OccurrenceRecord {
                occurrence_id: row.get(0)?,
                schedule_id: row.get(1)?,
                scheduled_at_ms: row.get(2)?,
                status: row.get(3)?,
                missed: row.get::<_, i64>(4)? != 0,
                dst_mark: row.get(5)?,
                jitter_ms: row.get(6)?,
                detail: row.get(7)?,
                created_at_ms: row.get(8)?,
                finished_at_ms: row.get(9)?,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    /// Updates one occurrence's status/detail/finish.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn update_occurrence(
        &self,
        occurrence_id: &str,
        status: &str,
        detail: Option<&str>,
        finished_at_ms: Option<i64>,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE schedule_occurrences SET status = ?2, detail = ?3, finished_at_ms = ?4
             WHERE occurrence_id = ?1",
            params![occurrence_id, status, detail, finished_at_ms],
        )?;
        Ok(())
    }

    /// Occurrences of one schedule, oldest first.
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn list_occurrences(&self, schedule_id: &str) -> Result<Vec<OccurrenceRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT occurrence_id, schedule_id, scheduled_at_ms, status, missed, dst_mark,
                    jitter_ms, detail, created_at_ms, finished_at_ms
             FROM schedule_occurrences WHERE schedule_id = ?1
             ORDER BY scheduled_at_ms, occurrence_id",
        )?;
        let rows = stmt.query_map(params![schedule_id], |row| {
            Ok(OccurrenceRecord {
                occurrence_id: row.get(0)?,
                schedule_id: row.get(1)?,
                scheduled_at_ms: row.get(2)?,
                status: row.get(3)?,
                missed: row.get::<_, i64>(4)? != 0,
                dst_mark: row.get(5)?,
                jitter_ms: row.get(6)?,
                detail: row.get(7)?,
                created_at_ms: row.get(8)?,
                finished_at_ms: row.get(9)?,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    /// Counts occurrences of a schedule in the given statuses (overlap
    /// accounting: `fired` = claimed and not yet finished).
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn count_occurrences(
        &self,
        schedule_id: &str,
        statuses: &[&str],
    ) -> Result<i64, StoreError> {
        let placeholders = statuses
            .iter()
            .enumerate()
            .map(|(index, _)| format!("?{}", index + 2))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT COUNT(*) FROM schedule_occurrences
             WHERE schedule_id = ?1 AND status IN ({placeholders})"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&schedule_id];
        for status in statuses {
            values.push(status);
        }
        let count: i64 = stmt.query_row(values.as_slice(), |row| row.get(0))?;
        Ok(count)
    }

    /// Queued occurrences ready to fire when overlap frees up.
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn queued_occurrences(&self) -> Result<Vec<OccurrenceRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT occurrence_id, schedule_id, scheduled_at_ms, status, missed, dst_mark,
                    jitter_ms, detail, created_at_ms, finished_at_ms
             FROM schedule_occurrences WHERE status = 'queued'
             ORDER BY scheduled_at_ms",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(OccurrenceRecord {
                occurrence_id: row.get(0)?,
                schedule_id: row.get(1)?,
                scheduled_at_ms: row.get(2)?,
                status: row.get(3)?,
                missed: row.get::<_, i64>(4)? != 0,
                dst_mark: row.get(5)?,
                jitter_ms: row.get(6)?,
                detail: row.get(7)?,
                created_at_ms: row.get(8)?,
                finished_at_ms: row.get(9)?,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    /// Enqueues a main-agent request; duplicate occurrence is ignored
    /// (exactly one request per occurrence).
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn enqueue_agent_request(&self, record: &AgentQueueRecord) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "INSERT OR IGNORE INTO agent_queue(occurrence_id, schedule_id, task, budget_json,
                fallback_agent_id, status, expires_at_ms, created_at_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                record.occurrence_id,
                record.schedule_id,
                record.task,
                record.budget_json,
                record.fallback_agent_id,
                record.status,
                record.expires_at_ms,
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(changed > 0)
    }

    /// One queued main-agent request by occurrence, when it exists.
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn agent_queue_record(
        &self,
        occurrence_id: &str,
    ) -> Result<Option<AgentQueueRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT occurrence_id, schedule_id, task, budget_json, fallback_agent_id,
                        status, expires_at_ms
                 FROM agent_queue WHERE occurrence_id = ?1",
                params![occurrence_id],
                |row| {
                    Ok(AgentQueueRecord {
                        occurrence_id: row.get(0)?,
                        schedule_id: row.get(1)?,
                        task: row.get(2)?,
                        budget_json: row.get(3)?,
                        fallback_agent_id: row.get(4)?,
                        status: row.get(5)?,
                        expires_at_ms: row.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Queued main-agent requests still inside their TTL at `now_ms`,
    /// oldest first — the drain candidates for one scheduler tick.
    /// Past-TTL rows are excluded here and closed by
    /// [`Self::expire_agent_queue`] instead of executing late.
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn queued_agent_requests(&self, now_ms: i64) -> Result<Vec<AgentQueueRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT occurrence_id, schedule_id, task, budget_json, fallback_agent_id,
                    status, expires_at_ms
             FROM agent_queue
             WHERE status = 'queued' AND expires_at_ms > ?1
             ORDER BY created_at_ms, occurrence_id",
        )?;
        let rows = stmt.query_map(params![now_ms], |row| {
            Ok(AgentQueueRecord {
                occurrence_id: row.get(0)?,
                schedule_id: row.get(1)?,
                task: row.get(2)?,
                budget_json: row.get(3)?,
                fallback_agent_id: row.get(4)?,
                status: row.get(5)?,
                expires_at_ms: row.get(6)?,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    /// Atomically claims one queued main-agent request for execution:
    /// `queued -> claimed` only while still inside its TTL, with the
    /// occurrence reopened as `fired` (unfinished) in the same
    /// transaction. Returns `false` when another tick already claimed
    /// or expired the request — the caller must not execute it. This
    /// is the exactly-once gate for queue draining: concurrent ticks
    /// (or a tick racing expiry) can never both win.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn claim_agent_request(
        &mut self,
        occurrence_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE agent_queue SET status = 'claimed'
             WHERE occurrence_id = ?1 AND status = 'queued' AND expires_at_ms > ?2",
            params![occurrence_id, now_ms],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        tx.execute(
            "UPDATE schedule_occurrences
             SET status = 'fired', detail = NULL, finished_at_ms = NULL
             WHERE occurrence_id = ?1 AND status = 'queued_agent'",
            params![occurrence_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Closes a claimed main-agent request with its real outcome:
    /// `claimed -> completed|failed` on the queue row and the matching
    /// terminal status/detail/finish on the occurrence, in one
    /// transaction. Returns `false` when the request was not claimed
    /// (already closed), so a late or duplicate finish can never
    /// overwrite a recorded outcome.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn finish_agent_request(
        &mut self,
        occurrence_id: &str,
        queue_status: &str,
        occurrence_status: &str,
        detail: Option<&str>,
        finished_at_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE agent_queue SET status = ?2
             WHERE occurrence_id = ?1 AND status = 'claimed'",
            params![occurrence_id, queue_status],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        tx.execute(
            "UPDATE schedule_occurrences
             SET status = ?2, detail = ?3, finished_at_ms = ?4
             WHERE occurrence_id = ?1",
            params![occurrence_id, occurrence_status, detail, finished_at_ms],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Expires queued agent requests past their TTL; returns the expired
    /// occurrence ids so each gets an explicit journal record. The
    /// transition is guarded on `status = 'queued'`, so a request a
    /// concurrent tick just claimed for execution is never expired
    /// underneath it, and only requests this call actually expired are
    /// returned. The occurrence closes as `expired` with the reason —
    /// an unexecuted request never looks completed.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn expire_agent_queue(&mut self, now_ms: i64) -> Result<Vec<String>, StoreError> {
        let candidates: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT occurrence_id FROM agent_queue
                 WHERE status = 'queued' AND expires_at_ms <= ?1
                 ORDER BY expires_at_ms, occurrence_id",
            )?;
            let rows = stmt.query_map(params![now_ms], |row| row.get::<_, String>(0))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            ids
        };
        let mut expired = Vec::new();
        for occurrence_id in candidates {
            let tx = self
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let changed = tx.execute(
                "UPDATE agent_queue SET status = 'expired'
                 WHERE occurrence_id = ?1 AND status = 'queued' AND expires_at_ms <= ?2",
                params![occurrence_id, now_ms],
            )?;
            if changed == 0 {
                continue;
            }
            tx.execute(
                "UPDATE schedule_occurrences
                 SET status = 'expired', detail = ?2, finished_at_ms = ?3
                 WHERE occurrence_id = ?1 AND status = 'queued_agent'",
                params![
                    occurrence_id,
                    "agent_unavailable: main agent did not become available \
                     before the queue TTL expired; request was not executed",
                    now_ms,
                ],
            )?;
            tx.commit()?;
            expired.push(occurrence_id);
        }
        Ok(expired)
    }

    /// Registers a workflow definition version (immutable).
    ///
    /// # Errors
    /// [`StoreError`] on duplicate version or write failure.
    pub fn register_workflow(&self, workflow: &RegisteredWorkflow) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO workflows(workflow_id, version, registered_json, registered_at_ms,
                owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                workflow.definition.id,
                workflow.definition.version.to_string(),
                serde_json::to_string(workflow).map_err(|e| json_error(&e))?,
                workflow.registered_at_ms,
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// Loads a registered workflow (latest version when unspecified,
    /// compared as `SemVer`, not lexically).
    ///
    /// # Errors
    /// [`StoreError`] on read/parse failure.
    pub fn load_workflow(
        &self,
        workflow_id: &str,
        version: Option<&str>,
    ) -> Result<Option<RegisteredWorkflow>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT registered_json FROM workflows WHERE workflow_id = ?1")?;
        let rows = stmt.query_map(params![workflow_id], |row| row.get::<_, String>(0))?;
        let mut best: Option<RegisteredWorkflow> = None;
        for row in rows {
            let workflow: RegisteredWorkflow =
                serde_json::from_str(&row?).map_err(|e| json_error(&e))?;
            if let Some(want) = version {
                if workflow.definition.version.to_string() == want {
                    return Ok(Some(workflow));
                }
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|current| workflow.definition.version > current.definition.version)
            {
                best = Some(workflow);
            }
        }
        Ok(best)
    }

    /// Latest registered version of every workflow, id order.
    ///
    /// # Errors
    /// [`StoreError`] on read/parse failure.
    pub fn list_workflows(&self) -> Result<Vec<RegisteredWorkflow>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT workflow_id FROM workflows ORDER BY workflow_id")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        drop(stmt);
        let mut workflows = Vec::new();
        for id in ids {
            if let Some(workflow) = self.load_workflow(&id, None)? {
                workflows.push(workflow);
            }
        }
        Ok(workflows)
    }

    /// Creates a live workflow instance (migration 13, #132).
    ///
    /// # Errors
    /// [`StoreError`] on duplicate id or write failure.
    pub fn create_instance(&self, instance: &WorkflowInstance) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO workflow_instances(instance_id, workflow_id, version, instance_json,
                status, created_at_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                instance.instance_id,
                instance.workflow_id,
                instance.version,
                serde_json::to_string(instance).map_err(|e| json_error(&e))?,
                instance.status,
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// Loads one instance by id.
    ///
    /// # Errors
    /// [`StoreError`] on read/parse failure.
    pub fn load_instance(&self, instance_id: &str) -> Result<Option<WorkflowInstance>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT instance_json FROM workflow_instances WHERE instance_id = ?1",
                params![instance_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        row.map(|json| serde_json::from_str(&json).map_err(|e| json_error(&e)))
            .transpose()
    }

    /// All instances, id order.
    ///
    /// # Errors
    /// [`StoreError`] on read/parse failure.
    pub fn list_instances(&self) -> Result<Vec<WorkflowInstance>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT instance_json FROM workflow_instances ORDER BY instance_id")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut instances = Vec::new();
        for row in rows {
            instances.push(serde_json::from_str(&row?).map_err(|e| json_error(&e))?);
        }
        Ok(instances)
    }

    /// Persists instance state/status/run bookkeeping after a run or
    /// a stop/start. State survives restart, so a continuous instance
    /// resumes instead of restarting from zero.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn save_instance(&self, instance: &WorkflowInstance) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE workflow_instances SET instance_json = ?2, status = ?3
             WHERE instance_id = ?1",
            params![
                instance.instance_id,
                serde_json::to_string(instance).map_err(|e| json_error(&e))?,
                instance.status,
            ],
        )?;
        Ok(())
    }

    /// Stores a draft.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn save_draft(&self, draft: &WorkflowDraft) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO workflow_drafts(draft_id, draft_json, state, created_at_ms,
                owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                draft.draft_id,
                serde_json::to_string(draft).map_err(|e| json_error(&e))?,
                draft.state.as_str(),
                draft.created_at_ms,
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// Loads a draft.
    ///
    /// # Errors
    /// [`StoreError`] on read/parse failure.
    pub fn load_draft(&self, draft_id: &str) -> Result<Option<WorkflowDraft>, StoreError> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT draft_json FROM workflow_drafts WHERE draft_id = ?1",
                params![draft_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(text) = json else { return Ok(None) };
        let mut draft: WorkflowDraft = serde_json::from_str(&text).map_err(|e| json_error(&e))?;
        let state: String = self.conn.query_row(
            "SELECT state FROM workflow_drafts WHERE draft_id = ?1",
            params![draft_id],
            |row| row.get(0),
        )?;
        draft.state = DraftState::parse(&state).unwrap_or(draft.state);
        Ok(Some(draft))
    }

    /// Lists drafts, newest first.
    ///
    /// # Errors
    /// [`StoreError`] on read/parse failure.
    pub fn list_drafts(&self) -> Result<Vec<WorkflowDraft>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT draft_id FROM workflow_drafts ORDER BY created_at_ms DESC, draft_id",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        drop(stmt);
        let mut drafts = Vec::new();
        for id in ids {
            if let Some(draft) = self.load_draft(&id)? {
                drafts.push(draft);
            }
        }
        Ok(drafts)
    }

    /// Updates draft state.
    ///
    /// # Errors
    /// [`StoreError`] on write failure / unknown draft.
    pub fn set_draft_state(&self, draft_id: &str, state: DraftState) -> Result<(), StoreError> {
        let changed = self.conn.execute(
            "UPDATE workflow_drafts SET state = ?2 WHERE draft_id = ?1",
            params![draft_id, state.as_str()],
        )?;
        if changed == 0 {
            return Err(StoreError::InvalidOutcome(format!(
                "draft {draft_id} not found"
            )));
        }
        Ok(())
    }

    /// Creates a run. The unique `occurrence_id` makes a second run for
    /// the same scheduler occurrence impossible.
    ///
    /// # Errors
    /// [`StoreError`] on duplicate run/occurrence or write failure.
    pub fn create_run(&self, run: &RunRecord) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO workflow_runs(run_id, correlation_id, workflow_id, version, run_json,
                state, trigger_source, occurrence_id, schedule_id, model_cost_micros,
                started_at_ms, finished_at_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                run.run_id,
                run.correlation_id,
                run.workflow.definition.id,
                run.workflow.definition.version.to_string(),
                serde_json::to_string(run).map_err(|e| json_error(&e))?,
                run.state.as_str(),
                trigger_name(run.trigger),
                run.occurrence_id,
                run.schedule_id,
                i64::try_from(run.model_cost_micros).unwrap_or(i64::MAX),
                run.started_at_ms,
                run.finished_at_ms,
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// Loads a run with its step records (blob outputs resolved).
    ///
    /// # Errors
    /// [`StoreError`] on read/parse failure.
    pub fn load_run(&self, run_id: &str) -> Result<Option<RunRecord>, StoreError> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT run_json FROM workflow_runs WHERE run_id = ?1",
                params![run_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(text) = json else { return Ok(None) };
        let mut run: RunRecord = serde_json::from_str(&text).map_err(|e| json_error(&e))?;
        let mut stmt = self
            .conn
            .prepare("SELECT step_json, output_blob FROM workflow_steps WHERE run_id = ?1")?;
        let rows = stmt.query_map(params![run_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
        })?;
        run.steps.clear();
        for row in rows {
            let (step_json, blob) = row?;
            let mut step: StepRecord =
                serde_json::from_str(&step_json).map_err(|e| json_error(&e))?;
            if let Some(bytes) = blob {
                step.output = Some(serde_json::from_slice(&bytes).map_err(|e| json_error(&e))?);
            }
            run.steps.insert(step.step_id.clone(), step);
        }
        Ok(Some(run))
    }

    /// Persists run state/report/cost (steps live in their own table).
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn update_run(&self, run: &RunRecord) -> Result<(), StoreError> {
        let mut stored = run.clone();
        stored.steps.clear();
        self.conn.execute(
            "UPDATE workflow_runs SET run_json = ?2, state = ?3,
                model_cost_micros = ?4, finished_at_ms = ?5
             WHERE run_id = ?1",
            params![
                run.run_id,
                serde_json::to_string(&stored).map_err(|e| json_error(&e))?,
                run.state.as_str(),
                i64::try_from(run.model_cost_micros).unwrap_or(i64::MAX),
                run.finished_at_ms,
            ],
        )?;
        Ok(())
    }

    /// Inserts/replaces one step record. Outputs over the journal cap
    /// are stored as a blob with a handle in the step JSON, never
    /// truncated.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn upsert_step(&self, run_id: &str, step: &StepRecord) -> Result<(), StoreError> {
        let mut stored = step.clone();
        let mut blob: Option<Vec<u8>> = None;
        if let Some(output) = &step.output {
            let bytes = serde_json::to_vec(output).map_err(|e| json_error(&e))?;
            if bytes.len() > MAX_JOURNAL_OUTPUT_BYTES {
                stored.output = Some(serde_json::json!({
                    "blob_handle": format!("{run_id}:{}", step.step_id),
                    "blob_bytes": bytes.len(),
                }));
                blob = Some(bytes);
            }
        }
        self.conn.execute(
            "INSERT INTO workflow_steps(run_id, step_id, state, idempotency_key, step_json,
                output_blob, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(run_id, step_id) DO UPDATE SET
                state = excluded.state,
                step_json = excluded.step_json,
                output_blob = excluded.output_blob",
            params![
                run_id,
                step.step_id,
                step.state.as_str(),
                step.idempotency_key,
                serde_json::to_string(&stored).map_err(|e| json_error(&e))?,
                blob,
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// Runs in non-terminal states (crash recovery / resume list).
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn incomplete_runs(&self) -> Result<Vec<RunRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT run_id FROM workflow_runs
             WHERE state IN ('running', 'waiting', 'compensating')
             ORDER BY started_at_ms",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        drop(stmt);
        let mut runs = Vec::new();
        for id in ids {
            if let Some(run) = self.load_run(&id)? {
                runs.push(run);
            }
        }
        Ok(runs)
    }

    /// Recent runs, newest first.
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn list_runs(&self, limit: i64) -> Result<Vec<RunRecord>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT run_id FROM workflow_runs ORDER BY started_at_ms DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        drop(stmt);
        let mut runs = Vec::new();
        for id in ids {
            if let Some(run) = self.load_run(&id)? {
                runs.push(run);
            }
        }
        Ok(runs)
    }

    /// Run created for one scheduler occurrence, when it exists.
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn run_for_occurrence(&self, occurrence_id: &str) -> Result<Option<RunRecord>, StoreError> {
        let run_id: Option<String> = self
            .conn
            .query_row(
                "SELECT run_id FROM workflow_runs WHERE occurrence_id = ?1",
                params![occurrence_id],
                |row| row.get(0),
            )
            .optional()?;
        match run_id {
            Some(id) => self.load_run(&id),
            None => Ok(None),
        }
    }

    /// First durable event payload on `topic` received after `after_ms`
    /// (`wait_event` steps never consume pre-wait events).
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn event_payload_after(
        &self,
        topic: &str,
        after_ms: i64,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        let payload: Option<String> = self
            .conn
            .query_row(
                "SELECT payload_json FROM events
                 WHERE topic = ?1 AND received_at_ms > ?2
                 ORDER BY received_at_ms LIMIT 1",
                params![topic, after_ms],
                |row| row.get(0),
            )
            .optional()?;
        payload
            .map(|text| serde_json::from_str(&text).map_err(|e| json_error(&e)))
            .transpose()
    }
}

fn trigger_name(trigger: veytron_core::TriggerSource) -> &'static str {
    match trigger {
        veytron_core::TriggerSource::Manual => "manual",
        veytron_core::TriggerSource::Schedule => "schedule",
        veytron_core::TriggerSource::Event => "event",
    }
}

/// `WorkflowJournal` over the shared SQLite store.
pub struct StoreWorkflowJournal(pub SharedStore);

impl WorkflowJournal for StoreWorkflowJournal {
    fn create_run(&self, run: &RunRecord) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?
            .create_run(run)
            .map_err(|e| e.to_string())
    }
    fn load_run(&self, run_id: &str) -> Result<Option<RunRecord>, String> {
        self.0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?
            .load_run(run_id)
            .map_err(|e| e.to_string())
    }
    fn update_run(&self, run: &RunRecord) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?
            .update_run(run)
            .map_err(|e| e.to_string())
    }
    fn upsert_step(&self, run_id: &str, step: &StepRecord) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?
            .upsert_step(run_id, step)
            .map_err(|e| e.to_string())
    }
}

/// `WorkflowStore` over the shared SQLite store.
pub struct StoreWorkflowStore(pub SharedStore);

impl WorkflowStore for StoreWorkflowStore {
    fn save_draft(&self, draft: &WorkflowDraft) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?
            .save_draft(draft)
            .map_err(|e| e.to_string())
    }
    fn load_draft(&self, draft_id: &str) -> Result<Option<WorkflowDraft>, String> {
        self.0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?
            .load_draft(draft_id)
            .map_err(|e| e.to_string())
    }
    fn set_draft_state(&self, draft_id: &str, state: DraftState) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?
            .set_draft_state(draft_id, state)
            .map_err(|e| e.to_string())
    }
    fn register(&self, workflow: &RegisteredWorkflow) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?
            .register_workflow(workflow)
            .map_err(|e| e.to_string())
    }
    fn load_registered(
        &self,
        workflow_id: &str,
        version: Option<&str>,
    ) -> Result<Option<RegisteredWorkflow>, String> {
        self.0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?
            .load_workflow(workflow_id, version)
            .map_err(|e| e.to_string())
    }
    fn list_registered(&self) -> Result<Vec<RegisteredWorkflow>, String> {
        self.0
            .lock()
            .map_err(|_| "store lock poisoned".to_owned())?
            .list_workflows()
            .map_err(|e| e.to_string())
    }
}

/// State name helper for reports.
#[must_use]
pub fn run_state_name(state: RunState) -> &'static str {
    state.as_str()
}
