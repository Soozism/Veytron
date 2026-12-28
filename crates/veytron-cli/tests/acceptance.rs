#![allow(clippy::expect_used, clippy::unwrap_used)]

//! MVP acceptance scenarios (issue #28), end to end over the real
//! SQLite store, executor, policy, journal and audit chain, with
//! local mocks/fixtures only — no real external calls or keys:
//!
//! 1. `acceptance_deterministic_no_agent`: the daily-report workflow
//!    fires from its schedule with no agent registered or designated,
//!    writes the report, and leaves a verifiable audit chain with
//!    zero model cost.
//! 2. `acceptance_agent_delegation`: a user-designated main agent
//!    delegates to a sub-agent through a mock model provider; the
//!    principal chain and cost accounting are recorded and the
//!    provider key never reaches audit or the database file.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use veytron_cli::activity::SessionEnded;
use veytron_cli::agent_host::AgentService;
use veytron_cli::automation::{Automation, daily_report_definition, daily_report_schedule};
use veytron_core::{DataClassification, Principal};
use veytron_runtime::{
    AgentError, AgentKind, AgentManifest, Budget, DelegationRights, DenyApprover,
    InMemorySecretStore, LatencyClass, Locality, LocalityPin, ModelBinding, ModelProviderConfig,
    ModelProviderKind, ModelTrait, ReauthProof, Reauthenticator, RunState, SecretValue,
    verify_chain,
};

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "veytron-acceptance-{name}-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn acceptance_deterministic_no_agent() {
    let dir = temp_dir("deterministic");
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    // No agent service is attached and no main agent is designated:
    // deterministic execution must be complete on its own.
    let mut automation = Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover))
        .expect("automation opens");
    automation.set_reauth(Arc::new(FakeReauth));

    let (day_start, _) =
        veytron_runtime::local_date_range_ms("Asia/Tehran", "2026-12-26").expect("date range");
    {
        let store = automation.store();
        let guard = store.lock().unwrap();
        for (app, offset_h, duration_ms) in [
            ("editor", 9_i64, 2 * 3600 * 1000_i64),
            ("terminal", 11, 3600 * 1000),
        ] {
            let started = day_start + offset_h * 3600 * 1000;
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

    let definition = daily_report_definition(&reports.to_string_lossy(), "Asia/Tehran", None);
    automation
        .register_workflow(definition, true)
        .expect("register workflow");
    // Registration creates no path grant; the user adds it manually
    // (interactive confirm + OS re-auth gate covered in
    // `path_grants.rs`, store write stands in for it here).
    {
        let store = automation.store();
        let mut guard = store.lock().unwrap();
        guard
            .add_local_path_grant(&veytron_cli::host::PathGrant {
                path: reports.clone(),
                write: true,
            })
            .unwrap();
    }
    let fire_at = day_start + (18 * 3600 + 30 * 60) * 1000;
    automation
        .create_schedule(
            daily_report_schedule("Asia/Tehran"),
            fire_at - 9 * 3600 * 1000,
            true,
        )
        .expect("create schedule");

    let report = automation.tick(fire_at).await;
    assert_eq!(report.fired.len(), 1, "report: {report:?}");
    assert!(report.failed.is_empty(), "report: {report:?}");
    let text = std::fs::read_to_string(reports.join("2026-12-26.md")).expect("report file");
    assert!(text.contains("editor: 2h 00m"), "report: {text}");
    assert!(text.contains("terminal: 1h 00m"), "report: {text}");

    let store = automation.store();
    let guard = store.lock().unwrap();
    verify_chain(&guard.audit_entries().unwrap()).expect("audit chain verifies");
    let runs = guard.list_runs(10).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, RunState::Succeeded);
    assert_eq!(runs[0].model_cost_micros, 0, "no model was involved");
}

struct FakeReauth;
impl Reauthenticator for FakeReauth {
    fn reauthenticate(&self, _reason: &str) -> Result<ReauthProof, AgentError> {
        Ok(ReauthProof {
            method: "fake_os_reauth".into(),
            verified_at_ms: 1,
        })
    }
}

async fn mock_server(responses: Vec<String>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let queue = Arc::clone(&queue);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buffer = [0_u8; 8192];
                let mut content_length = 0_usize;
                loop {
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&raw).into_owned();
                    if let Some(split) = text.find("\r\n\r\n") {
                        for line in text[..split].lines() {
                            if let Some(value) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                content_length = value.trim().parse().unwrap_or(0);
                            }
                        }
                        if text.len() >= split + 4 + content_length {
                            break;
                        }
                    }
                }
                let body = queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| "{}".into());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

fn openai_reply(text: &str, tool_calls: &Value, prompt: u64, completion: u64) -> String {
    json!({
        "choices": [{
            "message": {"role": "assistant", "content": text, "tool_calls": tool_calls},
            "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": prompt, "completion_tokens": completion},
    })
    .to_string()
}

fn agent(id: &str, delegatees: Vec<String>) -> AgentManifest {
    let mut allowed = vec!["llm.chat".to_owned(), "text.trim.generate".to_owned()];
    if !delegatees.is_empty() {
        allowed.push("agent.run".into());
    }
    AgentManifest {
        id: id.into(),
        display_name: format!("Agent {id}"),
        kind: AgentKind::BuiltinLoop,
        model_binding: ModelBinding::default(),
        system_prompt_ref: "default".into(),
        system_prompt_hash: None,
        allowed_capabilities: allowed,
        allowed_delegatees: delegatees,
        budget: Budget::default(),
        delegation: DelegationRights {
            can_delegate: id == "lead",
            max_depth: 3,
            max_parallel: 4,
        },
        locality_pin: LocalityPin::Any,
        enabled: true,
        entrypoint: None,
    }
}

#[tokio::test]
async fn acceptance_agent_delegation() {
    let base_url = mock_server(vec![
        openai_reply(
            "",
            &json!([{
                "id": "call-1",
                "type": "function",
                "function": {
                    "name": "agent_drun",
                    "arguments": json!({
                        "agent": "sub",
                        "task": "summarize the note",
                        "budget": {
                            "max_tokens": 5000,
                            "max_cost_micros": 100_000,
                            "max_steps": 5,
                            "max_time_ms": 60000
                        }
                    }).to_string(),
                },
            }]),
            100,
            50,
        ),
        openai_reply("sub summary", &json!([]), 80, 40),
        openai_reply("final: sub summary", &json!([]), 120, 30),
    ])
    .await;

    let dir = temp_dir("delegation");
    let mut automation = Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover))
        .expect("automation opens");
    let agents = Arc::new(AgentService::with_parts(
        automation.store(),
        Arc::new(InMemorySecretStore::default()),
        Arc::new(FakeReauth),
    ));
    automation.set_agents(Arc::clone(&agents));

    let config = ModelProviderConfig {
        id: "cloud".into(),
        kind: ModelProviderKind::OpenAiCompatible,
        base_url: format!("{base_url}/v1"),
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
    };
    let key = SecretValue::new(b"fixture-key-not-real".to_vec());
    agents
        .add_model_provider(&config, Some(&key), true, true)
        .unwrap();
    agents
        .add_agent(&agent("sub", Vec::new()), true, true)
        .unwrap();
    agents
        .add_agent(&agent("lead", vec!["sub".into()]), true, true)
        .unwrap();
    automation.refresh().unwrap();
    let _executor = veytron_cli::app::make_executor(
        &automation.store(),
        None,
        Some(Arc::clone(&agents)),
        Arc::new(DenyApprover),
        automation.snapshot().clone(),
        automation.policy().clone(),
    );
    let designation = agents
        .designate(&Principal::user(), true, Some("lead"), Some(Some("sub")))
        .unwrap();
    assert_eq!(designation.main_agent_id.as_deref(), Some("lead"));

    let output = agents
        .run_main("do it", None, DataClassification::Personal)
        .await
        .unwrap();
    assert_eq!(output["text"], "final: sub summary");
    assert_eq!(output["status"], "done");

    let usage = agents.model_usage(10).unwrap();
    assert_eq!(usage.len(), 3, "main, sub and final llm.chat calls");
    assert!(
        usage.iter().any(|record| {
            let chain = record.principal_chain.join(" ");
            chain.contains("Agent:lead") && chain.contains("Agent:sub")
        }),
        "principal chain recorded: {usage:?}"
    );

    let store = automation.store();
    let guard = store.lock().unwrap();
    let audit = guard.audit_entries().unwrap();
    verify_chain(&audit).expect("audit chain verifies");
    assert!(
        audit
            .iter()
            .all(|entry| !entry.detail_json.contains("fixture-key-not-real")),
        "key leaked into audit"
    );
    drop(guard);
    let db_bytes = std::fs::read(dir.join("veytron.db")).unwrap();
    assert!(
        !String::from_utf8_lossy(&db_bytes).contains("fixture-key-not-real"),
        "key leaked into database file"
    );
}
