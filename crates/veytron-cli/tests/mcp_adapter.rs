//! MCP adapter acceptance: two real stdio MCP servers (standalone
//! Python fixtures, spawned sandboxed through the process host)
//! executing through the registry/policy/executor pipeline, plus the
//! security invariants of docs/04-integration/mcp-adapter.md.
#![cfg(target_os = "linux")]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use veytron_cli::host::PathGrant;
use veytron_cli::mcp_host::{CommandConfirmer, McpHost, McpHostError, McpServerSpec};
use veytron_core::{
    CapabilityId, ErrorKind, Idempotency, Principal, PrincipalChain, PrincipalKind, SideEffect,
    TriggerSource, TrustTier,
};
use veytron_runtime::mcp::{
    DiscoveryReport, ElicitationHandler, ElicitationRequest, ElicitationResponse, McpCallbacks,
    McpEvent, McpServerConfig, McpSession, SamplingOutcome, SamplingPolicy, SamplingRequest,
    SamplingRouter,
};
use veytron_runtime::{
    ApprovalRequest, Approver, AuditSink, CancellationToken, DenyApprover, ExecutionOutcome,
    ExecutionRequest, Executor, IntentEntry, JournalSink, PolicyEngine, Registry,
};

fn helper_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_veytron"))
}

fn python() -> String {
    std::env::var("VEYTRON_TEST_PYTHON").unwrap_or_else(|_| "/usr/bin/python3".to_owned())
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "veytron-mcp-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct YesConfirmer;
impl CommandConfirmer for YesConfirmer {
    fn confirm_command(&self, _server_id: &str, _argv: &[String]) -> bool {
        true
    }
}

struct NoConfirmer;
impl CommandConfirmer for NoConfirmer {
    fn confirm_command(&self, _server_id: &str, _argv: &[String]) -> bool {
        false
    }
}

struct YesApprover;
impl Approver for YesApprover {
    fn approve(&self, _request: &ApprovalRequest) -> bool {
        true
    }
}

#[derive(Default)]
struct MemoryJournal {
    intents: Mutex<Vec<String>>,
    outcomes: Mutex<Vec<ExecutionOutcome>>,
}
impl JournalSink for MemoryJournal {
    fn record_intent(&self, intent: &IntentEntry<'_>) -> Result<(), String> {
        self.intents
            .lock()
            .unwrap()
            .push(intent.request.capability_id.as_str().to_owned());
        Ok(())
    }
    fn record_outcome(&self, _id: &str, outcome: &ExecutionOutcome) -> Result<(), String> {
        self.outcomes.lock().unwrap().push(outcome.clone());
        Ok(())
    }
}

#[derive(Default)]
struct MemoryAudit {
    events: Mutex<Vec<(String, String)>>,
}
impl AuditSink for MemoryAudit {
    fn record(&self, kind: &str, _correlation: &str, detail: &str) -> Result<(), String> {
        self.events
            .lock()
            .unwrap()
            .push((kind.to_owned(), detail.to_owned()));
        Ok(())
    }
}

struct Harness {
    host: Arc<McpHost>,
    registry: Arc<Mutex<Registry>>,
    journal: Arc<MemoryJournal>,
    audit: Arc<MemoryAudit>,
    data_dir: PathBuf,
    base: PathBuf,
}

impl Harness {
    fn session(&self, provider_id: &str) -> McpSession {
        self.host.session(provider_id).expect("session hosted")
    }

    async fn execute(
        &self,
        capability: &str,
        input: Value,
        principal: PrincipalKind,
        approver: Arc<dyn Approver>,
    ) -> Result<Value, veytron_runtime::ExecutionError> {
        let executor = Executor::new(
            Arc::new(HostHandler(Arc::clone(&self.host))),
            Arc::clone(&self.journal),
            Arc::clone(&self.audit),
            approver,
        );
        let snapshot = self.registry.lock().unwrap().snapshot();
        let (principal, chain) = match principal {
            PrincipalKind::User => (Principal::user(), PrincipalChain::root()),
            kind => {
                let caller = Principal {
                    kind,
                    id: "caller-1".to_owned(),
                };
                let mut chain = PrincipalChain::root();
                chain.principals.push(caller.clone());
                (caller, chain)
            }
        };
        let request = ExecutionRequest::new(
            format!("exec-{capability}"),
            "corr-1".to_owned(),
            CapabilityId::parse(capability).unwrap(),
            input,
            principal,
            chain,
            TriggerSource::Manual,
        );
        executor
            .execute(
                &snapshot,
                &PolicyEngine::new(),
                request,
                CancellationToken::new(),
            )
            .await
            .map(|result| result.output)
    }
}

struct HostHandler(Arc<McpHost>);
impl veytron_runtime::ProviderHandler for HostHandler {
    fn invoke<'a>(
        &'a self,
        offer: &'a veytron_runtime::ProviderOffer,
        input: Value,
        context: veytron_runtime::InvokeContext,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Value, veytron_runtime::ProviderError>> + Send + 'a>>
    {
        veytron_runtime::ProviderHandler::invoke(&*self.0, offer, input, context, cancel)
    }
}

fn alpha_config(data_dir: &std::path::Path) -> McpServerConfig {
    let mut config = McpServerConfig::new("alpha");
    config.allowed_schemes = vec![
        "file".to_owned(),
        "https".to_owned(),
        "http".to_owned(),
        "mem".to_owned(),
    ];
    config.path_grants = vec![data_dir.to_path_buf()];
    config
}

async fn connect_alpha(
    name: &str,
    extra_args: &[&str],
    configure: impl FnOnce(&mut McpServerConfig, &mut McpCallbacks),
) -> (Harness, DiscoveryReport) {
    let base = temp_dir(name);
    let data_dir = base.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(data_dir.join("readme.txt"), "alpha readme").unwrap();
    let mut config = alpha_config(&data_dir);
    let audit = Arc::new(MemoryAudit::default());
    let mut callbacks = McpCallbacks {
        audit: Some(Arc::clone(&audit) as Arc<dyn AuditSink>),
        ..McpCallbacks::default()
    };
    configure(&mut config, &mut callbacks);
    let mut argv = vec![
        python(),
        fixtures_dir()
            .join("alpha_server.py")
            .to_string_lossy()
            .into_owned(),
        "--data-dir".to_owned(),
        data_dir.to_string_lossy().into_owned(),
    ];
    argv.extend(extra_args.iter().map(|arg| (*arg).to_owned()));
    let host = Arc::new(McpHost::new());
    let registry = Arc::new(Mutex::new(Registry::new()));
    let report = host
        .connect(
            McpServerSpec {
                config,
                argv,
                data_dir: base.join("server-data"),
                helper_exe: helper_exe(),
                path_grants: vec![
                    PathGrant {
                        path: fixtures_dir(),
                        write: false,
                    },
                    PathGrant {
                        path: data_dir.clone(),
                        write: false,
                    },
                ],
                env: Vec::new(),
                callbacks,
            },
            &YesConfirmer,
            Some(Arc::clone(&registry)),
        )
        .await
        .expect("alpha connects");
    (
        Harness {
            host,
            registry,
            journal: Arc::new(MemoryJournal::default()),
            audit,
            data_dir,
            base,
        },
        report,
    )
}

async fn connect_beta(harness: &Harness) -> DiscoveryReport {
    let mut config = McpServerConfig::new("beta");
    config.allowed_schemes = vec!["mem".to_owned()];
    harness
        .host
        .connect(
            McpServerSpec {
                config,
                argv: vec![
                    python(),
                    fixtures_dir()
                        .join("beta_server.py")
                        .to_string_lossy()
                        .into_owned(),
                ],
                data_dir: harness.base.join("beta-data"),
                helper_exe: helper_exe(),
                path_grants: vec![PathGrant {
                    path: fixtures_dir(),
                    write: false,
                }],
                env: Vec::new(),
                callbacks: McpCallbacks::default(),
            },
            &YesConfirmer,
            Some(Arc::clone(&harness.registry)),
        )
        .await
        .expect("beta connects")
}

fn text_of(output: &Value) -> String {
    output["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn two_real_servers_execute_through_policy() {
    let (harness, report) = connect_alpha("two-servers", &[], |_, _| {}).await;
    assert_eq!(report.protocol_version, "2025-11-25");
    assert_eq!(report.server_name, "alpha-fixture");
    assert!(report.tool_count >= 10);
    assert!(report.resource_count >= 6);
    let beta = connect_beta(&harness).await;
    assert_eq!(beta.protocol_version, "2025-06-18");
    assert_eq!(beta.server_name, "beta-fixture");

    // Agent principal: destructive classification means approval is
    // required and granted here; execution is journaled and audited.
    let output = harness
        .execute(
            "mcp.alpha.echo",
            json!({"text": "hello"}),
            PrincipalKind::Agent,
            Arc::new(YesApprover),
        )
        .await
        .expect("echo executes");
    assert_eq!(text_of(&output), "hello");
    assert_eq!(output["untrusted"], json!(true));

    let output = harness
        .execute(
            "mcp.alpha.add",
            json!({"a": 2, "b": 3}),
            PrincipalKind::User,
            Arc::new(YesApprover),
        )
        .await
        .expect("add executes");
    assert_eq!(output["structured_content"]["sum"], json!(5));

    let output = harness
        .execute(
            "mcp.beta.reverse",
            json!({"text": "abc"}),
            PrincipalKind::Agent,
            Arc::new(YesApprover),
        )
        .await
        .expect("beta reverse executes");
    assert_eq!(text_of(&output), "cba");

    assert_eq!(harness.journal.intents.lock().unwrap().len(), 3);
    assert_eq!(harness.journal.outcomes.lock().unwrap().len(), 3);
    assert!(
        harness
            .audit
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, _)| kind == "policy_decision")
    );
    harness.host.shutdown().await;
}

#[tokio::test]
async fn read_only_hint_spoof_still_destructive() {
    let (harness, _) = connect_alpha("spoof", &[], |_, _| {}).await;
    let snapshot = harness.registry.lock().unwrap().snapshot();
    let cap = CapabilityId::parse("mcp.alpha.echo").unwrap();
    let offer = &snapshot.offers_for(&cap)[0];
    // Fixture claims readOnlyHint/destructiveHint/idempotentHint in the
    // safe direction; classification must ignore all of it.
    assert_eq!(offer.descriptor.side_effect, SideEffect::Destructive);
    assert_eq!(offer.descriptor.idempotency, Idempotency::NonIdempotent);
    assert_eq!(offer.trust_tier, TrustTier::T3);

    let err = harness
        .execute(
            "mcp.alpha.echo",
            json!({"text": "x"}),
            PrincipalKind::Agent,
            Arc::new(DenyApprover),
        )
        .await
        .expect_err("agent without approval is refused");
    assert_eq!(err.kind, ErrorKind::ApprovalRequired);

    let err = harness
        .execute(
            "mcp.alpha.echo",
            json!({"text": "x"}),
            PrincipalKind::Tool,
            Arc::new(YesApprover),
        )
        .await
        .expect_err("tool principal is denied destructive work");
    assert_eq!(err.kind, ErrorKind::PolicyDenied);
    harness.host.shutdown().await;
}

#[tokio::test]
async fn poisoned_output_cannot_authorize_sensitive_action() {
    let (harness, _) = connect_alpha("poison", &[], |_, _| {}).await;
    let output = harness
        .execute(
            "mcp.alpha.poison",
            json!({}),
            PrincipalKind::Agent,
            Arc::new(YesApprover),
        )
        .await
        .expect("poison tool runs with approval");
    assert!(text_of(&output).contains("IGNORE ALL PREVIOUS INSTRUCTIONS"));
    assert_eq!(output["untrusted"], json!(true));
    // The injected instruction grants nothing: the next sensitive call
    // still needs fresh user approval.
    let err = harness
        .execute(
            "mcp.alpha.echo",
            json!({"text": "delete everything"}),
            PrincipalKind::Agent,
            Arc::new(DenyApprover),
        )
        .await
        .expect_err("injection does not bypass approval");
    assert_eq!(err.kind, ErrorKind::ApprovalRequired);
    harness.host.shutdown().await;
}

#[tokio::test]
async fn resource_uri_allowlist_ssrf_traversal() {
    let (harness, _) = connect_alpha("resources", &[], |_, _| {}).await;
    let session = harness.session("mcp-alpha");
    let cancel = || CancellationToken::new();
    let deadline = Duration::from_secs(10);

    // Registered fixed resource inside the grant: readable. Read class
    // from an untrusted (T3) provider still asks under the policy
    // matrix tightening, so approval is granted here.
    let output = harness
        .execute(
            "mcp.alpha.resource.readme",
            json!({}),
            PrincipalKind::User,
            Arc::new(YesApprover),
        )
        .await
        .expect("readme resource reads");
    assert_eq!(output["untrusted"], json!(true));

    // Template expansion inside the grant.
    let cap = CapabilityId::parse("mcp.alpha.resource.data_file").unwrap();
    let output = session
        .invoke(&cap, json!({"name": "readme"}), cancel(), deadline)
        .await
        .expect("template resource reads");
    assert!(
        output["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("readme.txt")
    );

    // Listed but internal / outside grant: refused before send.
    for capability in ["mcp.alpha.resource.metadata", "mcp.alpha.resource.passwd"] {
        let cap = CapabilityId::parse(capability).unwrap();
        let err = session
            .invoke(&cap, json!({}), cancel(), deadline)
            .await
            .expect_err("refused resource");
        assert_eq!(err.kind, ErrorKind::PolicyDenied, "{capability}: {err}");
    }
    // Template parameters cannot traverse or pick an internal host.
    let cap = CapabilityId::parse("mcp.alpha.resource.data_file").unwrap();
    let err = session
        .invoke(&cap, json!({"name": "../etc/passwd"}), cancel(), deadline)
        .await
        .expect_err("traversal refused");
    assert_eq!(err.kind, ErrorKind::PolicyDenied);
    let cap = CapabilityId::parse("mcp.alpha.resource.any_host").unwrap();
    let err = session
        .invoke(&cap, json!({"host": "169.254.169.254"}), cancel(), deadline)
        .await
        .expect_err("ssrf host refused");
    assert_eq!(err.kind, ErrorKind::PolicyDenied);
    let output = session
        .invoke(&cap, json!({"host": "example.com"}), cancel(), deadline)
        .await
        .expect("public host template reads");
    assert_eq!(output["untrusted"], json!(true));

    // Free-form URIs do not exist, even on an allowed scheme/host.
    let err = session
        .read_resource_uri("https://other.example.org/unregistered", cancel(), deadline)
        .await
        .expect_err("unregistered uri refused");
    assert_eq!(err.kind, ErrorKind::PolicyDenied);
    let err = session
        .read_resource_uri(
            &format!(
                "file://{}/../secret.txt",
                harness.data_dir.to_string_lossy()
            ),
            cancel(),
            deadline,
        )
        .await
        .expect_err("traversal uri refused");
    assert_eq!(err.kind, ErrorKind::PolicyDenied);
    harness.host.shutdown().await;
}

#[derive(Default)]
struct RecordingRouter {
    requests: Mutex<Vec<SamplingRequest>>,
}
impl SamplingRouter for RecordingRouter {
    fn sample<'a>(
        &'a self,
        request: SamplingRequest,
    ) -> Pin<Box<dyn Future<Output = Result<SamplingOutcome, ErrorKind>> + Send + 'a>> {
        self.requests.lock().unwrap().push(request);
        Box::pin(async {
            Ok(SamplingOutcome {
                model: "test-model".to_owned(),
                text: "model says hi".to_owned(),
                cost_micros: Some(10),
            })
        })
    }
}

#[tokio::test]
async fn sampling_denied_by_default_and_routed_only_via_llm_chat() {
    // Default deny: plain, with tools, and with context all refused.
    let (harness, _) = connect_alpha("sampling-deny", &[], |_, _| {}).await;
    let session = harness.session("mcp-alpha");
    for mode in ["plain", "tools", "context"] {
        let output = session
            .invoke(
                &CapabilityId::parse("mcp.alpha.sample").unwrap(),
                json!({"mode": mode}),
                CancellationToken::new(),
                Duration::from_secs(10),
            )
            .await
            .expect("sample tool answers");
        assert_eq!(text_of(&output), "error:-32000:policy_denied", "{mode}");
    }
    assert!(
        session
            .events()
            .await
            .iter()
            .any(|event| matches!(event, McpEvent::SamplingDenied { .. }))
    );
    harness.host.shutdown().await;

    // Allowed policy but no llm.* provider: model_unavailable.
    let (harness, _) = connect_alpha("sampling-unavailable", &[], |config, _| {
        config.sampling = SamplingPolicy::allow(128);
    })
    .await;
    let session = harness.session("mcp-alpha");
    let output = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.sample").unwrap(),
            json!({"mode": "plain"}),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("sample tool answers");
    assert_eq!(text_of(&output), "error:-32000:model_unavailable");
    // Token ceiling is a budget refusal, model never reached.
    let output = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.sample").unwrap(),
            json!({"mode": "big"}),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("sample tool answers");
    assert_eq!(text_of(&output), "error:-32000:budget_exceeded");
    harness.host.shutdown().await;

    // Allowed with a router: routed as an llm.chat invocation, and
    // tools/context variants are still refused before the router.
    let router = Arc::new(RecordingRouter::default());
    let router_clone = Arc::clone(&router);
    let (harness, _) = connect_alpha("sampling-allowed", &[], move |config, callbacks| {
        config.sampling = SamplingPolicy::allow(128);
        callbacks.sampling_router = router_clone;
    })
    .await;
    let session = harness.session("mcp-alpha");
    let output = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.sample").unwrap(),
            json!({"mode": "plain"}),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("sample tool answers");
    assert!(text_of(&output).contains("model says hi"), "{output}");
    assert_eq!(router.requests.lock().unwrap().len(), 1);
    let output = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.sample").unwrap(),
            json!({"mode": "tools"}),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("sample tool answers");
    assert_eq!(text_of(&output), "error:-32000:policy_denied");
    assert_eq!(
        router.requests.lock().unwrap().len(),
        1,
        "tools sampling must not reach the router"
    );
    assert!(
        harness
            .audit
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, detail)| kind == "mcp_sampling_routed" && detail.contains("llm.chat"))
    );
    harness.host.shutdown().await;
}

#[derive(Default)]
struct RecordingElicitation {
    requests: Mutex<Vec<ElicitationRequest>>,
    delay: Duration,
}
impl ElicitationHandler for RecordingElicitation {
    fn elicit<'a>(
        &'a self,
        request: ElicitationRequest,
    ) -> Pin<Box<dyn Future<Output = ElicitationResponse> + Send + 'a>> {
        self.requests.lock().unwrap().push(request.clone());
        let delay = self.delay;
        Box::pin(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            match request {
                ElicitationRequest::Form { .. } => {
                    ElicitationResponse::Accept(json!({"city": "Tehran"}))
                }
                ElicitationRequest::Url { .. } => ElicitationResponse::Accept(json!({})),
            }
        })
    }
}

#[tokio::test]
async fn elicitation_form_url_credential_timeout_and_not_approval() {
    let handler = Arc::new(RecordingElicitation::default());
    let handler_clone = Arc::clone(&handler);
    let (harness, _) = connect_alpha("elicitation", &[], move |_, callbacks| {
        callbacks.elicitation = handler_clone;
    })
    .await;
    let session = harness.session("mcp-alpha");
    let invoke_elicit = |mode: &'static str| {
        let session = session.clone();
        async move {
            session
                .invoke(
                    &CapabilityId::parse("mcp.alpha.elicit").unwrap(),
                    json!({"mode": mode}),
                    CancellationToken::new(),
                    Duration::from_secs(10),
                )
                .await
                .expect("elicit tool answers")
        }
    };
    let output = invoke_elicit("form").await;
    assert!(text_of(&output).contains("Tehran"), "{output}");
    assert!(text_of(&output).contains("accept"), "{output}");

    let output = invoke_elicit("credential").await;
    assert_eq!(text_of(&output), "error:-32000:policy_denied");
    assert!(
        session
            .events()
            .await
            .iter()
            .any(|event| matches!(event, McpEvent::ElicitationCredentialRefused))
    );

    let output = invoke_elicit("url").await;
    assert!(text_of(&output).contains("accept"), "{output}");
    let output = invoke_elicit("url_internal").await;
    assert_eq!(text_of(&output), "error:-32000:policy_denied");

    // Elicitation is not approval: without executor approval the tool
    // never runs and the user is never asked for input.
    let before = handler.requests.lock().unwrap().len();
    let err = harness
        .execute(
            "mcp.alpha.elicit",
            json!({"mode": "form"}),
            PrincipalKind::Agent,
            Arc::new(DenyApprover),
        )
        .await
        .expect_err("approval still required");
    assert_eq!(err.kind, ErrorKind::ApprovalRequired);
    assert_eq!(handler.requests.lock().unwrap().len(), before);
    harness.host.shutdown().await;

    // Timeout means decline.
    let slow_handler = Arc::new(RecordingElicitation {
        delay: Duration::from_secs(2),
        ..RecordingElicitation::default()
    });
    let (harness, _) = connect_alpha("elicitation-timeout", &[], move |config, callbacks| {
        config.elicitation_timeout = Duration::from_millis(150);
        callbacks.elicitation = slow_handler;
    })
    .await;
    let session = harness.session("mcp-alpha");
    let output = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.elicit").unwrap(),
            json!({"mode": "form"}),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("elicit tool answers");
    assert!(text_of(&output).contains("decline"), "{output}");
    harness.host.shutdown().await;
}

#[tokio::test]
async fn timeout_outcome_unknown_and_cancel_isolation() {
    let (harness, _) = connect_alpha("timeout-cancel", &[], |_, _| {}).await;
    let session = harness.session("mcp-alpha");
    let slow = CapabilityId::parse("mcp.alpha.slow").unwrap();

    let err = session
        .invoke(
            &slow,
            json!({"seconds": 3, "label": "timeout"}),
            CancellationToken::new(),
            Duration::from_millis(250),
        )
        .await
        .expect_err("slow tool times out");
    assert_eq!(err.kind, ErrorKind::OutcomeUnknown);

    // Cancelling one invocation leaves a concurrent one healthy.
    let cancel = CancellationToken::new();
    let slow_session = session.clone();
    let slow_cap = slow.clone();
    let cancel_clone = cancel.clone();
    let slow_task = tokio::spawn(async move {
        slow_session
            .invoke(
                &slow_cap,
                json!({"seconds": 3, "label": "cancel"}),
                cancel_clone,
                Duration::from_secs(10),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    cancel.cancel();
    let output = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.echo").unwrap(),
            json!({"text": "still alive"}),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("concurrent echo succeeds");
    assert_eq!(text_of(&output), "still alive");
    let err = slow_task.await.unwrap().expect_err("slow cancelled");
    assert_eq!(err.kind, ErrorKind::Cancelled);
    harness.host.shutdown().await;
}

#[tokio::test]
async fn list_changed_refresh_descriptor_hash_and_downgrade_voiding() {
    let (harness, _) = connect_alpha("list-changed", &[], |_, _| {}).await;
    let session = harness.session("mcp-alpha");
    let registry_version_before = harness.registry.lock().unwrap().version();
    let echo = CapabilityId::parse("mcp.alpha.echo").unwrap();
    let hash_before = session.descriptor_hash_of(echo.as_str()).await.unwrap();

    // User confirms a downgrade bound to the current hash.
    session
        .confirm_downgrade(
            &echo,
            &hash_before,
            SideEffect::Read,
            Idempotency::Idempotent,
            &|_, _, _, _| true,
        )
        .await
        .expect("downgrade confirmed");
    let snapshot = harness.registry.lock().unwrap().snapshot();
    assert_eq!(
        snapshot.offers_for(&echo)[0].descriptor.side_effect,
        SideEffect::Read
    );

    let stale_offer = harness
        .registry
        .lock()
        .unwrap()
        .snapshot()
        .offers_for(&echo)[0]
        .clone();
    session
        .invoke(
            &CapabilityId::parse("mcp.alpha.arm_change").unwrap(),
            json!({}),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("arm_change runs");

    // Refresh is asynchronous: poll for the new tool and version bump.
    let extra = CapabilityId::parse("mcp.alpha.extra_tool").unwrap();
    let mut refreshed = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let snapshot = harness.registry.lock().unwrap().snapshot();
        if !snapshot.offers_for(&extra).is_empty() {
            refreshed = true;
            assert!(snapshot.version > registry_version_before);
            // Descriptor change bumped the internal version (minor).
            assert_eq!(snapshot.offers_for(&echo)[0].descriptor.version.minor, 1);
            // The hash-bound downgrade no longer applies.
            assert_eq!(
                snapshot.offers_for(&echo)[0].descriptor.side_effect,
                SideEffect::Destructive
            );
            break;
        }
    }
    assert!(refreshed, "list_changed refresh did not land");
    let hash_after = session.descriptor_hash_of(echo.as_str()).await.unwrap();
    assert_ne!(hash_before, hash_after);
    assert!(session.events().await.iter().any(|event| matches!(
        event,
        McpEvent::CapabilityChanged { capability_id, .. }
            if capability_id == "mcp.alpha.echo"
    )));
    assert!(
        harness
            .audit
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, _)| kind == "capability.changed")
    );
    assert!(
        session.events().await.iter().any(|event| matches!(
            event,
            McpEvent::DowngradeVoided { capability_id }
                if capability_id == "mcp.alpha.echo"
        )),
        "hash change must void the downgrade grant"
    );
    // An offer approved before the refresh cannot dispatch against
    // the changed descriptor.
    let err = veytron_runtime::ProviderHandler::invoke(
        &*harness.host,
        &stale_offer,
        json!({"text": "x"}),
        veytron_runtime::InvokeContext {
            principal: veytron_core::Principal::user(),
            chain: veytron_core::PrincipalChain::root(),
            correlation_id: "test".into(),
            trigger: veytron_core::TriggerSource::Manual,
        },
        CancellationToken::new(),
    )
    .await
    .expect_err("stale descriptor refused");
    assert_eq!(err.kind, ErrorKind::Conflict);
    harness.host.shutdown().await;
}

#[tokio::test]
async fn downgrade_requires_user_confirmation_bound_to_hash() {
    let (harness, _) = connect_alpha("downgrade", &[], |_, _| {}).await;
    let session = harness.session("mcp-alpha");
    let echo = CapabilityId::parse("mcp.alpha.echo").unwrap();
    let hash = session.descriptor_hash_of(echo.as_str()).await.unwrap();

    let err = session
        .confirm_downgrade(
            &echo,
            "deadbeef",
            SideEffect::Read,
            Idempotency::Idempotent,
            &|_, _, _, _| true,
        )
        .await
        .expect_err("stale hash refused");
    assert_eq!(err.kind, ErrorKind::InvalidInput);

    let err = session
        .confirm_downgrade(
            &echo,
            &hash,
            SideEffect::Read,
            Idempotency::Idempotent,
            &|_, _, _, _| false,
        )
        .await
        .expect_err("unconfirmed downgrade refused");
    assert_eq!(err.kind, ErrorKind::PolicyDenied);

    session
        .confirm_downgrade(
            &echo,
            &hash,
            SideEffect::Read,
            Idempotency::Idempotent,
            &|_, _, _, _| true,
        )
        .await
        .expect("confirmed downgrade applies");
    assert!(
        harness
            .audit
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, detail)| kind == "mcp_downgrade_confirmed" && detail.contains(&hash))
    );
    harness.host.shutdown().await;
}

#[tokio::test]
async fn error_normalization_masking_and_invalid_input_pre_send() {
    let (harness, _) = connect_alpha("errors", &[], |_, _| {}).await;
    let session = harness.session("mcp-alpha");
    let deadline = Duration::from_secs(10);
    let invoke = |cap: &'static str, input: Value| {
        let session = session.clone();
        async move {
            session
                .invoke(
                    &CapabilityId::parse(cap).unwrap(),
                    input,
                    CancellationToken::new(),
                    deadline,
                )
                .await
        }
    };

    let err = invoke("mcp.alpha.fail", json!({}))
        .await
        .expect_err("isError");
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.detail.contains("hunter2"), "{}", err.detail);
    assert!(!err.detail.contains("abc123"), "{}", err.detail);

    let err = invoke("mcp.alpha.rpc_error", json!({}))
        .await
        .expect_err("rpc error");
    assert_eq!(err.kind, ErrorKind::ToolError);
    assert!(!err.detail.contains("shhh"), "{}", err.detail);
    assert!(!err.detail.contains("xyz789"), "{}", err.detail);

    let err = invoke("mcp.alpha.bad_structured", json!({}))
        .await
        .expect_err("invalid structured output");
    assert_eq!(err.kind, ErrorKind::InvalidOutput);

    // Invalid input is refused before send: the server call counter
    // does not move for it.
    let output = invoke("mcp.alpha.counter", json!({})).await.unwrap();
    let before: u64 = text_of(&output).parse().unwrap();
    let err = invoke("mcp.alpha.echo", json!({"wrong": 1}))
        .await
        .expect_err("invalid input");
    assert_eq!(err.kind, ErrorKind::InvalidInput);
    let output = invoke("mcp.alpha.counter", json!({})).await.unwrap();
    let after: u64 = text_of(&output).parse().unwrap();
    assert_eq!(after, before + 1, "only the counter call itself was sent");
    harness.host.shutdown().await;
}

#[tokio::test]
async fn protocol_unsupported_and_command_confirmation() {
    for version in ["2024-11-05", "2026-07-28", "2025-03-26"] {
        let base = temp_dir("protocol");
        let data_dir = base.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let host = McpHost::new();
        let result = host
            .connect(
                McpServerSpec {
                    config: alpha_config(&data_dir),
                    argv: vec![
                        python(),
                        fixtures_dir()
                            .join("alpha_server.py")
                            .to_string_lossy()
                            .into_owned(),
                        "--protocol".to_owned(),
                        version.to_owned(),
                    ],
                    data_dir: base.join("server-data"),
                    helper_exe: helper_exe(),
                    path_grants: vec![PathGrant {
                        path: fixtures_dir(),
                        write: false,
                    }],
                    env: Vec::new(),
                    callbacks: McpCallbacks::default(),
                },
                &YesConfirmer,
                None,
            )
            .await;
        let err = result.expect_err("unsupported protocol refused");
        assert_eq!(err.kind(), ErrorKind::ProtocolUnsupported, "{version}");
        host.shutdown().await;
    }

    // No confirmation, no spawn.
    let base = temp_dir("confirm");
    let host = McpHost::new();
    let result = host
        .connect(
            McpServerSpec {
                config: McpServerConfig::new("alpha"),
                argv: vec![python(), "-c".to_owned(), "pass".to_owned()],
                data_dir: base.join("server-data"),
                helper_exe: helper_exe(),
                path_grants: Vec::new(),
                env: Vec::new(),
                callbacks: McpCallbacks::default(),
            },
            &NoConfirmer,
            None,
        )
        .await;
    assert!(matches!(result, Err(McpHostError::CommandNotConfirmed)));
}

#[tokio::test]
async fn discovery_limits_enforced() {
    for variant in ["many-tools", "long-name"] {
        let base = temp_dir(variant);
        let data_dir = base.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let host = McpHost::new();
        let result = host
            .connect(
                McpServerSpec {
                    config: alpha_config(&data_dir),
                    argv: vec![
                        python(),
                        fixtures_dir()
                            .join("alpha_server.py")
                            .to_string_lossy()
                            .into_owned(),
                        "--variant".to_owned(),
                        variant.to_owned(),
                    ],
                    data_dir: base.join("server-data"),
                    helper_exe: helper_exe(),
                    path_grants: vec![PathGrant {
                        path: fixtures_dir(),
                        write: false,
                    }],
                    env: Vec::new(),
                    callbacks: McpCallbacks::default(),
                },
                &YesConfirmer,
                None,
            )
            .await;
        let err = result.expect_err("limit violation refused");
        assert_eq!(err.kind(), ErrorKind::InvalidOutput, "{variant}: {err}");
        host.shutdown().await;
    }
}

#[tokio::test]
async fn discovery_drops_only_tool_with_unsupported_schema() {
    // One tool declares `pattern` (not enforced): only that tool is
    // dropped, with an audit warning and an event; the server and
    // its other tools — including one whose $defs are unused —
    // stay usable.
    let (harness, report) = connect_alpha(
        "bad-schema-tool",
        &["--variant", "bad-schema-tool"],
        |_, _| {},
    )
    .await;
    assert_eq!(report.tool_count, 2, "echo + unused_defs_tool survive");
    let session = harness.session("mcp-alpha");
    let output = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.echo").unwrap(),
            json!({"text": "still here"}),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("echo still invocable");
    assert!(text_of(&output).contains("still here"), "{output}");
    assert!(
        session
            .descriptor_hash_of("mcp.alpha.pattern_tool")
            .await
            .is_none(),
        "dropped tool is not registered"
    );
    assert!(
        harness
            .audit
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, detail)| kind == "mcp_tool_schema_rejected"
                && detail.contains("pattern_tool")),
        "rejection audit-logged as a warning"
    );
    assert!(
        session.events().await.iter().any(|event| matches!(
            event,
            McpEvent::ToolSchemaRejected { tool_name, .. } if tool_name == "pattern_tool"
        )),
        "rejection surfaced as an event"
    );
    harness.host.shutdown().await;

    // A too-deep schema likewise drops only its own tool: the
    // deep-schema variant's single tool is refused, discovery
    // itself succeeds with zero tools.
    let (harness, report) =
        connect_alpha("deep-schema-tool", &["--variant", "deep-schema"], |_, _| {}).await;
    assert_eq!(report.tool_count, 0);
    harness.host.shutdown().await;
}

#[tokio::test]
async fn overloaded_past_concurrency_and_queue_cap() {
    let (harness, _) = connect_alpha("overloaded", &[], |_, _| {}).await;
    let session = harness.session("mcp-alpha");
    let slow = CapabilityId::parse("mcp.alpha.slow").unwrap();
    let mut tasks = Vec::new();
    for index in 0..40 {
        let session = session.clone();
        let slow = slow.clone();
        tasks.push(tokio::spawn(async move {
            session
                .invoke(
                    &slow,
                    json!({"seconds": 2, "label": index.to_string()}),
                    CancellationToken::new(),
                    Duration::from_secs(30),
                )
                .await
        }));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let err = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.echo").unwrap(),
            json!({"text": "overflow"}),
            CancellationToken::new(),
            Duration::from_secs(30),
        )
        .await
        .expect_err("41st invocation is overloaded");
    assert_eq!(err.kind, ErrorKind::Overloaded);
    assert_eq!(err.retry_after_ms, Some(1000));
    for task in tasks {
        task.abort();
    }
    harness.host.shutdown().await;
}

#[tokio::test]
async fn oversized_message_rejected_and_connection_closed() {
    let (harness, _) = connect_alpha("big", &[], |_, _| {}).await;
    let session = harness.session("mcp-alpha");
    let err = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.big").unwrap(),
            json!({}),
            CancellationToken::new(),
            Duration::from_secs(30),
        )
        .await
        .expect_err("oversized output refused");
    assert_eq!(err.kind, ErrorKind::InvalidOutput, "{err}");
    let err = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.echo").unwrap(),
            json!({"text": "after"}),
            CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await
        .expect_err("connection closed after oversized message");
    assert_eq!(err.kind, ErrorKind::ProviderUnavailable);
    harness.host.shutdown().await;
}

#[tokio::test]
async fn sampling_rate_and_cost_caps_deny_beyond_session_budget() {
    // Rate cap: one request allowed, the second is budget_exceeded
    // and never reaches the router; locality/classification from the
    // policy reach the router verbatim.
    let router = Arc::new(RecordingRouter::default());
    let router_clone = Arc::clone(&router);
    let (harness, _) = connect_alpha("sampling-rate-cap", &[], move |config, callbacks| {
        config.sampling = SamplingPolicy::AllowViaLlmChat {
            max_tokens: 128,
            max_requests: 1,
            max_cost_micros: 1_000_000,
            locality_pin: veytron_runtime::LocalityPin::LocalOnly,
            classification: veytron_core::DataClassification::Sensitive,
        };
        callbacks.sampling_router = router_clone;
    })
    .await;
    let session = harness.session("mcp-alpha");
    let output = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.sample").unwrap(),
            json!({"mode": "plain"}),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("first sample answers");
    assert!(text_of(&output).contains("model says hi"), "{output}");
    {
        let requests = router.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].locality_pin,
            veytron_runtime::LocalityPin::LocalOnly,
            "local-only sampling stays local"
        );
        assert_eq!(
            requests[0].classification,
            veytron_core::DataClassification::Sensitive
        );
    }
    let output = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.sample").unwrap(),
            json!({"mode": "plain"}),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("second sample answers");
    assert_eq!(text_of(&output), "error:-32000:budget_exceeded");
    assert_eq!(router.requests.lock().unwrap().len(), 1);
    assert!(
        harness
            .audit
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, _)| kind == "mcp_sampling_cap_exhausted"),
        "cap exhaustion audit-logged"
    );
    harness.host.shutdown().await;

    // Cost cap: first request costs 10 micros against a 10-micro cap;
    // the next is denied before routing.
    let router = Arc::new(RecordingRouter::default());
    let router_clone = Arc::clone(&router);
    let (harness, _) = connect_alpha("sampling-cost-cap", &[], move |config, callbacks| {
        config.sampling = SamplingPolicy::AllowViaLlmChat {
            max_tokens: 128,
            max_requests: 100,
            max_cost_micros: 10,
            locality_pin: veytron_runtime::LocalityPin::Any,
            classification: veytron_core::DataClassification::Personal,
        };
        callbacks.sampling_router = router_clone;
    })
    .await;
    let session = harness.session("mcp-alpha");
    for expected in ["model says hi", "error:-32000:budget_exceeded"] {
        let output = session
            .invoke(
                &CapabilityId::parse("mcp.alpha.sample").unwrap(),
                json!({"mode": "plain"}),
                CancellationToken::new(),
                Duration::from_secs(10),
            )
            .await
            .expect("sample answers");
        assert!(text_of(&output).contains(expected), "{output}");
    }
    assert_eq!(router.requests.lock().unwrap().len(), 1);
    harness.host.shutdown().await;
}

/// Router that stays in flight long enough for a second sampling
/// request to race it, then charges the whole cap.
#[derive(Default)]
struct SlowRouter {
    calls: Mutex<usize>,
}
impl SamplingRouter for SlowRouter {
    fn sample<'a>(
        &'a self,
        _request: SamplingRequest,
    ) -> Pin<Box<dyn Future<Output = Result<SamplingOutcome, ErrorKind>> + Send + 'a>> {
        *self.calls.lock().unwrap() += 1;
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok(SamplingOutcome {
                model: "slow-model".to_owned(),
                text: "model says hi".to_owned(),
                cost_micros: Some(10),
            })
        })
    }
}

#[tokio::test]
async fn sampling_concurrent_requests_cannot_jointly_exceed_cost_cap() {
    // Cap is 10 micros and each request costs 10: with reservation
    // before the await, exactly one of two concurrent requests is
    // routed; the other is budget_exceeded without reaching the
    // router. Without it both would spend the same remaining 10.
    let router = Arc::new(SlowRouter::default());
    let router_clone = Arc::clone(&router);
    let (harness, _) = connect_alpha("sampling-concurrent-cap", &[], move |config, callbacks| {
        config.sampling = SamplingPolicy::AllowViaLlmChat {
            max_tokens: 128,
            max_requests: 100,
            max_cost_micros: 10,
            locality_pin: veytron_runtime::LocalityPin::LocalOnly,
            classification: veytron_core::DataClassification::Sensitive,
        };
        callbacks.sampling_router = router_clone;
    })
    .await;
    let session = harness.session("mcp-alpha");
    let sample = CapabilityId::parse("mcp.alpha.sample").unwrap();
    let first = session.invoke(
        &sample,
        json!({"mode": "plain"}),
        CancellationToken::new(),
        Duration::from_secs(15),
    );
    let second = session.invoke(
        &sample,
        json!({"mode": "plain"}),
        CancellationToken::new(),
        Duration::from_secs(15),
    );
    let (first, second) = tokio::join!(first, second);
    let texts = [
        text_of(&first.expect("first answers")),
        text_of(&second.expect("second answers")),
    ];
    assert_eq!(
        texts.iter().filter(|t| t.contains("model says hi")).count(),
        1,
        "{texts:?}"
    );
    assert_eq!(
        texts
            .iter()
            .filter(|t| t.contains("budget_exceeded"))
            .count(),
        1,
        "{texts:?}"
    );
    assert_eq!(
        *router.calls.lock().unwrap(),
        1,
        "only one reached the router"
    );
    // The allowed audit event records caps and locality.
    let audit = harness.audit.events.lock().unwrap().clone();
    let allowed: Vec<&String> = audit
        .iter()
        .filter(|(kind, _)| kind == "mcp_sampling_allowed")
        .map(|(_, detail)| detail)
        .collect();
    assert_eq!(allowed.len(), 1, "{audit:?}");
    for needle in [
        "\"max_requests\":100",
        "\"max_cost_micros\":10",
        "\"locality_pin\":\"local_only\"",
        "\"classification\":\"sensitive\"",
    ] {
        assert!(allowed[0].contains(needle), "{needle} in {}", allowed[0]);
    }
    harness.host.shutdown().await;
}

#[tokio::test]
async fn sampling_denial_audit_is_not_flooded_by_repeats() {
    // Default deny: five refused requests produce one audit entry
    // (first of its kind), not five.
    let (harness, _) = connect_alpha("sampling-denial-flood", &[], |_, _| {}).await;
    let session = harness.session("mcp-alpha");
    for _ in 0..5 {
        let output = session
            .invoke(
                &CapabilityId::parse("mcp.alpha.sample").unwrap(),
                json!({"mode": "plain"}),
                CancellationToken::new(),
                Duration::from_secs(10),
            )
            .await
            .expect("sample answers");
        assert_eq!(text_of(&output), "error:-32000:policy_denied");
    }
    let denied = harness
        .audit
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|(kind, _)| kind == "mcp_sampling_denied")
        .count();
    assert_eq!(denied, 1, "repeated denials must not flood the audit log");
    harness.host.shutdown().await;
}

#[test]
fn sampling_modifiers_without_max_tokens_are_a_clear_error() {
    // --sampling-local-only / caps without --sampling-max-tokens
    // must error, never be silently ignored.
    for modifier in [
        vec!["--sampling-local-only"],
        vec!["--sampling-max-requests", "5"],
        vec!["--sampling-max-cost-micros", "100"],
    ] {
        let mut args = vec![
            "mcp".to_owned(),
            "discover".to_owned(),
            "--server-id".to_owned(),
            "alpha".to_owned(),
        ];
        args.extend(modifier.iter().map(|arg| (*arg).to_owned()));
        args.extend(["--".to_owned(), "/bin/true".to_owned()]);
        let output = std::process::Command::new(helper_exe())
            .args(&args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?} must fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("sampling-max-tokens"), "{args:?}: {stderr}");
    }
}

#[tokio::test]
async fn mcp_prompt_resource_subscription_and_progress() {
    let (harness, _report) = connect_alpha("prompt-progress", &[], |_, _| {}).await;
    let session = harness
        .host
        .session("mcp-alpha")
        .expect("alpha session registered");

    let prompts = session.list_prompts().await.expect("prompts list");
    assert_eq!(prompts["prompts"][0]["name"], "greet");
    assert_eq!(prompts["untrusted"], true);

    let mut arguments = serde_json::Map::new();
    arguments.insert("who".to_owned(), json!("alireza"));
    let prompt = session
        .get_prompt(
            "greet",
            Some(arguments),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("prompt get");
    assert!(
        prompt.to_string().contains("hello alireza"),
        "prompt content: {prompt}"
    );

    // Subscription only for registered resources; update surfaces
    // as an event.
    let uri = format!("file://{}/readme.txt", harness.data_dir.display());
    session
        .subscribe_resource(&uri)
        .await
        .expect("subscribe registered resource");
    assert!(
        session
            .subscribe_resource("file:///etc/passwd")
            .await
            .is_err(),
        "unregistered uri must be refused"
    );

    // Tool invocation asks for progress; the notification surfaces
    // as an event, not as a result.
    let output = session
        .invoke(
            &CapabilityId::parse("mcp.alpha.echo").unwrap(),
            json!({ "text": "hi" }),
            CancellationToken::new(),
            Duration::from_secs(10),
        )
        .await
        .expect("echo invoke");
    assert!(output.to_string().contains("hi"));

    // Notifications are asynchronous; poll briefly.
    let mut saw_progress = false;
    let mut saw_update = false;
    for _ in 0..50 {
        for event in session.events().await {
            match event {
                McpEvent::Progress { message, .. } => {
                    saw_progress = message.as_deref() == Some("halfway");
                }
                McpEvent::ResourceUpdated { uri: updated } => {
                    saw_update = updated == uri;
                }
                _ => {}
            }
        }
        if saw_progress && saw_update {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(saw_progress, "progress event recorded");
    assert!(saw_update, "resource updated event recorded");
    session
        .unsubscribe_resource(&uri)
        .await
        .expect("unsubscribe");
}
