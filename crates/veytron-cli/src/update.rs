//! Side-by-side update and rollback (Baseline v3.2,
//! `docs/07-product/packaging-and-update.md` sections 4-5).
//!
//! Layout under the install root:
//!
//! ```text
//! <root>/versions/<version>/veytron[.exe]   immutable per-version binary
//! <root>/current.json                       active-version pointer
//! ```
//!
//! An update never replaces a running binary: the new version lands in
//! its own directory, the pointer flips atomically (write temp file,
//! fsync, rename), and the previous version stays in place until the
//! new one passes its self-test. Rollback is a pointer flip back, not
//! a reinstall.
//!
//! Update metadata is TUF-lite: a monotonic sequence number, an expiry,
//! an anti-rollback version floor, and the artifact SHA-256. Replayed
//! (sequence not greater than the last applied), expired, below-floor,
//! unsigned or hash-mismatched metadata is refused before anything is
//! installed. The signature field must be present and name a pinned
//! signer; cryptographic verification against the offline release key
//! happens in the release pipeline (see `packaging/README.md`) — this
//! module refuses unsigned metadata but does not claim to verify the
//! signature itself, and says so in its log output.
//!
//! Database migrations follow expand/contract: expand migrations keep
//! the previous binary working on the new schema, so rollback stays a
//! pointer flip. Once a contract migration has been applied, rollback
//! to a binary that does not understand the contracted schema is
//! refused by [`check_rollback_compat`] unless the caller explicitly
//! accepts restoring the pre-migration backup (with its data-loss
//! window).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Update/rollback failures. Every refusal is explicit; nothing is
/// silently downgraded.
#[derive(Debug, Error)]
pub enum UpdateError {
    /// Filesystem failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// Metadata or pointer file is not valid JSON / fields.
    #[error("invalid update data: {0}")]
    Invalid(String),
    /// Metadata sequence is not greater than the last applied one
    /// (replayed or stale update).
    #[error("replayed update metadata: sequence {offered} is not greater than applied {applied}")]
    Replayed {
        /// Sequence in the offered metadata.
        offered: u64,
        /// Sequence already applied.
        applied: u64,
    },
    /// Metadata expiry has passed.
    #[error("update metadata expired at {expires_at_unix} (now {now_unix})")]
    Expired {
        /// Metadata expiry, unix seconds.
        expires_at_unix: i64,
        /// Current time, unix seconds.
        now_unix: i64,
    },
    /// Offered/target version is below the anti-rollback floor.
    #[error("version {version} is below the anti-rollback floor {floor}")]
    BelowFloor {
        /// Refused version.
        version: String,
        /// Active floor.
        floor: String,
    },
    /// Metadata carries no signature or an unpinned signer.
    #[error("unsigned update metadata refused (signer: {0})")]
    Unsigned(String),
    /// Artifact bytes do not match the metadata hash.
    #[error("artifact hash mismatch: metadata {expected}, actual {actual}")]
    HashMismatch {
        /// Hash from metadata.
        expected: String,
        /// Hash of the artifact on disk.
        actual: String,
    },
    /// Rollback would cross a contract migration the target binary
    /// cannot read.
    #[error(
        "rollback refused: database schema {db_schema} exceeds target binary max schema \
         {target_max_schema} after a contract migration; restoring the pre-migration \
         backup would lose data written since"
    )]
    ContractMigration {
        /// Current database schema version.
        db_schema: i64,
        /// Highest schema the rollback target understands.
        target_max_schema: i64,
    },
    /// No previous version recorded / nothing installed.
    #[error("no {0} version recorded")]
    NoVersion(&'static str),
    /// Installed binary failed its self-test; pointer was restored.
    #[error("self-test failed for version {version}: {detail}; rolled back")]
    SelfTestFailed {
        /// Version that failed.
        version: String,
        /// What the self-test reported.
        detail: String,
    },
}

/// TUF-lite update metadata as published with a release.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateMetadata {
    /// Version being offered, e.g. `0.2.0`.
    pub version: String,
    /// Monotonic sequence; must exceed the last applied sequence.
    pub sequence: u64,
    /// Expiry, unix seconds. Expired metadata is refused.
    pub expires_at_unix: i64,
    /// Anti-rollback floor: no install or rollback below this version.
    pub floor_version: String,
    /// SHA-256 (hex) of the artifact binary.
    pub artifact_sha256: String,
    /// Signer identity; must be in the pinned signer list.
    pub signer: String,
    /// Detached signature over the metadata (verified by the release
    /// pipeline against the offline key; presence is required here).
    pub signature: String,
    /// Highest database schema this version understands.
    pub max_schema: i64,
    /// Whether installing this version applies a contract migration.
    #[serde(default)]
    pub contract_migration: bool,
}

/// The active-version pointer (`current.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstallState {
    /// Currently active version.
    pub current: String,
    /// Previous version kept for rollback, if any.
    pub previous: Option<String>,
    /// Last applied metadata sequence (anti-replay).
    pub applied_sequence: u64,
    /// Anti-rollback floor in force.
    pub floor_version: String,
    /// Highest database schema the current version understands.
    pub current_max_schema: i64,
    /// Highest database schema the previous version understands.
    pub previous_max_schema: Option<i64>,
    /// A contract migration has been applied since the previous
    /// version was active.
    #[serde(default)]
    pub contract_applied: bool,
}

/// Result of an install/rollback, with human-readable log lines.
#[derive(Debug, Clone)]
pub struct UpdateReport {
    /// State after the operation.
    pub state: InstallState,
    /// Log lines describing verification and the pointer flip.
    pub log: Vec<String>,
}

fn binary_name() -> &'static str {
    if cfg!(windows) {
        "veytron.exe"
    } else {
        "veytron"
    }
}

/// Directory holding one installed version.
#[must_use]
pub fn version_dir(root: &Path, version: &str) -> PathBuf {
    root.join("versions").join(version)
}

/// Path of the binary inside a version directory.
#[must_use]
pub fn version_binary(root: &Path, version: &str) -> PathBuf {
    version_dir(root, version).join(binary_name())
}

fn pointer_path(root: &Path) -> PathBuf {
    root.join("current.json")
}

/// Reads the install state, if any version has been installed.
///
/// # Errors
/// [`UpdateError::Invalid`] on a corrupt pointer file.
pub fn read_state(root: &Path) -> Result<Option<InstallState>, UpdateError> {
    let path = pointer_path(root);
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| UpdateError::Invalid(format!("current.json: {error}")))
}

/// Atomically replaces the pointer file (temp file + fsync + rename),
/// so a crash mid-flip leaves either the old or the new pointer.
fn write_state(root: &Path, state: &InstallState) -> Result<(), UpdateError> {
    std::fs::create_dir_all(root)?;
    let text = serde_json::to_string_pretty(state)
        .map_err(|error| UpdateError::Invalid(error.to_string()))?;
    let tmp = root.join("current.json.tmp");
    {
        use std::io::Write as _;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, pointer_path(root))?;
    #[cfg(unix)]
    {
        // Persist the rename itself.
        std::fs::File::open(root)?.sync_all()?;
    }
    Ok(())
}

fn parse_version(text: &str) -> Result<semver::Version, UpdateError> {
    semver::Version::parse(text)
        .map_err(|error| UpdateError::Invalid(format!("version {text:?}: {error}")))
}

/// SHA-256 hex of a file's bytes.
///
/// # Errors
/// [`UpdateError::Io`] when the file cannot be read.
pub fn sha256_file(path: &Path) -> Result<String, UpdateError> {
    let bytes = std::fs::read(path)?;
    Ok(hex::encode(Sha256::digest(&bytes)))
}

/// Verifies metadata against the current state and the artifact on
/// disk. Returns log lines; refuses replayed, expired, below-floor,
/// unsigned/unpinned or hash-mismatched updates.
///
/// # Errors
/// The specific [`UpdateError`] refusal.
pub fn verify_metadata(
    metadata: &UpdateMetadata,
    state: Option<&InstallState>,
    artifact: &Path,
    pinned_signers: &[&str],
    now_unix: i64,
) -> Result<Vec<String>, UpdateError> {
    let mut log = Vec::new();
    let version = parse_version(&metadata.version)?;
    let floor = parse_version(&metadata.floor_version)?;
    if version < floor {
        return Err(UpdateError::BelowFloor {
            version: metadata.version.clone(),
            floor: metadata.floor_version.clone(),
        });
    }
    if let Some(state) = state {
        if metadata.sequence <= state.applied_sequence {
            return Err(UpdateError::Replayed {
                offered: metadata.sequence,
                applied: state.applied_sequence,
            });
        }
        let active_floor = parse_version(&state.floor_version)?;
        if version < active_floor {
            return Err(UpdateError::BelowFloor {
                version: metadata.version.clone(),
                floor: state.floor_version.clone(),
            });
        }
    }
    if now_unix > metadata.expires_at_unix {
        return Err(UpdateError::Expired {
            expires_at_unix: metadata.expires_at_unix,
            now_unix,
        });
    }
    if metadata.signature.trim().is_empty() || !pinned_signers.contains(&metadata.signer.as_str()) {
        return Err(UpdateError::Unsigned(metadata.signer.clone()));
    }
    log.push(format!(
        "metadata signed by pinned signer {:?}; signature cryptography is verified \
         by the release pipeline, not re-verified here",
        metadata.signer
    ));
    let actual = sha256_file(artifact)?;
    if !actual.eq_ignore_ascii_case(&metadata.artifact_sha256) {
        return Err(UpdateError::HashMismatch {
            expected: metadata.artifact_sha256.clone(),
            actual,
        });
    }
    log.push(format!(
        "artifact sha256 verified: {}",
        metadata.artifact_sha256
    ));
    log.push(format!(
        "sequence {} accepted, expires {}, floor {}",
        metadata.sequence, metadata.expires_at_unix, metadata.floor_version
    ));
    Ok(log)
}

/// Expand/contract guard for rollback: allowed while only expand
/// migrations have run (the previous binary reads the new schema), or
/// when the target understands the current schema. Refused after a
/// contract migration the target cannot read, unless the caller
/// explicitly accepts the pre-migration-backup data-loss window.
///
/// # Errors
/// [`UpdateError::ContractMigration`] when refused.
pub fn check_rollback_compat(
    db_schema: i64,
    target_max_schema: i64,
    contract_applied: bool,
    accept_backup_restore: bool,
) -> Result<(), UpdateError> {
    if contract_applied && db_schema > target_max_schema && !accept_backup_restore {
        return Err(UpdateError::ContractMigration {
            db_schema,
            target_max_schema,
        });
    }
    Ok(())
}

/// Runs `<binary> --version` as the post-install self-test.
fn self_test(binary: &Path) -> Result<String, String> {
    let output = std::process::Command::new(binary)
        .arg("--version")
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(format!(
            "exit {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Installs `artifact` as `metadata.version` side by side with the
/// current version, flips the pointer, self-tests the new binary and
/// automatically flips back on self-test failure. The previous
/// version directory is never touched.
///
/// # Errors
/// Verification refusals, io failures, or
/// [`UpdateError::SelfTestFailed`] (pointer already restored).
pub fn install_update(
    root: &Path,
    artifact: &Path,
    metadata: &UpdateMetadata,
    pinned_signers: &[&str],
    now_unix: i64,
) -> Result<UpdateReport, UpdateError> {
    let prior = read_state(root)?;
    let mut log = verify_metadata(metadata, prior.as_ref(), artifact, pinned_signers, now_unix)?;

    let dir = version_dir(root, &metadata.version);
    std::fs::create_dir_all(&dir)?;
    let target = version_binary(root, &metadata.version);
    if target.exists() {
        // Immutable version dirs: identical content is a no-op,
        // different content under the same version is refused.
        let existing = sha256_file(&target)?;
        if !existing.eq_ignore_ascii_case(&metadata.artifact_sha256) {
            return Err(UpdateError::Invalid(format!(
                "version {} already installed with different content",
                metadata.version
            )));
        }
        log.push(format!(
            "version {} already present, identical",
            metadata.version
        ));
    } else {
        let staging = dir.join(format!("{}.staging", binary_name()));
        std::fs::copy(artifact, &staging)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&staging, &target)?;
        log.push(format!("installed side by side at {}", target.display()));
    }

    let new_state = InstallState {
        current: metadata.version.clone(),
        previous: prior.as_ref().map(|state| state.current.clone()),
        applied_sequence: metadata.sequence,
        floor_version: metadata.floor_version.clone(),
        current_max_schema: metadata.max_schema,
        previous_max_schema: prior.as_ref().map(|state| state.current_max_schema),
        contract_applied: metadata.contract_migration,
    };
    write_state(root, &new_state)?;
    log.push(format!(
        "pointer flipped: {} -> {} (previous kept for rollback)",
        prior
            .as_ref()
            .map_or("(none)", |state| state.current.as_str()),
        metadata.version
    ));

    match self_test(&target) {
        Ok(version_line) => {
            log.push(format!("self-test passed: {version_line}"));
            Ok(UpdateReport {
                state: new_state,
                log,
            })
        }
        Err(detail) => {
            // Automatic rollback: restore the prior pointer (or remove
            // it on a first install) and report honestly.
            match &prior {
                Some(state) => write_state(root, state)?,
                None => {
                    let _ = std::fs::remove_file(pointer_path(root));
                }
            }
            Err(UpdateError::SelfTestFailed {
                version: metadata.version.clone(),
                detail,
            })
        }
    }
}

/// Rolls back to the previous version by flipping the pointer.
/// Refused below the anti-rollback floor and across a contract
/// migration the target cannot read (unless the caller accepts the
/// backup-restore data-loss window). The version rolled back from
/// becomes the new "previous", so rollback is itself reversible.
///
/// # Errors
/// [`UpdateError::NoVersion`], [`UpdateError::BelowFloor`],
/// [`UpdateError::ContractMigration`] or io failures.
pub fn rollback(
    root: &Path,
    db_schema: i64,
    accept_backup_restore: bool,
) -> Result<UpdateReport, UpdateError> {
    let state = read_state(root)?.ok_or(UpdateError::NoVersion("installed"))?;
    let target = state
        .previous
        .clone()
        .ok_or(UpdateError::NoVersion("previous"))?;
    if parse_version(&target)? < parse_version(&state.floor_version)? {
        return Err(UpdateError::BelowFloor {
            version: target,
            floor: state.floor_version.clone(),
        });
    }
    let target_max_schema = state
        .previous_max_schema
        .unwrap_or(state.current_max_schema);
    check_rollback_compat(
        db_schema,
        target_max_schema,
        state.contract_applied,
        accept_backup_restore,
    )?;
    let binary = version_binary(root, &target);
    if !binary.exists() {
        return Err(UpdateError::Invalid(format!(
            "previous version binary missing at {}",
            binary.display()
        )));
    }
    let version_line = self_test(&binary).map_err(|detail| UpdateError::SelfTestFailed {
        version: target.clone(),
        detail,
    })?;
    let new_state = InstallState {
        current: target.clone(),
        previous: Some(state.current.clone()),
        applied_sequence: state.applied_sequence,
        floor_version: state.floor_version.clone(),
        current_max_schema: target_max_schema,
        previous_max_schema: Some(state.current_max_schema),
        contract_applied: false,
    };
    write_state(root, &new_state)?;
    Ok(UpdateReport {
        log: vec![
            format!("self-test passed: {version_line}"),
            format!(
                "pointer flipped back: {} -> {target} (floor {} respected)",
                state.current, state.floor_version
            ),
        ],
        state: new_state,
    })
}
