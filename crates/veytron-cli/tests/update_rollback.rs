#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Side-by-side update and rollback: versioned directories, atomic
//! pointer flip, TUF-lite metadata refusal (replay, expiry, floor,
//! unsigned, tampered), expand/contract migration guard, self-test
//! failure auto-rollback. Fixture "binaries" are shell scripts that
//! answer `--version`; on Windows the same flow uses the real exe
//! (self-test only), so script fixtures are unix-only.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use veytron_cli::update::{
    UpdateError, UpdateMetadata, check_rollback_compat, install_update, read_state, rollback,
    sha256_file, version_binary,
};

const NOW: i64 = 1_800_000_000;
const SIGNERS: &[&str] = &["veytron-release"];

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

fn metadata(artifact: &Path, version: &str, sequence: u64) -> UpdateMetadata {
    UpdateMetadata {
        version: version.into(),
        sequence,
        expires_at_unix: NOW + 86_400,
        floor_version: "0.1.0".into(),
        artifact_sha256: sha256_file(artifact).unwrap(),
        signer: "veytron-release".into(),
        signature: "fixture-signature".into(),
        max_schema: 7,
        contract_migration: false,
    }
}

#[test]
fn update_flips_pointer_and_rollback_restores_previous() {
    let dir = temp_dir("flip");
    let root = dir.join("install");

    let v1 = fixture_binary(&dir, "0.1.0", true);
    let report = install_update(&root, &v1, &metadata(&v1, "0.1.0", 1), SIGNERS, NOW).unwrap();
    assert_eq!(report.state.current, "0.1.0");
    assert!(
        report
            .log
            .iter()
            .any(|line| line.contains("self-test passed"))
    );

    let v2 = fixture_binary(&dir, "0.2.0", true);
    let report = install_update(&root, &v2, &metadata(&v2, "0.2.0", 2), SIGNERS, NOW).unwrap();
    assert_eq!(report.state.current, "0.2.0");
    assert_eq!(report.state.previous.as_deref(), Some("0.1.0"));
    // Side by side: both version directories remain intact.
    assert!(version_binary(&root, "0.1.0").exists());
    assert!(version_binary(&root, "0.2.0").exists());

    let report = rollback(&root, 7, false).unwrap();
    assert_eq!(report.state.current, "0.1.0");
    assert_eq!(report.state.previous.as_deref(), Some("0.2.0"));
    assert_eq!(read_state(&root).unwrap().unwrap().current, "0.1.0");
}

#[test]
fn replayed_expired_unsigned_and_tampered_metadata_are_refused() {
    let dir = temp_dir("refuse");
    let root = dir.join("install");
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install_update(&root, &v1, &metadata(&v1, "0.1.0", 5), SIGNERS, NOW).unwrap();

    let v2 = fixture_binary(&dir, "0.2.0", true);
    // Replay: same sequence as applied.
    let replay = metadata(&v2, "0.2.0", 5);
    assert!(matches!(
        install_update(&root, &v2, &replay, SIGNERS, NOW),
        Err(UpdateError::Replayed { .. })
    ));
    // Expired.
    let mut expired = metadata(&v2, "0.2.0", 6);
    expired.expires_at_unix = NOW - 1;
    assert!(matches!(
        install_update(&root, &v2, &expired, SIGNERS, NOW),
        Err(UpdateError::Expired { .. })
    ));
    // Unsigned / unpinned signer.
    let mut unsigned = metadata(&v2, "0.2.0", 6);
    unsigned.signature = String::new();
    assert!(matches!(
        install_update(&root, &v2, &unsigned, SIGNERS, NOW),
        Err(UpdateError::Unsigned(_))
    ));
    let mut unpinned = metadata(&v2, "0.2.0", 6);
    unpinned.signer = "someone-else".into();
    assert!(matches!(
        install_update(&root, &v2, &unpinned, SIGNERS, NOW),
        Err(UpdateError::Unsigned(_))
    ));
    // Tampered artifact: hash no longer matches metadata.
    let good = metadata(&v2, "0.2.0", 6);
    std::fs::write(&v2, "#!/bin/sh\necho tampered\n").unwrap();
    assert!(matches!(
        install_update(&root, &v2, &good, SIGNERS, NOW),
        Err(UpdateError::HashMismatch { .. })
    ));
    // Nothing was installed or flipped by any refusal.
    let state = read_state(&root).unwrap().unwrap();
    assert_eq!(state.current, "0.1.0");
    assert_eq!(state.applied_sequence, 5);
}

#[test]
fn below_floor_install_and_rollback_are_refused() {
    let dir = temp_dir("floor");
    let root = dir.join("install");
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install_update(&root, &v1, &metadata(&v1, "0.1.0", 1), SIGNERS, NOW).unwrap();
    // 0.2.0 raises the floor to itself; rollback to 0.1.0 then refuses.
    let v2 = fixture_binary(&dir, "0.2.0", true);
    let mut raised = metadata(&v2, "0.2.0", 2);
    raised.floor_version = "0.2.0".into();
    install_update(&root, &v2, &raised, SIGNERS, NOW).unwrap();
    assert!(matches!(
        rollback(&root, 7, false),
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
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install_update(&root, &v1, &metadata(&v1, "0.1.0", 1), SIGNERS, NOW).unwrap();
    let v2 = fixture_binary(&dir, "0.2.0", true);
    let mut contracting = metadata(&v2, "0.2.0", 2);
    contracting.max_schema = 8;
    contracting.contract_migration = true;
    install_update(&root, &v2, &contracting, SIGNERS, NOW).unwrap();
    assert!(matches!(
        rollback(&root, 8, false),
        Err(UpdateError::ContractMigration { .. })
    ));
    let report = rollback(&root, 8, true).unwrap();
    assert_eq!(report.state.current, "0.1.0");
}

#[test]
fn failed_self_test_rolls_back_automatically() {
    let dir = temp_dir("selftest");
    let root = dir.join("install");
    let v1 = fixture_binary(&dir, "0.1.0", true);
    install_update(&root, &v1, &metadata(&v1, "0.1.0", 1), SIGNERS, NOW).unwrap();

    let broken = fixture_binary(&dir, "0.2.0", false);
    let error =
        install_update(&root, &broken, &metadata(&broken, "0.2.0", 2), SIGNERS, NOW).unwrap_err();
    assert!(matches!(error, UpdateError::SelfTestFailed { .. }));
    // Pointer restored to the healthy version; sequence not advanced
    // past the failed install in the restored pointer.
    let state = read_state(&root).unwrap().unwrap();
    assert_eq!(state.current, "0.1.0");
    assert_eq!(state.applied_sequence, 1);
}
