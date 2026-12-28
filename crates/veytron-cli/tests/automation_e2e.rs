//! Scheduler/workflow/daily-report/authoring end to end over the real
//! SQLite store, executor, policy, journal and audit chain. The daily
//! report runs unattended on consecutive days with an MCP step; scope
//! deviation asks again and is denied unattended.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::Mutex;

use serde_json::json;
use veytron_cli::activity::SessionEnded;
use veytron_cli::automation::{Automation, daily_report_definition, daily_report_schedule};
#[cfg(target_os = "linux")]
use veytron_cli::host::PathGrant;
#[cfg(target_os = "linux")]
use veytron_cli::mcp_host::{CommandConfirmer, McpHost, McpServerSpec};
#[cfg(target_os = "linux")]
use veytron_runtime::mcp::{McpCallbacks, McpServerConfig};
use veytron_runtime::{
    AgentBudget, AgentError, AuthoringError, DenyApprover, DstFoldPolicy, DstGapPolicy, LlmChat,
    LlmChatRequest, LlmChatResponse, MissedPolicy, OnUnavailable, OverlapPolicy, ReauthProof,
    Reauthenticator, Registry, RunState, Schedule, ScheduleKind, ScheduleState, ScheduleTarget,
    verify_chain,
};

/// Workflow registration is OS re-auth gated; tests inject a fake
/// provider that verifies, standing in for Windows Hello / polkit.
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
        "veytron-automation-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Unix ms of 18:30 Asia/Tehran on a date (15:00 UTC).
fn tehran_1830(date: &str) -> i64 {
    let (start, _) = veytron_runtime::local_date_range_ms("Asia/Tehran", date).expect("date range");
    start + (18 * 3600 + 30 * 60) * 1000
}

fn seed_sessions(automation: &Automation, date: &str) {
    let (start, _) = veytron_runtime::local_date_range_ms("Asia/Tehran", date).expect("date range");
    let store = automation.store();
    let guard = store.lock().unwrap();
    for (app, offset_h, duration_ms) in [
        ("editor", 9_i64, 2 * 3600 * 1000_i64),
        ("terminal", 11, 3600 * 1000),
        ("editor", 13, 1800 * 1000),
    ] {
        let started = start + offset_h * 3600 * 1000;
        guard
            .insert_activity_session(&SessionEnded {
                app: app.to_owned(),
                title: None,
                started_at_ms: started,
                ended_at_ms: started + duration_ms,
                duration_ms,
            })
            .unwrap();
    }
}

fn open_automation(dir: &std::path::Path) -> Automation {
    let mut automation = Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover))
        .expect("automation opens");
    automation.set_reauth(Arc::new(FakeReauth));
    automation
}

/// Adds the reports path grant the way the user now must: manually,
/// as a separate act from workflow registration (the interactive
/// confirm + OS re-auth gate itself is covered in `path_grants.rs`;
/// here the store write stands in for that completed gate).
fn grant_reports(automation: &Automation, reports: &std::path::Path) {
    let store = automation.store();
    let mut guard = store.lock().unwrap();
    guard
        .add_local_path_grant(&PathGrant {
            path: reports.to_path_buf(),
            write: true,
        })
        .unwrap();
}

#[tokio::test]
async fn daily_report_runs_unattended_on_consecutive_days() {
    let dir = temp_dir("daily");
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    let mut automation = open_automation(&dir);
    seed_sessions(&automation, "2026-12-26"); // Saturday
    seed_sessions(&automation, "2026-12-27"); // Sunday
    let definition = daily_report_definition(&reports.to_string_lossy(), "Asia/Tehran", None);
    // Non-interactive registration is refused.
    assert!(
        automation
            .register_workflow(definition.clone(), false)
            .is_err()
    );
    automation
        .register_workflow(definition, true)
        .expect("register");
    grant_reports(&automation, &reports);
    // Schedule created Saturday morning; tick at 18:30 fires day one.
    let saturday_morning = tehran_1830("2026-12-26") - 9 * 3600 * 1000;
    let schedule = automation
        .create_schedule(daily_report_schedule("Asia/Tehran"), saturday_morning, true)
        .expect("schedule");
    assert_eq!(schedule.next_fire_at_ms, Some(tehran_1830("2026-12-26")));

    let report = automation.tick(tehran_1830("2026-12-26")).await;
    assert_eq!(report.fired.len(), 1, "report: {report:?}");
    assert!(report.failed.is_empty(), "report: {report:?}");
    let day_one = std::fs::read_to_string(reports.join("2026-12-26.md")).expect("day one report");
    assert!(day_one.contains("# Daily report — 2026-12-26"));
    assert!(day_one.contains("editor: 2h 30m"));
    assert!(day_one.contains("terminal: 1h 00m"));

    // Ticking again at the same instant does not duplicate the run.
    let report = automation.tick(tehran_1830("2026-12-26")).await;
    assert_eq!(report.fired.len(), 0);

    // Next day fires again unattended.
    let report = automation.tick(tehran_1830("2026-12-27")).await;
    assert_eq!(report.fired.len(), 1);
    assert!(reports.join("2026-12-27.md").exists());

    // Audit chain intact, correlation per run, zero model cost.
    let store = automation.store();
    let guard = store.lock().unwrap();
    verify_chain(&guard.audit_entries().unwrap()).unwrap();
    let runs = guard.list_runs(10).unwrap();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|run| run.state == RunState::Succeeded));
    assert!(runs.iter().all(|run| run.model_cost_micros == 0));
    assert!(
        runs.iter()
            .all(|run| run.correlation_id.starts_with("schedule:daily-report@"))
    );
    let occurrences = guard.list_occurrences("daily-report").unwrap();
    assert_eq!(occurrences.len(), 2);
    assert!(
        occurrences
            .iter()
            .all(|o| o.status == "completed" && !o.missed)
    );
}

#[tokio::test]
async fn missed_run_once_catches_up_exactly_once_after_sleep() {
    let dir = temp_dir("missed");
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    let mut automation = open_automation(&dir);
    seed_sessions(&automation, "2026-12-28");
    automation
        .register_workflow(
            daily_report_definition(&reports.to_string_lossy(), "Asia/Tehran", None),
            true,
        )
        .expect("register");
    grant_reports(&automation, &reports);
    automation
        .create_schedule(
            daily_report_schedule("Asia/Tehran"),
            tehran_1830("2026-12-26") - 3600 * 1000,
            true,
        )
        .expect("schedule");
    // Laptop asleep Sat 18:30 through Mon evening; wake Mon 20:00.
    let wake = tehran_1830("2026-12-28") + 90 * 60 * 1000;
    let report = automation.tick(wake).await;
    assert_eq!(report.fired.len(), 1, "run_once fires once: {report:?}");
    assert_eq!(report.skipped.len(), 2);
    assert!(reports.join("2026-12-28.md").exists());
    assert!(!reports.join("2026-12-26.md").exists());
    // Second tick after wake: nothing more.
    let report = automation.tick(wake + 1000).await;
    assert_eq!(report.fired.len(), 0);
    let store = automation.store();
    let guard = store.lock().unwrap();
    let occurrences = guard.list_occurrences("daily-report").unwrap();
    assert_eq!(
        occurrences
            .iter()
            .filter(|o| o.status == "completed")
            .count(),
        1
    );
    assert_eq!(
        occurrences.iter().filter(|o| o.status == "skipped").count(),
        2
    );
    assert!(occurrences.iter().all(|o| o.missed));
}

#[tokio::test]
async fn scope_deviation_denied_unattended_and_writes_nothing() {
    let dir = temp_dir("deviation");
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    let mut automation = open_automation(&dir);
    automation
        .register_workflow(
            daily_report_definition(&reports.to_string_lossy(), "Asia/Tehran", None),
            true,
        )
        .expect("register");
    grant_reports(&automation, &reports);
    // A date that escapes the approved directory: the write step falls
    // out of the approved scope, asks, and the unattended approver
    // denies. No file appears inside or outside the reports dir.
    let run = automation
        .run_workflow("daily-report", None, json!({"date": "../../escape"}))
        .await
        .expect("run completes with denial recorded");
    assert_ne!(run.state, RunState::Succeeded);
    assert!(!dir.join("escape.md").exists());
    assert_eq!(std::fs::read_dir(&reports).unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
struct YesConfirmer;
#[cfg(target_os = "linux")]
impl CommandConfirmer for YesConfirmer {
    fn confirm_command(&self, _server_id: &str, _argv: &[String]) -> bool {
        true
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn daily_report_with_mcp_step_through_policy() {
    let dir = temp_dir("daily-mcp");
    let reports = dir.join("reports");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&reports).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    let automation = open_automation(&dir);
    seed_sessions(&automation, "2026-12-26");
    // Connect the alpha MCP fixture into a registry seeded from the
    // store (built-ins + local providers already persisted).
    let store = automation.store();
    let registry = {
        let guard = store.lock().unwrap();
        guard.load_registry().unwrap()
    };
    let registry = Arc::new(Mutex::new(registry));
    let host = Arc::new(McpHost::new());
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut config = McpServerConfig::new("alpha");
    config.allowed_schemes = vec!["file".to_owned()];
    config.path_grants = vec![data_dir.clone()];
    host.connect(
        McpServerSpec {
            config,
            argv: vec![
                std::env::var("VEYTRON_TEST_PYTHON")
                    .unwrap_or_else(|_| "/usr/bin/python3".to_owned()),
                fixtures
                    .join("alpha_server.py")
                    .to_string_lossy()
                    .into_owned(),
                "--data-dir".to_owned(),
                data_dir.to_string_lossy().into_owned(),
            ],
            data_dir: dir.join("server-data"),
            helper_exe: PathBuf::from(env!("CARGO_BIN_EXE_veytron")),
            path_grants: vec![
                PathGrant {
                    path: fixtures,
                    write: false,
                },
                PathGrant {
                    path: data_dir,
                    write: false,
                },
            ],
            env: Vec::new(),
            callbacks: McpCallbacks::default(),
        },
        &YesConfirmer,
        Some(Arc::clone(&registry)),
    )
    .await
    .expect("alpha connects");
    let policy = {
        let guard = store.lock().unwrap();
        guard.load_policy().unwrap()
    };
    let mut automation = Automation::from_parts(
        store,
        registry.lock().unwrap().snapshot(),
        policy,
        Some(Arc::clone(&host)),
        Arc::new(DenyApprover),
    );
    automation.set_reauth(Arc::new(FakeReauth));
    automation
        .register_workflow(
            daily_report_definition(
                &reports.to_string_lossy(),
                "Asia/Tehran",
                Some("mcp.alpha.echo"),
            ),
            true,
        )
        .expect("register with mcp step");
    grant_reports(&automation, &reports);
    automation
        .create_schedule(
            daily_report_schedule("Asia/Tehran"),
            tehran_1830("2026-12-26") - 3600 * 1000,
            true,
        )
        .expect("schedule");
    let report = automation.tick(tehran_1830("2026-12-26")).await;
    assert_eq!(report.fired.len(), 1, "report: {report:?}");
    assert!(report.failed.is_empty(), "report: {report:?}");
    let markdown = std::fs::read_to_string(reports.join("2026-12-26.md")).expect("report written");
    assert!(
        markdown.contains("daily-report 2026-12-26"),
        "mcp note in report: {markdown}"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn main_agent_target_queues_or_fails_without_touching_deterministic() {
    let dir = temp_dir("agent-target");
    let mut automation = open_automation(&dir);
    let budget = AgentBudget {
        max_tokens: 1000,
        max_cost_micros: 1000,
        max_steps: 5,
        max_wall_time_ms: 60_000,
    };
    let base = Schedule {
        id: "agent-task".to_owned(),
        owner_id: "local-owner".to_owned(),
        device_id: "local-device".to_owned(),
        kind: ScheduleKind::Interval {
            seconds: 3600,
            anchor_ms: 0,
        },
        target: ScheduleTarget::MainAgent {
            task: "summarize my day".to_owned(),
            budget,
            on_unavailable: OnUnavailable::Queue,
            queue_ttl_seconds: Some(60),
            fallback_agent_id: None,
        },
        missed_policy: MissedPolicy::RunOnce,
        overlap_policy: OverlapPolicy::Skip,
        dst_gap_policy: DstGapPolicy::Skip,
        dst_fold_policy: DstFoldPolicy::First,
        jitter_seconds: 0,
        state: ScheduleState::Enabled,
        next_fire_at_ms: None,
    };
    automation
        .create_schedule(base.clone(), 0, true)
        .expect("create");
    let report = automation.tick(3600 * 1000).await;
    assert_eq!(report.agent_queued.len(), 1);
    // TTL expiry is explicit, never silent deletion.
    let report = automation.tick(3600 * 1000 + 61_000).await;
    assert_eq!(report.expired.len(), 1);
    let store = automation.store();
    {
        let guard = store.lock().unwrap();
        let occurrences = guard.list_occurrences("agent-task").unwrap();
        assert_eq!(occurrences[0].status, "expired");
    }

    // Fail mode: structured agent_unavailable.
    let mut failing = base;
    failing.id = "agent-fail".to_owned();
    if let ScheduleTarget::MainAgent {
        on_unavailable,
        queue_ttl_seconds,
        ..
    } = &mut failing.target
    {
        *on_unavailable = OnUnavailable::Fail;
        *queue_ttl_seconds = None;
    }
    automation
        .create_schedule(failing, 0, true)
        .expect("create");
    let report = automation.tick(3600 * 1000).await;
    assert!(report.failed.iter().any(|id| id.starts_with("agent-fail@")));
    let guard = store.lock().unwrap();
    let occurrences = guard.list_occurrences("agent-fail").unwrap();
    assert_eq!(occurrences[0].status, "agent_unavailable");
}

struct ScriptedChat {
    text: String,
}
impl LlmChat for ScriptedChat {
    fn chat<'a>(
        &'a self,
        _request: LlmChatRequest,
    ) -> Pin<Box<dyn Future<Output = Result<LlmChatResponse, AuthoringError>> + Send + 'a>> {
        let text = self.text.clone();
        Box::pin(async move {
            Ok(LlmChatResponse {
                text,
                model: "test-double-1".to_owned(),
                input_tokens: 10,
                output_tokens: 10,
                cost_micros: 100,
            })
        })
    }
}

#[tokio::test]
async fn authored_draft_cannot_schedule_until_approved_then_runs() {
    let dir = temp_dir("authoring");
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    let mut automation = open_automation(&dir);
    seed_sessions(&automation, "2026-12-26");
    let definition = daily_report_definition(&reports.to_string_lossy(), "Asia/Tehran", None);
    let chat = Arc::new(ScriptedChat {
        text: serde_json::to_string(&definition).unwrap(),
    });
    let service = automation.authoring(Some(chat));
    let draft = service
        .create_draft(
            "draft-1".to_owned(),
            "write my daily report every workday evening",
            None,
            automation.snapshot(),
            automation.policy(),
            1000,
        )
        .await
        .expect("draft");
    assert!(draft.preview.text.contains("file.text.write"));
    // Scheduling the unapproved draft's workflow id is refused: only
    // registered definitions can be scheduled.
    assert!(
        automation
            .create_schedule(daily_report_schedule("Asia/Tehran"), 0, true)
            .is_err()
    );
    // Approval registers it; scheduling and unattended execution work,
    // with no model call in the execution path.
    automation.approve_draft("draft-1", true).expect("approve");
    grant_reports(&automation, &reports);
    automation
        .create_schedule(
            daily_report_schedule("Asia/Tehran"),
            tehran_1830("2026-12-26") - 3600 * 1000,
            true,
        )
        .expect("schedule after approval");
    let report = automation.tick(tehran_1830("2026-12-26")).await;
    assert_eq!(report.fired.len(), 1);
    assert!(reports.join("2026-12-26.md").exists());
    let store = automation.store();
    let guard = store.lock().unwrap();
    let runs = guard.list_runs(5).unwrap();
    assert_eq!(runs[0].model_cost_micros, 0);
    // Draft cost was recorded at authoring time.
    let stored = guard.load_draft("draft-1").unwrap().expect("draft stored");
    assert_eq!(stored.cost.cost_micros, 100);
}

#[tokio::test]
async fn restart_resumes_incomplete_run_without_repeating_steps() {
    let dir = temp_dir("restart");
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    let automation = open_automation(&dir);
    seed_sessions(&automation, "2026-12-26");
    automation
        .register_workflow(
            daily_report_definition(&reports.to_string_lossy(), "Asia/Tehran", None),
            true,
        )
        .expect("register");
    grant_reports(&automation, &reports);
    // Journal a crashed run: read+generate succeeded, write intent only.
    let workflow = automation.load_workflow("daily-report", None).unwrap();
    let store = automation.store();
    {
        let guard = store.lock().unwrap();
        let run = veytron_runtime::RunRecord {
            run_id: "run-crashed".to_owned(),
            correlation_id: "corr-crashed".to_owned(),
            workflow,
            input: json!({"date": "2026-12-26"}),
            pinned_main_provider_id: None,
            trigger: veytron_core::TriggerSource::Schedule,
            occurrence_id: Some("daily-report@1".to_owned()),
            schedule_id: Some("daily-report".to_owned()),
            state: RunState::Running,
            steps: std::collections::BTreeMap::default(),
            model_cost_micros: 0,
            report: Vec::new(),
            started_at_ms: veytron_cli::store::now_unix_ms(),
            finished_at_ms: None,
        };
        guard.create_run(&run).unwrap();
        for (step_id, output) in [
            ("read-sessions", json!({"sessions": []})),
            ("generate", json!({"markdown": "# resumed\n"})),
        ] {
            guard
                .upsert_step(
                    "run-crashed",
                    &veytron_runtime::StepRecord {
                        step_id: step_id.to_owned(),
                        state: veytron_runtime::StepState::Succeeded,
                        idempotency_key: format!("run-crashed:{step_id}"),
                        execution_id: None,
                        input: None,
                        output: Some(output),
                        error_kind: None,
                        detail: None,
                        non_deterministic: false,
                        started_at_ms: run.started_at_ms,
                        finished_at_ms: Some(run.started_at_ms),
                    },
                )
                .unwrap();
        }
    }
    // Fresh service instance = daemon restart.
    let mut restarted = open_automation(&dir);
    let resumed = restarted.resume_incomplete().await.resumed;
    assert_eq!(resumed, 1);
    let markdown = std::fs::read_to_string(reports.join("2026-12-26.md")).expect("report");
    assert_eq!(markdown, "# resumed\n");
    let guard = store.lock().unwrap();
    let run = guard.load_run("run-crashed").unwrap().expect("run");
    assert_eq!(run.state, RunState::Succeeded);
    // The write executed exactly once in the journal.
    assert_eq!(guard.journal_count("succeeded").unwrap(), 1);
}

#[test]
fn registry_snapshot_is_available_for_validation() {
    // Guard: local providers are registered by open_app so definitions
    // validate against them.
    let dir = temp_dir("registry");
    let automation = open_automation(&dir);
    let snapshot = automation.snapshot();
    for capability in [
        "activity.session.read",
        "report.daily.generate",
        "file.text.write",
        "file.text.delete",
    ] {
        let id = veytron_core::CapabilityId::parse(capability).unwrap();
        assert!(!snapshot.offers_for(&id).is_empty(), "{capability} offered");
    }
    let _registry = Registry::new();
}

#[tokio::test]
async fn registration_creates_no_path_grant_and_file_step_fails_closed() {
    // Fail-closed by design: registering (even with confirmation +
    // re-authentication) mints no standing path grant, because a
    // derived grant cannot be tied to the workflow lifecycle. The
    // write step is denied until the user adds the grant manually.
    let dir = temp_dir("no-auto-grant");
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    let mut automation = open_automation(&dir);
    seed_sessions(&automation, "2026-12-26");
    automation
        .register_workflow(
            daily_report_definition(&reports.to_string_lossy(), "Asia/Tehran", None),
            true,
        )
        .expect("register");
    {
        let store = automation.store();
        let guard = store.lock().unwrap();
        assert!(
            guard.list_local_path_grants().unwrap().is_empty(),
            "registration must not create a path grant"
        );
    }
    let run = automation
        .run_workflow("daily-report", None, json!({"date": "2026-12-26"}))
        .await
        .expect("run completes with denial recorded");
    assert_ne!(run.state, RunState::Succeeded);
    assert!(!reports.join("2026-12-26.md").exists());

    // After the manual grant, the same workflow runs.
    grant_reports(&automation, &reports);
    let run = automation
        .run_workflow("daily-report", None, json!({"date": "2026-12-26"}))
        .await
        .expect("run after manual grant");
    assert_eq!(run.state, RunState::Succeeded);
    assert!(reports.join("2026-12-26.md").exists());
}
