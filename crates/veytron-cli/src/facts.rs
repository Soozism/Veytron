//! Facts memory (docs/05-data/knowledge-and-context.md): provenance
//! is mandatory, model/tool assertions start quarantined, and only
//! explicit user confirmation promotes a fact into shared context.

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::store::{LOCAL_OWNER, Store, StoreError, now_unix_ms};

/// One stored fact with full provenance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fact {
    /// Unique id.
    pub id: String,
    /// Semantic subject.
    pub subject: String,
    /// Semantic predicate.
    pub predicate: String,
    /// Semantic object.
    pub object: String,
    /// Exact origin (conversation, tool, file, event, manual).
    pub source: String,
    /// `user`, `tool`, or `model`.
    pub asserted_by: String,
    /// Asserting agent when `asserted_by` is `model`.
    pub asserted_by_agent_id: Option<String>,
    /// `shared` or `agent:<agent_id>`.
    pub scope: String,
    /// Assertion time, unix ms.
    pub asserted_at_unix_ms: i64,
    /// Confidence 0..=1.
    pub confidence: f64,
    /// `confirmed`, `quarantined`, `rejected`, or `superseded`.
    pub status: String,
    /// Journal/blob evidence reference.
    pub evidence_ref: Option<String>,
}

/// Initial status/confidence by asserter (doc §3): only the user
/// and allowlisted tools confirm directly; model assertions are
/// always quarantined at most 0.5.
fn initial_state(asserted_by: &str, trusted_tool: bool) -> (&'static str, f64) {
    match asserted_by {
        "user" => ("confirmed", 1.0),
        "tool" if trusted_tool => ("confirmed", 0.9),
        "tool" => ("quarantined", 0.6),
        _ => ("quarantined", 0.5),
    }
}

impl Store {
    /// Records one fact. Empty provenance fields refuse the record.
    /// Model-asserted facts default to the asserting agent's private
    /// scope; user facts default to `shared`.
    ///
    /// # Errors
    /// [`StoreError`] on invalid provenance or write failure.
    #[allow(clippy::too_many_arguments)]
    pub fn record_fact(
        &mut self,
        subject: &str,
        predicate: &str,
        object: &str,
        source: &str,
        asserted_by: &str,
        asserted_by_agent_id: Option<&str>,
        scope: Option<&str>,
        trusted_tool: bool,
    ) -> Result<Fact, StoreError> {
        for (name, value) in [
            ("subject", subject),
            ("predicate", predicate),
            ("object", object),
            ("source", source),
        ] {
            if value.trim().is_empty() {
                return Err(StoreError::PolicyRuleConflict(format!(
                    "fact {name} is empty; provenance is mandatory"
                )));
            }
        }
        if !matches!(asserted_by, "user" | "tool" | "model") {
            return Err(StoreError::PolicyRuleConflict(format!(
                "asserted_by must be user, tool, or model, not {asserted_by}"
            )));
        }
        if asserted_by == "model" && asserted_by_agent_id.is_none() {
            return Err(StoreError::PolicyRuleConflict(
                "model-asserted fact needs asserted_by_agent_id".to_owned(),
            ));
        }
        let scope = scope.map_or_else(
            || match (asserted_by, asserted_by_agent_id) {
                ("model", Some(agent)) => format!("agent:{agent}"),
                _ => "shared".to_owned(),
            },
            str::to_owned,
        );
        let (status, confidence) = initial_state(asserted_by, trusted_tool);
        let fact = Fact {
            id: uuid::Uuid::now_v7().to_string(),
            subject: subject.to_owned(),
            predicate: predicate.to_owned(),
            object: object.to_owned(),
            source: source.to_owned(),
            asserted_by: asserted_by.to_owned(),
            asserted_by_agent_id: asserted_by_agent_id.map(str::to_owned),
            scope,
            asserted_at_unix_ms: now_unix_ms(),
            confidence,
            status: status.to_owned(),
            evidence_ref: None,
        };
        self.conn.execute(
            "INSERT INTO facts (id, subject, predicate, object, source, asserted_by,
             asserted_by_agent_id, scope, asserted_at_unix_ms, confidence, status,
             evidence_ref, owner_id, device_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![
                fact.id,
                fact.subject,
                fact.predicate,
                fact.object,
                fact.source,
                fact.asserted_by,
                fact.asserted_by_agent_id,
                fact.scope,
                fact.asserted_at_unix_ms,
                fact.confidence,
                fact.status,
                fact.evidence_ref,
                LOCAL_OWNER,
                "local-device",
            ],
        )?;
        Ok(fact)
    }

    /// Lists facts in one scope (default `shared`), optionally one
    /// status, newest first, capped at 200.
    ///
    /// # Errors
    /// [`StoreError`] on read failure.
    pub fn list_facts(&self, scope: &str, status: Option<&str>) -> Result<Vec<Fact>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT id, subject, predicate, object, source, asserted_by,
             asserted_by_agent_id, scope, asserted_at_unix_ms, confidence, status, evidence_ref
             FROM facts WHERE scope = ?1 AND (?2 IS NULL OR status = ?2)
             ORDER BY asserted_at_unix_ms DESC LIMIT 200",
        )?;
        let rows = statement.query_map(params![scope, status], |row| {
            Ok(Fact {
                id: row.get(0)?,
                subject: row.get(1)?,
                predicate: row.get(2)?,
                object: row.get(3)?,
                source: row.get(4)?,
                asserted_by: row.get(5)?,
                asserted_by_agent_id: row.get(6)?,
                scope: row.get(7)?,
                asserted_at_unix_ms: row.get(8)?,
                confidence: row.get(9)?,
                status: row.get(10)?,
                evidence_ref: row.get(11)?,
            })
        })?;
        let mut facts = Vec::new();
        for row in rows {
            facts.push(row?);
        }
        Ok(facts)
    }

    /// User decision on one fact: `confirmed` (promote, optionally
    /// to shared scope) or `rejected`. History is never deleted.
    ///
    /// # Errors
    /// [`StoreError`] when the fact does not exist or write fails.
    pub fn decide_fact(
        &mut self,
        id: &str,
        confirm: bool,
        promote_shared: bool,
    ) -> Result<(), StoreError> {
        let changed = if confirm && promote_shared {
            self.conn.execute(
                "UPDATE facts SET status='confirmed', scope='shared', confidence=1.0 WHERE id=?1",
                params![id],
            )?
        } else if confirm {
            self.conn.execute(
                "UPDATE facts SET status='confirmed', confidence=1.0 WHERE id=?1",
                params![id],
            )?
        } else {
            self.conn.execute(
                "UPDATE facts SET status='rejected' WHERE id=?1",
                params![id],
            )?
        };
        if changed == 0 {
            return Err(StoreError::PolicyRuleConflict(format!(
                "fact {id} not found"
            )));
        }
        Ok(())
    }
}
