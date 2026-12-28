#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Main-agent queue draining (issue #75): a queued scheduled request
//! really executes when the main agent returns, expires with a
//! recorded reason when it does not, and is claimed exactly once
//! under concurrent ticks. Local mock model server only.

use std::collections::VecDeque;
use std::sync::{Arc, Barrier, Mutex};

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use veytron_cli::agent_host::AgentService;
use veytron_cli::automation::Automation;
use veytron_cli::automation_store::AgentQueueRecord;
use veytron_cli::store::Store;
use veytron_core::Principal;
use veytron_runtime::{
    AgentBudget, AgentError, AgentKind, AgentManifest, Budget, DelegationRights, DenyApprover,
    DstFoldPolicy, DstGapPolicy, InMemorySecretStore, LatencyClass, Locality, LocalityPin,
    MissedPolicy, ModelBinding, ModelProviderConfig, ModelProviderKind, ModelTrait, OnUnavailable,
    OverlapPolicy, ReauthProof, Reauthenticator, Schedule, ScheduleKind, ScheduleState,
    ScheduleTarget,
};

struct FakeReauth;
impl Reauthenticator for FakeReauth {
    fn reauthenticate(&self, _reason: &str) -> Result<ReauthProof, AgentError> {
        Ok(ReauthProof {
            method: "fake_os_reauth".into(),
            verified_at_ms: 1,
        })
    }
}

/// Scripted mock HTTP server recording raw requests.
struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

async fn mock_server(responses: Vec<String>) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let recorded = Arc::clone(&recorded);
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
                recorded
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&raw).into_owned());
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
    MockServer {
        base_url: format!("http://{addr}"),
        requests,
    }
}

fn ollama_reply(text: &str) -> String {
    json!({
        "message": {"role": "assistant", "content": text},
        "done_reason": "stop",
        "prompt_eval_count": 12,
        "eval_count": 7,
    })
    .to_string()
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "veytron-agent-queue-{name}-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const BUDGET: AgentBudget = AgentBudget {
    max_tokens: 54321,
    max_cost_micros: 100_000,
    max_steps: 5,
    max_wall_time_ms: 60_000,
};
const FIRE_MS: i64 = 3600 * 1000;

struct Setup {
    automation: Automation,
    agents: Arc<AgentService>,
    dir: std::path::PathBuf,
}

fn setup(name: &str) -> Setup {
    let dir = temp_dir(name);
    let mut automation =
        Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover)).unwrap();
    automation.set_reauth(Arc::new(FakeReauth));
    let agents = Arc::new(AgentService::with_parts(
        automation.store(),
        Arc::new(InMemorySecretStore::default()),
        Arc::new(FakeReauth),
    ));
    automation.set_agents(Arc::clone(&agents));
    Setup {
        automation,
        agents,
        dir,
    }
}

impl Setup {
    /// Creates the hourly main-agent schedule and fires it once with
    /// no main agent designated, so the request lands in the queue.
    async fn queue_one(&mut self, queue_ttl_seconds: u64) -> String {
        self.automation
            .create_schedule(
                Schedule {
                    id: "agent-task".to_owned(),
                    owner_id: "local-owner".to_owned(),
                    device_id: "local-device".to_owned(),
                    kind: ScheduleKind::Interval {
                        seconds: 3600,
                        anchor_ms: 0,
                    },
                    target: ScheduleTarget::MainAgent {
                        task: "summarize my day".to_owned(),
                        budget: BUDGET,
                        on_unavailable: OnUnavailable::Queue,
                        queue_ttl_seconds: Some(queue_ttl_seconds),
                        fallback_agent_id: None,
                    },
                    missed_policy: MissedPolicy::RunOnce,
                    overlap_policy: OverlapPolicy::Skip,
                    dst_gap_policy: DstGapPolicy::Skip,
                    dst_fold_policy: DstFoldPolicy::First,
                    jitter_seconds: 0,
                    state: ScheduleState::Enabled,
                    next_fire_at_ms: None,
                },
                0,
                true,
            )
            .expect("create schedule");
        let report = self.automation.tick(FIRE_MS).await;
        assert_eq!(report.agent_queued.len(), 1, "report: {report:?}");
        assert!(report.agent_executed.is_empty(), "report: {report:?}");
        report.agent_queued[0].clone()
    }

    /// The main agent returns: model provider + agent registered,
    /// designated, and this process refreshed so it can route to it.
    fn main_agent_returns(&mut self, base_url: &str) {
        self.agents
            .add_model_provider(
                &ModelProviderConfig {
                    id: "ollama".into(),
                    kind: ModelProviderKind::Ollama,
                    base_url: base_url.into(),
                    locality: Locality::Local,
                    secret_name: None,
                    models: vec![ModelTrait {
                        model: "local-model".into(),
                        context_window_tokens: 128_000,
                        modalities: vec!["text".into()],
                        input_cost_micros_per_1k: 0,
                        output_cost_micros_per_1k: 0,
                        latency_class: LatencyClass::Low,
                        tool_calling: true,
                        streaming: true,
                    }],
                    enabled: true,
                },
                None,
                true,
                true,
            )
            .unwrap();
        self.agents
            .add_agent(
                &AgentManifest {
                    id: "lead".into(),
                    display_name: "Agent lead".into(),
                    kind: AgentKind::BuiltinLoop,
                    model_binding: ModelBinding::default(),
                    system_prompt_ref: "default".into(),
                    system_prompt_hash: None,
                    allowed_capabilities: vec![
                        "llm.chat".to_owned(),
                        "text.trim.generate".to_owned(),
                    ],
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
                },
                true,
                true,
            )
            .unwrap();
        self.agents
            .designate(&Principal::user(), true, Some("lead"), None)
            .unwrap();
        self.automation.refresh().unwrap();
        let _executor = veytron_cli::app::make_executor(
            &self.automation.store(),
            None,
            Some(Arc::clone(&self.agents)),
            Arc::new(DenyApprover),
            self.automation.snapshot().clone(),
            self.automation.policy().clone(),
        );
    }

    fn occurrence(&self, occurrence_id: &str) -> veytron_cli::automation_store::OccurrenceRecord {
        let store = self.automation.store();
        let guard = store.lock().unwrap();
        guard
            .list_occurrences("agent-task")
            .unwrap()
            .into_iter()
            .find(|record| record.occurrence_id == occurrence_id)
            .expect("occurrence recorded")
    }

    fn queue_record(&self, occurrence_id: &str) -> AgentQueueRecord {
        let store = self.automation.store();
        let guard = store.lock().unwrap();
        guard
            .agent_queue_record(occurrence_id)
            .unwrap()
            .expect("queue record")
    }

    fn audit(&self) -> Vec<veytron_runtime::AuditEntry> {
        let store = self.automation.store();
        let guard = store.lock().unwrap();
        guard.audit_entries().unwrap()
    }
}

#[tokio::test]
async fn queued_agent_request_executes_when_main_agent_returns() {
    let ollama = mock_server(vec![ollama_reply("queued summary")]).await;
    let mut setup = setup("executes");
    let occurrence_id = setup.queue_one(3600).await;

    // Queued is explicitly not executed and not finished.
    let occurrence = setup.occurrence(&occurrence_id);
    assert_eq!(occurrence.status, "queued_agent");
    assert_eq!(occurrence.finished_at_ms, None);
    assert!(
        occurrence
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("not executed")),
        "detail: {:?}",
        occurrence.detail
    );
    assert_eq!(setup.queue_record(&occurrence_id).status, "queued");
    assert_eq!(ollama.requests.lock().unwrap().len(), 0);

    // A tick while the agent is still gone neither executes nor
    // expires the request.
    let report = setup.automation.tick(FIRE_MS + 30_000).await;
    assert!(report.agent_executed.is_empty(), "report: {report:?}");
    assert!(report.expired.is_empty(), "report: {report:?}");
    assert_eq!(setup.queue_record(&occurrence_id).status, "queued");

    setup.main_agent_returns(&ollama.base_url);
    let report = setup.automation.tick(FIRE_MS + 60_000).await;
    assert_eq!(
        report.agent_executed,
        vec![occurrence_id.clone()],
        "report: {report:?} occurrence: {:?}",
        setup.occurrence(&occurrence_id)
    );
    assert!(report.failed.is_empty(), "report: {report:?}");
    assert!(report.expired.is_empty(), "report: {report:?}");

    // It really ran: one model call carrying the recorded task.
    {
        let requests = ollama.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].contains("summarize my day"),
            "recorded task reached the agent: {}",
            requests[0]
        );
    }

    // Queue row and occurrence close as completed, with the recorded
    // budget intact on the queue record.
    let queue = setup.queue_record(&occurrence_id);
    assert_eq!(queue.status, "completed");
    let recorded_budget: AgentBudget = serde_json::from_str(&queue.budget_json).unwrap();
    assert_eq!(recorded_budget, BUDGET);
    let occurrence = setup.occurrence(&occurrence_id);
    assert_eq!(occurrence.status, "completed");
    assert!(occurrence.finished_at_ms.is_some());

    // Journal/audit: claimed then finished, executed, same occurrence.
    let audit = setup.audit();
    for kind in [
        "schedule_agent_queue_queued",
        "schedule_agent_queue_claimed",
        "schedule_agent_queue_finished",
    ] {
        assert!(
            audit
                .iter()
                .any(|entry| entry.kind == kind && entry.correlation_id == occurrence_id),
            "missing audit {kind}: {:?}",
            audit.iter().map(|entry| &entry.kind).collect::<Vec<_>>()
        );
    }
    let finished = audit
        .iter()
        .find(|entry| entry.kind == "schedule_agent_queue_finished")
        .unwrap();
    assert!(
        finished.detail_json.contains("\"executed\":true"),
        "finished audit: {}",
        finished.detail_json
    );

    // Accounting ties the model call to the designated agent.
    let usage = setup.agents.model_usage(10).unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].agent_id.as_deref(), Some("lead"));
    assert!(
        usage[0].principal_chain.join(" ").contains("Agent:lead"),
        "principal chain: {:?}",
        usage[0].principal_chain
    );

    // A later tick does not execute it again.
    let report = setup.automation.tick(FIRE_MS + 120_000).await;
    assert!(report.agent_executed.is_empty(), "report: {report:?}");
    assert_eq!(ollama.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn queued_agent_request_expires_with_recorded_reason() {
    let ollama = mock_server(vec![ollama_reply("too late")]).await;
    let mut setup = setup("expires");
    let occurrence_id = setup.queue_one(60).await;

    let occurrence = setup.occurrence(&occurrence_id);
    assert_eq!(occurrence.status, "queued_agent");
    assert_eq!(occurrence.finished_at_ms, None);

    // TTL passes with no main agent: explicit expiry, never a
    // completion-shaped record.
    let report = setup.automation.tick(FIRE_MS + 61_000).await;
    assert_eq!(report.expired, vec![occurrence_id.clone()]);
    assert!(report.agent_executed.is_empty(), "report: {report:?}");
    let occurrence = setup.occurrence(&occurrence_id);
    assert_eq!(occurrence.status, "expired");
    assert!(occurrence.finished_at_ms.is_some());
    let detail = occurrence.detail.clone().unwrap_or_default();
    assert!(
        detail.contains("agent_unavailable") && detail.contains("not executed"),
        "expiry reason recorded: {detail}"
    );
    assert_eq!(setup.queue_record(&occurrence_id).status, "expired");
    let audit = setup.audit();
    let expired = audit
        .iter()
        .find(|entry| {
            entry.kind == "schedule_agent_queue_expired" && entry.correlation_id == occurrence_id
        })
        .expect("expiry audited");
    assert!(
        expired.detail_json.contains("\"executed\":false")
            && expired.detail_json.contains("not executed"),
        "expiry audit: {}",
        expired.detail_json
    );
    assert!(
        !audit
            .iter()
            .any(|entry| entry.kind == "schedule_agent_queue_finished"
                && entry.correlation_id == occurrence_id),
        "unexecuted request must have no finished record"
    );

    // Expiry is recorded once; later ticks do not re-expire it.
    let report = setup.automation.tick(FIRE_MS + 122_000).await;
    assert!(report.expired.is_empty(), "report: {report:?}");

    // Even when the main agent returns afterwards, the expired
    // request does not execute late.
    setup.main_agent_returns(&ollama.base_url);
    let report = setup.automation.tick(FIRE_MS + 180_000).await;
    assert!(report.agent_executed.is_empty(), "report: {report:?}");
    assert_eq!(ollama.requests.lock().unwrap().len(), 0);
    assert_eq!(setup.occurrence(&occurrence_id).status, "expired");
    assert_eq!(setup.queue_record(&occurrence_id).status, "expired");
}

#[tokio::test]
async fn queued_agent_request_claimed_once() {
    let ollama = mock_server(vec![ollama_reply("once only")]).await;
    let mut setup = setup("claimed-once");
    let occurrence_id = setup.queue_one(3600).await;
    setup.main_agent_returns(&ollama.base_url);

    // A second automation over the same database (daemon + CLI tick
    // racing) drains concurrently: exactly one execution.
    let mut other =
        Automation::open(&setup.dir.join("veytron.db"), None, Arc::new(DenyApprover)).unwrap();
    other.set_reauth(Arc::new(FakeReauth));
    other.set_agents(Arc::clone(&setup.agents));
    other.refresh().unwrap();
    let (first, second) = tokio::join!(
        setup.automation.tick(FIRE_MS + 60_000),
        other.tick(FIRE_MS + 60_000),
    );
    assert_eq!(
        first.agent_executed.len() + second.agent_executed.len(),
        1,
        "first: {first:?} second: {second:?}"
    );
    assert_eq!(ollama.requests.lock().unwrap().len(), 1);
    assert_eq!(setup.queue_record(&occurrence_id).status, "completed");

    // The claim itself is atomic at the store level: two connections
    // racing to claim the same queued request, exactly one wins; the
    // loser can neither claim, expire, nor finish it.
    let race_id = "agent-task@race".to_owned();
    {
        let store = setup.automation.store();
        let guard = store.lock().unwrap();
        assert!(
            guard
                .enqueue_agent_request(&AgentQueueRecord {
                    occurrence_id: race_id.clone(),
                    schedule_id: "agent-task".to_owned(),
                    task: "race".to_owned(),
                    budget_json: serde_json::to_string(&BUDGET).unwrap(),
                    fallback_agent_id: None,
                    status: "queued".to_owned(),
                    expires_at_ms: FIRE_MS + 7_200_000,
                })
                .unwrap()
        );
    }
    let barrier = Arc::new(Barrier::new(2));
    let claims: Vec<bool> = (0..2)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            let db = setup.dir.join("veytron.db");
            let race_id = race_id.clone();
            std::thread::spawn(move || {
                let mut store = Store::open(&db).unwrap();
                barrier.wait();
                store
                    .claim_agent_request(&race_id, FIRE_MS + 60_000)
                    .unwrap()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    assert_eq!(
        claims.iter().filter(|claimed| **claimed).count(),
        1,
        "exactly one claim wins: {claims:?}"
    );

    let store = setup.automation.store();
    let mut guard = store.lock().unwrap();
    // Claimed: expiry cannot take it, a second claim cannot take it.
    assert!(
        !guard
            .expire_agent_queue(FIRE_MS + 7_200_001)
            .unwrap()
            .contains(&race_id),
        "claimed request must not expire underneath execution"
    );
    assert!(
        !guard
            .claim_agent_request(&race_id, FIRE_MS + 60_000)
            .unwrap()
    );
    // Finish closes it once; a duplicate finish is refused.
    assert!(
        guard
            .finish_agent_request(&race_id, "completed", "completed", None, FIRE_MS + 61_000,)
            .unwrap()
    );
    assert!(
        !guard
            .finish_agent_request(&race_id, "failed", "failed", None, FIRE_MS + 62_000)
            .unwrap()
    );
}
