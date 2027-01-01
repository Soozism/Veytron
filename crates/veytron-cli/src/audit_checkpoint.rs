//! Signed audit checkpoints (threat-model §9, T14).
//!
//! The hash chain alone is tamper-evident against edits but not
//! against tail truncation or a full rewrite: both produce a shorter
//! or different chain that still verifies internally. A checkpoint
//! anchors the chain head outside the database: an Ed25519 signature
//! over `(seq, head_hash, entry_count, created_at)` stored in an
//! anchor file next to the database, with a copy of every checkpoint
//! kept in the `audit_checkpoints` table for forensics.
//!
//! Key storage design (documented deviation from the threat model's
//! "anchor in keychain" sketch): the device key is a user-only file
//! (`audit-checkpoint.key`, mode 0600 on Unix) in the data directory,
//! not the OS keychain. The daemon must sign unattended (startup,
//! periodic, shutdown, and after every audit append), and a locked or
//! absent Secret Service / keychain would either block signing or
//! force a silent fallback — both worse than an explicit file. The
//! data directory is already outside every path grant (granting it is
//! refused), so sandboxed tools cannot read the key or rewrite the
//! anchor; an attacker with write access to the whole data directory
//! is same-user malware, which the threat model (§10) puts out of
//! scope. What this does catch, fail-closed in
//! [`verify_audit`]: middle-entry tampering, tail truncation,
//! database-only rewrite, anchor deletion, and a checkpoint that is
//! behind the head (interrupted checkpoint or truncation to an older
//! head). It is tamper-evidence, never "uneditable".
//!
//! Checkpoint points: every [`Store::append_audit`] commit (the
//! anchor always covers the head), after the transactional
//! audit-writing mutations in `app` (policy/path-grant changes), at
//! daemon startup (after verification) and shutdown, periodically in
//! the daemon loop (covers appends by other processes), and manually
//! via `veytron audit checkpoint` (interactive + confirm +
//! re-authentication, because it blesses the current head).
//! Trust-on-first-use: the first checkpoint on a pre-existing chain
//! anchors whatever head exists then; `audit verify` before that
//! point fails closed with guidance instead of blessing it silently.

use std::path::{Path, PathBuf};

use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use veytron_runtime::{GENESIS_HASH, verify_chain};

use crate::store::{LOCAL_DEVICE, LOCAL_OWNER, Store, StoreError, now_unix_ms};

/// Key file name inside the data directory.
pub const KEY_FILE: &str = "audit-checkpoint.key";
/// Anchor file name inside the data directory.
pub const ANCHOR_FILE: &str = "audit-checkpoint.anchor.json";
const DOMAIN: &str = "veytron-audit-checkpoint-v1";

/// Checkpoint/verification failures. Every variant is a refusal:
/// verification never downgrades to "probably fine".
#[derive(Debug, Error)]
pub enum CheckpointError {
    /// Store failure.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Filesystem failure reading/writing key or anchor.
    #[error("audit checkpoint io: {0}")]
    Io(#[from] std::io::Error),
    /// The chain itself does not verify (middle tamper, gap, relink).
    #[error("audit chain invalid: {0}")]
    ChainInvalid(String),
    /// Entries exist but no anchor file: deleted anchor, or a chain
    /// that predates checkpoints and was never anchored.
    #[error(
        "audit checkpoint anchor missing for {entries} entries: \
         possible tail truncation or unanchored legacy chain; \
         investigate, then run `veytron audit checkpoint --confirm` \
         interactively to anchor the current head"
    )]
    AnchorMissing {
        /// Number of audit entries present.
        entries: usize,
    },
    /// Anchor signature does not verify, or its key does not match
    /// the key pinned by the earliest stored checkpoint.
    #[error("audit checkpoint anchor signature invalid: {0}")]
    BadSignature(String),
    /// Anchor head does not match the chain at that sequence, or the
    /// anchor is behind/ahead of the head: truncation or rewrite.
    #[error(
        "audit checkpoint mismatch: anchor covers seq {anchor_seq}, \
         chain head is seq {head_seq} (possible tail truncation or rewrite)"
    )]
    HeadMismatch {
        /// Sequence covered by the anchor.
        anchor_seq: u64,
        /// Current chain head sequence.
        head_seq: u64,
    },
    /// Key file exists but cannot be parsed; never silently replaced
    /// (a fresh key would bless a rewritten chain).
    #[error("audit checkpoint key unusable: {0}")]
    BadKey(String),
}

/// One signed checkpoint (anchor file content and table row).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditCheckpoint {
    /// Schema version of the anchor file.
    pub schema_version: u32,
    /// Sequence number of the anchored head entry (0 = genesis).
    pub seq: u64,
    /// Hash of the anchored head entry ([`GENESIS_HASH`] at seq 0).
    pub head_hash: String,
    /// Entry count at checkpoint time (equals `seq` for a gapless
    /// chain; stored explicitly so a gap is visible in the anchor).
    pub entry_count: u64,
    /// Checkpoint creation time, unix milliseconds.
    pub created_at_unix_ms: i64,
    /// Hex Ed25519 public key that signed this checkpoint.
    pub public_key_hex: String,
    /// Hex Ed25519 signature over [`AuditCheckpoint::signing_payload`].
    pub signature_hex: String,
}

impl AuditCheckpoint {
    fn signing_payload(&self) -> Vec<u8> {
        let mut payload = Vec::new();
        for field in [
            DOMAIN.as_bytes(),
            &self.seq.to_be_bytes(),
            self.head_hash.as_bytes(),
            &self.entry_count.to_be_bytes(),
            &self.created_at_unix_ms.to_be_bytes(),
            self.public_key_hex.as_bytes(),
        ] {
            payload.extend_from_slice(&(field.len() as u64).to_be_bytes());
            payload.extend_from_slice(field);
        }
        payload
    }

    fn verify_signature(&self) -> Result<(), CheckpointError> {
        let public_key = hex::decode(&self.public_key_hex)
            .map_err(|_| CheckpointError::BadSignature("public key is not hex".into()))?;
        let signature = hex::decode(&self.signature_hex)
            .map_err(|_| CheckpointError::BadSignature("signature is not hex".into()))?;
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &public_key)
            .verify(&self.signing_payload(), &signature)
            .map_err(|_| {
                CheckpointError::BadSignature(
                    "signature does not verify against the anchored public key".into(),
                )
            })
    }
}

/// Successful verification summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditVerification {
    /// Entries verified.
    pub entries: usize,
    /// Head sequence (0 when empty).
    pub head_seq: u64,
    /// Head hash.
    pub head_hash: String,
    /// Sequence covered by the signed anchor, when one exists.
    pub checkpoint_seq: Option<u64>,
    /// Anchored public key fingerprint (first 16 hex chars), when an
    /// anchor exists. Never key material.
    pub key_fingerprint: Option<String>,
}

fn key_path(data_dir: &Path) -> PathBuf {
    data_dir.join(KEY_FILE)
}

fn anchor_path(data_dir: &Path) -> PathBuf {
    data_dir.join(ANCHOR_FILE)
}

/// Writes `contents` to `path` user-only: create/truncate with mode
/// 0600 on Unix (set before writing so the secret is never briefly
/// world-readable), fsync before returning.
fn write_user_only(path: &Path, contents: &[u8]) -> Result<(), CheckpointError> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // An existing file keeps its old mode through truncate;
        // tighten explicitly.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

/// Atomically replaces the anchor: write a user-only temp file in the
/// same directory, fsync, rename over the anchor, fsync the directory
/// (Unix) so a crash cannot leave a torn or missing anchor behind a
/// committed append without detection (a missing anchor fails closed).
fn write_anchor(data_dir: &Path, checkpoint: &AuditCheckpoint) -> Result<(), CheckpointError> {
    let tmp = data_dir.join(format!("{ANCHOR_FILE}.tmp-{}", std::process::id()));
    let json = serde_json::to_string_pretty(checkpoint)
        .map_err(|e| CheckpointError::BadSignature(e.to_string()))?;
    write_user_only(&tmp, json.as_bytes())?;
    std::fs::rename(&tmp, anchor_path(data_dir))?;
    #[cfg(unix)]
    {
        std::fs::File::open(data_dir)?.sync_all()?;
    }
    Ok(())
}

/// Loads the device key, creating it on first use (trust-on-first-use;
/// see module docs). An existing but unparseable key is an error,
/// never a silent regeneration.
fn load_or_create_key(data_dir: &Path) -> Result<Ed25519KeyPair, CheckpointError> {
    let path = key_path(data_dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let pkcs8 = hex::decode(text.trim())
                .map_err(|_| CheckpointError::BadKey("key file is not hex".into()))?;
            Ed25519KeyPair::from_pkcs8(&pkcs8)
                .map_err(|_| CheckpointError::BadKey("key file is not a valid Ed25519 key".into()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(data_dir)?;
            let rng = SystemRandom::new();
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
                .map_err(|_| CheckpointError::BadKey("key generation failed".into()))?;
            // create_new via write to a fresh path: if another process
            // won the race, load theirs instead of overwriting (two
            // keys would split the anchor history).
            match write_new_user_only(&path, hex::encode(pkcs8.as_ref()).as_bytes()) {
                Ok(()) => Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
                    .map_err(|_| CheckpointError::BadKey("generated key unusable".into())),
                Err(CheckpointError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    load_or_create_key(data_dir)
                }
                Err(other) => Err(other),
            }
        }
        Err(error) => Err(CheckpointError::Io(error)),
    }
}

fn write_new_user_only(path: &Path, contents: &[u8]) -> Result<(), CheckpointError> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

/// Reads the anchor file, if present. A present but unparseable
/// anchor is a signature failure, not "missing".
fn read_anchor(data_dir: &Path) -> Result<Option<AuditCheckpoint>, CheckpointError> {
    match std::fs::read_to_string(anchor_path(data_dir)) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| CheckpointError::BadSignature(format!("anchor unparseable: {e}"))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(CheckpointError::Io(error)),
    }
}

/// Whether an anchor file exists (daemon startup decides between
/// verify-then-run and trust-on-first-use initialization).
#[must_use]
pub fn anchor_exists(data_dir: &Path) -> bool {
    anchor_path(data_dir).exists()
}

/// Signs a checkpoint over the store's current head, records it in
/// `audit_checkpoints`, and atomically replaces the anchor file.
/// Called after every audit append commit and at the defined points
/// in the module docs. In-memory stores (no data dir) are skipped by
/// callers; this function always writes.
///
/// # Errors
/// [`CheckpointError`] when the key, database row, or anchor write
/// fails; callers fail closed rather than continue unanchored.
pub fn checkpoint_now(store: &Store, data_dir: &Path) -> Result<AuditCheckpoint, CheckpointError> {
    let (seq, head_hash): (i64, String) = store
        .conn
        .query_row(
            "SELECT seq, hash FROM audit_log ORDER BY seq DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from)?
        .unwrap_or((0, GENESIS_HASH.to_owned()));
    let seq = u64::try_from(seq).unwrap_or(0);
    let key = load_or_create_key(data_dir)?;
    let mut checkpoint = AuditCheckpoint {
        schema_version: 1,
        seq,
        head_hash,
        entry_count: seq,
        created_at_unix_ms: now_unix_ms(),
        public_key_hex: hex::encode(key.public_key().as_ref()),
        signature_hex: String::new(),
    };
    checkpoint.signature_hex = hex::encode(key.sign(&checkpoint.signing_payload()).as_ref());
    store
        .conn
        .execute(
            "INSERT INTO audit_checkpoints(seq, head_hash, entry_count, created_at_unix_ms,
                public_key_hex, signature_hex, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                i64::try_from(checkpoint.seq).unwrap_or(i64::MAX),
                checkpoint.head_hash,
                i64::try_from(checkpoint.entry_count).unwrap_or(i64::MAX),
                checkpoint.created_at_unix_ms,
                checkpoint.public_key_hex,
                checkpoint.signature_hex,
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )
        .map_err(StoreError::from)?;
    write_anchor(data_dir, &checkpoint)?;
    Ok(checkpoint)
}

/// Verifies the full chain plus the signed anchor, fail-closed:
/// chain errors, a missing anchor over a non-empty chain, a bad
/// signature, a key that does not match the earliest stored
/// checkpoint, or an anchor that does not cover exactly the current
/// head all refuse. An empty chain with no anchor (fresh install)
/// verifies as genesis.
///
/// # Errors
/// The first [`CheckpointError`] encountered.
pub fn verify_audit(store: &Store, data_dir: &Path) -> Result<AuditVerification, CheckpointError> {
    let entries = store.audit_entries()?;
    verify_chain(&entries).map_err(|e| CheckpointError::ChainInvalid(e.to_string()))?;
    let head_seq = entries.last().map_or(0, |entry| entry.seq);
    let head_hash = entries
        .last()
        .map_or_else(|| GENESIS_HASH.to_owned(), |entry| entry.hash.clone());
    let anchor = read_anchor(data_dir)?;
    let Some(anchor) = anchor else {
        if entries.is_empty() {
            return Ok(AuditVerification {
                entries: 0,
                head_seq: 0,
                head_hash,
                checkpoint_seq: None,
                key_fingerprint: None,
            });
        }
        return Err(CheckpointError::AnchorMissing {
            entries: entries.len(),
        });
    };
    anchor.verify_signature()?;
    // Pin the key: the earliest stored checkpoint fixes which key may
    // anchor this chain, so replacing key+anchor alone is detected.
    let pinned_key: Option<String> = store
        .conn
        .query_row(
            "SELECT public_key_hex FROM audit_checkpoints ORDER BY id ASC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if let Some(pinned) = pinned_key
        && pinned != anchor.public_key_hex
    {
        return Err(CheckpointError::BadSignature(
            "anchor key does not match the key pinned by the earliest checkpoint".into(),
        ));
    }
    if anchor.seq != head_seq || anchor.head_hash != head_hash || anchor.entry_count != head_seq {
        return Err(CheckpointError::HeadMismatch {
            anchor_seq: anchor.seq,
            head_seq,
        });
    }
    Ok(AuditVerification {
        entries: entries.len(),
        head_seq,
        head_hash,
        checkpoint_seq: Some(anchor.seq),
        key_fingerprint: Some(anchor.public_key_hex.chars().take(16).collect()),
    })
}
