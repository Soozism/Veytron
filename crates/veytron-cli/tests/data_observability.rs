#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Phase 5: encrypted backup/restore, facts quarantine, config
//! registry, rotating trace.

use std::path::PathBuf;

use veytron_cli::store::Store;

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("veytron-data-test-{name}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn backup_restore_roundtrip_and_tamper_refusal() {
    let dir = temp_dir("backup");
    let mut store = Store::open(&dir.join("veytron.db")).unwrap();
    store
        .record_fact(
            "user", "lives_in", "Zanjan", "manual", "user", None, None, false,
        )
        .unwrap();
    let backup = dir.join("backup.veytron");
    let manifest =
        veytron_cli::backup::create_backup(&store, &backup, "correct horse battery").unwrap();
    assert_eq!(manifest["secrets_included"], false);
    drop(store);

    // Wrong passphrase and tamper both refuse.
    assert!(veytron_cli::backup::verify_backup(&backup, "wrong passphrase!!").is_err());
    let mut bytes = std::fs::read(&backup).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    let tampered = dir.join("tampered.veytron");
    std::fs::write(&tampered, &bytes).unwrap();
    assert!(veytron_cli::backup::verify_backup(&tampered, "correct horse battery").is_err());

    // Restore into a fresh dir; fact survives.
    let restored = temp_dir("restore");
    veytron_cli::backup::restore_backup(&backup, "correct horse battery", &restored).unwrap();
    let store = Store::open(&restored.join("veytron.db")).unwrap();
    let facts = store.list_facts("shared", Some("confirmed")).unwrap();
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0].object, "Zanjan");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&restored);
}

#[test]
fn facts_quarantine_and_promotion() {
    let dir = temp_dir("facts");
    let mut store = Store::open(&dir.join("veytron.db")).unwrap();
    // Model assertion: quarantined, private scope, capped confidence.
    let fact = store
        .record_fact(
            "user",
            "likes",
            "tea",
            "conversation",
            "model",
            Some("main"),
            None,
            false,
        )
        .unwrap();
    assert_eq!(fact.status, "quarantined");
    assert_eq!(fact.scope, "agent:main");
    assert!(fact.confidence <= 0.5);
    assert!(store.list_facts("shared", None).unwrap().is_empty());
    // Empty provenance refuses.
    assert!(
        store
            .record_fact("", "likes", "tea", "x", "user", None, None, false)
            .is_err()
    );
    // User confirms and promotes to shared.
    store.decide_fact(&fact.id, true, true).unwrap();
    let shared = store.list_facts("shared", Some("confirmed")).unwrap();
    assert_eq!(shared.len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_registry_unknown_keys_and_atomic_set() {
    let dir = temp_dir("config");
    std::fs::write(
        dir.join("config.toml"),
        "log_level = \"debug\"\nmain_agent_id = \"evil\"\nunknown_key = 1\n",
    )
    .unwrap();
    let mut config = veytron_cli::config::Config::load(&dir).unwrap();
    assert_eq!(config.get("log_level"), "debug");
    assert_eq!(
        config.warnings.len(),
        2,
        "unknown keys warned: {:?}",
        config.warnings
    );
    assert_eq!(config.get("timezone"), "Asia/Tehran");
    let restart = config.set("timezone", "Europe/Berlin").unwrap();
    assert!(restart, "timezone is not hot");
    assert!(config.set("nope", "x").is_err());
    assert!(config.set("log_level", "loud").is_err());
    let reloaded = veytron_cli::config::Config::load(&dir).unwrap();
    assert_eq!(reloaded.get("timezone"), "Europe/Berlin");
    assert_eq!(reloaded.get("log_level"), "debug");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn trace_rotation_keeps_bounded_files() {
    let dir = temp_dir("trace");
    let writer = veytron_cli::trace::TraceWriter::open(&dir, 1, 2).unwrap();
    // ~1.2 MiB of records forces rotation at 1 MiB cap.
    let message = "x".repeat(4096);
    for _ in 0..300 {
        writer.record("info", "test", &message);
    }
    let logs = dir.join("logs");
    assert!(logs.join("trace.jsonl").exists());
    assert!(logs.join("trace.1.jsonl").exists());
    assert!(!logs.join("trace.3.jsonl").exists());
    let tail = veytron_cli::trace::tail_trace(&dir, 5).unwrap();
    assert_eq!(tail.len(), 5);
    assert!(tail[0].contains("\"level\":\"info\""));
    let _ = std::fs::remove_dir_all(&dir);
}
