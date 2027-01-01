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
        entrypoint: None,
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
    let (allow_reauth, _allow_calls) = reauthenticator(Mode::Allow, true, Duration::from_secs(5));
    let agents = Arc::new(AgentService::with_parts(
        automation.store(),
        Arc::new(InMemorySecretStore::default()),
        allow_reauth,
    ));
    agents.add_agent(&agent_manifest(), true, true).unwrap();
    agents.set_reauth(reauth);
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
fn agent_and_model_registration_require_reauth_and_removal_revokes_rules() {
    let dir = temp_dir("grant-paths");
    let db = dir.join("veytron.db");
    let automation = Automation::open(&db, None, Arc::new(DenyApprover)).unwrap();
    let (deny_reauth, _calls) = reauthenticator(Mode::Deny, true, Duration::from_secs(5));
    let agents = Arc::new(AgentService::with_parts(
        automation.store(),
        Arc::new(InMemorySecretStore::default()),
        deny_reauth,
    ));

    // Denied re-auth: agent registration persists nothing.
    assert!(agents.add_agent(&agent_manifest(), true, true).is_err());
    // Only the built-in ready agent is present; the refused
    // registration persisted nothing of its own.
    assert_eq!(agents.registry().unwrap().list().len(), 1);
    let (_version, rules) = veytron_cli::app::policy_list(&db).unwrap();
    assert!(rules.is_empty(), "no grant rules on refusal: {rules:?}");

    // Verified: registration writes the persistent allow rules.
    let (allow_reauth, _calls) = reauthenticator(Mode::Allow, true, Duration::from_secs(5));
    agents.set_reauth(allow_reauth);
    agents.add_agent(&agent_manifest(), true, true).unwrap();
    let (_version, rules) = veytron_cli::app::policy_list(&db).unwrap();
    assert!(
        rules
            .iter()
            .any(|rule| rule.capability_id.as_str() == "agent.run"
                && rule.decision == Decision::Allow),
        "registration grant persisted: {rules:?}"
    );

    // Removal revokes the grants registration wrote, except the
    // ones the built-in agent still references.
    agents.remove_agent("lead", true, true).unwrap();
    let (_version, rules) = veytron_cli::app::policy_list(&db).unwrap();
    assert!(
        rules.iter().all(|rule| rule.decision != Decision::Allow
            || rule.capability_id.as_str() == "agent.run"
            || rule.capability_id.as_str() == "llm.chat"),
        "orphan allow rules revoked on removal: {rules:?}"
    );
}

#[test]
fn schedule_creation_requires_confirmation_and_reauth() {
    let dir = temp_dir("schedule-reauth");
    let db = dir.join("veytron.db");
    let mut automation = Automation::open(&db, None, Arc::new(DenyApprover)).unwrap();
    let (allow_reauth, _calls) = reauthenticator(Mode::Allow, true, Duration::from_secs(5));
    automation.set_reauth(allow_reauth);
    automation
        .register_workflow(
            daily_report_definition(&dir.to_string_lossy(), "Asia/Tehran", None),
            true,
        )
        .unwrap();
    let schedule = veytron_cli::automation::daily_report_schedule("Asia/Tehran");

    // Unconfirmed creation is refused before any prompt.
    assert!(
        automation
            .create_schedule(schedule.clone(), 0, false)
            .is_err()
    );

    // Denied re-auth persists no schedule.
    let (deny_reauth, _calls) = reauthenticator(Mode::Deny, true, Duration::from_secs(5));
    automation.set_reauth(deny_reauth);
    assert!(
        automation
            .create_schedule(schedule.clone(), 0, true)
            .is_err()
    );
    assert_reauth_audit(
        &audit_kinds(&automation),
        "denied",
        "create persistent schedule",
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

#[test]
fn agent_registration_never_overwrites_user_deny_and_grants_manual_only() {
    use veytron_core::{CapabilityId, TriggerSource};
    use veytron_runtime::PolicyRule;

    // Pre-existing user deny on llm.chat (agent): registration must
    // fail loudly, persist no agent, and leave the deny intact.
    let dir = temp_dir("agent-deny-conflict");
    let automation =
        Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover)).unwrap();
    {
        let store = automation.store();
        let mut guard = store.lock().unwrap();
        guard
            .set_policy_rule(&PolicyRule::new(
                CapabilityId::parse("llm.chat").unwrap(),
                PrincipalKind::Agent,
                Decision::Deny,
            ))
            .unwrap();
    }
    let (reauth, _calls) = reauthenticator(Mode::Allow, true, Duration::from_secs(5));
    let agents = AgentService::with_parts(
        automation.store(),
        Arc::new(InMemorySecretStore::default()),
        reauth,
    );
    let error = agents
        .add_agent(&agent_manifest(), true, true)
        .expect_err("deny conflict must surface, not be overwritten");
    assert!(error.to_string().contains("not overwritten"), "{error}");
    assert_eq!(
        agents.registry().unwrap().list().len(),
        1,
        "no partial registration (only built-in agent)"
    );
    {
        let store = automation.store();
        let guard = store.lock().unwrap();
        let rule = guard
            .policy_rule(
                &CapabilityId::parse("llm.chat").unwrap(),
                PrincipalKind::Agent,
            )
            .unwrap()
            .unwrap();
        assert_eq!(rule.decision, Decision::Deny);
    }

    // Clean registration writes manual-trigger-only expiring
    // allows, never an all-trigger grant.
    let (automation, _agents, _calls, _dir) = designation_setup(
        "agent-manual-grants",
        Mode::Allow,
        true,
        Duration::from_secs(5),
    );
    let store = automation.store();
    let guard = store.lock().unwrap();
    for (capability, principal) in [
        ("llm.chat", PrincipalKind::Agent),
        ("agent.run", PrincipalKind::User),
    ] {
        let rule = guard
            .policy_rule(&CapabilityId::parse(capability).unwrap(), principal)
            .unwrap()
            .unwrap_or_else(|| panic!("grant for {capability}"));
        assert_eq!(rule.decision, Decision::Allow);
        assert_eq!(
            rule.triggers,
            Some(vec![TriggerSource::Manual]),
            "{capability} grant is manual-only"
        );
        assert!(
            rule.expires_at_unix_ms.is_some(),
            "{capability} grant expires"
        );
    }
}

fn model_config() -> veytron_runtime::ModelProviderConfig {
    use veytron_runtime::{
        LatencyClass, Locality, ModelProviderConfig, ModelProviderKind, ModelTrait,
    };
    ModelProviderConfig {
        id: "cloud".into(),
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: "https://example.invalid/v1".into(),
        locality: Locality::Cloud,
        secret_name: Some("api_key".into()),
        models: vec![ModelTrait {
            model: "cloud-model".into(),
            context_window_tokens: 128_000,
            modalities: vec!["text".into()],
            input_cost_micros_per_1k: 100,
            output_cost_micros_per_1k: 100,
            latency_class: LatencyClass::Low,
            tool_calling: true,
            streaming: true,
        }],
        enabled: true,
    }
}

#[test]
fn model_registration_requires_reauth_and_removal_revokes_only_allow() {
    use veytron_core::CapabilityId;
    use veytron_runtime::{PolicyRule, SecretStore, SecretValue};

    let dir = temp_dir("model-grant-paths");
    let db = dir.join("veytron.db");
    let automation = Automation::open(&db, None, Arc::new(DenyApprover)).unwrap();
    let secrets = Arc::new(InMemorySecretStore::default());
    let (deny_reauth, _calls) = reauthenticator(Mode::Deny, true, Duration::from_secs(5));
    let agents = AgentService::with_parts(
        automation.store(),
        Arc::clone(&secrets) as Arc<dyn SecretStore>,
        deny_reauth,
    );
    let key = SecretValue::new(b"test-key".to_vec());

    // Denied re-auth: model registration persists nothing — no
    // provider, no grant rules, no keychain entry.
    assert!(
        agents
            .add_model_provider(&model_config(), Some(&key), true, true)
            .is_err()
    );
    assert_eq!(agents.providers().unwrap().len(), 0);
    let (_version, rules) = veytron_cli::app::policy_list(&db).unwrap();
    assert!(rules.is_empty(), "no grant rules on refusal: {rules:?}");
    assert!(
        secrets
            .get(&model_config().keychain_entry("local-owner"))
            .is_err(),
        "no key stored on refusal"
    );

    // Verified: registration writes llm.chat allow for user+agent.
    let (allow_reauth, _calls) = reauthenticator(Mode::Allow, true, Duration::from_secs(5));
    agents.set_reauth(allow_reauth);
    agents
        .add_model_provider(&model_config(), Some(&key), true, true)
        .unwrap();
    assert_eq!(agents.providers().unwrap().len(), 1);
    let (_version, rules) = veytron_cli::app::policy_list(&db).unwrap();
    for principal in [PrincipalKind::User, PrincipalKind::Agent] {
        assert!(
            rules
                .iter()
                .any(|rule| rule.capability_id.as_str() == "llm.chat"
                    && rule.principal == principal
                    && rule.decision == Decision::Allow),
            "llm.chat allow for {principal:?}: {rules:?}"
        );
    }

    // User tightens llm.chat/user to deny, then removes the model:
    // the allow grant is revoked, the user deny is NOT deleted.
    {
        let store = automation.store();
        let mut guard = store.lock().unwrap();
        guard
            .set_policy_rule(&PolicyRule::new(
                CapabilityId::parse("llm.chat").unwrap(),
                PrincipalKind::User,
                Decision::Deny,
            ))
            .unwrap();
    }
    agents.remove_model_provider("cloud", true, true).unwrap();
    assert_eq!(agents.providers().unwrap().len(), 0);
    let (_version, rules) = veytron_cli::app::policy_list(&db).unwrap();
    assert!(
        rules
            .iter()
            .any(|rule| rule.capability_id.as_str() == "llm.chat"
                && rule.principal == PrincipalKind::User
                && rule.decision == Decision::Deny),
        "user deny survives model removal: {rules:?}"
    );
    // The agent-principal llm.chat allow survives because the
    // built-in agent still declares llm.chat; the user allow is
    // revoked with the provider.
    assert!(
        !rules
            .iter()
            .any(|rule| rule.decision == Decision::Allow && rule.principal == PrincipalKind::User),
        "orphan user allow revoked: {rules:?}"
    );
    assert!(
        secrets
            .get(&model_config().keychain_entry("local-owner"))
            .is_err(),
        "keychain entry deleted"
    );
}

#[test]
fn agent_removal_keeps_user_deny_and_ask_rules() {
    use veytron_core::CapabilityId;
    use veytron_runtime::PolicyRule;

    let (automation, agents, _calls, dir) = designation_setup(
        "agent-removal-deny",
        Mode::Allow,
        true,
        Duration::from_secs(5),
    );
    // User tightens two of the registration grants after the fact.
    {
        let store = automation.store();
        let mut guard = store.lock().unwrap();
        for (capability, principal, decision) in [
            ("llm.chat", PrincipalKind::Agent, Decision::Deny),
            ("agent.run", PrincipalKind::User, Decision::Ask),
        ] {
            guard
                .set_policy_rule(&PolicyRule::new(
                    CapabilityId::parse(capability).unwrap(),
                    principal,
                    decision,
                ))
                .unwrap();
        }
    }
    agents.remove_agent("lead", true, true).unwrap();
    let (_version, rules) = veytron_cli::app::policy_list(&dir.join("veytron.db")).unwrap();
    assert!(
        rules
            .iter()
            .any(|rule| rule.capability_id.as_str() == "llm.chat"
                && rule.principal == PrincipalKind::Agent
                && rule.decision == Decision::Deny),
        "user deny survives agent removal: {rules:?}"
    );
    assert!(
        rules
            .iter()
            .any(|rule| rule.capability_id.as_str() == "agent.run"
                && rule.principal == PrincipalKind::User
                && rule.decision == Decision::Ask),
        "user ask survives agent removal: {rules:?}"
    );
    assert!(
        !rules.iter().any(|rule| rule.decision == Decision::Allow),
        "orphan allows revoked: {rules:?}"
    );
}

#[test]
fn model_registration_never_overwrites_user_deny() {
    use veytron_core::CapabilityId;
    use veytron_runtime::{PolicyRule, SecretValue};

    let dir = temp_dir("model-deny-conflict");
    let automation =
        Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover)).unwrap();
    {
        let store = automation.store();
        let mut guard = store.lock().unwrap();
        guard
            .set_policy_rule(&PolicyRule::new(
                CapabilityId::parse("llm.chat").unwrap(),
                PrincipalKind::User,
                Decision::Deny,
            ))
            .unwrap();
    }
    let (reauth, _calls) = reauthenticator(Mode::Allow, true, Duration::from_secs(5));
    let agents = AgentService::with_parts(
        automation.store(),
        Arc::new(InMemorySecretStore::default()),
        reauth,
    );
    let config = model_config();
    let key = SecretValue::new(b"test-key".to_vec());
    let error = agents
        .add_model_provider(&config, Some(&key), true, true)
        .expect_err("deny conflict must surface");
    assert!(error.to_string().contains("not overwritten"), "{error}");
    assert!(agents.providers().unwrap().is_empty(), "nothing persisted");
    let store = automation.store();
    let guard = store.lock().unwrap();
    let rule = guard
        .policy_rule(
            &CapabilityId::parse("llm.chat").unwrap(),
            PrincipalKind::User,
        )
        .unwrap()
        .unwrap();
    assert_eq!(rule.decision, Decision::Deny);
}
