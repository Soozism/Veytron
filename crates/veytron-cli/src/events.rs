//! Durable and ephemeral event delivery (docs/03-runtime/events.md).
//!
//! Durable subscribers get at-least-once delivery from the SQLite journal
//! with a persisted offset per (subscriber, topic, publisher); ephemeral
//! subscribers get a bounded in-memory queue with drop-oldest and an
//! explicit gap counter. Exactly-once is never promised: durable
//! consumers must deduplicate on `event_id`.

use std::collections::VecDeque;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::{LOCAL_DEVICE, LOCAL_OWNER, Store, StoreError, now_unix_ms};

/// Maximum inline event payload: 256 KiB. Larger data travels by blob
/// handle, never inline.
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 256 * 1024;

/// Consecutive processing failures before an event is dead-lettered and
/// the offset advances past it, so a poison event cannot block the queue.
pub const MAX_EVENT_FAILURES: i64 = 5;

/// Ephemeral queue capacity; a slow ephemeral subscriber drops oldest.
pub const EPHEMERAL_QUEUE_CAPACITY: usize = 1024;

/// Reserved topic namespace: only runtime publishers may use it.
pub const RESERVED_TOPIC_PREFIX: &str = "veytron.";

/// An event offered for durable publication.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewEvent {
    /// Globally unique event id (`UUIDv7`); the deduplication key.
    pub event_id: String,
    /// Lowercase dotted topic, e.g. `activity.session.ended`.
    pub topic: String,
    /// Provider id, or `veytron.<component>` for runtime publishers.
    pub publisher_id: String,
    /// Stable publisher install/run epoch identifier.
    pub publisher_epoch: String,
    /// Per-publisher, per-epoch sequence, starting at 1.
    pub publisher_seq: i64,
    /// When the event occurred, unix milliseconds.
    pub occurred_at_ms: i64,
    /// Optional chain correlation id.
    pub correlation_id: Option<String>,
    /// JSON payload conforming to the topic schema.
    pub payload: serde_json::Value,
}

/// A stored event as delivered to durable subscribers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    /// Globally unique event id.
    pub event_id: String,
    /// Lowercase dotted topic.
    pub topic: String,
    /// Publisher id.
    pub publisher_id: String,
    /// Publisher epoch.
    pub publisher_epoch: String,
    /// Per-publisher, per-epoch sequence.
    pub publisher_seq: i64,
    /// When the event occurred, unix milliseconds.
    pub occurred_at_ms: i64,
    /// When the runtime received it, unix milliseconds.
    pub received_at_ms: i64,
    /// Optional chain correlation id.
    pub correlation_id: Option<String>,
    /// JSON payload.
    pub payload: serde_json::Value,
    /// SHA-256 hex of the canonical payload JSON.
    pub payload_hash: String,
    /// Owning user id.
    pub owner_id: String,
    /// Originating device id.
    pub device_id: String,
}

/// Outcome of a durable publish, mirrored on the wire as `event_ack`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishOutcome {
    /// Committed to the journal.
    Stored,
    /// Same `event_id` or same (publisher, epoch, seq) already stored;
    /// the publisher may stop retrying.
    Duplicate,
    /// Refused at the boundary (oversize payload, bad topic, reserved
    /// namespace, bad sequence); nothing was stored.
    Rejected(String),
}

/// Outcome of recording a processing failure for one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NackOutcome {
    /// Offset held; the event will be redelivered.
    Retry {
        /// Consecutive failures recorded so far.
        failures: i64,
    },
    /// Failure budget exhausted: the event was dead-lettered and the
    /// offset advanced past it.
    DeadLettered,
}

/// One dead-lettered event, kept for user inspection and replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeadLetter {
    /// Subscriber that could not process the event.
    pub subscriber: String,
    /// Topic of the event.
    pub topic: String,
    /// Publisher of the event.
    pub publisher_id: String,
    /// Publisher epoch, when the event was still in the journal.
    pub publisher_epoch: Option<String>,
    /// Publisher sequence of the event.
    pub publisher_seq: i64,
    /// Event id, when the event was still in the journal.
    pub event_id: Option<String>,
    /// Recorded failure reason.
    pub reason: String,
    /// When it was dead-lettered, unix milliseconds.
    pub failed_at_ms: i64,
}

/// Validates a topic name: at least two dot-separated segments, each
/// starting with a lowercase letter and containing only lowercase
/// letters, digits and underscores.
///
/// # Errors
/// A human-readable reason when the topic is malformed.
pub fn validate_topic(topic: &str) -> Result<(), String> {
    if topic.len() > 128 {
        return Err("topic exceeds 128 bytes".to_owned());
    }
    let segments: Vec<&str> = topic.split('.').collect();
    if segments.len() < 2 {
        return Err("topic needs at least two dotted segments".to_owned());
    }
    for segment in segments {
        let mut chars = segment.chars();
        match chars.next() {
            Some(first) if first.is_ascii_lowercase() => {}
            _ => return Err(format!("topic segment {segment:?} must start lowercase")),
        }
        if !segment
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(format!("topic segment {segment:?} has invalid characters"));
        }
    }
    Ok(())
}

fn payload_hash(payload_json: &str) -> String {
    hex::encode(Sha256::digest(payload_json.as_bytes()))
}

impl Store {
    /// Publishes one event to the durable journal. The outcome is only
    /// returned after the insert commits (the store runs
    /// `synchronous=FULL`), which is what makes `Stored` an honest ack.
    ///
    /// # Errors
    /// [`StoreError`] on database failure. Validation and duplication
    /// are reported as [`PublishOutcome`], not errors.
    pub fn publish_event(&self, event: &NewEvent) -> Result<PublishOutcome, StoreError> {
        self.publish_event_at(event, now_unix_ms())
    }

    /// [`Store::publish_event`] with an explicit receive time (tests and
    /// replay of journaled input).
    ///
    /// # Errors
    /// [`StoreError`] on database failure.
    pub fn publish_event_at(
        &self,
        event: &NewEvent,
        received_at_ms: i64,
    ) -> Result<PublishOutcome, StoreError> {
        if let Err(reason) = validate_topic(&event.topic) {
            return Ok(PublishOutcome::Rejected(reason));
        }
        if event.topic.starts_with(RESERVED_TOPIC_PREFIX)
            && !event.publisher_id.starts_with(RESERVED_TOPIC_PREFIX)
        {
            return Ok(PublishOutcome::Rejected(format!(
                "topic {} is reserved for runtime publishers",
                event.topic
            )));
        }
        if event.publisher_seq < 1 {
            return Ok(PublishOutcome::Rejected(
                "publisher_seq must start at 1".to_owned(),
            ));
        }
        if event.event_id.is_empty() || event.publisher_id.is_empty() {
            return Ok(PublishOutcome::Rejected(
                "event_id and publisher_id are required".to_owned(),
            ));
        }
        let payload_json = serde_json::to_string(&event.payload)
            .map_err(|e| StoreError::InvalidOutcome(e.to_string()))?;
        if payload_json.len() > MAX_EVENT_PAYLOAD_BYTES {
            return Ok(PublishOutcome::Rejected(format!(
                "payload of {} bytes exceeds the 256 KiB cap",
                payload_json.len()
            )));
        }
        let inserted = self.conn.execute(
            "INSERT INTO events(event_id, topic, publisher_id, publisher_epoch,
                publisher_seq, occurred_at_ms, received_at_ms, correlation_id,
                payload_json, payload_hash, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                event.event_id,
                event.topic,
                event.publisher_id,
                event.publisher_epoch,
                event.publisher_seq,
                event.occurred_at_ms,
                received_at_ms,
                event.correlation_id,
                payload_json,
                payload_hash(&payload_json),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        );
        match inserted {
            Ok(_) => Ok(PublishOutcome::Stored),
            Err(rusqlite::Error::SqliteFailure(failure, _))
                if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Ok(PublishOutcome::Duplicate)
            }
            Err(other) => Err(StoreError::Sqlite(other)),
        }
    }

    /// Returns up to `limit` events after the subscriber's stored offset
    /// for (topic, publisher), in publisher sequence order. Events are
    /// redelivered until acked; polling never advances the offset. A
    /// subscriber with no offset row starts from the beginning of
    /// retention.
    ///
    /// # Errors
    /// [`StoreError::OffsetExpired`] when retention purged events the
    /// subscriber had not yet consumed, [`StoreError`] on query failure.
    pub fn poll_events(
        &self,
        subscriber: &str,
        topic: &str,
        publisher_id: &str,
        limit: usize,
    ) -> Result<Vec<EventRecord>, StoreError> {
        let offset = self.event_offset(subscriber, topic, publisher_id)?;
        // If retention purged past this offset, delivery would silently
        // skip events: fail loudly instead.
        let purged_through: Option<i64> = self
            .conn
            .query_row(
                "SELECT MAX(purged_through_seq) FROM event_retention
                 WHERE topic = ?1 AND publisher_id = ?2",
                params![topic, publisher_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(purged) = purged_through
            && offset < purged
        {
            return Err(StoreError::OffsetExpired {
                subscriber: subscriber.to_owned(),
                topic: topic.to_owned(),
                publisher_id: publisher_id.to_owned(),
                offset_seq: offset,
                retained_from_seq: purged + 1,
            });
        }
        let mut stmt = self.conn.prepare(
            "SELECT event_id, topic, publisher_id, publisher_epoch, publisher_seq,
                    occurred_at_ms, received_at_ms, correlation_id, payload_json,
                    payload_hash, owner_id, device_id
             FROM events
             WHERE topic = ?1 AND publisher_id = ?2 AND publisher_seq > ?3
             ORDER BY publisher_epoch ASC, publisher_seq ASC
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                topic,
                publisher_id,
                offset,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |row| {
                let payload_json: String = row.get(8)?;
                Ok(EventRecord {
                    event_id: row.get(0)?,
                    topic: row.get(1)?,
                    publisher_id: row.get(2)?,
                    publisher_epoch: row.get(3)?,
                    publisher_seq: row.get(4)?,
                    occurred_at_ms: row.get(5)?,
                    received_at_ms: row.get(6)?,
                    correlation_id: row.get(7)?,
                    payload: serde_json::from_str(&payload_json).unwrap_or(serde_json::Value::Null),
                    payload_hash: row.get(9)?,
                    owner_id: row.get(10)?,
                    device_id: row.get(11)?,
                })
            },
        )?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        Ok(events)
    }

    /// Events on one topic from every publisher, oldest first.
    /// Used by event-triggered workflow instances (#132).
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn events_for_topic(
        &self,
        topic: &str,
        limit: usize,
    ) -> Result<Vec<EventRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT event_id, topic, publisher_id, publisher_epoch, publisher_seq,
                    occurred_at_ms, received_at_ms, correlation_id, payload_json,
                    payload_hash, owner_id, device_id
             FROM events WHERE topic = ?1
             ORDER BY received_at_ms ASC, publisher_seq ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![topic, i64::try_from(limit).unwrap_or(i64::MAX)],
            |row| {
                let payload_json: String = row.get(8)?;
                Ok(EventRecord {
                    event_id: row.get(0)?,
                    topic: row.get(1)?,
                    publisher_id: row.get(2)?,
                    publisher_epoch: row.get(3)?,
                    publisher_seq: row.get(4)?,
                    occurred_at_ms: row.get(5)?,
                    received_at_ms: row.get(6)?,
                    correlation_id: row.get(7)?,
                    payload: serde_json::from_str(&payload_json).unwrap_or(serde_json::Value::Null),
                    payload_hash: row.get(9)?,
                    owner_id: row.get(10)?,
                    device_id: row.get(11)?,
                })
            },
        )?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        Ok(events)
    }

    /// Stored offset for one (subscriber, topic, publisher); 0 when the
    /// subscriber has never acked.
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn event_offset(
        &self,
        subscriber: &str,
        topic: &str,
        publisher_id: &str,
    ) -> Result<i64, StoreError> {
        let offset: Option<i64> = self
            .conn
            .query_row(
                "SELECT offset_seq FROM event_offsets
                 WHERE subscriber = ?1 AND topic = ?2 AND publisher_id = ?3",
                params![subscriber, topic, publisher_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(offset.unwrap_or(0))
    }

    /// Acknowledges successful processing up to `seq`: the offset only
    /// moves forward and the consecutive-failure counter resets.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn ack_event(
        &self,
        subscriber: &str,
        topic: &str,
        publisher_id: &str,
        seq: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO event_offsets(subscriber, topic, publisher_id, offset_seq,
                failures, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)
             ON CONFLICT(subscriber, topic, publisher_id) DO UPDATE SET
                offset_seq = MAX(offset_seq, excluded.offset_seq),
                failures = 0",
            params![
                subscriber,
                topic,
                publisher_id,
                seq,
                LOCAL_OWNER,
                LOCAL_DEVICE
            ],
        )?;
        Ok(())
    }

    /// Records one processing failure for the event at `seq`. Below
    /// [`MAX_EVENT_FAILURES`] the offset holds and the event is
    /// redelivered; at the budget the event is dead-lettered with
    /// `reason` and the offset advances past it.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn nack_event(
        &mut self,
        subscriber: &str,
        topic: &str,
        publisher_id: &str,
        seq: i64,
        reason: &str,
    ) -> Result<NackOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO event_offsets(subscriber, topic, publisher_id, offset_seq,
                failures, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)
             ON CONFLICT(subscriber, topic, publisher_id) DO UPDATE SET
                failures = failures + 1",
            params![
                subscriber,
                topic,
                publisher_id,
                seq - 1,
                LOCAL_OWNER,
                LOCAL_DEVICE
            ],
        )?;
        let failures: i64 = tx.query_row(
            "SELECT failures FROM event_offsets
             WHERE subscriber = ?1 AND topic = ?2 AND publisher_id = ?3",
            params![subscriber, topic, publisher_id],
            |row| row.get(0),
        )?;
        if failures < MAX_EVENT_FAILURES {
            tx.commit()?;
            return Ok(NackOutcome::Retry { failures });
        }
        let event: Option<(String, String)> = tx
            .query_row(
                "SELECT event_id, publisher_epoch FROM events
                 WHERE topic = ?1 AND publisher_id = ?2 AND publisher_seq = ?3",
                params![topic, publisher_id, seq],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (event_id, epoch) = match event {
            Some((id, epoch)) => (Some(id), Some(epoch)),
            None => (None, None),
        };
        tx.execute(
            "INSERT INTO event_dead_letters(subscriber, topic, publisher_id,
                publisher_epoch, publisher_seq, event_id, reason, failed_at_ms,
                owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                subscriber,
                topic,
                publisher_id,
                epoch,
                seq,
                event_id,
                reason,
                now_unix_ms(),
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        tx.execute(
            "UPDATE event_offsets SET offset_seq = MAX(offset_seq, ?4), failures = 0
             WHERE subscriber = ?1 AND topic = ?2 AND publisher_id = ?3",
            params![subscriber, topic, publisher_id, seq],
        )?;
        tx.commit()?;
        Ok(NackOutcome::DeadLettered)
    }

    /// Dead letters recorded for one subscriber, oldest first.
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn dead_letters(&self, subscriber: &str) -> Result<Vec<DeadLetter>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT subscriber, topic, publisher_id, publisher_epoch, publisher_seq,
                    event_id, reason, failed_at_ms
             FROM event_dead_letters WHERE subscriber = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![subscriber], |row| {
            Ok(DeadLetter {
                subscriber: row.get(0)?,
                topic: row.get(1)?,
                publisher_id: row.get(2)?,
                publisher_epoch: row.get(3)?,
                publisher_seq: row.get(4)?,
                event_id: row.get(5)?,
                reason: row.get(6)?,
                failed_at_ms: row.get(7)?,
            })
        })?;
        let mut letters = Vec::new();
        for row in rows {
            letters.push(row?);
        }
        Ok(letters)
    }

    /// Retention purge: deletes events received before `cutoff_ms` and
    /// records the purged horizon per (topic, publisher, epoch) so a
    /// lagging subscriber gets `offset_expired` instead of a silent gap.
    /// Returns how many events were deleted.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn purge_events_before(&mut self, cutoff_ms: i64) -> Result<usize, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO event_retention(topic, publisher_id, publisher_epoch,
                purged_through_seq, owner_id, device_id)
             SELECT topic, publisher_id, publisher_epoch, MAX(publisher_seq), ?2, ?3
             FROM events WHERE received_at_ms < ?1
             GROUP BY topic, publisher_id, publisher_epoch
             ON CONFLICT(topic, publisher_id, publisher_epoch) DO UPDATE SET
                purged_through_seq = MAX(purged_through_seq, excluded.purged_through_seq)",
            params![cutoff_ms, LOCAL_OWNER, LOCAL_DEVICE],
        )?;
        let deleted = tx.execute(
            "DELETE FROM events WHERE received_at_ms < ?1",
            params![cutoff_ms],
        )?;
        tx.commit()?;
        Ok(deleted)
    }
}

/// One durable subscriber offset row (`veytron events offsets`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventOffset {
    /// Subscriber id.
    pub subscriber: String,
    /// Topic.
    pub topic: String,
    /// Publisher id.
    pub publisher_id: String,
    /// Last acked publisher sequence (delivery resumes after it).
    pub offset_seq: i64,
    /// Consecutive processing failures at the head event.
    pub failures: i64,
}

impl Store {
    /// All durable offsets, optionally for one subscriber, ordered
    /// by (subscriber, topic, publisher).
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn list_event_offsets(
        &self,
        subscriber: Option<&str>,
    ) -> Result<Vec<EventOffset>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT subscriber, topic, publisher_id, offset_seq, failures
             FROM event_offsets
             WHERE (?1 IS NULL OR subscriber = ?1)
             ORDER BY subscriber, topic, publisher_id",
        )?;
        let rows = stmt.query_map(params![subscriber], |row| {
            Ok(EventOffset {
                subscriber: row.get(0)?,
                topic: row.get(1)?,
                publisher_id: row.get(2)?,
                offset_seq: row.get(3)?,
                failures: row.get(4)?,
            })
        })?;
        let mut offsets = Vec::new();
        for row in rows {
            offsets.push(row?);
        }
        Ok(offsets)
    }
}

/// Explicit gap marker for an ephemeral subscriber: this many events
/// were dropped since the gap was last reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    /// Events dropped since the previous gap report.
    pub dropped: u64,
}

/// Bounded ephemeral queue: at-most-once delivery, drop-oldest when the
/// subscriber is slow, with a dropped counter and explicit gap reports
/// instead of silent loss.
#[derive(Debug)]
pub struct EphemeralQueue<T> {
    capacity: usize,
    queue: VecDeque<T>,
    dropped_total: u64,
    dropped_unreported: u64,
}

impl<T> Default for EphemeralQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> EphemeralQueue<T> {
    /// Queue with the standard [`EPHEMERAL_QUEUE_CAPACITY`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(EPHEMERAL_QUEUE_CAPACITY)
    }

    /// Queue with an explicit capacity (at least 1).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            queue: VecDeque::new(),
            dropped_total: 0,
            dropped_unreported: 0,
        }
    }

    /// Enqueues one event, dropping the oldest when full. Returns true
    /// when an older event was dropped to make room.
    pub fn push(&mut self, event: T) -> bool {
        let mut dropped = false;
        while self.queue.len() >= self.capacity {
            self.queue.pop_front();
            self.dropped_total += 1;
            self.dropped_unreported += 1;
            dropped = true;
        }
        self.queue.push_back(event);
        dropped
    }

    /// Dequeues the oldest retained event.
    pub fn pop(&mut self) -> Option<T> {
        self.queue.pop_front()
    }

    /// Events currently retained.
    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Whether nothing is retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Total events dropped over the queue's lifetime.
    #[must_use]
    pub fn dropped_total(&self) -> u64 {
        self.dropped_total
    }

    /// Reports and clears the pending gap, when events were dropped
    /// since the last report.
    pub fn take_gap(&mut self) -> Option<Gap> {
        if self.dropped_unreported == 0 {
            return None;
        }
        let gap = Gap {
            dropped: self.dropped_unreported,
        };
        self.dropped_unreported = 0;
        Some(gap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_validation() {
        assert!(validate_topic("activity.session.ended").is_ok());
        assert!(validate_topic("veytron.provider.ready").is_ok());
        assert!(validate_topic("single").is_err());
        assert!(validate_topic("Activity.session").is_err());
        assert!(validate_topic("activity..ended").is_err());
        assert!(validate_topic("activity.session-ended").is_err());
        assert!(validate_topic("1activity.session").is_err());
        assert!(validate_topic("").is_err());
    }

    #[test]
    fn ephemeral_drop_oldest_with_gap() {
        let mut queue = EphemeralQueue::with_capacity(3);
        for n in 0..5 {
            queue.push(n);
        }
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.dropped_total(), 2);
        assert_eq!(queue.take_gap(), Some(Gap { dropped: 2 }));
        assert_eq!(queue.take_gap(), None);
        assert_eq!(queue.pop(), Some(2));
        assert_eq!(queue.pop(), Some(3));
        assert_eq!(queue.pop(), Some(4));
        assert_eq!(queue.pop(), None);
    }
}
