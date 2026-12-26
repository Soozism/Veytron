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
        provider_id: None,
        registry_version: None,
        resolution_json: None,
        policy_decision: None,
        principal_chain_json: None,
        idempotency_key: None,
    }
}

#[test]
fn migration_idempotent() {
    let mut store = Store::open_in_memory().unwrap();
    assert_eq!(store.schema_version().unwrap(), 4);
    store.migrate().unwrap();
    store.migrate().unwrap();
    assert_eq!(store.schema_version().unwrap(), 4);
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

#[test]
fn registry_and_policy_persist_across_reopen() {
    use veytron_core::{CapabilityId, PrincipalKind};
    use veytron_runtime::{Decision, PolicyRule, builtin_offers};
    let dir = std::env::temp_dir().join(format!("veytron-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("veytron.db");
    let _ = std::fs::remove_file(&path);
    {
        let mut store = Store::open(&path).unwrap();
        let v1 = store.upsert_offer(&builtin_offers()[0]).unwrap();
        let v2 = store.upsert_offer(&builtin_offers()[1]).unwrap();
        assert_eq!(v2, v1 + 1);
        store
            .set_policy_rule(&PolicyRule {
                capability_id: CapabilityId::parse("text.trim.generate").unwrap(),
                principal: PrincipalKind::Agent,
                decision: Decision::Deny,
            })
            .unwrap();
    }
    let store = Store::open(&path).unwrap();
    let registry = store.load_registry().unwrap();
    assert_eq!(registry.snapshot().offer_count(), 2);
    let policy = store.load_policy().unwrap();
    assert_eq!(policy.rules().len(), 1);
    assert_eq!(policy.rules()[0].decision, Decision::Deny);
    let _ = std::fs::remove_dir_all(&dir);
}
