//! Issue #74 CLI surface on a real data directory: audit
//! list/verify/checkpoint, journal list, events subscribe/list/ack,
//! grant list/revoke, plus the named tamper-evidence test.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use veytron_cli::events::{NewEvent, PublishOutcome};
use veytron_cli::store::{IntentRecord, Store};
use veytron_cli::surface::{
    AuditListFilter, audit_list, audit_verify, events_ack, events_offsets, events_poll, grant_list,
    grant_revoke_path, grant_revoke_policy, journal_list,
};
use veytron_core::PrincipalKind;
use veytron_runtime::{AgentError, Decision, PolicyRule, ReauthProof, Reauthenticator};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "veytron-surface-{name}-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct FakeReauth {
    allow: bool,
    prompts: AtomicUsize,
}

impl FakeReauth {
    fn allowing() -> Arc<dyn Reauthenticator> {
        Arc::new(Self {
            allow: true,
            prompts: AtomicUsize::new(0),
        })
    }
    fn denying() -> Arc<dyn Reauthenticator> {
        Arc::new(Self {
            allow: false,
            prompts: AtomicUsize::new(0),
        })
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
                method: "fake".into(),
                verified_at_ms: 1,
            })
        } else {
            Err(AgentError::ReauthRequired("denied by fake".into()))
        }
    }
}

fn seed_audit(db: &Path, count: usize) {
    let mut store = Store::open(db).unwrap();
    for n in 0..count {
        store
            .append_audit(
                "execution.intent",
                &format!("corr-{n}"),
                &serde_json::json!({"capability_id": "text.trim.generate", "n": n}).to_string(),
            )
            .unwrap();
    }
}

fn raw_sql(db: &Path, sql: &str) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute_batch(sql).unwrap();
}

/// Named security test (issue #74): middle tampering, tail
/// truncation, anchor deletion and key replacement are all detected
/// fail-closed by audit verify; the intact chain verifies.
#[test]
fn sec_audit_tamper_evident_fail_closed() {
    // Intact chain verifies, anchored at the head.
    let dir = temp_dir("tamper-ok");
    let db = dir.join("veytron.db");
    seed_audit(&db, 5);
    let verification = audit_verify(&db).unwrap();
    assert_eq!(verification.entries, 5);
    assert_eq!(verification.checkpoint_seq, Some(5));
    assert!(dir.join("audit-checkpoint.key").exists());
    assert!(dir.join("audit-checkpoint.anchor.json").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("audit-checkpoint.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "checkpoint key must be user-only");
    }
    let _ = std::fs::remove_dir_all(&dir);

    // Middle-entry tampering breaks the hash chain.
    let dir = temp_dir("tamper-middle");
    let db = dir.join("veytron.db");
    seed_audit(&db, 5);
    raw_sql(
        &db,
        "UPDATE audit_log SET detail_json = '{\"capability_id\":\"evil\"}' WHERE seq = 3",
    );
    let error = audit_verify(&db).unwrap_err().to_string();
    assert!(error.contains("audit chain invalid"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);

    // Tail truncation: the shortened chain still verifies internally,
    // but the signed anchor covers seq 5, so verify refuses.
    let dir = temp_dir("tamper-tail");
    let db = dir.join("veytron.db");
    seed_audit(&db, 5);
    raw_sql(&db, "DELETE FROM audit_log WHERE seq > 3");
    let error = audit_verify(&db).unwrap_err().to_string();
    assert!(error.contains("checkpoint mismatch"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);

    // Anchor deletion over a non-empty chain fails closed.
    let dir = temp_dir("tamper-anchor");
    let db = dir.join("veytron.db");
    seed_audit(&db, 3);
    std::fs::remove_file(dir.join("audit-checkpoint.anchor.json")).unwrap();
    let error = audit_verify(&db).unwrap_err().to_string();
    assert!(error.contains("anchor missing"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);

    // Rewriting the anchor with a forged head fails the signature.
    let dir = temp_dir("tamper-forge");
    let db = dir.join("veytron.db");
    seed_audit(&db, 3);
    raw_sql(&db, "DELETE FROM audit_log WHERE seq > 1");
    let anchor_path = dir.join("audit-checkpoint.anchor.json");
    let mut anchor: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&anchor_path).unwrap()).unwrap();
    anchor["seq"] = serde_json::json!(1);
    anchor["entry_count"] = serde_json::json!(1);
    std::fs::write(&anchor_path, anchor.to_string()).unwrap();
    let error = audit_verify(&db).unwrap_err().to_string();
    assert!(error.contains("signature invalid"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);

    // Empty fresh chain verifies as genesis without an anchor.
    let dir = temp_dir("tamper-empty");
    let db = dir.join("veytron.db");
    let verification = audit_verify(&db).unwrap();
    assert_eq!(verification.entries, 0);
    assert_eq!(verification.checkpoint_seq, None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn audit_and_journal_list_filters_on_real_data_dir() {
    let dir = temp_dir("list");
    let db = dir.join("veytron.db");
    seed_audit(&db, 4);
    {
        let mut store = Store::open(&db).unwrap();
        store
            .append_audit(
                "policy.decision",
                "corr-x",
                &serde_json::json!({"capability_id": "file.text.read"}).to_string(),
            )
            .unwrap();
        store
            .record_intent(&IntentRecord {
                execution_id: "exec-1",
                correlation_id: "corr-1",
                capability_id: "text.trim.generate",
                principal_kind: "user",
                principal_id: "local-owner",
                trigger_source: "manual",
                input_hash: "abc",
                provider_id: None,
                registry_version: None,
                resolution_json: None,
                policy_decision: None,
                principal_chain_json: None,
                idempotency_key: None,
            })
            .unwrap();
        store
            .record_outcome("exec-1", "succeeded", None, Some("out"), 12)
            .unwrap();
    }
    let all = audit_list(&db, &AuditListFilter::default()).unwrap();
    assert_eq!(all.len(), 5);
    assert_eq!(all[0].seq, 1);
    let by_capability = audit_list(
        &db,
        &AuditListFilter {
            capability_id: Some("file.text.read".into()),
            ..AuditListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(by_capability.len(), 1);
    assert_eq!(by_capability[0].kind, "policy.decision");
    let limited = audit_list(
        &db,
        &AuditListFilter {
            limit: 2,
            ..AuditListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(limited.len(), 2);
    assert_eq!(limited[1].seq, 5);

    let journal = journal_list(&db, 10, None, None, None).unwrap();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0].state, "succeeded");
    assert_eq!(
        journal_list(&db, 10, None, Some("failed"), None)
            .unwrap()
            .len(),
        0
    );
    assert!(journal_list(&db, 10, None, Some("bogus"), None).is_err());
    // Listing is read-only and the chain still verifies afterwards.
    audit_verify(&db).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn events_subscribe_offset_and_ack_semantics() {
    let dir = temp_dir("events");
    let db = dir.join("veytron.db");
    {
        let store = Store::open(&db).unwrap();
        for seq in 1..=3 {
            let outcome = store
                .publish_event(&NewEvent {
                    event_id: format!("event-{seq}"),
                    topic: "activity.session.ended".into(),
                    publisher_id: "activity-tracker".into(),
                    publisher_epoch: "epoch-1".into(),
                    publisher_seq: seq,
                    occurred_at_ms: 1_000 + seq,
                    correlation_id: None,
                    payload: serde_json::json!({"app": "editor"}),
                })
                .unwrap();
            assert_eq!(outcome, PublishOutcome::Stored);
        }
    }
    // list polls without consuming: redelivered next time.
    let poll = events_poll(
        &db,
        "cli-sub",
        "activity.session.ended",
        "activity-tracker",
        10,
        false,
    )
    .unwrap();
    assert_eq!(poll.events.len(), 3);
    assert_eq!(poll.offset_seq, 0);
    assert_eq!(poll.acked_seq, None);
    // subscribe --ack consumes what was delivered.
    let poll = events_poll(
        &db,
        "cli-sub",
        "activity.session.ended",
        "activity-tracker",
        2,
        true,
    )
    .unwrap();
    assert_eq!(poll.events.len(), 2);
    assert_eq!(poll.acked_seq, Some(2));
    let poll = events_poll(
        &db,
        "cli-sub",
        "activity.session.ended",
        "activity-tracker",
        10,
        false,
    )
    .unwrap();
    assert_eq!(poll.events.len(), 1);
    assert_eq!(poll.offset_seq, 2);
    // Explicit ack advances; acking backwards never rewinds.
    assert_eq!(
        events_ack(
            &db,
            "cli-sub",
            "activity.session.ended",
            "activity-tracker",
            3
        )
        .unwrap(),
        3
    );
    assert_eq!(
        events_ack(
            &db,
            "cli-sub",
            "activity.session.ended",
            "activity-tracker",
            1
        )
        .unwrap(),
        3
    );
    let offsets = events_offsets(&db, Some("cli-sub")).unwrap();
    assert_eq!(offsets.len(), 1);
    assert_eq!(offsets[0].offset_seq, 3);
    // Invalid topic/subscriber refused.
    assert!(events_poll(&db, "cli-sub", "Bad Topic", "activity-tracker", 10, false).is_err());
    assert!(
        events_poll(
            &db,
            "",
            "activity.session.ended",
            "activity-tracker",
            10,
            false
        )
        .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn grant_list_and_revoke_policy_and_path_with_reauth() {
    let dir = temp_dir("grants");
    let db = dir.join("veytron.db");
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    {
        let mut store = Store::open(&db).unwrap();
        store
            .set_policy_rule(&PolicyRule {
                capability_id: veytron_core::CapabilityId::parse("text.trim.generate").unwrap(),
                principal: PrincipalKind::Agent,
                decision: Decision::Allow,
                created_at_unix_ms: Some(1),
                expires_at_unix_ms: None,
                triggers: None,
            })
            .unwrap();
        store
            .set_policy_rule(&PolicyRule {
                capability_id: veytron_core::CapabilityId::parse("file.text.read").unwrap(),
                principal: PrincipalKind::Agent,
                decision: Decision::Deny,
                created_at_unix_ms: Some(1),
                expires_at_unix_ms: None,
                triggers: None,
            })
            .unwrap();
        store
            .add_local_path_grant(&veytron_cli::host::PathGrant {
                path: reports.clone(),
                write: true,
            })
            .unwrap();
        store.append_audit("seed", "test", "{}").unwrap();
    }
    let grants = grant_list(&db).unwrap();
    assert_eq!(grants.policy_rules.len(), 2);
    assert_eq!(grants.path_grants.len(), 1);
    assert!(grants.path_grants[0].write);

    // Gates: non-interactive, unconfirmed, and denied re-auth all
    // refuse and revoke nothing.
    assert!(
        grant_revoke_policy(
            &db,
            "text.trim.generate",
            PrincipalKind::Agent,
            true,
            false,
            &FakeReauth::allowing(),
        )
        .is_err()
    );
    assert!(
        grant_revoke_policy(
            &db,
            "text.trim.generate",
            PrincipalKind::Agent,
            false,
            true,
            &FakeReauth::allowing(),
        )
        .is_err()
    );
    assert!(
        grant_revoke_policy(
            &db,
            "text.trim.generate",
            PrincipalKind::Agent,
            true,
            true,
            &FakeReauth::denying(),
        )
        .is_err()
    );
    assert_eq!(grant_list(&db).unwrap().policy_rules.len(), 2);

    // A deny rule is not a grant: revoking it would widen authority.
    let error = grant_revoke_policy(
        &db,
        "file.text.read",
        PrincipalKind::Agent,
        true,
        true,
        &FakeReauth::allowing(),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("not a grant"), "{error}");

    // Confirmed + re-authenticated revocation works and is audited.
    grant_revoke_policy(
        &db,
        "text.trim.generate",
        PrincipalKind::Agent,
        true,
        true,
        &FakeReauth::allowing(),
    )
    .unwrap();
    let grants = grant_list(&db).unwrap();
    assert_eq!(grants.policy_rules.len(), 1);
    assert_eq!(grants.policy_rules[0].decision, "deny");
    let audit = audit_list(
        &db,
        &AuditListFilter {
            kind: Some("policy_grant_revoked".into()),
            ..AuditListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(audit.len(), 1);

    // Path grant: same gate, then revoked + audited.
    assert!(grant_revoke_path(&db, &reports, true, true, &FakeReauth::denying()).is_err());
    assert_eq!(grant_list(&db).unwrap().path_grants.len(), 1);
    grant_revoke_path(&db, &reports, true, true, &FakeReauth::allowing()).unwrap();
    assert_eq!(grant_list(&db).unwrap().path_grants.len(), 0);
    let audit = audit_list(
        &db,
        &AuditListFilter {
            kind: Some("local_path_grant_revoked".into()),
            ..AuditListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(audit.len(), 1);
    // Revoking again is an explicit error, not a silent no-op.
    assert!(grant_revoke_path(&db, &reports, true, true, &FakeReauth::allowing()).is_err());
    // Whole flow stayed anchored: verify passes.
    audit_verify(&db).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn grant_output_sanitizes_untrusted_paths() {
    let dir = temp_dir("sanitize");
    let db = dir.join("veytron.db");
    let evil = dir.join("rep\u{202e}orts\nveytron grant revoked");
    {
        let mut store = Store::open(&db).unwrap();
        store
            .add_local_path_grant(&veytron_cli::host::PathGrant {
                path: evil,
                write: false,
            })
            .unwrap();
    }
    let grants = grant_list(&db).unwrap();
    let json = serde_json::to_string_pretty(&grants).unwrap();
    let sanitized = veytron_cli::terminal::sanitize_json(&json);
    assert!(!sanitized.contains('\u{202e}'), "{sanitized}");
    assert!(
        !sanitized
            .lines()
            .any(|line| line == "veytron grant revoked"),
        "{sanitized}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every new command against a real data directory through the
/// actual binary (read commands + non-interactive revocation
/// refusal, which must never prompt or revoke).
#[test]
fn binary_commands_on_real_data_dir() {
    let dir = temp_dir("binary");
    let db = dir.join("veytron.db");
    seed_audit(&db, 2);
    {
        let store = Store::open(&db).unwrap();
        store
            .publish_event(&NewEvent {
                event_id: "event-1".into(),
                topic: "activity.session.ended".into(),
                publisher_id: "activity-tracker".into(),
                publisher_epoch: "epoch-1".into(),
                publisher_seq: 1,
                occurred_at_ms: 1_000,
                correlation_id: None,
                payload: serde_json::json!({"app": "editor"}),
            })
            .unwrap();
    }
    let bin = env!("CARGO_BIN_EXE_veytron");
    let run = |args: &[&str]| {
        std::process::Command::new(bin)
            .arg("--data-dir")
            .arg(&dir)
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        vec!["audit", "list"],
        vec!["audit", "verify"],
        vec!["journal", "list"],
        vec!["grant", "list"],
        vec![
            "events",
            "list",
            "--subscriber",
            "s",
            "--topic",
            "activity.session.ended",
            "--publisher",
            "activity-tracker",
        ],
        vec![
            "events",
            "subscribe",
            "--subscriber",
            "s",
            "--topic",
            "activity.session.ended",
            "--publisher",
            "activity-tracker",
            "--ack",
        ],
        vec!["events", "offsets"],
        vec![
            "events",
            "ack",
            "--subscriber",
            "s",
            "--topic",
            "activity.session.ended",
            "--publisher",
            "activity-tracker",
            "--seq",
            "1",
        ],
    ] {
        let output = run(&args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("\"schema_version\": 1"),
            "{args:?}: {stdout}"
        );
    }
    // Revocation without a TTY is refused by the binary.
    let output = run(&[
        "grant",
        "revoke",
        "policy",
        "text.trim.generate",
        "--principal",
        "agent",
        "--confirm",
    ]);
    assert!(!output.status.success());
    // Verify detects tail truncation through the binary too.
    raw_sql(
        &db,
        "DELETE FROM audit_log WHERE seq = (SELECT MAX(seq) FROM audit_log)",
    );
    let output = run(&["audit", "verify"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("checkpoint mismatch"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
