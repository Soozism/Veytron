#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Authenticated daemon IPC (issue #72): session token + peer-pid
//! authentication, forged-principal rejection, approval relay bound
//! to the request hash, and real capability/agent execution through
//! the daemon channel — in-process server and separate daemon
//! process. Unix-socket specific raw-client cases are `cfg(unix)`;
//! the Windows named-pipe transport shares the same protocol and
//! validation code above the transport.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use veytron_cli::daemon::DaemonPaths;
use veytron_cli::ipc::{IpcClient, IpcError, SessionToken};
use veytron_cli::store::Store;
use veytron_runtime::DenyApprover;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "veytron-ipc-{name}-{}",
        uuid::Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// In-process daemon IPC server over a fresh data dir, with the
/// token published exactly as `daemon run` publishes it.
struct TestDaemon {
    paths: DaemonPaths,
    token: SessionToken,
    task: tokio::task::JoinHandle<()>,
}

fn start_test_daemon(name: &str) -> TestDaemon {
    let dir = temp_dir(name);
    let paths = DaemonPaths::new(dir);
    // Store must exist for audit appends, as in daemon run.
    drop(Store::open(&paths.db()).unwrap());
    let token = SessionToken::generate().unwrap();
    veytron_cli::ipc::write_token_file(&paths.session_token_file(), &token).unwrap();
    std::fs::write(paths.pid_file(), std::process::id().to_string()).unwrap();
    let listener = veytron_cli::ipc::bind(&paths, token.clone()).unwrap();
    let task = tokio::spawn(listener.serve());
    TestDaemon { paths, token, task }
}

impl TestDaemon {
    fn audit_kinds(&self) -> Vec<(String, String)> {
        let store = Store::open(&self.paths.db()).unwrap();
        store
            .audit_entries()
            .unwrap()
            .into_iter()
            .map(|entry| (entry.kind, entry.detail_json))
            .collect()
    }

    fn rejected_reasons(&self) -> Vec<String> {
        self.audit_kinds()
            .into_iter()
            .filter(|(kind, _)| kind == "ipc_auth_rejected")
            .filter_map(|(_, detail)| {
                serde_json::from_str::<Value>(&detail)
                    .ok()?
                    .get("reason")?
                    .as_str()
                    .map(str::to_owned)
            })
            .collect()
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn connect_client(daemon: &TestDaemon, interactive: bool) -> IpcClient {
    IpcClient::connect(&daemon.paths, interactive, Arc::new(DenyApprover))
        .await
        .unwrap()
}

/// Raw framed client for forged-handshake cases (Unix socket).
#[cfg(unix)]
struct RawClient {
    stream: tokio::net::UnixStream,
    decoder: veytron_sdk::FrameDecoder,
    pending: std::collections::VecDeque<Value>,
}

#[cfg(unix)]
impl RawClient {
    async fn connect(paths: &DaemonPaths) -> Self {
        let stream = tokio::net::UnixStream::connect(paths.ipc_socket())
            .await
            .unwrap();
        Self {
            stream,
            decoder: veytron_sdk::FrameDecoder::new(),
            pending: std::collections::VecDeque::new(),
        }
    }

    async fn send(&mut self, frame: &Value) {
        use tokio::io::AsyncWriteExt;
        let bytes = veytron_sdk::encode_frame(frame).unwrap();
        self.stream.write_all(&bytes).await.unwrap();
    }

    async fn recv(&mut self) -> Option<Value> {
        use tokio::io::AsyncReadExt;
        loop {
            if let Some(frame) = self.pending.pop_front() {
                return Some(frame);
            }
            let mut chunk = [0_u8; 8192];
            let read = tokio::time::timeout(Duration::from_secs(5), self.stream.read(&mut chunk))
                .await
                .unwrap()
                .unwrap();
            if read == 0 {
                return None;
            }
            self.pending
                .extend(self.decoder.push(&chunk[..read]).unwrap());
        }
    }

    /// Sends a hello and returns the daemon's first reply frame.
    async fn hello(&mut self, hello: Value) -> Value {
        self.send(&hello).await;
        self.recv().await.expect("daemon reply frame")
    }
}

fn hello(token: Option<&str>, pid: u32) -> Value {
    let mut frame = json!({
        "type": "hello",
        "protocol": 1,
        "pid": pid,
        "interactive": false,
    });
    if let Some(token) = token {
        frame["token"] = json!(token);
    }
    frame
}

/// Acceptance checklist §4: an IPC request without a valid session
/// token or with a mismatched peer pid is rejected and audited, the
/// User role cannot be forged, and a correctly authenticated
/// session executes in the daemon.
#[tokio::test]
#[cfg(unix)]
async fn sec_ipc_principal_token_and_peer_pid() {
    let daemon = start_test_daemon("sec");
    let own_pid = std::process::id();
    let good_token = daemon.token.to_hex();

    // No token, but claiming the User role: rejected.
    let mut raw = RawClient::connect(&daemon.paths).await;
    let mut claim = hello(None, own_pid);
    claim["principal"] = json!("user");
    claim["role"] = json!("user");
    let reply = raw.hello(claim).await;
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["error"], "unauthorized");

    // Wrong token (well-formed 256-bit hex, wrong value): rejected.
    let mut raw = RawClient::connect(&daemon.paths).await;
    let reply = raw.hello(hello(Some(&"00".repeat(32)), own_pid)).await;
    assert_eq!(reply["error"], "unauthorized");

    // Right token, claimed pid is not the kernel peer pid: rejected.
    let mut raw = RawClient::connect(&daemon.paths).await;
    let reply = raw
        .hello(hello(Some(&good_token), own_pid.wrapping_add(1)))
        .await;
    assert_eq!(reply["error"], "unauthorized");

    // Right token + right pid: welcomed, and a forged principal in
    // the request payload is ignored — execution runs as the
    // session's authenticated user (a `tool` principal would not
    // get this capability under default policy).
    let mut raw = RawClient::connect(&daemon.paths).await;
    let reply = raw.hello(hello(Some(&good_token), own_pid)).await;
    assert_eq!(reply["type"], "welcome");
    raw.send(&json!({
        "type": "request",
        "id": "forged-principal",
        "method": "capability.run",
        "params": {
            "capability_id": "text.trim.generate",
            "input": { "text": "  via ipc  " },
            "principal": "tool",
            "role": "tool",
        },
    }))
    .await;
    let reply = raw.recv().await.expect("response frame");
    assert_eq!(reply["ok"], true, "response: {reply}");
    assert_eq!(reply["output"]["text"], "via ipc");

    // Every rejection was audited with its reason; the wire error
    // stayed generic.
    let reasons = daemon.rejected_reasons();
    assert!(reasons.contains(&"missing_token".to_owned()), "{reasons:?}");
    assert!(reasons.contains(&"bad_token".to_owned()), "{reasons:?}");
    assert!(
        reasons.contains(&"peer_pid_mismatch".to_owned()),
        "{reasons:?}"
    );
    assert!(
        daemon
            .audit_kinds()
            .iter()
            .any(|(kind, _)| kind == "ipc_session_opened")
    );

    // Token file is user-only (0600) and the socket is 0600.
    let token_mode = std::fs::metadata(daemon.paths.session_token_file())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(token_mode, 0o600);
    let socket_mode = std::fs::metadata(daemon.paths.ipc_socket())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(socket_mode, 0o600);
}

/// Real execution through the typed client: capability run and
/// agent run (unknown agent surfaces the daemon's structured
/// error, proving the request was dispatched daemon-side).
#[tokio::test]
async fn ipc_client_executes_capability_and_routes_agent_run() {
    let daemon = start_test_daemon("exec");

    let mut client = connect_client(&daemon, false).await;
    let output = client
        .request(
            "capability.run",
            json!({
                "capability_id": "text.case.generate",
                "input": { "text": "daemon", "mode": "upper" },
            }),
        )
        .await
        .unwrap();
    assert_eq!(output["text"], "DAEMON");

    let mut client = connect_client(&daemon, false).await;
    let error = client
        .request(
            "agent.run",
            json!({ "agent": "no-such-agent", "task": "hi" }),
        )
        .await
        .unwrap_err();
    match error {
        IpcError::Remote { kind, .. } => {
            assert!(
                [
                    "not_found",
                    "agent_unavailable",
                    "invalid_input",
                    "unavailable"
                ]
                .contains(&kind.as_str()),
                "unexpected kind {kind}"
            );
        }
        other => panic!("expected structured remote error, got {other:?}"),
    }

    // Unknown method is a structured refusal, not a hang or crash.
    let mut client = connect_client(&daemon, false).await;
    let error = client.request("policy.set", json!({})).await.unwrap_err();
    assert!(matches!(error, IpcError::Remote { .. }), "{error:?}");
}

/// Approval relay: with an `ask` policy rule, the daemon sends the
/// approval request (binding hash) to the interactive client and
/// executes only on a response echoing that exact hash. A response
/// with a wrong hash is ignored; denial blocks execution.
#[tokio::test]
#[cfg(unix)]
async fn ipc_approval_bound_to_request_hash() {
    let daemon = start_test_daemon("approval");
    // ask rule for a builtin, set directly in the store (the CLI
    // policy path is gated separately; here we need the rule).
    {
        let mut store = Store::open(&daemon.paths.db()).unwrap();
        // Register builtin offers first via a capability list open.
        drop(store);
        let _ = veytron_cli::app::capability_list(&daemon.paths.db()).unwrap();
        store = Store::open(&daemon.paths.db()).unwrap();
        store
            .set_policy_rule(&veytron_runtime::PolicyRule {
                capability_id: veytron_core::CapabilityId::parse("text.trim.generate").unwrap(),
                principal: veytron_core::PrincipalKind::User,
                decision: veytron_runtime::Decision::Ask,
                created_at_unix_ms: None,
                expires_at_unix_ms: None,
                triggers: None,
            })
            .unwrap();
    }

    // Non-interactive session: ask denies in the daemon, no prompt.
    let mut client = connect_client(&daemon, false).await;
    let error = client
        .request(
            "capability.run",
            json!({
                "capability_id": "text.trim.generate",
                "input": { "text": " x " },
            }),
        )
        .await
        .unwrap_err();
    match error {
        IpcError::Remote { kind, .. } => assert_eq!(kind, "approval_required"),
        other => panic!("expected approval_required, got {other:?}"),
    }

    // Interactive session, wrong-hash approval ignored, then the
    // exact-hash approval executes.
    let mut raw = RawClient::connect(&daemon.paths).await;
    let mut hello_frame = hello(Some(&daemon.token.to_hex()), std::process::id());
    hello_frame["interactive"] = json!(true);
    assert_eq!(raw.hello(hello_frame).await["type"], "welcome");
    raw.send(&json!({
        "type": "request",
        "id": "approval-1",
        "method": "capability.run",
        "params": {
            "capability_id": "text.trim.generate",
            "input": { "text": " approved " },
        },
    }))
    .await;
    let prompt = raw.recv().await.expect("approval request frame");
    assert_eq!(prompt["type"], "approval_request", "{prompt}");
    let binding_hash = prompt["approval"]["binding_hash"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(binding_hash, "");
    raw.send(&json!({
        "type": "approval_response",
        "binding_hash": "00".repeat(32),
        "approved": true,
    }))
    .await;
    raw.send(&json!({
        "type": "approval_response",
        "binding_hash": binding_hash,
        "approved": true,
    }))
    .await;
    let reply = raw.recv().await.expect("response frame");
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["output"]["text"], "approved");

    // Interactive session, explicit denial: no execution.
    let mut raw = RawClient::connect(&daemon.paths).await;
    let mut hello_frame = hello(Some(&daemon.token.to_hex()), std::process::id());
    hello_frame["interactive"] = json!(true);
    assert_eq!(raw.hello(hello_frame).await["type"], "welcome");
    raw.send(&json!({
        "type": "request",
        "id": "approval-2",
        "method": "capability.run",
        "params": {
            "capability_id": "text.trim.generate",
            "input": { "text": " denied " },
        },
    }))
    .await;
    let prompt = raw.recv().await.expect("approval request frame");
    let binding_hash = prompt["approval"]["binding_hash"]
        .as_str()
        .unwrap()
        .to_owned();
    raw.send(&json!({
        "type": "approval_response",
        "binding_hash": binding_hash,
        "approved": false,
    }))
    .await;
    let reply = raw.recv().await.expect("response frame");
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["kind"], "approval_required");
}

/// Separate-process end to end: with no daemon running, the CLI
/// starts it detached and executes through IPC; the execution is
/// journaled by the daemon, the session token exists user-only,
/// and `daemon stop` cleans the session up. Agent run with no
/// designated main agent also routes through the daemon and
/// surfaces its structured error instead of executing locally.
#[test]
fn cli_starts_daemon_and_executes_over_ipc() {
    let bin = env!("CARGO_BIN_EXE_veytron");
    let dir = temp_dir("process");
    let data_dir = dir.to_string_lossy().into_owned();
    let input_file = dir.join("input.json");
    std::fs::write(&input_file, r#"{"text":"  separate process  "}"#).unwrap();

    let output = std::process::Command::new(bin)
        .args([
            "--data-dir",
            &data_dir,
            "capability",
            "run",
            "text.trim.generate",
            "--input-file",
        ])
        .arg(&input_file)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "capability run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("separate process"), "{stdout}");

    // The daemon the CLI started is a different process, holding a
    // session token; the IPC session was audited.
    let paths = DaemonPaths::new(dir.clone());
    let daemon_pid: u32 = std::fs::read_to_string(paths.pid_file())
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(daemon_pid, std::process::id());
    assert!(paths.session_token_file().exists());
    let store = Store::open(&paths.db()).unwrap();
    let audit = store.audit_entries().unwrap();
    assert!(
        audit.iter().any(|entry| entry.kind == "ipc_session_opened"),
        "ipc session not audited: {:?}",
        audit.iter().map(|e| &e.kind).collect::<Vec<_>>()
    );
    drop(store);

    // Agent run routes to the daemon too: no main agent designated
    // is the daemon's structured refusal, exit non-zero.
    let task_file = dir.join("task.txt");
    std::fs::write(&task_file, "do the thing").unwrap();
    let output = std::process::Command::new(bin)
        .args(["--data-dir", &data_dir, "agent", "run", "--task-file"])
        .arg(&task_file)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "agent run without main agent must fail: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let output = std::process::Command::new(bin)
        .args(["--data-dir", &data_dir, "daemon", "stop"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "daemon stop failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Session token is removed at shutdown; a stale token must not
    // authenticate against a future daemon session.
    for _ in 0..50 {
        if !paths.session_token_file().exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!paths.session_token_file().exists());
}

struct FakeReauth;
impl veytron_runtime::Reauthenticator for FakeReauth {
    fn reauthenticate(
        &self,
        _reason: &str,
    ) -> Result<veytron_runtime::ReauthProof, veytron_runtime::AgentError> {
        Ok(veytron_runtime::ReauthProof {
            method: "fake_os_reauth".into(),
            verified_at_ms: 1,
        })
    }
}

/// Minimal Ollama-shaped mock: every request gets the same final
/// assistant answer.
async fn mock_ollama(answer: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = json!({
        "message": { "role": "assistant", "content": answer },
        "done_reason": "stop",
        "prompt_eval_count": 5,
        "eval_count": 3,
    })
    .to_string();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let body = body.clone();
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
                    let text = String::from_utf8_lossy(&raw);
                    if let Some(split) = text.find("\r\n\r\n") {
                        for line in text[..split].lines() {
                            if let Some(value) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                content_length = value.trim().parse().unwrap_or(0);
                            }
                        }
                        if raw.len() >= split + 4 + content_length {
                            break;
                        }
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

/// Real agent execution through IPC: the agent loop and its model
/// call run daemon-side (the mock model is hit from the server
/// task, and the result returns over the authenticated channel).
#[tokio::test]
async fn ipc_agent_run_executes_daemon_side() {
    use veytron_runtime::{
        AgentKind, AgentManifest, Budget, DelegationRights, InMemorySecretStore, Locality,
        LocalityPin, ModelBinding, ModelProviderConfig, ModelProviderKind, ModelTrait,
    };

    let daemon = start_test_daemon("agent");
    let base_url = mock_ollama("agent answer via ipc").await;

    // Register provider + agent in the store (setup only; execution
    // below is purely over IPC).
    let automation =
        veytron_cli::automation::Automation::open(&daemon.paths.db(), None, Arc::new(DenyApprover))
            .unwrap();
    let agents = Arc::new(veytron_cli::agent_host::AgentService::with_parts(
        automation.store(),
        Arc::new(InMemorySecretStore::default()),
        Arc::new(FakeReauth),
    ));
    agents
        .add_model_provider(
            &ModelProviderConfig {
                id: "ollama".into(),
                kind: ModelProviderKind::Ollama,
                base_url,
                locality: Locality::Local,
                secret_name: None,
                models: vec![ModelTrait {
                    model: "local-model".into(),
                    context_window_tokens: 128_000,
                    modalities: vec!["text".into()],
                    input_cost_micros_per_1k: 0,
                    output_cost_micros_per_1k: 0,
                    latency_class: veytron_runtime::LatencyClass::Low,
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
    agents
        .add_agent(
            &AgentManifest {
                id: "solo".into(),
                display_name: "Solo".into(),
                kind: AgentKind::BuiltinLoop,
                model_binding: ModelBinding::default(),
                system_prompt_ref: "default".into(),
                system_prompt_hash: None,
                allowed_capabilities: vec!["llm.chat".into()],
                allowed_delegatees: vec![],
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
    drop(agents);
    drop(automation);

    let mut client = connect_client(&daemon, false).await;
    let output = client
        .request("agent.run", json!({ "agent": "solo", "task": "say hi" }))
        .await
        .unwrap();
    assert_eq!(output["text"], "agent answer via ipc", "{output}");
    assert_eq!(output["status"], "done");
}
