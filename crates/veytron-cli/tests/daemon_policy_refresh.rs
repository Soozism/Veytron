//! Issue #73: daemon policy refresh and loud scheduler failure.
//!
//! A long-lived automation service (the daemon's) must pick up
//! policy changes and agent removals made by another process on
//! its next tick, without a restart; a failed refresh must fail
//! closed; and a scheduler failure must be visible in
//! `status`/`doctor` and in the audit log, never swallowed.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::json;
use veytron_cli::agent_host::AgentService;
use veytron_cli::app::{PolicySetOptions, policy_set_with_reauth};
use veytron_cli::automation::{Automation, SCHEDULER_FAILURE_AUDIT_KIND};
use veytron_cli::daemon::{self, DaemonPaths};
use veytron_cli::store::Store;
use veytron_core::PrincipalKind;
use veytron_runtime::{
    AgentError, AgentKind, AgentManifest, Budget, Decision, DelegationRights, DenyApprover,
    DstFoldPolicy, DstGapPolicy, InMemorySecretStore, LocalityPin, MissedPolicy, ModelBinding,
    OverlapPolicy, ReauthProof, Reauthenticator, Schedule, ScheduleKind, ScheduleState,
    ScheduleTarget, verify_chain,
};

/// Stand-in for OS re-authentication (Windows Hello / polkit).
struct FakeReauth;
impl Reauthenticator for FakeReauth {
    fn method_name(&self) -> &'static str {
        "fake_os_reauth"
    }

    fn reauthenticate(&self, _reason: &str) -> Result<ReauthProof, AgentError> {
        Ok(ReauthProof {
            method: "fake_os_reauth".into(),
            verified_at_ms: 1,
        })
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "veytron-daemon-refresh-{name}-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The daemon's long-lived automation service.
fn open_automation(dir: &Path) -> Automation {
    let mut automation = Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover))
        .expect("automation opens");
    automation.set_reauth(Arc::new(FakeReauth));
    automation
}

fn capability_schedule(id: &str, capability_id: &str, input: serde_json::Value) -> Schedule {
    Schedule {
        id: id.to_owned(),
        owner_id: "local-owner".to_owned(),
        device_id: "local-device".to_owned(),
        kind: ScheduleKind::Interval {
            seconds: 3600,
            anchor_ms: 0,
        },
        target: ScheduleTarget::Capability {
            capability_id: capability_id.to_owned(),
            major_version: 1,
            input,
        },
        missed_policy: MissedPolicy::RunOnce,
        overlap_policy: OverlapPolicy::Skip,
        dst_gap_policy: DstGapPolicy::Skip,
        dst_fold_policy: DstFoldPolicy::First,
        jitter_seconds: 0,
        state: ScheduleState::Enabled,
        next_fire_at_ms: None,
    }
}

fn agent_manifest(id: &str) -> AgentManifest {
    AgentManifest {
        id: id.into(),
        display_name: format!("Agent {id}"),
        kind: AgentKind::BuiltinLoop,
        model_binding: ModelBinding::default(),
        system_prompt_ref: "default".into(),
        system_prompt_hash: None,
        allowed_capabilities: vec!["llm.chat".to_owned(), "text.trim.generate".to_owned()],
        allowed_delegatees: Vec::new(),
        budget: Budget::default(),
        delegation: DelegationRights {
            can_delegate: false,
            max_depth: 3,
            max_parallel: 4,
        },
        locality_pin: LocalityPin::Any,
        enabled: true,
        entrypoint: None,
    }
}

/// Agent service over its own store connection, standing in for a
/// separate CLI process acting while the daemon keeps running.
fn external_agents(dir: &Path) -> AgentService {
    let store = Arc::new(Mutex::new(
        Store::open(&dir.join("veytron.db")).expect("external store opens"),
    ));
    AgentService::with_parts(
        store,
        Arc::new(InMemorySecretStore::default()),
        Arc::new(FakeReauth),
    )
}

#[tokio::test]
async fn daemon_policy_refresh_applies_change_without_restart() {
    let dir = temp_dir("policy");
    let mut automation = open_automation(&dir);
    automation
        .create_schedule(
            capability_schedule("trim", "text.trim.generate", json!({"text": " hi "})),
            0,
            true,
        )
        .expect("schedule created");

    // First tick under the default policy: fires and completes.
    let report = automation.tick(3_600_000).await;
    assert_eq!(report.fired.len(), 1, "report: {report:?}");
    assert!(report.failed.is_empty(), "report: {report:?}");
    assert!(report.error.is_none(), "report: {report:?}");

    // Another process denies the capability. The daemon's
    // automation service is not restarted and refresh() is not
    // called by hand: the next tick must see the new policy.
    let reauth: Arc<dyn Reauthenticator> = Arc::new(FakeReauth);
    policy_set_with_reauth(
        &dir.join("veytron.db"),
        "text.trim.generate",
        PrincipalKind::User,
        Decision::Deny,
        true,
        &PolicySetOptions::default(),
        true,
        &reauth,
    )
    .expect("external policy change");

    let report = automation.tick(7_200_000).await;
    assert_eq!(report.fired.len(), 1, "report: {report:?}");
    assert_eq!(report.failed.len(), 1, "report: {report:?}");
    let error = report.error.expect("failed occurrence is loud");
    assert_eq!(error.at_unix_ms, 7_200_000);
    assert!(
        error.message.contains("failed occurrences"),
        "error: {error:?}"
    );

    // The refreshed policy is the one in force now.
    assert!(
        automation
            .policy()
            .rules()
            .iter()
            .any(|rule| rule.capability_id.as_str() == "text.trim.generate"
                && rule.decision == Decision::Deny),
        "policy refreshed in place"
    );
    let store = automation.store();
    let guard = store.lock().unwrap();
    let occurrences = guard.list_occurrences("trim").unwrap();
    assert_eq!(occurrences.len(), 2);
    assert_eq!(occurrences[0].status, "completed");
    assert_eq!(occurrences[1].status, "failed");
    assert!(
        occurrences[1]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("policy")),
        "detail: {:?}",
        occurrences[1].detail
    );
}

#[tokio::test]
async fn daemon_agent_removal_takes_effect_without_restart() {
    let dir = temp_dir("agent-removal");
    // Agent registered before the daemon's automation opens, so
    // its offer is in the daemon's starting snapshot.
    external_agents(&dir)
        .add_agent(&agent_manifest("worker"), true, true)
        .expect("agent registered");
    let mut automation = open_automation(&dir);
    let agent_run = veytron_core::CapabilityId::parse("agent.run").unwrap();
    assert!(
        automation
            .snapshot()
            .offers_for(&agent_run)
            .iter()
            .any(|offer| offer.provider_id.as_str() == "agent-worker"),
        "agent offer present at daemon start"
    );
    automation
        .create_schedule(
            capability_schedule(
                "run-worker",
                "agent.run",
                json!({"agent": "worker", "task": "hi"}),
            ),
            0,
            true,
        )
        .expect("schedule created");

    // Another process removes the agent. Until the next tick the
    // daemon snapshot is stale; the tick must refresh it away.
    external_agents(&dir)
        .remove_agent("worker", true, true)
        .expect("agent removed externally");
    assert!(
        automation
            .snapshot()
            .offers_for(&agent_run)
            .iter()
            .any(|offer| offer.provider_id.as_str() == "agent-worker"),
        "snapshot stale before tick (no restart, no manual refresh)"
    );

    let report = automation.tick(3_600_000).await;
    assert!(
        automation
            .snapshot()
            .offers_for(&agent_run)
            .iter()
            .all(|offer| offer.provider_id.as_str() != "agent-worker"),
        "removed agent offer gone after tick"
    );
    // The scheduled run fails explicitly instead of executing a
    // removed agent. (The built-in agent still offers agent.run,
    // so policy asks and the non-interactive schedule is denied.)
    assert_eq!(report.failed.len(), 1, "report: {report:?}");
    assert!(report.error.is_some(), "report: {report:?}");
    let store = automation.store();
    let guard = store.lock().unwrap();
    let occurrences = guard.list_occurrences("run-worker").unwrap();
    assert_eq!(occurrences.len(), 1);
    assert_eq!(occurrences[0].status, "failed");
    assert!(
        occurrences[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("approval")
                || detail.contains("no provider offers agent.run")),
        "detail: {:?}",
        occurrences[0].detail
    );
}

#[tokio::test]
async fn scheduler_failure_visible_in_status_and_doctor() {
    let dir = temp_dir("failure");
    let mut automation = open_automation(&dir);
    automation
        .create_schedule(
            capability_schedule("trim", "text.trim.generate", json!({"text": " hi "})),
            0,
            true,
        )
        .expect("schedule created");

    // Corrupt the stored policy (unknown trigger, carrying a bidi
    // override) so the tick's refresh fails. Refresh failure must
    // fail closed: the due occurrence neither claims nor fires.
    {
        let conn = rusqlite::Connection::open(dir.join("veytron.db")).unwrap();
        conn.execute(
            "INSERT INTO policy_rules(capability_id, principal_kind, decision, \
             owner_id, device_id, trigger_scope) \
             VALUES ('text.trim.generate', 'user', 'deny', \
             'local-owner', 'local-device', ?1)",
            rusqlite::params!["bogus\u{202e}trigger"],
        )
        .unwrap();
    }
    let report = automation.tick(3_600_000).await;
    assert!(report.fired.is_empty(), "fail-closed: {report:?}");
    assert!(report.failed.is_empty(), "report: {report:?}");
    let error = report.error.clone().expect("tick failure is reported");
    assert_eq!(error.at_unix_ms, 3_600_000);
    assert!(error.message.starts_with("refresh:"), "error: {error:?}");
    assert!(
        error.message.contains("unknown trigger"),
        "error: {error:?}"
    );
    // Sanitized: no raw bidi override reaches status/doctor.
    assert!(!error.message.contains('\u{202e}'), "error: {error:?}");
    assert!(error.message.contains("\\u{202e}"), "error: {error:?}");
    {
        let store = automation.store();
        let guard = store.lock().unwrap();
        assert!(
            guard.list_occurrences("trim").unwrap().is_empty(),
            "nothing claimed under a failed refresh"
        );
        // Audited, with the sanitized message, chain intact.
        let entries = guard.audit_entries().unwrap();
        verify_chain(&entries).unwrap();
        let failures: Vec<_> = entries
            .iter()
            .filter(|entry| entry.kind == SCHEDULER_FAILURE_AUDIT_KIND)
            .collect();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].detail_json.contains("unknown trigger"));
        assert!(!failures[0].detail_json.contains('\u{202e}'));
    }

    // Visible in status (from the audit log; no daemon running)
    // and in doctor, at top level and inside the daemon section.
    let paths = DaemonPaths::new(dir.clone());
    let status = daemon::status(&paths).expect("status");
    assert_eq!(status.scheduler_last_error.as_ref(), Some(&error));
    let doctor = daemon::doctor_report(&paths, Path::new("veytron-nonexistent-helper"));
    assert_eq!(
        doctor["scheduler_last_error"]["at_unix_ms"],
        json!(3_600_000)
    );
    assert_eq!(
        doctor["scheduler_last_error"]["message"],
        json!(error.message)
    );
    assert_eq!(
        doctor["daemon"]["scheduler_last_error"]["message"],
        json!(error.message)
    );
    assert!(doctor.get("sandbox").is_some(), "doctor: {doctor}");

    // The same failure on the next tick is reported with a fresh
    // timestamp but not re-audited (no audit spam every tick).
    let report = automation.tick(3_601_000).await;
    let error = report.error.expect("still failing loudly");
    assert_eq!(error.at_unix_ms, 3_601_000);
    {
        let store = automation.store();
        let guard = store.lock().unwrap();
        let count = guard
            .audit_entries()
            .unwrap()
            .iter()
            .filter(|entry| entry.kind == SCHEDULER_FAILURE_AUDIT_KIND)
            .count();
        assert_eq!(count, 1, "identical consecutive failure audited once");
    }

    // Fixing the cause recovers without a restart: the missed
    // occurrence fires on the next tick. The last error remains
    // visible in status as history, with its timestamp.
    {
        let conn = rusqlite::Connection::open(dir.join("veytron.db")).unwrap();
        conn.execute("DELETE FROM policy_rules", []).unwrap();
    }
    let report = automation.tick(3_602_000).await;
    assert_eq!(report.fired.len(), 1, "report: {report:?}");
    assert!(report.error.is_none(), "report: {report:?}");
    let status = daemon::status(&paths).expect("status after recovery");
    let last = status
        .scheduler_last_error
        .expect("last error kept as history");
    // From the audit log: the identical repeat one second later
    // was reported live but not re-audited, so the audited
    // timestamp is when this failure was first seen.
    assert_eq!(last.at_unix_ms, 3_600_000);
}
