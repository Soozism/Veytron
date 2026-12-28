#![allow(clippy::expect_used, clippy::unwrap_used)]

//! OS re-authentication gates on the three standing-authority paths:
//! main-agent designation, sensitive policy changes, and workflow
//! registration / draft approval. A fake platform verifier stands in
//! for Windows Hello / polkit; allow, deny, timeout, and
//! non-interactive behavior are exercised on every path, including
//! audit entries and "nothing persisted on refusal".

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use veytron_cli::agent_host::AgentService;
use veytron_cli::app::{PolicySetOptions, policy_change_requires_reauth, policy_set_with_reauth};
use veytron_cli::automation::{Automation, daily_report_definition};
use veytron_cli::reauth::{OsReauthenticator, ReauthDenial, ReauthVerifier};
use veytron_core::{Principal, PrincipalKind};
use veytron_runtime::{
    AgentKind, AgentManifest, AuthoringCost, Budget, Decision, DelegationRights, DenyApprover,
    DraftPreview, DraftState, InMemorySecretStore, LocalityPin, ModelBinding, Reauthenticator,
    WorkflowDraft,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Allow,
    Deny,
    Slow,
}

/// Fake platform verifier counting prompt attempts.
struct FakeVerifier {
    mode: Mode,
    calls: Arc<AtomicUsize>,
}

impl ReauthVerifier for FakeVerifier {
    fn method_name(&self) -> &'static str {
        "fake_os_reauth"
    }

    fn verify(&self, _reason: &str, _timeout: Duration) -> Result<(), ReauthDenial> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.mode {
            Mode::Allow => Ok(()),
            Mode::Deny => Err(ReauthDenial {
                method: "fake_os_reauth".into(),
                detail: "verification was canceled".into(),
            }),
            Mode::Slow => {
                std::thread::sleep(Duration::from_secs(2));
                Ok(())
            }
        }
    }
}

fn reauthenticator(
    mode: Mode,
    interactive: bool,
    timeout: Duration,
) -> (Arc<dyn Reauthenticator>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let verifier = Arc::new(FakeVerifier {
        mode,
        calls: Arc::clone(&calls),
    });
    (
        Arc::new(OsReauthenticator::with_verifier(
            verifier,
            interactive,
            timeout,
        )),
        calls,
    )
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("veytron-reauth-{name}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn audit_kinds(automation: &Automation) -> Vec<(String, String)> {
    let store = automation.store();
    let guard = store.lock().unwrap();
    guard
        .audit_entries()
        .unwrap()
        .into_iter()
        .map(|entry| (entry.kind, entry.detail_json))
        .collect()
}

fn assert_reauth_audit(entries: &[(String, String)], outcome: &str, reason_part: &str) {
    let attempts: Vec<&(String, String)> = entries
        .iter()
        .filter(|(kind, _)| kind == "os_reauth_attempt")
        .collect();
    let results: Vec<&(String, String)> = entries
        .iter()
        .filter(|(kind, _)| kind == "os_reauth_result")
        .collect();
    assert!(!attempts.is_empty(), "attempt audited: {entries:?}");
    assert!(
        attempts
            .iter()
            .any(|(_, detail)| detail.contains("fake_os_reauth") && detail.contains(reason_part)),
        "attempt carries method+reason: {attempts:?}"
    );
    assert!(
        results.iter().any(|(_, detail)| {
            detail.contains(&format!("\"outcome\":\"{outcome}\""))
                && detail.contains("fake_os_reauth")
                && detail.contains(reason_part)
        }),
        "result carries method+reason+outcome {outcome}: {results:?}"
    );
}

fn agent_manifest() -> AgentManifest {
    AgentManifest {
        id: "lead".into(),
        display_name: "Agent lead".into(),
        kind: AgentKind::BuiltinLoop,
        model_binding: ModelBinding::default(),
        system_prompt_ref: "default".into(),
        system_prompt_hash: None,
        allowed_capabilities: vec!["llm.chat".into()],
        allowed_delegatees: Vec::new(),
        budget: Budget::default(),
        delegation: DelegationRights {
            can_delegate: false,
            max_depth: 3,
            max_parallel: 4,
        },
        locality_pin: LocalityPin::Any,
        enabled: true,
    }
}

fn designation_setup(
    name: &str,
    mode: Mode,
    interactive: bool,
    timeout: Duration,
) -> (Automation, Arc<AgentService>, Arc<AtomicUsize>, PathBuf) {
    let dir = temp_dir(name);
    let automation =
        Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover)).unwrap();
    let (reauth, calls) = reauthenticator(mode, interactive, timeout);
    let agents = Arc::new(AgentService::with_parts(
        automation.store(),
        Arc::new(InMemorySecretStore::default()),
        reauth,
    ));
    agents.add_agent(&agent_manifest(), true, true).unwrap();
    (automation, agents, calls, dir)
}

#[test]
fn designation_allow_deny_timeout_and_non_interactive() {
    // Allow: designation persists with the verified method.
    let (automation, agents, calls, _dir) =
        designation_setup("designate-allow", Mode::Allow, true, Duration::from_secs(5));
    let designation = agents
        .designate(&Principal::user(), true, Some("lead"), None)
        .expect("verified designation");
    assert_eq!(designation.main_agent_id.as_deref(), Some("lead"));
    assert_eq!(designation.auth_method.as_deref(), Some("fake_os_reauth"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_reauth_audit(
        &audit_kinds(&automation),
        "verified",
        "designate main agent",
    );

    // Deny: refused, previous (empty) designation unchanged, audited.
    let (automation, agents, _calls, _dir) =
        designation_setup("designate-deny", Mode::Deny, true, Duration::from_secs(5));
    let error = agents
        .designate(&Principal::user(), true, Some("lead"), None)
        .expect_err("canceled verification refuses designation");
    assert!(error.to_string().contains("canceled"), "{error}");
    assert_eq!(agents.registry().unwrap().designation().main_agent_id, None);
    assert_reauth_audit(&audit_kinds(&automation), "denied", "designate main agent");

    // Timeout: a prompt that outlives the deadline denies, even
    // though the fake would eventually verify.
    let (automation, agents, _calls, _dir) = designation_setup(
        "designate-slow",
        Mode::Slow,
        true,
        Duration::from_millis(50),
    );
    let started = std::time::Instant::now();
    let error = agents
        .designate(&Principal::user(), true, Some("lead"), None)
        .expect_err("timed-out verification refuses designation");
    assert!(error.to_string().contains("timed out"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(agents.registry().unwrap().designation().main_agent_id, None);
    assert_reauth_audit(&audit_kinds(&automation), "denied", "designate main agent");

    // Non-interactive: denied before prompting; verifier never runs.
    let (automation, agents, calls, _dir) = designation_setup(
        "designate-piped",
        Mode::Allow,
        false,
        Duration::from_secs(5),
    );
    let error = agents
        .designate(&Principal::user(), true, Some("lead"), None)
        .expect_err("non-interactive channel refuses designation");
    assert!(error.to_string().contains("non-interactive"), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no prompt attempted");
    assert_eq!(agents.registry().unwrap().designation().main_agent_id, None);
    assert_reauth_audit(&audit_kinds(&automation), "denied", "designate main agent");
}

#[test]
fn policy_widening_requires_reauth_tightening_does_not() {
    assert!(policy_change_requires_reauth(Decision::Allow));
    assert!(policy_change_requires_reauth(Decision::Ask));
    assert!(!policy_change_requires_reauth(Decision::Deny));

    for (name, mode, interactive, timeout, should_pass, needle) in [
        (
            "policy-allow",
            Mode::Allow,
            true,
            Duration::from_secs(5),
            true,
            "",
        ),
        (
            "policy-deny",
            Mode::Deny,
            true,
            Duration::from_secs(5),
            false,
            "canceled",
        ),
        (
            "policy-slow",
            Mode::Slow,
            true,
            Duration::from_millis(50),
            false,
            "timed out",
        ),
        (
            "policy-piped",
            Mode::Allow,
            false,
            Duration::from_secs(5),
            false,
            "non-interactive",
        ),
    ] {
        let dir = temp_dir(name);
        let db = dir.join("veytron.db");
        let (reauth, calls) = reauthenticator(mode, interactive, timeout);
        let result = policy_set_with_reauth(
            &db,
            "file.text.write",
            PrincipalKind::Agent,
            Decision::Allow,
            true,
            &PolicySetOptions::default(),
            true,
            &reauth,
        );
        if should_pass {
            result.expect("verified policy widening persists");
        } else {
            let error = result.expect_err("unverified policy widening refused");
            assert!(error.to_string().contains(needle), "{name}: {error}");
            if !interactive {
                assert_eq!(calls.load(Ordering::SeqCst), 0, "no prompt attempted");
            }
            // Nothing persisted: no allow rule for the capability.
            let (_version, rules) = veytron_cli::app::policy_list(&db).unwrap();
            assert!(
                !rules.iter().any(|rule| {
                    rule.capability_id.as_str() == "file.text.write"
                        && rule.decision == Decision::Allow
                }),
                "{name}: refused widening must not persist: {rules:?}"
            );
        }
        // Attempt+result audited with method, reason, outcome.
        let automation = Automation::open(&db, None, Arc::new(DenyApprover)).unwrap();
        assert_reauth_audit(
            &audit_kinds(&automation),
            if should_pass { "verified" } else { "denied" },
            "change policy for file.text.write",
        );
    }

    // Tightening to deny needs no prompt: the user can always lock a
    // capability down, even when verification would fail.
    let dir = temp_dir("policy-tighten");
    let db = dir.join("veytron.db");
    let (reauth, calls) = reauthenticator(Mode::Deny, true, Duration::from_secs(5));
    policy_set_with_reauth(
        &db,
        "file.text.write",
        PrincipalKind::Agent,
        Decision::Deny,
        true,
        &PolicySetOptions::default(),
        true,
        &reauth,
    )
    .expect("tightening persists without re-auth");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no prompt for tightening");
}

#[test]
fn workflow_registration_and_draft_approval_require_reauth() {
    for (name, mode, interactive, timeout, should_pass, needle) in [
        (
            "workflow-allow",
            Mode::Allow,
            true,
            Duration::from_secs(5),
            true,
            "",
        ),
        (
            "workflow-deny",
            Mode::Deny,
            true,
            Duration::from_secs(5),
            false,
            "canceled",
        ),
        (
            "workflow-slow",
            Mode::Slow,
            true,
            Duration::from_millis(50),
            false,
            "timed out",
        ),
        (
            "workflow-piped",
            Mode::Allow,
            false,
            Duration::from_secs(5),
            false,
            "non-interactive",
        ),
    ] {
        let dir = temp_dir(name);
        let reports = dir.join("reports");
        std::fs::create_dir_all(&reports).unwrap();
        let mut automation =
            Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover)).unwrap();
        let (reauth, calls) = reauthenticator(mode, interactive, timeout);
        automation.set_reauth(reauth);
        let definition = daily_report_definition(&reports.to_string_lossy(), "Asia/Tehran", None);
        let result = automation.register_workflow(definition, true);
        if should_pass {
            result.expect("verified registration persists");
            assert!(automation.load_workflow("daily-report", None).is_ok());
        } else {
            let error = result.expect_err("unverified registration refused");
            assert!(error.to_string().contains(needle), "{name}: {error}");
            if !interactive {
                assert_eq!(calls.load(Ordering::SeqCst), 0, "no prompt attempted");
            }
            assert!(
                automation.load_workflow("daily-report", None).is_err(),
                "{name}: refused registration must persist nothing"
            );
        }
        assert_reauth_audit(
            &audit_kinds(&automation),
            if should_pass { "verified" } else { "denied" },
            "register workflow daily-report",
        );
    }
}

#[test]
fn draft_approval_requires_reauth_and_refusal_leaves_draft_pending() {
    // Draft approval: refusal leaves the draft pending and registers
    // nothing; verification registers it.
    let dir = temp_dir("draft-approval");
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    let mut automation =
        Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover)).unwrap();
    let definition = daily_report_definition(&reports.to_string_lossy(), "Asia/Tehran", None);
    {
        let store = automation.store();
        let guard = store.lock().unwrap();
        guard
            .save_draft(&WorkflowDraft {
                draft_id: "draft-1".into(),
                instruction: "daily report".into(),
                definition,
                preview: DraftPreview {
                    workflow_id: "daily-report".into(),
                    version: "1.0.0".into(),
                    title: "Daily report".into(),
                    non_deterministic: false,
                    steps: Vec::new(),
                    sensitive_scope: veytron_runtime::ApprovedScope::default(),
                    diff: Vec::new(),
                    text: "preview".into(),
                },
                cost: AuthoringCost::default(),
                state: DraftState::PendingApproval,
                base_workflow_id: None,
                base_version: None,
                created_at_ms: 1,
            })
            .unwrap();
    }
    let (reauth, _calls) = reauthenticator(Mode::Deny, true, Duration::from_secs(5));
    automation.set_reauth(reauth);
    let error = automation
        .approve_draft("draft-1", true)
        .expect_err("unverified draft approval refused");
    assert!(error.to_string().contains("canceled"), "{error}");
    assert!(automation.load_workflow("daily-report", None).is_err());
    {
        let store = automation.store();
        let guard = store.lock().unwrap();
        assert_eq!(
            guard.load_draft("draft-1").unwrap().unwrap().state,
            DraftState::PendingApproval,
            "refused approval leaves the draft pending"
        );
    }
    assert_reauth_audit(
        &audit_kinds(&automation),
        "denied",
        "approve workflow draft draft-1",
    );

    let (reauth, _calls) = reauthenticator(Mode::Allow, true, Duration::from_secs(5));
    automation.set_reauth(reauth);
    automation
        .approve_draft("draft-1", true)
        .expect("verified draft approval registers");
    assert!(automation.load_workflow("daily-report", None).is_ok());
    assert_reauth_audit(
        &audit_kinds(&automation),
        "verified",
        "approve workflow draft draft-1",
    );
}

#[test]
fn destructive_allow_registration_requires_expiry_and_double_confirmation() {
    let dir = temp_dir("policy-destructive-expiry");
    let db = dir.join("veytron.db");
    let (reauth, _calls) = reauthenticator(Mode::Allow, true, Duration::from_secs(5));

    // Re-auth alone does not open a destructive capability to
    // non-manual triggers: no expiry / no second confirmation.
    let refused = policy_set_with_reauth(
        &db,
        "file.text.delete",
        PrincipalKind::User,
        Decision::Allow,
        true,
        &PolicySetOptions::default(),
        true,
        &reauth,
    );
    assert!(refused.is_err(), "bare destructive allow must be refused");
    let (_version, rules) = veytron_cli::app::policy_list(&db).unwrap();
    assert!(
        !rules
            .iter()
            .any(|rule| rule.capability_id.as_str() == "file.text.delete"),
        "refused rule must not persist: {rules:?}"
    );

    // With a <=90-day expiry and double confirmation it registers,
    // and the expiry/scope round-trip through the store.
    policy_set_with_reauth(
        &db,
        "file.text.delete",
        PrincipalKind::User,
        Decision::Allow,
        true,
        &PolicySetOptions {
            expires_days: Some(30),
            triggers: None,
            double_confirmed: true,
        },
        true,
        &reauth,
    )
    .expect("double-confirmed expiring destructive allow registers");
    let (_version, rules) = veytron_cli::app::policy_list(&db).unwrap();
    let rule = rules
        .iter()
        .find(|rule| rule.capability_id.as_str() == "file.text.delete")
        .expect("rule persisted");
    assert!(rule.expires_at_unix_ms.is_some(), "expiry persisted");
    assert!(rule.created_at_unix_ms.is_some(), "creation persisted");
}
