//! Integration tests.
use veytron_cli::store::{IntentRecord, Store};
use veytron_runtime::verify_chain;

fn intent(id: &str) -> IntentRecord<'_> {
    IntentRecord {
        execution_id: id,
        correlation_id: "corr-1",
        capability_id: "file.text.read",
        principal_kind: "user",
        principal_id: "local-user",
        trigger_source: "manual",
        input_hash: "abc",
    }
}

#[test]
fn migration_idempotent() {
    let mut store = Store::open_in_memory().unwrap();
    assert_eq!(store.schema_version().unwrap(), 1);
    store.migrate().unwrap();
    store.migrate().unwrap();
    assert_eq!(store.schema_version().unwrap(), 1);
}

#[test]
fn journal_intent_outcome_and_unknown_recovery() {
    let store = Store::open_in_memory().unwrap();
    store.record_intent(&intent("exec-1")).unwrap();
    store.record_intent(&intent("exec-2")).unwrap();
    store
        .record_outcome("exec-1", "succeeded", None, Some("hash"), 12)
        .unwrap();
    assert_eq!(store.recover_unknown().unwrap(), 1);
    assert_eq!(store.journal_count("unknown").unwrap(), 1);
    assert_eq!(store.journal_count("succeeded").unwrap(), 1);
    assert_eq!(store.recover_unknown().unwrap(), 0);
}

#[test]
fn audit_chain_persisted_and_verifiable() {
    let mut store = Store::open_in_memory().unwrap();
    store
        .append_audit("daemon.started", "daemon", "{}")
        .unwrap();
    store
        .append_audit("execution.intent", "corr-1", "{}")
        .unwrap();
    let entries = store.audit_entries().unwrap();
    assert_eq!(entries.len(), 2);
    verify_chain(&entries).unwrap();
}

#[test]
fn outcome_cannot_overwrite_terminal_or_unknown() {
    let store = Store::open_in_memory().unwrap();
    store.record_intent(&intent("exec-9")).unwrap();
    assert_eq!(store.recover_unknown().unwrap(), 1);
    // unknown -> succeeded must be rejected: never fabricate success.
    assert!(
        store
            .record_outcome("exec-9", "succeeded", None, None, 1)
            .is_err()
    );
    assert!(
        store
            .record_outcome("missing", "failed", None, None, 1)
            .is_err()
    );
    assert!(
        store
            .record_outcome("exec-9", "intent", None, None, 1)
            .is_err()
    );
}
