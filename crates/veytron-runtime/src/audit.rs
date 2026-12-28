//! Tamper-evident audit hash chain.
//!
//! Each entry hashes the previous entry's hash together with its own
//! canonical fields. This is tamper-evidence, not uneditability: a local
//! attacker can rewrite the whole chain, which is why signed checkpoints
//! anchored outside the database are layered on top
//! (`veytron_cli::audit_checkpoint`).

use sha2::{Digest, Sha256};
use thiserror::Error;

/// Hash of the virtual genesis entry (all zero bytes, hex).
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// One audit entry. `hash` is computed over `prev_hash` and the canonical
/// encoding of the remaining fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    /// Monotonic sequence number, starting at 1.
    pub seq: u64,
    /// Unix timestamp in milliseconds.
    pub at_unix_ms: i64,
    /// Event kind, e.g. `execution.intent`, `policy.decision`.
    pub kind: String,
    /// Correlation id tying the entry to an execution chain.
    pub correlation_id: String,
    /// Canonical JSON detail payload (no secrets, ever).
    pub detail_json: String,
    /// Hash of the previous entry, or [`GENESIS_HASH`] for the first.
    pub prev_hash: String,
    /// This entry's hash.
    pub hash: String,
}

impl AuditEntry {
    /// Creates an entry chained onto `prev_hash`, computing its hash.
    #[must_use]
    pub fn new(
        seq: u64,
        at_unix_ms: i64,
        kind: String,
        correlation_id: String,
        detail_json: String,
        prev_hash: String,
    ) -> Self {
        let hash = compute_hash(
            seq,
            at_unix_ms,
            &kind,
            &correlation_id,
            &detail_json,
            &prev_hash,
        );
        Self {
            seq,
            at_unix_ms,
            kind,
            correlation_id,
            detail_json,
            prev_hash,
            hash,
        }
    }
}

fn compute_hash(
    seq: u64,
    at_unix_ms: i64,
    kind: &str,
    correlation_id: &str,
    detail_json: &str,
    prev_hash: &str,
) -> String {
    let mut hasher = Sha256::new();
    // Length-prefixed fields prevent ambiguity between adjacent fields.
    for field in [
        prev_hash.as_bytes(),
        &seq.to_be_bytes(),
        &at_unix_ms.to_be_bytes(),
        kind.as_bytes(),
        correlation_id.as_bytes(),
        detail_json.as_bytes(),
    ] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field);
    }
    hex::encode(hasher.finalize())
}

/// Audit chain verification failures.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AuditError {
    /// An entry's stored hash does not match its contents.
    #[error("audit entry {seq} hash mismatch (tampered or corrupted)")]
    HashMismatch {
        /// Sequence number of the bad entry.
        seq: u64,
    },
    /// An entry does not link to its predecessor.
    #[error("audit entry {seq} does not chain to previous entry")]
    BrokenLink {
        /// Sequence number of the bad entry.
        seq: u64,
    },
    /// Sequence numbers are not strictly increasing by 1.
    #[error("audit sequence gap at {seq}")]
    SequenceGap {
        /// Sequence number where the gap was found.
        seq: u64,
    },
}

/// Verifies a full chain from genesis.
///
/// # Errors
/// The first [`AuditError`] encountered, in sequence order.
pub fn verify_chain(entries: &[AuditEntry]) -> Result<(), AuditError> {
    let mut expected_prev = GENESIS_HASH.to_owned();
    for (index, entry) in entries.iter().enumerate() {
        let expected_seq = index as u64 + 1;
        if entry.seq != expected_seq {
            return Err(AuditError::SequenceGap { seq: entry.seq });
        }
        if entry.prev_hash != expected_prev {
            return Err(AuditError::BrokenLink { seq: entry.seq });
        }
        let recomputed = compute_hash(
            entry.seq,
            entry.at_unix_ms,
            &entry.kind,
            &entry.correlation_id,
            &entry.detail_json,
            &entry.prev_hash,
        );
        if recomputed != entry.hash {
            return Err(AuditError::HashMismatch { seq: entry.seq });
        }
        expected_prev.clone_from(&entry.hash);
    }
    Ok(())
}
