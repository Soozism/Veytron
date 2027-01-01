#![allow(clippy::expect_used, clippy::unwrap_used)]

//! End-to-end agent/model behaviour with local mock HTTP servers:
//! cloud OpenAI-compatible + Ollama providers, delegation with
//! sub-budgets, local-only pinning, streaming, sampling, authoring
//! and designation. No real external calls or keys.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use veytron_cli::agent_host::AgentService;
use veytron_cli::automation::Automation;
use veytron_core::{DataClassification, ErrorKind, Principal, PrincipalChain, PrincipalKind};
use veytron_runtime::mcp::SamplingRequest;
use veytron_runtime::{
    AgentError, AgentKind, AgentManifest, Budget, ChatMessage, ChatRequest, DelegationRights,
    DenyApprover, InMemorySecretStore, LatencyClass, Locality, LocalityPin, ModelBinding,
    ModelProviderConfig, ModelProviderKind, ModelTrait, ReauthProof, Reauthenticator, SecretValue,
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

async fn mock_server(responses: Vec<(String, String)>) -> MockServer {
    // responses: (content_type, body)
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
                // Read headers, then body by content-length.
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
                let (content_type, body) = queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| ("application/json".into(), "{}".into()));
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n\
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

fn openai_reply(text: &str, tool_calls: &Value, prompt: u64, completion: u64) -> (String, String) {
    (
        "application/json".into(),
        json!({
            "choices": [{
                "message": {"role": "assistant", "content": text, "tool_calls": tool_calls},
                "finish_reason": "stop",
            }],
            "usage": {"prompt_tokens": prompt, "completion_tokens": completion},
        })
        .to_string(),
    )
}

fn ollama_reply(text: &str) -> (String, String) {
    (
        "application/json".into(),
        json!({
            "message": {"role": "assistant", "content": text},
            "done_reason": "stop",
            "prompt_eval_count": 12,
            "eval_count": 7,
        })
        .to_string(),
    )
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "veytron-agent-test-{name}-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn model_trait(name: &str, cost: u64) -> ModelTrait {
    ModelTrait {
        model: name.into(),
        context_window_tokens: 128_000,
        modalities: vec!["text".into()],
        input_cost_micros_per_1k: cost,
        output_cost_micros_per_1k: cost,
        latency_class: LatencyClass::Low,
        tool_calling: true,
        streaming: true,
    }
}

fn agent(id: &str, delegatees: Vec<String>, locality: LocalityPin) -> AgentManifest {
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
        locality_pin: locality,
        enabled: true,
        entrypoint: None,
    }
}

struct Setup {
    automation: Automation,
    agents: Arc<AgentService>,
    dir: std::path::PathBuf,
}

fn setup(name: &str) -> Setup {
    let dir = temp_dir(name);
    let mut automation =
        Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover)).unwrap();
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
    fn add_cloud(&mut self, base_url: &str) {
        let config = ModelProviderConfig {
            id: "cloud".into(),
            kind: ModelProviderKind::OpenAiCompatible,
            base_url: format!("{base_url}/v1"),
            locality: Locality::Cloud,
            secret_name: Some("api_key".into()),
            models: vec![model_trait("cloud-model", 100)],
            enabled: true,
        };
        let key = SecretValue::new(b"sk-mock-cloud-key".to_vec());
        self.agents
            .add_model_provider(&config, Some(&key), true, true)
            .unwrap();
    }

    fn add_ollama(&mut self, base_url: &str) {
        let config = ModelProviderConfig {
            id: "ollama".into(),
            kind: ModelProviderKind::Ollama,
            base_url: base_url.into(),
            locality: Locality::Local,
            secret_name: None,
            models: vec![model_trait("local-model", 0)],
            enabled: true,
        };
        self.agents
            .add_model_provider(&config, None, true, true)
            .unwrap();
    }

    fn bind(&mut self) {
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
}

#[tokio::test]
async fn main_delegates_to_sub_with_accounting_and_no_key_leak() {
    let cloud = mock_server(vec![
        // Main agent delegates to sub.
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
        // Sub-agent answers.
        openai_reply("sub summary", &json!([]), 80, 40),
        // Main agent final answer.
        openai_reply("final: sub summary", &json!([]), 120, 30),
    ])
    .await;
    let mut setup = setup("delegate");
    setup.add_cloud(&cloud.base_url);
    setup
        .agents
        .add_agent(&agent("sub", Vec::new(), LocalityPin::Any), true, true)
        .unwrap();
    setup
        .agents
        .add_agent(
            &agent("lead", vec!["sub".into()], LocalityPin::Any),
            true,
            true,
        )
        .unwrap();
    setup.bind();
    // Designation with re-auth, audited.
    let designation = setup
        .agents
        .designate(&Principal::user(), true, Some("lead"), Some(Some("sub")))
        .unwrap();
    assert_eq!(designation.main_agent_id.as_deref(), Some("lead"));

    let output = setup
        .agents
        .run_main("do it", None, DataClassification::Personal)
        .await
        .unwrap();
    assert_eq!(output["text"], "final: sub summary");
    assert_eq!(output["status"], "done");

    let requests = cloud.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .all(|request| request.contains("Authorization: Bearer sk-mock-cloud-key")),
        "key sent only as Authorization header"
    );
    drop(requests);

    // Accounting: three llm.chat rows, sub call chain includes main+sub.
    let usage = setup.agents.model_usage(10).unwrap();
    assert_eq!(usage.len(), 3);
    assert!(
        usage.iter().any(
            |record| record.principal_chain.join(" ").contains("Agent:lead")
                && record.principal_chain.join(" ").contains("Agent:sub")
        ),
        "principal chain accounting: {usage:?}"
    );
    assert!(usage.iter().all(|record| record.cost_micros > 0));
    assert!(
        usage
            .iter()
            .all(|record| record.routing_json.contains("chosen_provider_id")),
        "routing decision recorded"
    );

    // Key absent from audit, journal-facing records and the DB file.
    let store = setup.automation.store();
    let guard = store.lock().unwrap();
    let audit = guard.audit_entries().unwrap();
    assert!(
        audit
            .iter()
            .any(|entry| entry.kind == "main_agent_designation_changed")
    );
    assert!(
        audit
            .iter()
            .all(|entry| !entry.detail_json.contains("sk-mock-cloud-key")),
        "key leaked into audit"
    );
    drop(guard);
    let db_bytes = std::fs::read(setup.dir.join("veytron.db")).unwrap();
    assert!(
        !String::from_utf8_lossy(&db_bytes).contains("sk-mock-cloud-key"),
        "key leaked into database file"
    );
}

#[tokio::test]
async fn local_only_and_sensitive_never_reach_cloud() {
    let cloud = mock_server(vec![openai_reply("cloud answer", &json!([]), 10, 5)]).await;
    let ollama = mock_server(vec![
        ollama_reply("local answer"),
        ollama_reply("local again"),
    ])
    .await;
    let mut setup = setup("local-only");
    setup.add_cloud(&cloud.base_url);
    setup.add_ollama(&ollama.base_url);
    setup
        .agents
        .add_agent(
            &agent("local", Vec::new(), LocalityPin::LocalOnly),
            true,
            true,
        )
        .unwrap();
    setup.bind();

    let output = setup
        .agents
        .run_agent_as_user("local", "hi", None, DataClassification::Personal)
        .await
        .unwrap();
    assert_eq!(output["text"], "local answer");
    assert_eq!(
        cloud.requests.lock().unwrap().len(),
        0,
        "local-only pinned call reached cloud"
    );
    assert_eq!(ollama.requests.lock().unwrap().len(), 1);

    // Sensitive classification also stays local.
    let output = setup
        .agents
        .run_agent_as_user("local", "secret stuff", None, DataClassification::Sensitive)
        .await
        .unwrap();
    assert_eq!(output["text"], "local again");
    assert_eq!(cloud.requests.lock().unwrap().len(), 0);

    // Route test records the decision without sending context.
    let decision = setup
        .agents
        .route_test(&ChatRequest {
            messages: vec![ChatMessage::user("x")],
            tools: Vec::new(),
            provider_id: None,
            model: None,
            locality_pin: LocalityPin::LocalOnly,
            classification: DataClassification::Personal,
            max_output_tokens: 16,
            min_context_window_tokens: 0,
            stream: false,
            max_cost_micros: None,
        })
        .unwrap();
    assert_eq!(decision.chosen_provider_id, "ollama");
    assert_eq!(decision.chosen_locality, "local");
}

#[tokio::test]
async fn streaming_cloud_and_ollama_assemble() {
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"lo\",\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"text_dtrim_dgenerate\",\"arguments\":\"{\\\"text\\\":\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\" hi \\\"}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
        "data: [DONE]\n\n",
    );
    let cloud = mock_server(vec![("text/event-stream".into(), sse.into())]).await;
    let ndjson = concat!(
        "{\"message\":{\"role\":\"assistant\",\"content\":\"loc\"},\"done\":false}\n",
        "{\"message\":{\"role\":\"assistant\",\"content\":\"al\"},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":3,\"eval_count\":2}\n",
    );
    let ollama = mock_server(vec![("application/x-ndjson".into(), ndjson.into())]).await;
    let mut setup = setup("streaming");
    setup.add_cloud(&cloud.base_url);
    setup.add_ollama(&ollama.base_url);
    setup.bind();

    let request = ChatRequest {
        messages: vec![ChatMessage::user("hi")],
        tools: Vec::new(),
        provider_id: Some("cloud".into()),
        model: None,
        locality_pin: LocalityPin::Any,
        classification: DataClassification::Personal,
        max_output_tokens: 100,
        min_context_window_tokens: 0,
        stream: true,
        max_cost_micros: None,
    };
    let response = setup
        .agents
        .chat_via_executor(
            Principal::user(),
            PrincipalChain::root(),
            "corr-stream",
            request,
            Duration::from_secs(30),
            veytron_core::TriggerSource::Manual,
        )
        .await
        .unwrap();
    assert_eq!(response.text, "hello");
    assert_eq!(response.streamed_chunks, 3);
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].name, "text.trim.generate");
    assert_eq!(response.usage.total(), 15);

    let request = ChatRequest {
        messages: vec![ChatMessage::user("hi")],
        tools: Vec::new(),
        provider_id: Some("ollama".into()),
        model: None,
        locality_pin: LocalityPin::LocalOnly,
        classification: DataClassification::Personal,
        max_output_tokens: 100,
        min_context_window_tokens: 0,
        stream: true,
        max_cost_micros: None,
    };
    let response = setup
        .agents
        .chat_via_executor(
            Principal::user(),
            PrincipalChain::root(),
            "corr-stream-2",
            request,
            Duration::from_secs(30),
            veytron_core::TriggerSource::Manual,
        )
        .await
        .unwrap();
    assert_eq!(response.text, "local");
    assert_eq!(response.streamed_chunks, 2);
    assert_eq!(response.cost_micros, 0);
}

#[tokio::test]
async fn authoring_direct_llm_and_sampling_router() {
    let definition = json!({
        "id": "trim-note",
        "version": "1.0.0",
        "title": "Trim note",
        "run_input_schema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
        "run_cap_ms": 60000,
        "steps": [{
            "id": "trim",
            "kind": "capability",
            "capability_id": "text.trim.generate",
            "major_version": 1,
            "input": {"text": {"ref": "run.text"}},
            "on_failure": "stop",
            "optional": false
        }]
    });
    let cloud = mock_server(vec![
        openai_reply(&definition.to_string(), &json!([]), 200, 100),
        openai_reply("sampled text", &json!([]), 20, 10),
    ])
    .await;
    let mut setup = setup("authoring");
    setup.add_cloud(&cloud.base_url);
    setup.bind();

    // No main agent designated: authoring uses direct llm.chat.
    let service = setup.automation.authoring(None);
    let draft = service
        .create_draft(
            "draft-1".into(),
            "trim the note text",
            None,
            setup.automation.snapshot(),
            setup.automation.policy(),
            1_000,
        )
        .await
        .unwrap();
    assert_eq!(draft.definition.id, "trim-note");
    assert!(draft.cost.cost_micros > 0, "authoring cost recorded");
    let registered = service
        .approve_draft(
            "draft-1",
            true,
            setup.automation.snapshot(),
            setup.automation.policy(),
            2_000,
        )
        .unwrap();
    assert_eq!(registered.definition.id, "trim-note");

    // Sampling routes through llm.chat under tool policy. Grant the
    // tool rule explicitly (as the CLI sampling flag does), refresh,
    // rebind, then sample.
    {
        let store = setup.automation.store();
        let mut guard = store.lock().unwrap();
        guard
            .set_policy_rule(&veytron_runtime::PolicyRule::new(
                veytron_core::CapabilityId::parse("llm.chat").unwrap(),
                PrincipalKind::Tool,
                veytron_runtime::Decision::Allow,
            ))
            .unwrap();
    }
    setup.bind();
    let router = setup.agents.sampling_router();
    let outcome = router
        .sample(SamplingRequest {
            server_id: "alpha".into(),
            messages: json!([{"role": "user", "content": {"type": "text", "text": "say hi"}}]),
            system_prompt: Some("you are helpful".into()),
            max_tokens: 100,
            locality_pin: LocalityPin::Any,
            classification: veytron_core::DataClassification::Personal,
            max_cost_micros: 1_000_000,
        })
        .await
        .unwrap();
    assert_eq!(outcome.text, "sampled text");
    // Sensitive local-only sampling must not reach the cloud mock:
    // no local provider is registered, so it fails closed.
    let local_only = router
        .sample(SamplingRequest {
            server_id: "alpha".into(),
            messages: json!([{"role": "user", "content": {"type": "text", "text": "say hi"}}]),
            system_prompt: None,
            max_tokens: 100,
            locality_pin: LocalityPin::LocalOnly,
            classification: veytron_core::DataClassification::Sensitive,
            max_cost_micros: 1_000_000,
        })
        .await;
    assert!(local_only.is_err(), "local-only sampling stays off cloud");
    let usage = setup.agents.model_usage(10).unwrap();
    assert!(
        usage
            .iter()
            .any(|record| record.principal_chain.join(" ").contains("Tool:alpha")),
        "sampling accounted under tool chain"
    );
}

#[tokio::test]
async fn zero_main_authoring_unavailable_and_designation_refused_without_reauth() {
    let mut setup = setup("zero-main");
    setup.bind();
    // No main, no model: authoring reports model_unavailable.
    let service = setup.automation.authoring(None);
    let error = service
        .create_draft(
            "draft-x".into(),
            "make a workflow",
            None,
            setup.automation.snapshot(),
            setup.automation.policy(),
            1_000,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ModelUnavailable);
    // run_main with zero main agents: agent_unavailable.
    let error = setup
        .agents
        .run_main("hi", None, DataClassification::Personal)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("agent_unavailable"), "{error}");
    // Designation with the honest unavailable re-authenticator fails.
    setup
        .agents
        .add_agent(&agent("main", Vec::new(), LocalityPin::Any), true, true)
        .unwrap();
    let honest = AgentService::with_parts(
        setup.automation.store(),
        Arc::new(InMemorySecretStore::default()),
        Arc::new(veytron_runtime::UnavailableReauthenticator),
    );
    let error = honest
        .designate(&Principal::user(), true, Some("main"), None)
        .unwrap_err();
    assert!(error.to_string().contains("re-authentication"), "{error}");
    // An agent principal can never designate, even with re-auth.
    let error = setup
        .agents
        .designate(
            &Principal {
                kind: PrincipalKind::Agent,
                id: "main".into(),
            },
            true,
            Some("main"),
            None,
        )
        .unwrap_err();
    assert!(error.to_string().contains("policy_denied"), "{error}");
}

#[tokio::test]
async fn sub_budget_floor_lets_sub_run() {
    let cloud = mock_server(vec![
        openai_reply(
            "",
            &json!([{
                "id": "call-1",
                "type": "function",
                "function": {
                    "name": "agent_drun",
                    "arguments": json!({
                        "agent": "sub",
                        "task": "expensive",
                        "budget": {
                            "max_tokens": 10,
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
        openai_reply("sub done", &json!([]), 120, 30),
        openai_reply("lead final", &json!([]), 120, 30),
    ])
    .await;
    let mut setup = setup("sub-budget");
    setup.add_cloud(&cloud.base_url);
    setup
        .agents
        .add_agent(&agent("sub", Vec::new(), LocalityPin::Any), true, true)
        .unwrap();
    setup
        .agents
        .add_agent(
            &agent("lead", vec!["sub".into()], LocalityPin::Any),
            true,
            true,
        )
        .unwrap();
    setup.bind();
    let output = setup
        .agents
        .run_agent_as_user("lead", "delegate", None, DataClassification::Personal)
        .await
        .unwrap();
    // The delegation budget floor raises the model's tiny budget,
    // so the sub-agent runs instead of failing on 10 tokens.
    assert_eq!(output["text"], "lead final");
    assert_eq!(cloud.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn cost_ceiling_refuses_before_provider_call() {
    let cloud = mock_server(vec![openai_reply("never sent", &json!([]), 10, 5)]).await;
    let mut setup = setup("cost-ceiling");
    setup.add_cloud(&cloud.base_url);
    setup
        .agents
        .add_agent(&agent("solo", Vec::new(), LocalityPin::Any), true, true)
        .unwrap();
    setup.bind();
    let budget = Budget {
        max_cost_micros: 1,
        ..Budget::default()
    };
    let error = setup
        .agents
        .run_agent_as_user("solo", "hi", Some(budget), DataClassification::Personal)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("budget_exceeded"),
        "expected budget_exceeded, got {error}"
    );
    assert_eq!(
        cloud.requests.lock().unwrap().len(),
        0,
        "cost ceiling must refuse before any provider call"
    );
}

const EXTERNAL_AGENT_PY: &str = r#"
import json, struct, sys
inp, out = sys.stdin.buffer, sys.stdout.buffer
def read_msg():
    head = inp.read(4)
    if len(head) < 4: return None
    (length,) = struct.unpack(">I", head)
    return json.loads(inp.read(length))
def send(msg):
    body = json.dumps(msg).encode()
    out.write(struct.pack(">I", len(body)) + body); out.flush()
def reply(msg, kind, payload):
    send({"type": kind,
          "message_id": "00000000-0000-7000-8000-000000000001",
          "request_id": msg.get("request_id"),
          "correlation_id": msg.get("correlation_id", "x"),
          "payload": payload})
while True:
    msg = read_msg()
    if msg is None: break
    kind = msg["type"]
    if kind == "hello":
        reply(msg, "hello_ack", {"protocol_versions": ["1.0"],
              "provider_id": msg["payload"]["provider_id"]})
    elif kind == "describe":
        reply(msg, "describe_result", {"capabilities": [{"id": "agent.run"}]})
    elif kind == "invoke":
        # Ask the host to run a capability under our ceiling.
        send({"type": "capability_request",
              "message_id": "00000000-0000-7000-8000-000000000002",
              "request_id": "00000000-0000-7000-8000-000000000003",
              "correlation_id": msg.get("correlation_id", "x"),
              "payload": {"capability_id": "text.trim.generate",
                          "input": {"text": "  external hi  "}}})
        result = read_msg()
        trimmed = result["payload"]["output"]["text"]
        reply(msg, "invoke_result", {"output": {
            "summary": "external: " + trimmed, "status": "done",
            "usage": {"tokens": 0}}})
    elif kind == "shutdown":
        break
"#;

#[tokio::test]
#[allow(unsafe_code)]
async fn external_agent_process_runs_in_sandbox_with_capability_requests() {
    // SAFETY: test setup before any spawn.
    unsafe {
        std::env::set_var("VEYTRON_HELPER_EXE", env!("CARGO_BIN_EXE_veytron"));
    }
    let mut setup = setup("external-agent");
    let script = setup.dir.join("external_agent.py");
    std::fs::write(&script, EXTERNAL_AGENT_PY).unwrap();
    let mut manifest = agent("ext", Vec::new(), LocalityPin::Any);
    manifest.kind = AgentKind::ExternalProcess;
    manifest.entrypoint = Some(vec![
        "/usr/bin/python3".to_owned(),
        script.to_string_lossy().into_owned(),
    ]);
    setup.agents.add_agent(&manifest, true, true).unwrap();
    setup.bind();
    let output = setup
        .agents
        .run_agent_as_user("ext", "trim it", None, DataClassification::Personal)
        .await
        .expect("external agent runs");
    assert_eq!(output["summary"], "external: external hi");
    assert_eq!(output["status"], "done");
}
