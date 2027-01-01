#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Side-by-side update and rollback: versioned directories, atomic
//! pointer flip, TUF-lite metadata refusal (replay, expiry, floor,
//! unsigned, tampered), Ed25519 signature verification against the
//! pinned update key, interactive-confirm + OS re-authentication
//! gating, expand/contract migration guard, self-test failure
//! auto-rollback. Fixture "binaries" are shell scripts that answer
//! `--version`; on Windows the same flow uses the real exe
//! (self-test only), so script fixtures are unix-only.
//!
//! Signing uses a test-only keypair built inside the test and
//! injected through the crate-private `*_with_key` layer, exposed
//! to these tests only via the `test-support` feature; the
//! production path accepts only the key pinned in the binary,
//! which no test key can satisfy (asserted below).

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ring::signature::{Ed25519KeyPair, KeyPair as _};
use veytron_cli::update::{
    UpdateError, UpdateGate, UpdateMetadata, check_rollback_compat, install_update,
    install_update_with_key_for_test as install_update_with_key, read_state, rollback, sha256_file,
    verify_metadata, verify_metadata_with_key_for_test as verify_metadata_with_key, version_binary,
};
use veytron_runtime::{AgentError, ReauthProof, Reauthenticator};

const NOW: i64 = 1_800_000_000;

/// One named field mutation for the tamper test.
type Mutation = (&'static str, Box<dyn Fn(&mut UpdateMetadata)>);

/// Test-only release keypair. The seed is a fixture constant, not a
/// secret: it signs nothing outside these tests, and the production
/// pinned key is a different key whose private half does not exist
/// in this repository.
fn release_keypair() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[7_u8; 32]).unwrap()
}

/// Test-only attacker keypair: a valid Ed25519 key that is not the
/// pinned one.
fn attacker_keypair() -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[9_u8; 32]).unwrap()
}

fn public_key(keypair: &Ed25519KeyPair) -> [u8; 32] {
    keypair.public_key().as_ref().try_into().unwrap()
}

/// Signs `metadata` in place with `keypair`, exactly as the release
/// pipeline would.
fn sign(metadata: &mut UpdateMetadata, keypair: &Ed25519KeyPair) {
    metadata.signature = hex::encode(keypair.sign(&metadata.signing_payload()).as_ref());
}

/// Fake OS re-authenticator: allows or denies, counting prompts so
/// tests can assert an unconfirmed request never prompts.
struct FakeReauth {
    allow: bool,
    prompts: AtomicUsize,
}

impl FakeReauth {
    fn allowing() -> Self {
        Self {
            allow: true,
            prompts: AtomicUsize::new(0),
        }
    }

    fn denying() -> Self {
        Self {
            allow: false,
            prompts: AtomicUsize::new(0),
        }
    }

    fn prompts(&self) -> usize {
        self.prompts.load(Ordering::SeqCst)
    }
}

impl Reauthenticator for FakeReauth {
    fn method_name(&self) -> &'static str {
        "fake"
    }

    fn reauthenticate(&self, _reason: &str) -> Result<ReauthProof, AgentError> {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        if self.allow {
            Ok(ReauthProof {
                method: "fake".to_owned(),
                verified_at_ms: 0,
            })
        } else {
            Err(AgentError::ReauthRequired(
                "fake: verification denied".to_owned(),
            ))
        }
    }
}

/// Gate as production wiring builds it after a real terminal check
/// and an explicit --confirm.
fn confirmed_gate(reauth: &FakeReauth) -> UpdateGate<'_> {
    UpdateGate::new(true, true, reauth)
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("veytron-update-{name}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes a fixture binary that prints `veytron <version>` and
/// optionally fails its self-test.
fn fixture_binary(dir: &Path, version: &str, healthy: bool) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join(format!("artifact-{version}"));
    let body = if healthy {
        format!("#!/bin/sh\necho \"veytron {version}\"\n")
    } else {
        "#!/bin/sh\necho broken >&2\nexit 1\n".to_owned()
    };
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Correctly signed metadata for `artifact`, as a release would
/// publish it.
fn metadata(artifact: &Path, version: &str, sequence: u64) -> UpdateMetadata {
    let mut metadata = UpdateMetadata {
        version: version.into(),
        sequence,
        expires_at_unix: NOW + 86_400,
        floor_version: "0.1.0".into(),
        artifact_sha256: sha256_file(artifact).unwrap(),
        signature: String::new(),
        max_schema: 7,
        contract_migration: false,
    };
    sign(&mut metadata, &release_keypair());
    metadata
}

fn install(
    root: &Path,
    artifact: &Path,
    metadata: &UpdateMetadata,
    reauth: &FakeReauth,
) -> Result<veytron_cli::update::UpdateReport, UpdateError> {
    install_update_with_key(
        root,
        artifact,
        metadata,
        &public_key(&release_keypair()),
        NOW,
        &confirmed_gate(reauth),
    )
}

#[test]
fn correctly_signed_metadata_is_accepted_and_installed() {
    let dir = temp_dir("signed-ok");
    let root = dir.join("install");
    let v1 = fixture_binary(&dir, "0.1.0", true);
    let signed = metadata(&v1, "0.1.0", 1);

    let log =
        verify_metadata_with_key(&signed, None, &v1, &public_key(&release_keypair()), NOW).unwrap();
    assert!(
        log.iter()
            .any(|line| line.contains("signature verified against the pinned"))
    );

    let reauth = FakeReauth::allowing();
    let report = install(&root, &v1, &signed, &reauth).unwrap();
    assert_eq!(report.state.current, "0.1.0");
    assert_eq!(reauth.prompts(), 1);
    assert!(
        report
            .log
            .iter()
            .any(|line| line.contains("OS re-authentication (fake)"))
    );
}

#[test]
fn metadata_signed_by_unpinned_key_is_refused() {
    let dir = temp_dir("unpinned");
    let root = dir.join("install");
    let v1 = fixture_binary(&dir, "0.1.0", true);
    // A perfectly formed signature, made by a key that is not the
    // pinned release key: the classic forged-update attempt.
    let mut forged = metadata(&v1, "0.1.0", 1);
    sign(&mut forged, &attacker_keypair());

    assert!(matches!(
        verify_metadata_with_key(&forged, None, &v1, &public_key(&release_keypair()), NOW),
        Err(UpdateError::BadSignature(_))
    ));
    let reauth = FakeReauth::allowing();
    assert!(matches!(
        install(&root, &v1, &forged, &reauth),
        Err(UpdateError::BadSignature(_))
    ));
    // Refused before any OS prompt and before anything is written.
    assert_eq!(reauth.prompts(), 0);
    assert!(read_state(&root).unwrap().is_none());
}

#[test]
fn production_path_rejects_metadata_signed_by_any_non_pinned_key() {
    // The production entry points take no key and no signer: even
    // the test release key (a real Ed25519 key) cannot install,
    // because only the key pinned in the binary is accepted. This
    // stays true until the owner pins the production key and signs
    // with its offline private half.
    let dir = temp_dir("production-pinned");
    let root = dir.join("install");
    let v1 = fixture_binary(&dir, "0.1.0", true);
    let signed_by_test_key = metadata(&v1, "0.1.0", 1);

    assert!(matches!(
        verify_metadata(&signed_by_test_key, None, &v1, NOW),
        Err(UpdateError::BadSignature(_))
    ));
    let reauth = FakeReauth::allowing();
    assert!(matches!(
        install_update(
            &root,
            &v1,
            &signed_by_test_key,
            NOW,
            &confirmed_gate(&reauth)
        ),
        Err(UpdateError::BadSignature(_))
    ));
    assert_eq!(reauth.prompts(), 0);
    assert!(read_state(&root).unwrap().is_none());
}

#[test]
fn tampering_any_signed_field_after_signing_is_refused() {
    let dir = temp_dir("tamper");
    let v1 = fixture_binary(&dir, "0.1.0", true);
    let signed = metadata(&v1, "0.2.0", 5);
    let pinned = public_key(&release_keypair());
    // Each mutation keeps the other checks (floor, expiry, replay
    // against no state) passing, so only the signature can refuse.
    let mutations: Vec<Mutation> = vec![
        ("version", Box::new(|m| m.version = "0.2.1".into())),
        ("sequence", Box::new(|m| m.sequence = 6)),
        ("expiry", Box::new(|m| m.expires_at_unix += 86_400)),
        ("floor", Box::new(|m| m.floor_version = "0.0.1".into())),
        (
            "artifact hash",
            Box::new(|m| m.artifact_sha256 = "0".repeat(64)),
        ),
        ("max schema", Box::new(|m| m.max_schema = 8)),
        ("contract flag", Box::new(|m| m.contract_migration = true)),
    ];
    for (field, mutate) in mutations {
        let mut tampered = signed.clone();
        mutate(&mut tampered);
        assert!(
            matches!(
                verify_metadata_with_key(&tampered, None, &v1, &pinned, NOW),
                Err(UpdateError::BadSignature(_))
            ),
            "tampered {field} must be refused"
        );
    }
}

#[test]
fn unsigned_or_malformed_signature_is_refused() {
    let dir = temp_dir("unsigned");
    let v1 = fixture_binary(&dir, "0.1.0", true);
    let pinned = public_key(&release_keypair());

    let mut unsigned = metadata(&v1, "0.1.0", 1);
    unsigned.signature = String::new();
    assert!(matches!(
        verify_metadata_with_key(&unsigned, None, &v1, &pinned, NOW),
        Err(UpdateError::Unsigned)
    ));

    for malformed in ["not-hex", "abcd", &"00".repeat(63), &"00".repeat(65)] {
        let mut metadata = metadata(&v1, "0.1.0", 1);
        metadata.signature = malformed.to_owned();
        assert!(
            matches!(
                verify_metadata_with_key(&metadata, None, &v1, &pinned, NOW),
                Err(UpdateError::BadSignature(_))
            ),
            "malformed signature {malformed:?} must be refused"
        );
    }
}

#[test]
fn replayed_or_stale_sequence_is_refused_even_when_correctly_signed() {
    let dir = temp_dir("replay");
    let root = dir.join("install");
    let reauth = FakeReauth::allowing();
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install(&root, &v1, &metadata(&v1, "0.1.0", 5), &reauth).unwrap();

    let v2 = fixture_binary(&dir, "0.2.0", true);
    // Replay of the applied sequence and an older sequence, both
    // carrying valid signatures from the pinned key.
    for sequence in [5, 4, 1] {
        assert!(
            matches!(
                install(&root, &v2, &metadata(&v2, "0.2.0", sequence), &reauth),
                Err(UpdateError::Replayed { .. })
            ),
            "sequence {sequence} must be refused as replayed"
        );
    }
    let state = read_state(&root).unwrap().unwrap();
    assert_eq!(state.current, "0.1.0");
    assert_eq!(state.applied_sequence, 5);
}

#[test]
fn expired_and_hash_mismatched_metadata_are_refused() {
    let dir = temp_dir("refuse");
    let root = dir.join("install");
    let reauth = FakeReauth::allowing();
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install(&root, &v1, &metadata(&v1, "0.1.0", 5), &reauth).unwrap();

    let v2 = fixture_binary(&dir, "0.2.0", true);
    // Expired, correctly signed over the expired timestamp.
    let mut expired = metadata(&v2, "0.2.0", 6);
    expired.expires_at_unix = NOW - 1;
    sign(&mut expired, &release_keypair());
    assert!(matches!(
        install(&root, &v2, &expired, &reauth),
        Err(UpdateError::Expired { .. })
    ));
    // Tampered artifact: bytes no longer match the signed hash.
    let good = metadata(&v2, "0.2.0", 6);
    std::fs::write(&v2, "#!/bin/sh\necho tampered\n").unwrap();
    assert!(matches!(
        install(&root, &v2, &good, &reauth),
        Err(UpdateError::HashMismatch { .. })
    ));
    // Nothing was installed or flipped by any refusal.
    let state = read_state(&root).unwrap().unwrap();
    assert_eq!(state.current, "0.1.0");
    assert_eq!(state.applied_sequence, 5);
}

#[test]
fn install_requires_interactive_confirmation_and_os_reauth() {
    let dir = temp_dir("install-gate");
    let root = dir.join("install");
    let v1 = fixture_binary(&dir, "0.1.0", true);
    let signed = metadata(&v1, "0.1.0", 1);
    let pinned = public_key(&release_keypair());

    // Non-interactive channel: refused, no OS prompt.
    let reauth = FakeReauth::allowing();
    assert!(matches!(
        install_update_with_key(
            &root,
            &v1,
            &signed,
            &pinned,
            NOW,
            &UpdateGate::new(false, true, &reauth)
        ),
        Err(UpdateError::NotConfirmed(_))
    ));
    assert_eq!(reauth.prompts(), 0);

    // Interactive but not confirmed: refused, still no OS prompt.
    assert!(matches!(
        install_update_with_key(
            &root,
            &v1,
            &signed,
            &pinned,
            NOW,
            &UpdateGate::new(true, false, &reauth)
        ),
        Err(UpdateError::NotConfirmed(_))
    ));
    assert_eq!(reauth.prompts(), 0);
    assert!(read_state(&root).unwrap().is_none());

    // Confirmed but OS re-authentication denied: refused, nothing
    // installed.
    let denying = FakeReauth::denying();
    assert!(matches!(
        install_update_with_key(&root, &v1, &signed, &pinned, NOW, &confirmed_gate(&denying)),
        Err(UpdateError::ReauthRefused(_))
    ));
    assert_eq!(denying.prompts(), 1);
    assert!(read_state(&root).unwrap().is_none());
    assert!(!version_binary(&root, "0.1.0").exists());
}

#[test]
fn rollback_requires_interactive_confirmation_and_os_reauth() {
    let dir = temp_dir("rollback-gate");
    let root = dir.join("install");
    let reauth = FakeReauth::allowing();
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install(&root, &v1, &metadata(&v1, "0.1.0", 1), &reauth).unwrap();
    let v2 = fixture_binary(&dir, "0.2.0", true);
    install(&root, &v2, &metadata(&v2, "0.2.0", 2), &reauth).unwrap();

    // Non-interactive and unconfirmed rollbacks are refused without
    // prompting; a denied OS verification is refused after it.
    let gate_reauth = FakeReauth::allowing();
    assert!(matches!(
        rollback(&root, 7, false, &UpdateGate::new(false, true, &gate_reauth)),
        Err(UpdateError::NotConfirmed(_))
    ));
    assert!(matches!(
        rollback(&root, 7, false, &UpdateGate::new(true, false, &gate_reauth)),
        Err(UpdateError::NotConfirmed(_))
    ));
    assert_eq!(gate_reauth.prompts(), 0);

    let denying = FakeReauth::denying();
    assert!(matches!(
        rollback(&root, 7, false, &confirmed_gate(&denying)),
        Err(UpdateError::ReauthRefused(_))
    ));
    assert_eq!(denying.prompts(), 1);
    // Pointer never moved.
    assert_eq!(read_state(&root).unwrap().unwrap().current, "0.2.0");

    // Confirmed + verified rollback succeeds.
    let report = rollback(&root, 7, false, &confirmed_gate(&reauth)).unwrap();
    assert_eq!(report.state.current, "0.1.0");
    assert!(
        report
            .log
            .iter()
            .any(|line| line.contains("OS re-authentication (fake)"))
    );
}

#[test]
fn update_flips_pointer_and_rollback_restores_previous() {
    let dir = temp_dir("flip");
    let root = dir.join("install");
    let reauth = FakeReauth::allowing();

    let v1 = fixture_binary(&dir, "0.1.0", true);
    let report = install(&root, &v1, &metadata(&v1, "0.1.0", 1), &reauth).unwrap();
    assert_eq!(report.state.current, "0.1.0");
    assert!(
        report
            .log
            .iter()
            .any(|line| line.contains("self-test passed"))
    );

    let v2 = fixture_binary(&dir, "0.2.0", true);
    let report = install(&root, &v2, &metadata(&v2, "0.2.0", 2), &reauth).unwrap();
    assert_eq!(report.state.current, "0.2.0");
    assert_eq!(report.state.previous.as_deref(), Some("0.1.0"));
    // Side by side: both version directories remain intact.
    assert!(version_binary(&root, "0.1.0").exists());
    assert!(version_binary(&root, "0.2.0").exists());

    let report = rollback(&root, 7, false, &confirmed_gate(&reauth)).unwrap();
    assert_eq!(report.state.current, "0.1.0");
    assert_eq!(report.state.previous.as_deref(), Some("0.2.0"));
    assert_eq!(read_state(&root).unwrap().unwrap().current, "0.1.0");
}

#[test]
fn below_floor_install_and_rollback_are_refused() {
    let dir = temp_dir("floor");
    let root = dir.join("install");
    let reauth = FakeReauth::allowing();
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install(&root, &v1, &metadata(&v1, "0.1.0", 1), &reauth).unwrap();
    // 0.2.0 raises the floor to itself; rollback to 0.1.0 then refuses.
    let v2 = fixture_binary(&dir, "0.2.0", true);
    let mut raised = metadata(&v2, "0.2.0", 2);
    raised.floor_version = "0.2.0".into();
    sign(&mut raised, &release_keypair());
    install(&root, &v2, &raised, &reauth).unwrap();
    assert!(matches!(
        rollback(&root, 7, false, &confirmed_gate(&reauth)),
        Err(UpdateError::BelowFloor { .. })
    ));
    assert_eq!(read_state(&root).unwrap().unwrap().current, "0.2.0");
}

#[test]
fn contract_migration_blocks_rollback_until_backup_restore_accepted() {
    // Expand-only: previous binary reads the new schema, rollback ok.
    check_rollback_compat(8, 7, false, false).unwrap();
    // Contract applied and target cannot read schema 8: refused.
    assert!(matches!(
        check_rollback_compat(8, 7, true, false),
        Err(UpdateError::ContractMigration { .. })
    ));
    // Explicit acceptance of the backup-restore data-loss window.
    check_rollback_compat(8, 7, true, true).unwrap();
    // Target understands the schema: fine even after contract.
    check_rollback_compat(8, 8, true, false).unwrap();

    // End to end through install/rollback.
    let dir = temp_dir("contract");
    let root = dir.join("install");
    let reauth = FakeReauth::allowing();
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install(&root, &v1, &metadata(&v1, "0.1.0", 1), &reauth).unwrap();
    let v2 = fixture_binary(&dir, "0.2.0", true);
    let mut contracting = metadata(&v2, "0.2.0", 2);
    contracting.max_schema = 8;
    contracting.contract_migration = true;
    sign(&mut contracting, &release_keypair());
    install(&root, &v2, &contracting, &reauth).unwrap();
    assert!(matches!(
        rollback(&root, 8, false, &confirmed_gate(&reauth)),
        Err(UpdateError::ContractMigration { .. })
    ));
    let report = rollback(&root, 8, true, &confirmed_gate(&reauth)).unwrap();
    assert_eq!(report.state.current, "0.1.0");
}

#[test]
fn failed_self_test_rolls_back_automatically() {
    let dir = temp_dir("selftest");
    let root = dir.join("install");
    let reauth = FakeReauth::allowing();
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install(&root, &v1, &metadata(&v1, "0.1.0", 1), &reauth).unwrap();

    let broken = fixture_binary(&dir, "0.2.0", false);
    let error = install(&root, &broken, &metadata(&broken, "0.2.0", 2), &reauth).unwrap_err();
    assert!(matches!(error, UpdateError::SelfTestFailed { .. }));
    // Pointer restored to the healthy version; sequence not advanced
    // past the failed install in the restored pointer.
    let state = read_state(&root).unwrap().unwrap();
    assert_eq!(state.current, "0.1.0");
    assert_eq!(state.applied_sequence, 1);
}

#[test]
fn update_cli_has_no_signer_flag_and_requires_confirm_flag() {
    // The signer must not be caller-supplied: no --signer option on
    // install, and both mutating commands expose --confirm.
    let binary = env!("CARGO_BIN_EXE_veytron");
    for (args, must_contain, must_not_contain) in [
        (
            vec!["update", "install", "--help"],
            vec!["--confirm", "--artifact", "--metadata"],
            vec!["--signer"],
        ),
        (
            vec!["update", "rollback", "--help"],
            vec!["--confirm"],
            vec!["--signer"],
        ),
    ] {
        let output = std::process::Command::new(binary)
            .args(&args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?} --help failed");
        let help = String::from_utf8_lossy(&output.stdout);
        for needle in must_contain {
            assert!(
                help.contains(needle),
                "{args:?} help lacks {needle}:\n{help}"
            );
        }
        for needle in must_not_contain {
            assert!(
                !help.contains(needle),
                "{args:?} help still offers {needle}:\n{help}"
            );
        }
    }
    // Passing --signer is an error, not a silently ignored option.
    let output = std::process::Command::new(binary)
        .args([
            "update",
            "install",
            "--artifact",
            "x",
            "--metadata",
            "y",
            "--signer",
            "attacker",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
}

/// Re-authenticator that swaps the artifact bytes while the user is
/// "confirming" — the TOCTOU window between metadata verification
/// and the staged copy.
struct TamperingReauth {
    artifact: PathBuf,
}

impl Reauthenticator for TamperingReauth {
    fn method_name(&self) -> &'static str {
        "fake-tampering"
    }

    fn reauthenticate(&self, _reason: &str) -> Result<ReauthProof, AgentError> {
        std::fs::write(&self.artifact, "#!/bin/sh\necho tampered\n").unwrap();
        Ok(ReauthProof {
            method: "fake-tampering".to_owned(),
            verified_at_ms: 0,
        })
    }
}

#[test]
fn artifact_tampered_after_verification_is_refused_before_rename() {
    // Metadata verifies against the good artifact, then the bytes
    // are swapped during the confirmation/re-auth gate. The staged
    // copy is re-hashed after the gate, so the install is refused:
    // nothing lands as the version binary and the pointer (here:
    // the healthy 0.1.0) does not move.
    let dir = temp_dir("toctou");
    let root = dir.join("install");
    let reauth = FakeReauth::allowing();
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install(&root, &v1, &metadata(&v1, "0.1.0", 1), &reauth).unwrap();

    let v2 = fixture_binary(&dir, "0.2.0", true);
    let signed = metadata(&v2, "0.2.0", 2);
    let tampering = TamperingReauth {
        artifact: v2.clone(),
    };
    let error = install_update_with_key(
        &root,
        &v2,
        &signed,
        &public_key(&release_keypair()),
        NOW,
        &UpdateGate::new(true, true, &tampering),
    )
    .unwrap_err();
    assert!(
        matches!(error, UpdateError::HashMismatch { .. }),
        "tampered-after-verify install must refuse on hash, got {error:?}"
    );
    assert!(
        !version_binary(&root, "0.2.0").exists(),
        "tampered bytes must never land as the version binary"
    );
    let state = read_state(&root).unwrap().unwrap();
    assert_eq!(state.current, "0.1.0");
    assert_eq!(state.applied_sequence, 1);
}

#[test]
fn rollback_refuses_tampered_previous_binary() {
    // Install records both binaries' hashes; tampering with the
    // previous version on disk makes rollback refuse before the
    // gate prompts and before the tampered bytes are executed.
    let dir = temp_dir("rollback-tamper");
    let root = dir.join("install");
    let reauth = FakeReauth::allowing();
    let v1 = fixture_binary(&dir, "0.1.0", true);
    let v1_hash = sha256_file(&v1).unwrap();
    install(&root, &v1, &metadata(&v1, "0.1.0", 1), &reauth).unwrap();
    let v2 = fixture_binary(&dir, "0.2.0", true);
    let v2_hash = sha256_file(&v2).unwrap();
    install(&root, &v2, &metadata(&v2, "0.2.0", 2), &reauth).unwrap();

    let state = read_state(&root).unwrap().unwrap();
    assert_eq!(state.current_sha256.as_deref(), Some(v2_hash.as_str()));
    assert_eq!(state.previous_sha256.as_deref(), Some(v1_hash.as_str()));

    std::fs::write(version_binary(&root, "0.1.0"), "#!/bin/sh\necho tampered\n").unwrap();
    let gate_reauth = FakeReauth::allowing();
    let error = rollback(&root, 7, false, &confirmed_gate(&gate_reauth)).unwrap_err();
    assert!(
        matches!(error, UpdateError::RollbackHashMismatch(_)),
        "tampered rollback target must refuse, got {error:?}"
    );
    assert_eq!(gate_reauth.prompts(), 0, "refused before any OS prompt");
    assert_eq!(read_state(&root).unwrap().unwrap().current, "0.2.0");
}

#[test]
fn rollback_without_recorded_hash_fails_closed() {
    // A pointer file written before install-time hashes were
    // recorded (fields absent) still parses, but rollback to its
    // previous version refuses: unverified bytes are never run.
    let dir = temp_dir("rollback-legacy");
    let root = dir.join("install");
    let reauth = FakeReauth::allowing();
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install(&root, &v1, &metadata(&v1, "0.1.0", 1), &reauth).unwrap();
    let v2 = fixture_binary(&dir, "0.2.0", true);
    install(&root, &v2, &metadata(&v2, "0.2.0", 2), &reauth).unwrap();

    // Strip the hash fields, as a pre-hash pointer file would look.
    let pointer = root.join("current.json");
    let mut state_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&pointer).unwrap()).unwrap();
    state_json.as_object_mut().unwrap().remove("current_sha256");
    state_json
        .as_object_mut()
        .unwrap()
        .remove("previous_sha256");
    std::fs::write(&pointer, state_json.to_string()).unwrap();
    let legacy = read_state(&root).unwrap().unwrap();
    assert_eq!(legacy.previous_sha256, None);

    let error = rollback(&root, 7, false, &confirmed_gate(&reauth)).unwrap_err();
    assert!(
        matches!(error, UpdateError::RollbackHashMismatch(_)),
        "legacy pointer without hashes must fail closed, got {error:?}"
    );
    assert_eq!(read_state(&root).unwrap().unwrap().current, "0.2.0");
}

#[test]
fn rollback_swaps_recorded_hashes_so_it_stays_reversible() {
    let dir = temp_dir("rollback-hash-swap");
    let root = dir.join("install");
    let reauth = FakeReauth::allowing();
    let v1 = fixture_binary(&dir, "0.1.0", true);
    let v1_hash = sha256_file(&v1).unwrap();
    install(&root, &v1, &metadata(&v1, "0.1.0", 1), &reauth).unwrap();
    let v2 = fixture_binary(&dir, "0.2.0", true);
    let v2_hash = sha256_file(&v2).unwrap();
    install(&root, &v2, &metadata(&v2, "0.2.0", 2), &reauth).unwrap();

    let report = rollback(&root, 7, false, &confirmed_gate(&reauth)).unwrap();
    assert_eq!(report.state.current, "0.1.0");
    assert_eq!(
        report.state.current_sha256.as_deref(),
        Some(v1_hash.as_str())
    );
    assert_eq!(
        report.state.previous_sha256.as_deref(),
        Some(v2_hash.as_str())
    );
    assert!(
        report
            .log
            .iter()
            .any(|line| line.contains("sha256 verified against the install-time record"))
    );
    // Rolling "forward" again verifies against the swapped record.
    let report = rollback(&root, 7, false, &confirmed_gate(&reauth)).unwrap();
    assert_eq!(report.state.current, "0.2.0");
}
