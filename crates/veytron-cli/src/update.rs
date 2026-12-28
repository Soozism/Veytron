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
//! installed. The metadata carries a detached Ed25519 signature over
//! every other field (see [`UpdateMetadata::signing_payload`]) and this
//! module verifies it cryptographically against the release public key
//! pinned in the binary ([`PINNED_UPDATE_PUBLIC_KEY`],
//! `docs/06-security/supply-chain.md` section 6). The signer is never
//! taken from the metadata, the command line, or any other caller
//! input: metadata signed by any other key is refused, however it is
//! presented.
//!
//! Installing an update and rolling back are standing-authority
//! changes, so both additionally require an interactive terminal, an
//! explicit confirmation, and successful OS re-authentication
//! ([`UpdateGate`], `crate::reauth`), failing closed on any refusal
//! before the pointer moves.
//!
//! Verification is not a one-time check on a path that can change
//! under it: after the gate, the staged copy is hashed again against
//! the signed metadata before it is renamed into place, and the
//! installed binary is hashed again before the pointer flips and
//! its self-test executes it, so an artifact swapped after the
//! first verification is refused instead of installed. The pointer
//! file records the SHA-256 of the current and previous binaries as
//! installed; rollback re-hashes its target against that record
//! (before the gate and again before executing its self-test) and
//! refuses — fail-closed — when no hash was recorded or the bytes
//! no longer match, so a tampered previous version is never run.
//!
//! Ed25519 verification uses `ring`, deliberately: `ring` is
//! already in the dependency tree as the rustls crypto provider
//! (workspace `Cargo.toml`), so verification adds no new crate, no
//! new build script and no new audit surface, where a dedicated
//! Ed25519 crate would. Only the verification half is used — this
//! module never signs and never handles a private key; signing
//! stays with the offline release key. The key-injecting
//! `*_with_key` layer is crate-private (exposed to integration
//! tests only under the `test-support` feature), so no caller can
//! substitute a signer through the public API.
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
use veytron_runtime::Reauthenticator;

/// Ed25519 public key pinned in the binary for update-metadata
/// verification. This is the only key the production install path
/// accepts; there is no CLI flag, metadata field, or config value
/// that can substitute another signer.
///
/// PLACEHOLDER: the project has no production release key yet, so
/// this is a placeholder public key whose private half was generated
/// and discarded without ever being stored or printed. The release
/// owner must replace it with the production (offline root) public
/// key before any signed release ships. Until then no metadata can
/// verify against it, so every update install fails closed — which
/// is the intended state, not a bypass to work around. Key rotation
/// follows `docs/06-security/supply-chain.md` section 6 (bridging
/// release signed by the old key); the private key never enters
/// this repository.
pub const PINNED_UPDATE_PUBLIC_KEY: [u8; 32] = [
    0x2b, 0xd3, 0x91, 0x2f, 0x43, 0x04, 0x40, 0x0b, 0xd9, 0x52, 0x3c, 0xa3, 0x29, 0x68, 0x34, 0xfe,
    0x0b, 0x77, 0x9f, 0x37, 0x55, 0xcd, 0xd8, 0x07, 0xeb, 0xb4, 0x8a, 0x52, 0x05, 0x41, 0xf8, 0xb3,
];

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
    /// Metadata carries no signature at all.
    #[error("unsigned update metadata refused")]
    Unsigned,
    /// Signature is malformed or does not verify against the pinned
    /// update public key. The detail never contains key or signature
    /// bytes.
    #[error("update metadata signature refused: {0}")]
    BadSignature(String),
    /// Install/rollback was not explicitly confirmed on an
    /// interactive terminal.
    #[error("update refused: {0}")]
    NotConfirmed(String),
    /// OS re-authentication was refused, cancelled, unavailable, or
    /// timed out. Nothing was installed or flipped.
    #[error("update refused: OS re-authentication failed: {0}")]
    ReauthRefused(String),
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
    /// Rollback target has no install-time hash on record, or its
    /// bytes no longer match it. The target is never executed.
    #[error("rollback refused: {0}")]
    RollbackHashMismatch(String),
    /// Installed binary failed its self-test; pointer was restored.
    #[error("self-test failed for version {version}: {detail}; rolled back")]
    SelfTestFailed {
        /// Version that failed.
        version: String,
        /// What the self-test reported.
        detail: String,
    },
}

/// TUF-lite update metadata as published with a release. Unknown
/// fields are refused: metadata this binary does not fully
/// understand must not be acted on, and every field below except
/// `signature` itself is covered by the signature.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// Detached Ed25519 signature (hex, 64 bytes) over
    /// [`UpdateMetadata::signing_payload`], made by the offline
    /// release key whose public half is pinned in this binary.
    /// There is deliberately no signer-identity field: the pinned
    /// key is the only accepted signer.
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
    /// SHA-256 of the current binary as verified at install time.
    /// Recorded so a later rollback *to* this version can prove the
    /// bytes on disk are still the bytes that were installed.
    /// `default` so pointer files written before hashes were
    /// recorded still parse; a missing hash fails rollback closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_sha256: Option<String>,
    /// SHA-256 of the previous binary as verified when it was
    /// installed; rollback refuses when this is missing or the
    /// previous binary no longer matches it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_sha256: Option<String>,
}

impl UpdateMetadata {
    /// Canonical bytes the release key signs: a domain-separation
    /// magic followed by every metadata field except `signature`,
    /// strings length-prefixed and integers fixed-width little
    /// endian, so no two distinct metadata values share a payload
    /// and a signature cannot be replayed onto another document
    /// type. The release pipeline signs exactly these bytes; any
    /// field changed after signing fails verification.
    #[must_use]
    pub fn signing_payload(&self) -> Vec<u8> {
        fn push_field(payload: &mut Vec<u8>, bytes: &[u8]) {
            payload
                .extend_from_slice(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
            payload.extend_from_slice(bytes);
        }
        let mut payload = Vec::new();
        payload.extend_from_slice(b"veytron.update.metadata.v1\0");
        push_field(&mut payload, self.version.as_bytes());
        payload.extend_from_slice(&self.sequence.to_le_bytes());
        payload.extend_from_slice(&self.expires_at_unix.to_le_bytes());
        push_field(&mut payload, self.floor_version.as_bytes());
        push_field(&mut payload, self.artifact_sha256.as_bytes());
        payload.extend_from_slice(&self.max_schema.to_le_bytes());
        payload.push(u8::from(self.contract_migration));
        payload
    }
}

/// Authorization gate for update install and rollback: an
/// interactive terminal, an explicit user confirmation, and
/// successful OS re-authentication (`crate::reauth`: Windows Hello
/// or polkit), checked in that order and failing closed. The
/// re-authenticator is injected so tests use a fake; production
/// wiring passes the audited OS re-authenticator. `interactive`
/// must come from a real terminal check by the caller.
pub struct UpdateGate<'a> {
    interactive: bool,
    confirmed: bool,
    reauth: &'a dyn Reauthenticator,
}

impl<'a> UpdateGate<'a> {
    /// Gate over the caller's terminal state, confirmation, and
    /// re-authenticator.
    #[must_use]
    pub fn new(interactive: bool, confirmed: bool, reauth: &'a dyn Reauthenticator) -> Self {
        Self {
            interactive,
            confirmed,
            reauth,
        }
    }

    /// Runs the gate for `reason`, returning the OS verification
    /// method name on success. Confirmation is checked before the
    /// OS prompt so an unconfirmed request never prompts, and any
    /// refusal (non-interactive, unconfirmed, cancelled,
    /// unavailable, timed out) is an error the caller must not
    /// proceed past.
    fn authorize(&self, reason: &str) -> Result<String, UpdateError> {
        if !self.interactive {
            return Err(UpdateError::NotConfirmed(
                "update install and rollback require an interactive terminal".to_owned(),
            ));
        }
        if !self.confirmed {
            return Err(UpdateError::NotConfirmed(
                "not confirmed; review the update and re-run with --confirm".to_owned(),
            ));
        }
        self.reauth
            .reauthenticate(reason)
            .map(|proof| proof.method)
            .map_err(|error| UpdateError::ReauthRefused(error.to_string()))
    }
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
/// disk, with the signature checked against the public key pinned
/// in this binary ([`PINNED_UPDATE_PUBLIC_KEY`]). This is the only
/// verification the production CLI path uses. Returns log lines;
/// refuses replayed, expired, below-floor, unsigned, badly signed
/// or hash-mismatched updates.
///
/// # Errors
/// The specific [`UpdateError`] refusal.
pub fn verify_metadata(
    metadata: &UpdateMetadata,
    state: Option<&InstallState>,
    artifact: &Path,
    now_unix: i64,
) -> Result<Vec<String>, UpdateError> {
    verify_metadata_with_key(
        metadata,
        state,
        artifact,
        &PINNED_UPDATE_PUBLIC_KEY,
        now_unix,
    )
}

/// [`verify_metadata`] against an explicitly pinned key: the
/// crate-private layer the production entry point binds to
/// [`PINNED_UPDATE_PUBLIC_KEY`]. It is not public API, so no caller
/// can supply a signer; integration tests reach it only through
/// the `test-support` feature wrapper below.
fn verify_metadata_with_key(
    metadata: &UpdateMetadata,
    state: Option<&InstallState>,
    artifact: &Path,
    pinned_public_key: &[u8; 32],
    now_unix: i64,
) -> Result<Vec<String>, UpdateError> {
    let mut log = Vec::new();
    if metadata.sequence == 0 {
        return Err(UpdateError::Invalid(
            "metadata sequence must be at least 1".to_owned(),
        ));
    }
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
    verify_signature(metadata, pinned_public_key)?;
    log.push("metadata Ed25519 signature verified against the pinned update public key".to_owned());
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

/// Test-only access to the key-injecting verification layer.
/// Compiled only under the `test-support` feature (enabled for this
/// crate's own integration tests via a dev-dependency); production
/// builds do not contain it.
///
/// # Errors
/// The specific [`UpdateError`] refusal.
#[cfg(feature = "test-support")]
pub fn verify_metadata_with_key_for_test(
    metadata: &UpdateMetadata,
    state: Option<&InstallState>,
    artifact: &Path,
    pinned_public_key: &[u8; 32],
    now_unix: i64,
) -> Result<Vec<String>, UpdateError> {
    verify_metadata_with_key(metadata, state, artifact, pinned_public_key, now_unix)
}

/// Cryptographic signature check: hex-decodes the detached
/// signature and verifies it over [`UpdateMetadata::signing_payload`]
/// with the pinned Ed25519 public key. Empty, malformed, wrong-length
/// and non-verifying signatures are all refused; no key or signature
/// bytes appear in errors or logs.
fn verify_signature(
    metadata: &UpdateMetadata,
    pinned_public_key: &[u8; 32],
) -> Result<(), UpdateError> {
    let signature_hex = metadata.signature.trim();
    if signature_hex.is_empty() {
        return Err(UpdateError::Unsigned);
    }
    let signature = hex::decode(signature_hex)
        .map_err(|_| UpdateError::BadSignature("signature is not valid hex".to_owned()))?;
    if signature.len() != 64 {
        return Err(UpdateError::BadSignature(format!(
            "signature must be 64 bytes, got {}",
            signature.len()
        )));
    }
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, pinned_public_key)
        .verify(&metadata.signing_payload(), &signature)
        .map_err(|_| {
            UpdateError::BadSignature(
                "signature does not verify against the pinned update public key".to_owned(),
            )
        })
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
/// Retries briefly on `ETXTBSY`: the binary was written moments
/// earlier and a just-forked process may still hold it open for
/// writing, which must not fail an otherwise healthy install.
fn self_test(binary: &Path) -> Result<String, String> {
    let mut attempt = 0;
    let output = loop {
        match std::process::Command::new(binary).arg("--version").output() {
            Ok(output) => break output,
            Err(error) if error.raw_os_error() == Some(26) && attempt < 25 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => return Err(error.to_string()),
        }
    };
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
/// version directory is never touched. The metadata signature is
/// verified against the key pinned in this binary, and `gate`
/// (interactive confirmation + OS re-authentication) must pass
/// before anything is written.
///
/// # Errors
/// Verification or gate refusals, io failures, or
/// [`UpdateError::SelfTestFailed`] (pointer already restored).
pub fn install_update(
    root: &Path,
    artifact: &Path,
    metadata: &UpdateMetadata,
    now_unix: i64,
    gate: &UpdateGate<'_>,
) -> Result<UpdateReport, UpdateError> {
    install_update_with_key(
        root,
        artifact,
        metadata,
        &PINNED_UPDATE_PUBLIC_KEY,
        now_unix,
        gate,
    )
}

/// [`install_update`] against an explicitly pinned key: the
/// crate-private layer the production entry point binds to
/// [`PINNED_UPDATE_PUBLIC_KEY`]. Not public API; integration tests
/// reach it only through the `test-support` feature wrapper below.
///
/// # Errors
/// Verification or gate refusals, io failures, or
/// [`UpdateError::SelfTestFailed`] (pointer already restored).
fn install_update_with_key(
    root: &Path,
    artifact: &Path,
    metadata: &UpdateMetadata,
    pinned_public_key: &[u8; 32],
    now_unix: i64,
    gate: &UpdateGate<'_>,
) -> Result<UpdateReport, UpdateError> {
    let prior = read_state(root)?;
    let mut log = verify_metadata_with_key(
        metadata,
        prior.as_ref(),
        artifact,
        pinned_public_key,
        now_unix,
    )?;
    // Authenticate the metadata first so a forged update never
    // triggers an OS prompt, then require the user's confirmation
    // and OS re-authentication before any filesystem change.
    let method = gate.authorize(&format!(
        "install Veytron update {} (sequence {})",
        metadata.version, metadata.sequence
    ))?;
    log.push(format!(
        "install authorized: interactive confirmation + OS re-authentication ({method})"
    ));

    // TOCTOU guard: everything below re-hashes what is actually on
    // disk against the signed metadata. The artifact verified above
    // may have been swapped while the user was confirming /
    // re-authenticating; only bytes matching the signed hash may be
    // renamed into place, pointed at, or executed.
    let check_hash = |path: &Path, what: &str| -> Result<(), UpdateError> {
        let actual = sha256_file(path)?;
        if actual.eq_ignore_ascii_case(&metadata.artifact_sha256) {
            Ok(())
        } else {
            Err(UpdateError::HashMismatch {
                expected: format!(
                    "{} ({what} changed after verification)",
                    metadata.artifact_sha256
                ),
                actual,
            })
        }
    };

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
        // Re-hash the staged copy after the gate, before the rename:
        // a tampered artifact (swapped between verification and
        // copy) is refused here and never lands as the version
        // binary. The staging file is removed so a later retry
        // cannot pick it up.
        if let Err(error) = check_hash(&staging, "staged artifact") {
            let _ = std::fs::remove_file(&staging);
            return Err(error);
        }
        std::fs::rename(&staging, &target)?;
        log.push(format!("installed side by side at {}", target.display()));
    }

    // Final re-hash of the exact binary the pointer is about to
    // name and the self-test is about to execute (covers the
    // already-present path too).
    check_hash(&target, "installed binary")?;
    log.push("installed binary sha256 re-verified after the gate".to_owned());

    let new_state = InstallState {
        current: metadata.version.clone(),
        previous: prior.as_ref().map(|state| state.current.clone()),
        applied_sequence: metadata.sequence,
        floor_version: metadata.floor_version.clone(),
        current_max_schema: metadata.max_schema,
        previous_max_schema: prior.as_ref().map(|state| state.current_max_schema),
        contract_applied: metadata.contract_migration,
        current_sha256: Some(metadata.artifact_sha256.to_ascii_lowercase()),
        previous_sha256: prior
            .as_ref()
            .and_then(|state| state.current_sha256.clone()),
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

/// Test-only access to the key-injecting install layer. Compiled
/// only under the `test-support` feature; production builds do not
/// contain it.
///
/// # Errors
/// Verification or gate refusals, io failures, or
/// [`UpdateError::SelfTestFailed`] (pointer already restored).
#[cfg(feature = "test-support")]
pub fn install_update_with_key_for_test(
    root: &Path,
    artifact: &Path,
    metadata: &UpdateMetadata,
    pinned_public_key: &[u8; 32],
    now_unix: i64,
    gate: &UpdateGate<'_>,
) -> Result<UpdateReport, UpdateError> {
    install_update_with_key(root, artifact, metadata, pinned_public_key, now_unix, gate)
}

/// Rolls back to the previous version by flipping the pointer.
/// Refused below the anti-rollback floor and across a contract
/// migration the target cannot read (unless the caller accepts the
/// backup-restore data-loss window). `gate` (interactive
/// confirmation + OS re-authentication) must pass before the
/// pointer moves. The version rolled back from becomes the new
/// "previous", so rollback is itself reversible.
///
/// # Errors
/// [`UpdateError::NoVersion`], [`UpdateError::BelowFloor`],
/// [`UpdateError::ContractMigration`], gate refusals, or io
/// failures.
pub fn rollback(
    root: &Path,
    db_schema: i64,
    accept_backup_restore: bool,
    gate: &UpdateGate<'_>,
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
    // The rollback target must be byte-identical to what was
    // verified when it was installed. No recorded hash (pointer
    // written before hashes were recorded) or a mismatch refuses
    // the rollback before any prompt and before the target is
    // executed for its self-test: fail closed, never run
    // unverified bytes as the "previous version".
    let check_target_hash = |when: &str| -> Result<String, UpdateError> {
        let Some(expected) = &state.previous_sha256 else {
            return Err(UpdateError::RollbackHashMismatch(format!(
                "no install-time sha256 recorded for previous version {target};                  refusing to roll back to unverified bytes"
            )));
        };
        let actual = sha256_file(&binary)?;
        if actual.eq_ignore_ascii_case(expected) {
            Ok(expected.clone())
        } else {
            Err(UpdateError::RollbackHashMismatch(format!(
                "previous version {target} sha256 mismatch {when}: recorded {expected},                  actual {actual}; refusing to execute tampered bytes"
            )))
        }
    };
    let target_sha256 = check_target_hash("before authorization")?;
    // All refusal checks that do not need the user run first; then
    // confirmation + OS re-authentication gate the flip itself.
    let method = gate.authorize(&format!(
        "roll back Veytron {} to {}",
        state.current, target
    ))?;
    // Re-hash after the gate, immediately before executing the
    // target's self-test, so a swap during confirmation is caught.
    check_target_hash("after authorization")?;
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
        current_sha256: Some(target_sha256),
        previous_sha256: state.current_sha256.clone(),
    };
    write_state(root, &new_state)?;
    Ok(UpdateReport {
        log: vec![
            format!(
                "rollback authorized: interactive confirmation + OS re-authentication ({method})"
            ),
            "previous binary sha256 verified against the install-time record".to_owned(),
            format!("self-test passed: {version_line}"),
            format!(
                "pointer flipped back: {} -> {target} (floor {} respected)",
                state.current, state.floor_version
            ),
        ],
        state: new_state,
    })
}
