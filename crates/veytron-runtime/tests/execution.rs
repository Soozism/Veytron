#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Registry/catalog/policy/executor/built-in behaviour against the
//! acceptance criteria of the corresponding deliverables.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use veytron_core::{
    CapabilityId, ErrorKind, Principal, PrincipalChain, PrincipalKind, SideEffect, TriggerSource,
    TrustTier,
};
use veytron_runtime::{
    ApprovalBinding, Approver, AuditSink, CancellationToken, Catalog, Decision, DenyApprover,
    ExecutionOutcome, ExecutionQueue, ExecutionRequest, Executor, IntentEntry, JournalSink,
    PolicyEngine, PolicyQuery, PolicyRule, ProviderError, ProviderHandler, ProviderOffer, Registry,
    ResolveRequest, builtin_offers, canonical_json, invoke_builtin, is_builtin, queue_priority,
    resolve,
};

fn registry_with_builtins() -> Registry {
    let mut registry = Registry::new();
    for offer in builtin_offers() {
        registry.register(offer).expect("builtin registers");
    }
    registry
}

fn write_offer() -> ProviderOffer {
    let mut offer = builtin_offers().remove(0);
    offer.descriptor.id = CapabilityId::parse("notes.entry.create").expect("id");
    offer.descriptor.side_effect = SideEffect::Write;
    offer.trust_tier = TrustTier::T2;
    offer.provider_id = veytron_core::ProviderId::new("notes-tool").expect("id");
    offer
}

#[test]
fn snapshot_version_increments_and_catalog_hides_denied_from_agent() {
    let mut registry = registry_with_builtins();
    let v1 = registry.version();
    registry.register(write_offer()).expect("register");
    assert_eq!(registry.version(), v1 + 1);
    let snapshot = registry.snapshot();
    let mut policy = PolicyEngine::new();
    policy.set_rule(&PolicyRule::new(
        CapabilityId::parse("notes.entry.create").expect("id"),
        PrincipalKind::Agent,
        Decision::Deny,
    ));
    let agent_view = Catalog::derive(
        &snapshot,
        &policy,
        PrincipalKind::Agent,
        TriggerSource::Manual,
    );
    assert!(
        agent_view
            .entries
            .iter()
            .all(|e| e.capability_id.as_str() != "notes.entry.create"),
        "denied capability must be absent from agent catalog"
    );
    let user_view = Catalog::derive(
        &snapshot,
        &policy,
        PrincipalKind::User,
        TriggerSource::Manual,
    );
    assert!(
        user_view
            .entries
            .iter()
            .any(|e| e.capability_id.as_str() == "notes.entry.create")
    );
    assert_eq!(agent_view.registry_version, snapshot.version);
}

#[test]
fn resolver_is_deterministic_and_records_candidates() {
    let registry = registry_with_builtins();
    let snapshot = registry.snapshot();
    let policy = PolicyEngine::new();
    let cap = CapabilityId::parse("text.trim.generate").expect("id");
    let (a, _) = resolve(
        &snapshot,
        &policy,
        PrincipalKind::User,
        TriggerSource::Manual,
        &ResolveRequest {
            major_version: 1,
            ..ResolveRequest::default()
        },
        &cap,
    )
    .expect("resolve");
    let (b, _) = resolve(
        &snapshot,
        &policy,
        PrincipalKind::User,
        TriggerSource::Manual,
        &ResolveRequest {
            major_version: 1,
            ..ResolveRequest::default()
        },
        &cap,
    )
    .expect("resolve");
    assert_eq!(a.provider_id, b.provider_id);
    assert_eq!(a.candidates.len(), 1);
    assert_ne!(a.candidates[0].reasons.len(), 0);
    let missing = CapabilityId::parse("notes.entry.create").expect("id");
    let err = resolve(
        &snapshot,
        &policy,
        PrincipalKind::User,
        TriggerSource::Manual,
        &ResolveRequest {
            major_version: 1,
            ..ResolveRequest::default()
        },
        &missing,
    )
    .expect_err("unavailable");
    assert_eq!(err.kind, ErrorKind::Unavailable);
}

#[test]
fn policy_matrix_and_approval_binding() {
    let policy = PolicyEngine::new();
    let cap = CapabilityId::parse("notes.entry.create").expect("id");
    let agent_write = policy.evaluate(&PolicyQuery {
        capability_id: &cap,
        side_effect: SideEffect::Write,
        trust_tier: TrustTier::T2,
        principal: PrincipalKind::Agent,
        trigger: TriggerSource::Manual,
        now_unix_ms: 0,
    });
    assert_eq!(agent_write, Decision::Ask);
    let tool_external = policy.evaluate(&PolicyQuery {
        capability_id: &cap,
        side_effect: SideEffect::External,
        trust_tier: TrustTier::T2,
        principal: PrincipalKind::Tool,
        trigger: TriggerSource::Manual,
        now_unix_ms: 0,
    });
    assert_eq!(tool_external, Decision::Deny);
    // Approval for one input does not authorize a different input.
    let provider = veytron_core::ProviderId::new("notes-tool").expect("id");
    let chain = PrincipalChain::root();
    let input_a = canonical_json(&json!({"title": "a"}));
    let input_b = canonical_json(&json!({"title": "b"}));
    let hash_a = ApprovalBinding {
        capability_id: &cap,
        provider_id: &provider,
        canonical_input: &input_a,
        chain: &chain,
        grant_version: 0,
        policy_version: 0,
    }
    .hash();
    let hash_b = ApprovalBinding {
        capability_id: &cap,
        provider_id: &provider,
        canonical_input: &input_b,
        chain: &chain,
        grant_version: 0,
        policy_version: 0,
    }
    .hash();
    assert_ne!(hash_a, hash_b);
    assert_eq!(Decision::Allow.intersect(Decision::Deny), Decision::Deny);
    assert_eq!(Decision::Ask.intersect(Decision::Allow), Decision::Ask);
}

#[derive(Default)]
struct MemoryJournal {
    intents: Mutex<Vec<String>>,
    outcomes: Mutex<Vec<(String, ExecutionOutcome)>>,
}
impl JournalSink for MemoryJournal {
    fn record_intent(&self, intent: &IntentEntry<'_>) -> Result<(), String> {
        self.intents
            .lock()
            .expect("lock")
            .push(intent.resolution_json.to_owned());
        Ok(())
    }
    fn record_outcome(&self, execution_id: &str, outcome: &ExecutionOutcome) -> Result<(), String> {
        self.outcomes
            .lock()
            .expect("lock")
            .push((execution_id.to_owned(), outcome.clone()));
        Ok(())
    }
}

#[derive(Default)]
struct MemoryAudit {
    events: Mutex<Vec<String>>,
}
impl AuditSink for MemoryAudit {
    fn record(&self, kind: &str, _correlation_id: &str, _detail_json: &str) -> Result<(), String> {
        self.events.lock().expect("lock").push(kind.to_owned());
        Ok(())
    }
}

struct BuiltinHandler;
impl ProviderHandler for BuiltinHandler {
    fn invoke<'a>(
        &'a self,
        offer: &'a ProviderOffer,
        input: Value,
        _context: veytron_runtime::InvokeContext,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProviderError>> + Send + 'a>> {
        let id = offer.descriptor.id.clone();
        Box::pin(async move { invoke_builtin(&id, &input).map_err(ProviderError::from) })
    }
}

struct SlowHandler;
impl ProviderHandler for SlowHandler {
    fn invoke<'a>(
        &'a self,
        _offer: &'a ProviderOffer,
        _input: Value,
        _context: veytron_runtime::InvokeContext,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProviderError>> + Send + 'a>> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(json!({"text": "late"}))
        })
    }
}

#[derive(Default)]
struct CountingHandler {
    calls: Mutex<usize>,
}
impl ProviderHandler for CountingHandler {
    fn invoke<'a>(
        &'a self,
        _offer: &'a ProviderOffer,
        _input: Value,
        _context: veytron_runtime::InvokeContext,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProviderError>> + Send + 'a>> {
        *self.calls.lock().expect("lock") += 1;
        Box::pin(async { Ok(json!({"text": "dispatched"})) })
    }
}

struct YesApprover;
impl Approver for YesApprover {
    fn approve(&self, _request: &veytron_runtime::ApprovalRequest) -> bool {
        true
    }
}

fn request(cap: &str, input: Value, principal: PrincipalKind) -> ExecutionRequest {
    ExecutionRequest::new(
        "exec-1".to_owned(),
        "corr-1".to_owned(),
        CapabilityId::parse(cap).expect("id"),
        input,
        Principal {
            kind: principal,
            id: "caller".to_owned(),
        },
        PrincipalChain::root(),
        TriggerSource::Manual,
    )
}

#[tokio::test]
async fn builtin_executes_through_pipeline_with_journal_and_audit() {
    let registry = registry_with_builtins();
    let journal = Arc::new(MemoryJournal::default());
    let audit = Arc::new(MemoryAudit::default());
    let executor = Executor::new(
        Arc::new(BuiltinHandler),
        Arc::clone(&journal),
        Arc::clone(&audit),
        Arc::new(DenyApprover),
    );
    let result = executor
        .execute(
            &registry.snapshot(),
            &PolicyEngine::new(),
            request(
                "text.trim.generate",
                json!({"text": "  hi  "}),
                PrincipalKind::User,
            ),
            CancellationToken::new(),
        )
        .await
        .expect("execute");
    assert_eq!(result.output, json!({"text": "hi"}));
    assert_eq!(journal.intents.lock().expect("lock").len(), 1);
    assert_eq!(journal.outcomes.lock().expect("lock").len(), 1);
    assert!(
        audit
            .events
            .lock()
            .expect("lock")
            .iter()
            .any(|e| e == "policy_decision")
    );
    assert!(is_builtin(
        &CapabilityId::parse("text.trim.generate").expect("id")
    ));
    for offer in builtin_offers() {
        assert_eq!(
            offer.descriptor.side_effect,
            SideEffect::None,
            "no IO built-in"
        );
    }
}

#[tokio::test]
async fn agent_write_without_approval_is_denied_before_intent() {
    let mut registry = registry_with_builtins();
    registry.register(write_offer()).expect("register");
    let journal = Arc::new(MemoryJournal::default());
    let executor = Executor::new(
        Arc::new(BuiltinHandler),
        Arc::clone(&journal),
        Arc::new(MemoryAudit::default()),
        Arc::new(DenyApprover),
    );
    let err = executor
        .execute(
            &registry.snapshot(),
            &PolicyEngine::new(),
            request(
                "notes.entry.create",
                json!({"text": "x"}),
                PrincipalKind::Agent,
            ),
            CancellationToken::new(),
        )
        .await
        .expect_err("approval required");
    assert_eq!(err.kind, ErrorKind::ApprovalRequired);
    assert!(journal.intents.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn agent_write_with_approval_executes() {
    let mut registry = registry_with_builtins();
    let mut offer = write_offer();
    offer.descriptor.id = CapabilityId::parse("text.trim.generate").expect("id");
    registry.register(offer).expect("register");
    let journal = Arc::new(MemoryJournal::default());
    let executor = Executor::new(
        Arc::new(BuiltinHandler),
        Arc::clone(&journal),
        Arc::new(MemoryAudit::default()),
        Arc::new(YesApprover),
    );
    // Two providers now offer the capability; the write-classified one is
    // ask for an agent, the built-in is allow. Resolution picks by score;
    // either way execution succeeds and is journaled.
    let result = executor
        .execute(
            &registry.snapshot(),
            &PolicyEngine::new(),
            request(
                "text.trim.generate",
                json!({"text": " x "}),
                PrincipalKind::Agent,
            ),
            CancellationToken::new(),
        )
        .await
        .expect("execute");
    assert_eq!(result.output, json!({"text": "x"}));
}

#[tokio::test]
async fn timeout_and_cancel_leave_journal_outcomes() {
    let registry = registry_with_builtins();
    let journal = Arc::new(MemoryJournal::default());
    let executor = Executor::new(
        Arc::new(SlowHandler),
        Arc::clone(&journal),
        Arc::new(MemoryAudit::default()),
        Arc::new(DenyApprover),
    );
    let mut req = request(
        "text.trim.generate",
        json!({"text": "x"}),
        PrincipalKind::User,
    );
    req.deadline = Duration::from_millis(50);
    let err = executor
        .execute(
            &registry.snapshot(),
            &PolicyEngine::new(),
            req,
            CancellationToken::new(),
        )
        .await
        .expect_err("timeout");
    assert_eq!(err.kind, ErrorKind::Timeout);

    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = executor
        .execute(
            &registry.snapshot(),
            &PolicyEngine::new(),
            request(
                "text.trim.generate",
                json!({"text": "x"}),
                PrincipalKind::User,
            ),
            cancel,
        )
        .await
        .expect_err("cancelled");
    assert_eq!(err.kind, ErrorKind::Cancelled);
    assert_eq!(journal.outcomes.lock().expect("lock").len(), 2);
}

#[test]
fn queue_priority_aging_capacity_and_expiry() {
    let mut queue = ExecutionQueue::new(2);
    let far = Instant::now() + Duration::from_secs(60);
    queue
        .push(
            queue_priority(PrincipalKind::Agent, TriggerSource::Manual),
            far,
            "agent",
        )
        .expect("push");
    queue
        .push(
            queue_priority(PrincipalKind::User, TriggerSource::Manual),
            far,
            "user",
        )
        .expect("push");
    assert_eq!(
        queue.push(0, far, "overflow"),
        Err(ErrorKind::ResourceExhausted)
    );
    let (first, dropped) = queue.pop();
    assert_eq!(first, Some("user"));
    assert_eq!(dropped, 0);

    let mut queue = ExecutionQueue::new(4);
    queue
        .push(
            0,
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .expect("instant"),
            "expired",
        )
        .expect("push");
    let (item, dropped) = queue.pop();
    assert_eq!(item, None);
    assert_eq!(dropped, 1);
}

#[derive(Default)]
struct CapturingApprover {
    seen: Mutex<Option<veytron_runtime::ApprovalRequest>>,
}
impl Approver for CapturingApprover {
    fn approve(&self, request: &veytron_runtime::ApprovalRequest) -> bool {
        *self.seen.lock().expect("lock") = Some(request.clone());
        false
    }
}

#[tokio::test]
async fn destructive_approval_request_shows_exact_target_and_redacted_input() {
    let mut registry = registry_with_builtins();
    let mut offer = write_offer();
    offer.descriptor.id = CapabilityId::parse("file.text.delete").expect("id");
    offer.descriptor.side_effect = SideEffect::Destructive;
    offer.descriptor.input_schema = json!({"type": "object"});
    registry.register(offer).expect("register");
    let approver = Arc::new(CapturingApprover::default());
    let executor = Executor::new(
        Arc::new(BuiltinHandler),
        Arc::new(MemoryJournal::default()),
        Arc::new(MemoryAudit::default()),
        approver.clone() as Arc<dyn Approver>,
    );
    let _ = executor
        .execute(
            &registry.snapshot(),
            &PolicyEngine::new(),
            request(
                "file.text.delete",
                json!({"path": "/home/user/secret-notes.md", "api_key": "sk-never-show"}),
                PrincipalKind::User,
            ),
            CancellationToken::new(),
        )
        .await;
    let seen = approver
        .seen
        .lock()
        .expect("lock")
        .clone()
        .expect("approval was requested");
    assert_eq!(seen.side_effect, "destructive");
    assert_eq!(seen.trust_tier, "T2");
    let target = seen.target_summary.expect("destructive target summary");
    assert!(target.contains("/home/user/secret-notes.md"), "{target}");
    assert!(
        !seen.input_summary.contains("sk-never-show"),
        "secret redacted: {}",
        seen.input_summary
    );
}

#[tokio::test]
async fn schema_violation_rejected_before_dispatch() {
    // additionalProperties: false without properties allows no keys;
    // the extra field must not reach the handler.
    let mut offer = builtin_offers().remove(0);
    offer.descriptor.input_schema = json!({"type": "object", "additionalProperties": false});
    let mut registry = Registry::new();
    registry.register(offer).expect("register");
    let handler = Arc::new(CountingHandler::default());
    let executor = Executor::new(
        Arc::clone(&handler),
        Arc::new(MemoryJournal::default()),
        Arc::new(MemoryAudit::default()),
        Arc::new(DenyApprover),
    );
    let err = executor
        .execute(
            &registry.snapshot(),
            &PolicyEngine::new(),
            request(
                "text.trim.generate",
                json!({"text": "x", "extra": true}),
                PrincipalKind::User,
            ),
            CancellationToken::new(),
        )
        .await
        .expect_err("extra field rejected");
    assert_eq!(err.kind, ErrorKind::InvalidInput);
    assert_eq!(
        *handler.calls.lock().expect("lock"),
        0,
        "handler not dispatched"
    );
}

#[tokio::test]
async fn unsupported_schema_keyword_rejected_before_dispatch() {
    // A declared constraint the validator does not enforce (pattern)
    // fails closed: even a conforming input is refused before dispatch
    // rather than silently under-validated.
    let mut offer = builtin_offers().remove(0);
    offer.descriptor.input_schema = json!({
        "type": "object",
        "properties": {"text": {"type": "string", "pattern": "^[a-z]+$"}},
        "required": ["text"],
        "additionalProperties": false
    });
    let mut registry = Registry::new();
    registry.register(offer).expect("register");
    let handler = Arc::new(CountingHandler::default());
    let executor = Executor::new(
        Arc::clone(&handler),
        Arc::new(MemoryJournal::default()),
        Arc::new(MemoryAudit::default()),
        Arc::new(DenyApprover),
    );
    let err = executor
        .execute(
            &registry.snapshot(),
            &PolicyEngine::new(),
            request(
                "text.trim.generate",
                json!({"text": "abc"}),
                PrincipalKind::User,
            ),
            CancellationToken::new(),
        )
        .await
        .expect_err("unsupported schema rejected");
    assert_eq!(err.kind, ErrorKind::InvalidInput);
    assert_eq!(
        *handler.calls.lock().expect("lock"),
        0,
        "handler not dispatched"
    );
}

#[test]
fn resolver_prefers_allow_over_ask_regardless_of_score() {
    // Same capability from two providers: the preferred, higher
    // version offer evaluates to Ask (destructive), the other to
    // Allow (read). The resolver must not pick the looser path.
    let mut registry = Registry::new();
    let mut ask = write_offer();
    ask.provider_id = veytron_core::ProviderId::new("aaa-ask").unwrap();
    ask.descriptor.side_effect = SideEffect::Destructive;
    ask.descriptor.version = semver::Version::new(1, 9, 0);
    let mut allow = write_offer();
    allow.provider_id = veytron_core::ProviderId::new("zzz-allow").unwrap();
    allow.descriptor.side_effect = SideEffect::Read;
    allow.descriptor.version = semver::Version::new(1, 0, 0);
    registry.register(ask).unwrap();
    registry.register(allow).unwrap();
    let snapshot = registry.snapshot();
    let policy = PolicyEngine::new();
    let mut request = ResolveRequest {
        major_version: 1,
        ..ResolveRequest::default()
    };
    request.preferred_provider_id = Some(veytron_core::ProviderId::new("aaa-ask").unwrap());
    let (resolution, offer) = resolve(
        &snapshot,
        &policy,
        PrincipalKind::User,
        TriggerSource::Manual,
        &request,
        &CapabilityId::parse("notes.entry.create").unwrap(),
    )
    .expect("resolves");
    assert_eq!(offer.provider_id.as_str(), "zzz-allow");
    assert_eq!(resolution.decision, Decision::Allow);
}
