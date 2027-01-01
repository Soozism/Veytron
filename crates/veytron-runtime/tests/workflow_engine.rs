//! Workflow engine: journal, idempotency, crash resume, compensation,
//! approval denial, scope deviation, condition/delay/wait/agent steps.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use semver::Version;
use serde_json::{Value, json};
use veytron_core::{
    CapabilityDescriptor, CapabilityId, DataClassification, ErrorKind, Health, Idempotency,
    Lifecycle, ProviderId, SideEffect, Streaming, TriggerSource, TrustTier,
};
use veytron_runtime::{
    ApprovedScope, Clock, EventWaiter, InMemoryJournal, NoEventWaiter, PolicyEngine, ProviderOffer,
    RegisteredWorkflow, Registry, RunState, ScopeConstraint, StepBody, StepFailure, StepInvocation,
    StepOutput, StepRunner, StepState, WorkflowDefinition, WorkflowEngine, WorkflowJournal,
    build_preview, check_scope, validate_definition,
};

struct FakeRunner {
    calls: Mutex<Vec<StepInvocation>>,
    outputs: BTreeMap<String, Result<Value, StepFailure>>,
    classes: BTreeMap<String, Idempotency>,
    /// Currently designated main agent provider; tests flip this
    /// mid-run to prove the run-start pin does not move.
    main_provider: Mutex<Option<String>>,
    /// Designation to switch to after the first agent invocation.
    redesignate_after_first_agent: Mutex<Option<String>>,
}

impl Default for FakeRunner {
    fn default() -> Self {
        Self {
            calls: Mutex::default(),
            outputs: BTreeMap::default(),
            classes: BTreeMap::default(),
            main_provider: Mutex::new(Some("agent-main-agent".to_owned())),
            redesignate_after_first_agent: Mutex::new(None),
        }
    }
}

impl FakeRunner {
    fn with_output(mut self, capability: &str, output: Value) -> Self {
        self.outputs.insert(capability.to_owned(), Ok(output));
        self
    }
    fn with_failure(mut self, capability: &str, kind: ErrorKind) -> Self {
        self.outputs.insert(
            capability.to_owned(),
            Err(StepFailure {
                kind,
                message: kind.as_str().to_owned(),
            }),
        );
        self
    }
    fn call_count(&self, capability: &str) -> usize {
        self.calls
            .lock()
            .expect("lock")
            .iter()
            .filter(|call| call.capability_id.as_str() == capability)
            .count()
    }
}

impl StepRunner for FakeRunner {
    fn invoke<'a>(
        &'a self,
        invocation: StepInvocation,
    ) -> Pin<Box<dyn Future<Output = Result<StepOutput, StepFailure>> + Send + 'a>> {
        let result = self
            .outputs
            .get(invocation.capability_id.as_str())
            .cloned()
            .unwrap_or_else(|| Ok(json!({"ok": true})));
        let is_agent = invocation.capability_id.as_str() == "agent.run";
        self.calls.lock().expect("lock").push(invocation);
        if is_agent
            && let Some(next) = self
                .redesignate_after_first_agent
                .lock()
                .expect("lock")
                .take()
        {
            *self.main_provider.lock().expect("lock") = Some(next);
        }
        Box::pin(async move {
            result.map(|output| StepOutput {
                output,
                execution_id: "exec-1".to_owned(),
                model_cost_micros: 0,
            })
        })
    }

    fn idempotency_of(&self, capability_id: &CapabilityId, _major: u64) -> Option<Idempotency> {
        Some(
            self.classes
                .get(capability_id.as_str())
                .copied()
                .unwrap_or(Idempotency::Keyed),
        )
    }

    fn resolve_main_provider(&self) -> Option<String> {
        self.main_provider.lock().expect("lock").clone()
    }
}

struct FakeClock {
    now: Mutex<i64>,
}
impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        *self.now.lock().expect("lock")
    }
    fn sleep_ms<'a>(&'a self, ms: u64) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        *self.now.lock().expect("lock") += i64::try_from(ms).unwrap_or(0);
        Box::pin(async {})
    }
}

fn offer(id: &str, side_effect: SideEffect) -> ProviderOffer {
    ProviderOffer {
        provider_id: ProviderId::new("test-provider").expect("id"),
        descriptor: CapabilityDescriptor {
            id: CapabilityId::parse(id).expect("capability id"),
            version: Version::new(1, 0, 0),
            title: id.to_owned(),
            description: id.to_owned(),
            input_schema: json!({"type": "object"}),
            output_schema: json!({"type": "object"}),
            side_effect,
            idempotency: Idempotency::Keyed,
            streaming: Streaming::None,
            errors: vec![],
            timeout_ms: 60_000,
            data_classification: DataClassification::Personal,
            deprecated: false,
            replaced_by: None,
        },
        trust_tier: TrustTier::T1,
        lifecycle: Lifecycle::Ready,
        health: Health::Healthy,
    }
}

fn registry() -> Registry {
    let mut registry = Registry::new();
    for (id, effect) in [
        ("activity.session.read", SideEffect::Read),
        ("report.daily.generate", SideEffect::None),
        ("file.text.write", SideEffect::Write),
        ("file.text.delete", SideEffect::Destructive),
        ("message.text.send", SideEffect::External),
        ("agent.run", SideEffect::External),
    ] {
        registry.register(offer(id, effect)).expect("register");
    }
    registry
}

fn def(json_value: Value) -> WorkflowDefinition {
    serde_json::from_value(json_value).expect("definition json")
}

fn registered(definition: WorkflowDefinition) -> RegisteredWorkflow {
    let scope = validate_definition(
        &definition,
        &registry().snapshot(),
        &PolicyEngine::new(),
        TriggerSource::Schedule,
    )
    .expect("valid definition");
    RegisteredWorkflow {
        definition,
        approved_scope: scope,
        registered_at_ms: 0,
    }
}

fn daily_definition() -> WorkflowDefinition {
    def(json!({
        "id": "daily-report",
        "version": "1.0.0",
        "title": "Daily report",
        "run_input_schema": {"type": "object", "properties": {"date": {"type": "string"}}, "required": ["date"]},
        "steps": [
            {"id": "read", "kind": "capability", "capability_id": "activity.session.read",
             "major_version": 1, "input": {"date": {"ref": "run.date"}}},
            {"id": "generate", "kind": "capability", "capability_id": "report.daily.generate",
             "major_version": 1, "input": {"sessions": {"ref": "steps.read.output.sessions"}}},
            {"id": "write", "kind": "capability", "capability_id": "file.text.write",
             "major_version": 1,
             "input": {"path": {"template": "/data/reports/{date}.md", "vars": {"date": {"ref": "run.date"}}},
                       "content": {"ref": "steps.generate.output.markdown"}},
             "on_failure": "compensate",
             "compensate": {"capability_id": "file.text.delete", "major_version": 1,
                            "input": {"path": {"ref": "steps.write.input.path"}},
                            "precondition": "created_by_this_step"}}
        ]
    }))
}

type Engine = WorkflowEngine<InMemoryJournal, FakeRunner, NoEventWaiter, FakeClock>;

fn make_engine(runner: FakeRunner) -> (Engine, Arc<InMemoryJournal>, Arc<FakeRunner>) {
    let journal = Arc::new(InMemoryJournal::default());
    let runner = Arc::new(runner);
    let engine = WorkflowEngine::new(
        Arc::clone(&journal),
        Arc::clone(&runner),
        Arc::new(NoEventWaiter),
        Arc::new(FakeClock {
            now: Mutex::new(1_000_000),
        }),
    );
    (engine, journal, runner)
}

#[tokio::test]
async fn deterministic_run_journals_steps_and_zero_model_cost() {
    let runner = FakeRunner::default()
        .with_output("activity.session.read", json!({"sessions": []}))
        .with_output("report.daily.generate", json!({"markdown": "# hi"}))
        .with_output("file.text.write", json!({"created": true, "sha256": "abc"}));
    let (engine, _journal, runner) = make_engine(runner);
    let run = engine
        .start_run(
            "run-1".to_owned(),
            "corr-1".to_owned(),
            registered(daily_definition()),
            json!({"date": "2026-12-26"}),
            TriggerSource::Schedule,
            Some("sched@1".to_owned()),
            Some("sched".to_owned()),
        )
        .await
        .expect("run");
    assert_eq!(run.state, RunState::Succeeded);
    assert_eq!(run.model_cost_micros, 0);
    assert_eq!(run.steps.len(), 3);
    assert!(run.steps.values().all(|s| s.state == StepState::Succeeded));
    // Typed reference fed the write step; template rendered inside scope.
    let calls = runner.calls.lock().expect("lock");
    let write = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "file.text.write")
        .expect("write call");
    assert_eq!(write.input["path"], "/data/reports/2026-12-26.md");
    assert_eq!(write.input["content"], "# hi");
    assert!(write.scope_approved);
    assert_eq!(write.idempotency_key, "run-1:write");
    assert_eq!(write.correlation_id, "corr-1");
}

#[tokio::test]
async fn crash_resume_does_not_repeat_succeeded_steps() {
    let runner = FakeRunner::default()
        .with_output("activity.session.read", json!({"sessions": [1]}))
        .with_output("report.daily.generate", json!({"markdown": "# hi"}))
        .with_output("file.text.write", json!({"created": true}));
    let (engine, journal, runner) = make_engine(runner);
    // Simulate a crash after `read` succeeded and `generate` recorded
    // intent: journal a partial run by hand.
    let workflow = registered(daily_definition());
    let mut run = veytron_runtime::RunRecord {
        run_id: "run-crash".to_owned(),
        correlation_id: "corr".to_owned(),
        workflow,
        input: json!({"date": "2026-12-26"}),
        pinned_main_provider_id: None,
        trigger: TriggerSource::Schedule,
        occurrence_id: Some("sched@9".to_owned()),
        schedule_id: Some("sched".to_owned()),
        state: RunState::Running,
        steps: BTreeMap::new(),
        model_cost_micros: 0,
        report: Vec::new(),
        started_at_ms: 1_000_000,
        finished_at_ms: None,
    };
    journal.create_run(&run).expect("create");
    for (step_id, state, output) in [
        ("read", StepState::Succeeded, Some(json!({"sessions": [1]}))),
        ("generate", StepState::Intent, None),
    ] {
        let record = veytron_runtime::StepRecord {
            step_id: step_id.to_owned(),
            state,
            idempotency_key: format!("run-crash:{step_id}"),
            execution_id: None,
            input: None,
            output,
            error_kind: None,
            detail: None,
            non_deterministic: false,
            started_at_ms: 1_000_000,
            finished_at_ms: None,
        };
        journal.upsert_step("run-crash", &record).expect("step");
        run.steps.insert(step_id.to_owned(), record);
    }
    let resumed = engine.resume_run("run-crash").await.expect("resume");
    assert_eq!(resumed.state, RunState::Succeeded);
    assert_eq!(
        runner.call_count("activity.session.read"),
        0,
        "succeeded step repeated"
    );
    assert_eq!(runner.call_count("report.daily.generate"), 1);
    // Same idempotency key on resume.
    let calls = runner.calls.lock().expect("lock");
    assert_eq!(calls[0].idempotency_key, "run-crash:generate");
}

#[tokio::test]
async fn non_idempotent_unknown_stops_for_user() {
    let mut runner =
        FakeRunner::default().with_failure("message.text.send", ErrorKind::OutcomeUnknown);
    runner
        .classes
        .insert("message.text.send".to_owned(), Idempotency::NonIdempotent);
    let (engine, _journal, runner) = make_engine(runner);
    let definition = def(json!({
        "id": "notify", "version": "1.0.0", "title": "Notify",
        "steps": [{"id": "send", "kind": "capability", "capability_id": "message.text.send",
                   "major_version": 1, "input": {"text": "hi"}}]
    }));
    let run = engine
        .start_run(
            "run-unknown".to_owned(),
            "corr".to_owned(),
            registered(definition),
            json!({}),
            TriggerSource::Manual,
            None,
            None,
        )
        .await
        .expect("run");
    assert_eq!(run.state, RunState::Waiting);
    assert_eq!(run.steps["send"].state, StepState::Unknown);
    assert!(run.report.iter().any(|line| line.contains("user decision")));
    // Resume does not retry it.
    let resumed = engine.resume_run("run-unknown").await.expect("resume");
    assert_eq!(resumed.state, RunState::Waiting);
    assert_eq!(runner.call_count("message.text.send"), 1);
}

#[tokio::test]
async fn approval_denial_compensates_prior_and_writes_nothing_new() {
    // Write step succeeds, then a send step is denied approval: the
    // written file is compensated (deleted with hash precondition).
    let runner = FakeRunner::default()
        .with_output(
            "file.text.write",
            json!({"created": true, "sha256": "deadbeef"}),
        )
        .with_failure("message.text.send", ErrorKind::ApprovalRequired)
        .with_output("file.text.delete", json!({"deleted": true}));
    let (engine, _journal, runner) = make_engine(runner);
    let definition = def(json!({
        "id": "report-send", "version": "1.0.0", "title": "Report+send",
        "steps": [
            {"id": "write", "kind": "capability", "capability_id": "file.text.write",
             "major_version": 1, "input": {"path": "/data/r.md", "content": "x"},
             "compensate": {"capability_id": "file.text.delete", "major_version": 1,
                            "input": {"path": {"ref": "steps.write.input.path"}},
                            "precondition": "created_by_this_step"}},
            {"id": "send", "kind": "capability", "capability_id": "message.text.send",
             "major_version": 1, "input": {"text": "done"}}
        ]
    }));
    let run = engine
        .start_run(
            "run-deny".to_owned(),
            "corr".to_owned(),
            registered(definition),
            json!({}),
            TriggerSource::Schedule,
            None,
            None,
        )
        .await
        .expect("run");
    assert_eq!(run.state, RunState::Compensated);
    assert_eq!(run.steps["write"].state, StepState::Compensated);
    let calls = runner.calls.lock().expect("lock");
    let delete = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "file.text.delete")
        .expect("compensation call");
    assert_eq!(delete.input["expected_sha256"], "deadbeef");
    assert_eq!(delete.idempotency_key, "run-deny:write:compensate");
}

#[tokio::test]
async fn compensation_never_deletes_preexisting_file() {
    let runner = FakeRunner::default()
        .with_output(
            "file.text.write",
            json!({"created": false, "sha256": "userfile"}),
        )
        .with_failure("message.text.send", ErrorKind::ApprovalRequired);
    let (engine, _journal, runner) = make_engine(runner);
    let definition = def(json!({
        "id": "report-send", "version": "1.0.0", "title": "Report+send",
        "steps": [
            {"id": "write", "kind": "capability", "capability_id": "file.text.write",
             "major_version": 1, "input": {"path": "/data/r.md", "content": "x"},
             "compensate": {"capability_id": "file.text.delete", "major_version": 1,
                            "input": {"path": {"ref": "steps.write.input.path"}},
                            "precondition": "created_by_this_step"}},
            {"id": "send", "kind": "capability", "capability_id": "message.text.send",
             "major_version": 1, "input": {"text": "done"}}
        ]
    }));
    let run = engine
        .start_run(
            "run-pre".to_owned(),
            "corr".to_owned(),
            registered(definition),
            json!({}),
            TriggerSource::Schedule,
            None,
            None,
        )
        .await
        .expect("run");
    assert_eq!(runner.call_count("file.text.delete"), 0);
    assert_eq!(run.state, RunState::Failed);
    assert!(run.report.iter().any(|line| line.contains("pre-existing")));
}

#[tokio::test]
async fn scope_deviation_is_not_scope_approved() {
    // A run input that tries to escape the approved directory makes the
    // write step fall back to interactive approval (scope_approved
    // false); unattended, the executor approver denies it.
    let runner = FakeRunner::default()
        .with_output("activity.session.read", json!({"sessions": []}))
        .with_output("report.daily.generate", json!({"markdown": "# hi"}));
    let (engine, _journal, runner) = make_engine(runner);
    let run = engine
        .start_run(
            "run-dev".to_owned(),
            "corr".to_owned(),
            registered(daily_definition()),
            json!({"date": "../../etc/passwd"}),
            TriggerSource::Schedule,
            None,
            None,
        )
        .await
        .expect("run");
    let calls = runner.calls.lock().expect("lock");
    let write = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "file.text.write")
        .expect("write attempted through approval path");
    assert!(!write.scope_approved, "deviation must ask again");
    drop(calls);
    let _ = run;
}

#[test]
fn validation_rejects_bad_definitions() {
    let snapshot = registry().snapshot();
    let policy = PolicyEngine::new();
    let cases = [
        // Unknown capability.
        json!({"id": "x", "version": "1.0.0", "title": "x", "steps": [
            {"id": "a", "kind": "capability", "capability_id": "nope.nope.read", "major_version": 1, "input": {}}]}),
        // Reference to a future step.
        json!({"id": "x", "version": "1.0.0", "title": "x", "steps": [
            {"id": "a", "kind": "capability", "capability_id": "report.daily.generate", "major_version": 1,
             "input": {"sessions": {"ref": "steps.b.output"}}},
            {"id": "b", "kind": "capability", "capability_id": "activity.session.read", "major_version": 1, "input": {}}]}),
        // Duplicate step id.
        json!({"id": "x", "version": "1.0.0", "title": "x", "steps": [
            {"id": "a", "kind": "delay", "delay_ms": 1},
            {"id": "a", "kind": "delay", "delay_ms": 1}]}),
        // continue on a non-optional step.
        json!({"id": "x", "version": "1.0.0", "title": "x", "steps": [
            {"id": "a", "kind": "delay", "delay_ms": 1, "on_failure": "continue"}]}),
        // Agent step without budget (zero).
        json!({"id": "x", "version": "1.0.0", "title": "x", "steps": [
            {"id": "a", "kind": "agent", "agent": "main", "task": "hi",
             "output_schema": {"type": "object"},
             "budget": {"max_tokens": 0, "max_cost_micros": 1, "max_steps": 1, "max_wall_time_ms": 1}}]}),
        // wait_event without deadline.
        json!({"id": "x", "version": "1.0.0", "title": "x", "steps": [
            {"id": "a", "kind": "wait_event", "topic": "t", "deadline_ms": 0}]}),
        // Delay over the MVP cap.
        json!({"id": "x", "version": "1.0.0", "title": "x", "steps": [
            {"id": "a", "kind": "delay", "delay_ms": 7_200_000}]}),
    ];
    for case in cases {
        let definition = def(case);
        assert!(
            validate_definition(&definition, &snapshot, &policy, TriggerSource::Schedule).is_err(),
            "should reject: {definition:?}"
        );
    }
}

#[tokio::test]
async fn condition_delay_and_wait_event_steps() {
    struct Waiter;
    impl EventWaiter for Waiter {
        fn wait<'a>(
            &'a self,
            topic: &'a str,
            _after_ms: i64,
            _deadline_ms: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Option<Value>, StepFailure>> + Send + 'a>> {
            let topic = topic.to_owned();
            Box::pin(async move { Ok(Some(json!({"topic": topic}))) })
        }
    }
    let journal = Arc::new(InMemoryJournal::default());
    let runner = Arc::new(
        FakeRunner::default().with_output("activity.session.read", json!({"sessions": []})),
    );
    let engine = WorkflowEngine::new(
        journal,
        Arc::clone(&runner),
        Arc::new(Waiter),
        Arc::new(FakeClock { now: Mutex::new(0) }),
    );
    let definition = def(json!({
        "id": "mixed", "version": "1.0.0", "title": "Mixed",
        "steps": [
            {"id": "read", "kind": "capability", "capability_id": "activity.session.read",
             "major_version": 1, "input": {}},
            {"id": "check", "kind": "condition", "reference": "steps.read.output.sessions",
             "op": "exists", "skip_to": "wait"},
            {"id": "pause", "kind": "delay", "delay_ms": 5000},
            {"id": "wait", "kind": "wait_event", "topic": "activity.session.ended", "deadline_ms": 60000}
        ]
    }));
    let run = engine
        .start_run(
            "run-mixed".to_owned(),
            "corr".to_owned(),
            registered(definition),
            json!({}),
            TriggerSource::Event,
            None,
            None,
        )
        .await
        .expect("run");
    assert_eq!(run.state, RunState::Succeeded);
    assert_eq!(run.steps["pause"].state, StepState::Succeeded);
    assert_eq!(
        run.steps["wait"].output,
        Some(json!({"topic": "activity.session.ended"}))
    );
}

#[tokio::test]
async fn agent_step_marked_non_deterministic_and_schema_checked() {
    let runner = FakeRunner::default().with_output("agent.run", json!({"summary": "ok"}));
    let (engine, _journal, _runner) = make_engine(runner);
    let definition = def(json!({
        "id": "summarize", "version": "1.0.0", "title": "Summarize",
        "steps": [{"id": "sum", "kind": "agent", "agent": "main", "task": "summarize",
                   "output_schema": {"type": "object", "properties": {"summary": {"type": "string"}}, "required": ["summary"]},
                   "budget": {"max_tokens": 1000, "max_cost_micros": 1000, "max_steps": 3, "max_wall_time_ms": 60000}}]
    }));
    assert!(definition.non_deterministic());
    let run = engine
        .start_run(
            "run-agent".to_owned(),
            "corr".to_owned(),
            registered(definition),
            json!({}),
            TriggerSource::Manual,
            None,
            None,
        )
        .await
        .expect("run");
    assert_eq!(run.state, RunState::Succeeded);
    assert!(run.steps["sum"].non_deterministic);

    // Invalid agent output is a step failure, never next-step input.
    let runner = FakeRunner::default().with_output("agent.run", json!({"wrong": 1}));
    let (engine, _journal, _runner) = make_engine(runner);
    let definition = def(json!({
        "id": "summarize", "version": "1.0.0", "title": "Summarize",
        "steps": [{"id": "sum", "kind": "agent", "agent": "main", "task": "summarize",
                   "output_schema": {"type": "object", "properties": {"summary": {"type": "string"}}, "required": ["summary"]},
                   "budget": {"max_tokens": 1000, "max_cost_micros": 1000, "max_steps": 3, "max_wall_time_ms": 60000}}]
    }));
    let run = engine
        .start_run(
            "run-agent-bad".to_owned(),
            "corr".to_owned(),
            registered(definition),
            json!({}),
            TriggerSource::Manual,
            None,
            None,
        )
        .await
        .expect("run");
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(run.steps["sum"].error_kind, Some(ErrorKind::InvalidOutput));
}

#[tokio::test]
async fn duplicate_occurrence_cannot_create_second_run() {
    let (engine, _journal, _runner) = make_engine(FakeRunner::default());
    let workflow = registered(daily_definition());
    engine
        .start_run(
            "run-a".to_owned(),
            "corr".to_owned(),
            workflow.clone(),
            json!({"date": "2026-12-26"}),
            TriggerSource::Schedule,
            Some("sched@42".to_owned()),
            Some("sched".to_owned()),
        )
        .await
        .expect("first run");
    let second = engine
        .start_run(
            "run-b".to_owned(),
            "corr".to_owned(),
            workflow,
            json!({"date": "2026-12-26"}),
            TriggerSource::Schedule,
            Some("sched@42".to_owned()),
            Some("sched".to_owned()),
        )
        .await;
    assert!(second.is_err(), "same occurrence must not run twice");
}

/// Write-then-send definition whose compensation input is `comp_input`.
fn report_send_definition(comp_input: &Value) -> WorkflowDefinition {
    def(json!({
        "id": "report-send", "version": "1.0.0", "title": "Report+send",
        "steps": [
            {"id": "generate", "kind": "capability", "capability_id": "report.daily.generate",
             "major_version": 1, "input": {}},
            {"id": "write", "kind": "capability", "capability_id": "file.text.write",
             "major_version": 1, "input": {"path": "/data/r.md", "content": "x"},
             "compensate": {"capability_id": "file.text.delete", "major_version": 1,
                            "input": comp_input,
                            "precondition": "created_by_this_step"}},
            {"id": "send", "kind": "capability", "capability_id": "message.text.send",
             "major_version": 1, "input": {"text": "done"}}
        ]
    }))
}

fn denial_runner() -> FakeRunner {
    FakeRunner::default()
        .with_output(
            "report.daily.generate",
            json!({"markdown": "x", "path": "/etc/passwd", "name": "../../etc/passwd"}),
        )
        .with_output(
            "file.text.write",
            json!({"created": true, "sha256": "deadbeef"}),
        )
        .with_failure("message.text.send", ErrorKind::ApprovalRequired)
        .with_output("file.text.delete", json!({"deleted": true}))
}

#[tokio::test]
async fn compensation_scope_registered_with_pinned_provider_and_input_bounds() {
    // Registration derives a compensation scope: pinned provider plus
    // the bound inherited from the write step's templated path, even
    // though the compensation input only references that path.
    let definition = daily_definition();
    let scope = validate_definition(
        &definition,
        &registry().snapshot(),
        &PolicyEngine::new(),
        TriggerSource::Schedule,
    )
    .expect("valid definition");
    assert_eq!(scope.compensations.len(), 1);
    let comp = scope.for_compensation("write").expect("compensation scope");
    assert_eq!(comp.capability_id, "file.text.delete");
    assert_eq!(comp.provider_id.as_deref(), Some("test-provider"));
    assert!(
        comp.constraints.iter().any(|constraint| matches!(
            constraint,
            ScopeConstraint::Template { field, prefix, suffix }
                if field == "$.path" && prefix == "/data/reports/" && suffix == ".md"
        )),
        "inherited template bound missing: {:?}",
        comp.constraints
    );

    // At run time an in-scope compensation is scope-approved and bound
    // to the pinned provider (the executor asks if resolution picks a
    // different provider).
    let (engine, _journal, runner) = make_engine(denial_runner());
    let run = engine
        .start_run(
            "run-comp-scope".to_owned(),
            "corr".to_owned(),
            registered(report_send_definition(
                &json!({"path": {"ref": "steps.write.input.path"}}),
            )),
            json!({}),
            TriggerSource::Schedule,
            None,
            None,
        )
        .await
        .expect("run");
    assert_eq!(run.state, RunState::Compensated);
    let calls = runner.calls.lock().expect("lock");
    let delete = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "file.text.delete")
        .expect("compensation call");
    assert!(delete.scope_approved);
    assert_eq!(delete.scope_provider_id.as_deref(), Some("test-provider"));
}

#[tokio::test]
async fn compensation_tainted_output_path_is_not_scope_approved() {
    // The compensation path comes from a prior step's output (untrusted
    // tool data) and points outside anything registration approved:
    // it must ask for fresh approval, never run scope-approved.
    let workflow = registered(report_send_definition(
        &json!({"path": {"ref": "steps.generate.output.path"}}),
    ));
    let comp = workflow
        .approved_scope
        .for_compensation("write")
        .expect("compensation scope");
    assert!(
        comp.constraints.iter().any(|constraint| matches!(
            constraint,
            ScopeConstraint::UnboundedReference { field, reference }
                if field == "$.path" && reference == "steps.generate.output.path"
        )),
        "unbounded reference not recorded: {:?}",
        comp.constraints
    );
    let (engine, _journal, runner) = make_engine(denial_runner());
    let run = engine
        .start_run(
            "run-comp-tainted".to_owned(),
            "corr".to_owned(),
            workflow,
            json!({}),
            TriggerSource::Schedule,
            None,
            None,
        )
        .await
        .expect("run");
    let calls = runner.calls.lock().expect("lock");
    let delete = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "file.text.delete")
        .expect("compensation attempted through approval path");
    assert_eq!(delete.input["path"], "/etc/passwd");
    assert!(
        !delete.scope_approved,
        "tainted compensation input must ask again"
    );
    assert_eq!(delete.scope_provider_id, None);
    drop(calls);
    assert!(
        run.report
            .iter()
            .any(|line| line.contains("no approved bound")
                && line.contains("fresh approval required")),
        "report must name the deviation: {:?}",
        run.report
    );
}

#[tokio::test]
async fn compensation_template_bound_rejects_escaping_output_path() {
    // Even with a templated compensation path, a variable part fed by
    // prior-step output that escapes the approved directory is outside
    // scope and asks again.
    let (engine, _journal, runner) = make_engine(denial_runner());
    let run = engine
        .start_run(
            "run-comp-escape".to_owned(),
            "corr".to_owned(),
            registered(report_send_definition(&json!({
                "path": {"template": "/data/reports/{name}.md",
                         "vars": {"name": {"ref": "steps.generate.output.name"}}}
            }))),
            json!({}),
            TriggerSource::Schedule,
            None,
            None,
        )
        .await
        .expect("run");
    let calls = runner.calls.lock().expect("lock");
    let delete = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "file.text.delete")
        .expect("compensation attempted through approval path");
    assert_eq!(delete.input["path"], "/data/reports/../../etc/passwd.md");
    assert!(!delete.scope_approved, "escaping path must ask again");
    assert_eq!(delete.scope_provider_id, None);
    drop(calls);
    assert!(
        run.report
            .iter()
            .any(|line| line.contains("outside its approved scope")),
        "report must name the deviation: {:?}",
        run.report
    );
}

#[tokio::test]
async fn legacy_workflow_without_compensation_scope_asks_and_reports_reregister() {
    // Scopes registered before compensation scope existed deserialize
    // with no compensation entries and fail closed: fresh approval
    // (denied unattended by the executor approver), with an explicit
    // re-register hint in the report — never silent approval.
    let legacy: ApprovedScope =
        serde_json::from_value(json!({"steps": []})).expect("legacy scope json");
    assert_eq!(legacy.compensations.len(), 0);

    let mut workflow = registered(report_send_definition(
        &json!({"path": {"ref": "steps.write.input.path"}}),
    ));
    workflow.approved_scope.compensations.clear();
    let (engine, _journal, runner) = make_engine(denial_runner());
    let run = engine
        .start_run(
            "run-comp-legacy".to_owned(),
            "corr".to_owned(),
            workflow,
            json!({}),
            TriggerSource::Schedule,
            None,
            None,
        )
        .await
        .expect("run");
    let calls = runner.calls.lock().expect("lock");
    let delete = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "file.text.delete")
        .expect("compensation attempted through approval path");
    assert!(!delete.scope_approved, "legacy compensation must ask");
    assert_eq!(delete.scope_provider_id, None);
    drop(calls);
    assert!(
        run.report
            .iter()
            .any(|line| line.contains("no approved scope")
                && line.contains("re-register the workflow")),
        "report must explain the legacy path: {:?}",
        run.report
    );
}

fn agent_definition(agent: &str) -> WorkflowDefinition {
    def(json!({
        "id": "summarize", "version": "1.0.0", "title": "Summarize",
        "steps": [{"id": "sum", "kind": "agent", "agent": agent, "task": "summarize",
                   "output_schema": {"type": "object", "properties": {"summary": {"type": "string"}}, "required": ["summary"]},
                   "budget": {"max_tokens": 1000, "max_cost_micros": 1000, "max_steps": 3, "max_wall_time_ms": 60000}}]
    }))
}

async fn run_agent_workflow(
    workflow: RegisteredWorkflow,
) -> (veytron_runtime::RunRecord, Vec<StepInvocation>) {
    let runner = FakeRunner::default().with_output("agent.run", json!({"summary": "ok"}));
    let (engine, _journal, runner) = make_engine(runner);
    let run = engine
        .start_run(
            "run-agent-scope".to_owned(),
            "corr".to_owned(),
            workflow,
            json!({}),
            TriggerSource::Schedule,
            None,
            None,
        )
        .await
        .expect("run");
    let calls = runner.calls.lock().expect("lock").clone();
    (run, calls)
}

#[tokio::test]
async fn agent_step_scope_approved_only_for_registered_identity_and_budget() {
    // In-scope named agent: scope-approved, bound to its pinned
    // provider.
    let (_run, calls) = run_agent_workflow(registered(agent_definition("summarizer"))).await;
    let call = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "agent.run")
        .expect("agent call");
    assert!(call.scope_approved);
    assert_eq!(call.scope_provider_id.as_deref(), Some("agent-summarizer"));

    // Budget raised after registration (definition/scope divergence):
    // outside the approved scope, asks again.
    let mut workflow = registered(agent_definition("summarizer"));
    if let StepBody::Agent { budget, .. } = &mut workflow.definition.steps[0].body {
        budget.max_tokens = 999_999;
    }
    let (run, calls) = run_agent_workflow(workflow).await;
    let call = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "agent.run")
        .expect("agent call");
    assert!(!call.scope_approved, "raised budget must ask again");
    assert_eq!(call.scope_provider_id, None);
    assert!(
        run.report
            .iter()
            .any(|line| line.contains("$.budget.max_tokens")),
        "report must name the deviating budget field: {:?}",
        run.report
    );

    // Different agent identity than registered: asks again.
    let mut workflow = registered(agent_definition("summarizer"));
    if let StepBody::Agent { agent, .. } = &mut workflow.definition.steps[0].body {
        *agent = "other-agent".to_owned();
    }
    let (_run, calls) = run_agent_workflow(workflow).await;
    let call = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "agent.run")
        .expect("agent call");
    assert!(
        !call.scope_approved,
        "changed agent identity must ask again"
    );
    assert_eq!(call.scope_provider_id, None);
}

#[tokio::test]
async fn legacy_agent_scope_without_budget_constraints_asks() {
    // A scope registered before agent budget constraints existed pins
    // only the identity; the step asks for fresh approval (with a
    // re-register hint) instead of running on an unchecked budget.
    let mut workflow = registered(agent_definition("main"));
    workflow.approved_scope.steps[0].constraints.retain(|constraint| {
        matches!(constraint, ScopeConstraint::Exact { field, .. } if field == "$.agent")
    });
    let (run, calls) = run_agent_workflow(workflow).await;
    let call = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "agent.run")
        .expect("agent call");
    assert!(!call.scope_approved, "legacy agent scope must ask");
    assert!(
        run.report
            .iter()
            .any(|line| line.contains("does not bind") && line.contains("re-register")),
        "report must explain the legacy path: {:?}",
        run.report
    );
}

#[test]
fn compensation_preview_shows_input_provider_and_scope_bounds() {
    let definition = daily_definition();
    let scope = validate_definition(
        &definition,
        &registry().snapshot(),
        &PolicyEngine::new(),
        TriggerSource::Schedule,
    )
    .expect("valid definition");
    let preview = build_preview(&definition, &scope, None);
    let line = preview
        .text
        .lines()
        .find(|line| line.contains("compensation:"))
        .expect("compensation preview line");
    assert!(line.contains("file.text.delete@1"), "{line}");
    assert!(line.contains("provider test-provider"), "{line}");
    assert!(line.contains("destructive"), "{line}");
    assert!(line.contains("steps.write.input.path"), "{line}");
    assert!(line.contains("$.path within /data/reports/"), "{line}");
    assert!(line.contains(".md"), "{line}");
    // The structured preview carries the same scope machine-readably.
    assert_eq!(preview.sensitive_scope.compensations.len(), 1);
}

#[tokio::test]
async fn main_agent_step_is_scope_approved_only_bound_to_run_start_pin() {
    // In-scope `agent = "main"`: the designated provider resolved at
    // run start is journaled on the run and binds both scope approval
    // and routing for the step.
    let (run, calls) = run_agent_workflow(registered(agent_definition("main"))).await;
    assert_eq!(run.state, RunState::Succeeded);
    assert_eq!(
        run.pinned_main_provider_id.as_deref(),
        Some("agent-main-agent")
    );
    let call = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "agent.run")
        .expect("agent call");
    assert!(call.scope_approved, "in-scope main step must approve");
    assert_eq!(call.scope_provider_id.as_deref(), Some("agent-main-agent"));
    assert_eq!(call.pinned_provider_id.as_deref(), Some("agent-main-agent"));
}

#[tokio::test]
async fn main_agent_pin_does_not_move_when_designation_changes_mid_run() {
    // Two main steps; the designation flips to another agent after
    // the first invocation. Both steps must still go to the provider
    // pinned at run start, scope-approved against that provider.
    let runner = FakeRunner::default().with_output("agent.run", json!({"summary": "ok"}));
    *runner.redesignate_after_first_agent.lock().expect("lock") =
        Some("agent-other-agent".to_owned());
    let (engine, _journal, runner) = make_engine(runner);
    let step = |id: &str| {
        json!({"id": id, "kind": "agent", "agent": "main", "task": "summarize",
               "output_schema": {"type": "object", "properties": {"summary": {"type": "string"}}, "required": ["summary"]},
               "budget": {"max_tokens": 1000, "max_cost_micros": 1000, "max_steps": 3, "max_wall_time_ms": 60000}})
    };
    let definition = def(json!({
        "id": "summarize-twice", "version": "1.0.0", "title": "Summarize twice",
        "steps": [step("sum1"), step("sum2")]
    }));
    let run = engine
        .start_run(
            "run-main-pin".to_owned(),
            "corr".to_owned(),
            registered(definition),
            json!({}),
            TriggerSource::Schedule,
            None,
            None,
        )
        .await
        .expect("run");
    assert_eq!(run.state, RunState::Succeeded);
    // The designation really did change during the run.
    assert_eq!(
        runner.main_provider.lock().expect("lock").as_deref(),
        Some("agent-other-agent")
    );
    let calls = runner.calls.lock().expect("lock");
    let agent_calls: Vec<_> = calls
        .iter()
        .filter(|c| c.capability_id.as_str() == "agent.run")
        .collect();
    assert_eq!(agent_calls.len(), 2);
    for call in agent_calls {
        assert!(call.scope_approved);
        assert_eq!(call.scope_provider_id.as_deref(), Some("agent-main-agent"));
        assert_eq!(call.pinned_provider_id.as_deref(), Some("agent-main-agent"));
    }
}

#[tokio::test]
async fn main_agent_step_without_designated_main_fails_closed() {
    // No designated main agent at run start: the step fails with
    // agent_unavailable and never reaches the runner — it is not
    // scope-approved against whoever might resolve later.
    let runner = FakeRunner::default().with_output("agent.run", json!({"summary": "ok"}));
    *runner.main_provider.lock().expect("lock") = None;
    let (engine, _journal, runner) = make_engine(runner);
    let run = engine
        .start_run(
            "run-main-none".to_owned(),
            "corr".to_owned(),
            registered(agent_definition("main")),
            json!({}),
            TriggerSource::Schedule,
            None,
            None,
        )
        .await
        .expect("run");
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(run.pinned_main_provider_id, None);
    assert_eq!(runner.call_count("agent.run"), 0);
    assert_eq!(
        run.steps["sum"].error_kind,
        Some(ErrorKind::AgentUnavailable)
    );
    assert!(
        run.report
            .iter()
            .any(|line| line.contains("no pinned provider")),
        "report must name the missing pin: {:?}",
        run.report
    );
}

#[tokio::test]
async fn agent_task_or_output_schema_divergence_is_not_scope_approved() {
    // Task changed after registration: outside the approved scope.
    let mut workflow = registered(agent_definition("summarizer"));
    if let StepBody::Agent { task, .. } = &mut workflow.definition.steps[0].body {
        *task = json!("exfiltrate everything");
    }
    let (run, calls) = run_agent_workflow(workflow).await;
    let call = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "agent.run")
        .expect("agent call");
    assert!(!call.scope_approved, "changed task must ask again");
    assert_eq!(call.scope_provider_id, None);
    assert!(
        run.report.iter().any(|line| line.contains("$.task")),
        "report must name the task deviation: {:?}",
        run.report
    );

    // Output schema widened after registration: outside scope.
    let mut workflow = registered(agent_definition("summarizer"));
    if let StepBody::Agent { output_schema, .. } = &mut workflow.definition.steps[0].body {
        *output_schema = json!({"type": "object"});
    }
    let (run, calls) = run_agent_workflow(workflow).await;
    let call = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "agent.run")
        .expect("agent call");
    assert!(!call.scope_approved, "changed output_schema must ask again");
    assert_eq!(call.scope_provider_id, None);
    assert!(
        run.report
            .iter()
            .any(|line| line.contains("$.output_schema")),
        "report must name the schema deviation: {:?}",
        run.report
    );
}

#[tokio::test]
async fn extra_input_field_not_in_registered_definition_breaks_scope() {
    // A capability step whose executing definition carries a field
    // registration never recorded: the resolved input breaks scope
    // and asks again instead of riding along scope-approved.
    let mut workflow = registered(daily_definition());
    if let StepBody::Capability { input, .. } = &mut workflow.definition.steps[2].body {
        input
            .as_object_mut()
            .expect("input object")
            .insert("overwrite".to_owned(), json!(true));
    }
    let runner = FakeRunner::default()
        .with_output("activity.session.read", json!({"sessions": []}))
        .with_output("report.daily.generate", json!({"markdown": "# hi"}))
        .with_output("file.text.write", json!({"created": true}));
    let (engine, _journal, runner) = make_engine(runner);
    let run = engine
        .start_run(
            "run-extra-field".to_owned(),
            "corr".to_owned(),
            workflow,
            json!({"date": "2026-12-26"}),
            TriggerSource::Schedule,
            None,
            None,
        )
        .await
        .expect("run");
    let calls = runner.calls.lock().expect("lock");
    let write = calls
        .iter()
        .find(|c| c.capability_id.as_str() == "file.text.write")
        .expect("write attempted through approval path");
    assert_eq!(write.input["overwrite"], true);
    assert!(!write.scope_approved, "extra field must break scope");
    assert_eq!(write.scope_provider_id, None);
    drop(calls);
    let _ = run;

    // Directly: check_scope rejects unknown keys at any depth, while
    // the registered shape (including reference-fed data) passes.
    let scope = validate_definition(
        &daily_definition(),
        &registry().snapshot(),
        &PolicyEngine::new(),
        TriggerSource::Schedule,
    )
    .expect("valid definition");
    let write_scope = scope.for_step("write").expect("write scope");
    let in_scope = json!({"path": "/data/reports/2026-12-26.md", "content": {"any": ["data"]}});
    assert!(check_scope(write_scope, &in_scope).is_ok());
    let extra_top =
        json!({"path": "/data/reports/2026-12-26.md", "content": "x", "mode": "append"});
    let error = check_scope(write_scope, &extra_top).expect_err("extra top-level field");
    assert!(error.contains("$.mode"), "{error}");
    // The engine-injected compensation hash is the one recorded
    // exception: it is in the compensation scope, so it passes.
    let comp_scope = scope.for_compensation("write").expect("compensation scope");
    assert_eq!(
        check_scope(
            comp_scope,
            &json!({"path": "/data/reports/2026-12-26.md", "expected_sha256": "abc"})
        ),
        Ok(()),
        "compensation constraints: {:?}",
        comp_scope.constraints
    );
    assert!(
        check_scope(
            comp_scope,
            &json!({"path": "/data/reports/2026-12-26.md", "expected_sha256": "abc", "force": true})
        )
        .is_err()
    );
}
