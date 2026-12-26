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
    Clock, EventWaiter, InMemoryJournal, NoEventWaiter, PolicyEngine, ProviderOffer,
    RegisteredWorkflow, Registry, RunState, StepFailure, StepInvocation, StepOutput, StepRunner,
    StepState, WorkflowDefinition, WorkflowEngine, WorkflowJournal, validate_definition,
};

#[derive(Default)]
struct FakeRunner {
    calls: Mutex<Vec<StepInvocation>>,
    outputs: BTreeMap<String, Result<Value, StepFailure>>,
    classes: BTreeMap<String, Idempotency>,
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
        self.calls.lock().expect("lock").push(invocation);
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
