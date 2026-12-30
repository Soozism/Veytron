//! Natural-language authoring with an injected llm.chat double:
//! draft -> validate/repair -> preview -> approval gate -> versioned
//! registration; drafts never execute; no model = clear unavailable.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use semver::Version;
use serde_json::json;
use veytron_core::{
    CapabilityDescriptor, CapabilityId, DataClassification, Health, Idempotency, Lifecycle,
    ProviderId, SideEffect, Streaming, TrustTier,
};
use veytron_runtime::{
    AuthoringError, AuthoringService, DraftState, LlmChat, LlmChatRequest, LlmChatResponse,
    PolicyEngine, ProviderOffer, RegisteredWorkflow, Registry, WorkflowDraft, WorkflowStore,
};

#[derive(Default)]
struct MemoryStore {
    drafts: Mutex<BTreeMap<String, WorkflowDraft>>,
    registered: Mutex<BTreeMap<(String, String), RegisteredWorkflow>>,
}

impl WorkflowStore for MemoryStore {
    fn save_draft(&self, draft: &WorkflowDraft) -> Result<(), String> {
        self.drafts
            .lock()
            .map_err(|_| "lock")?
            .insert(draft.draft_id.clone(), draft.clone());
        Ok(())
    }
    fn load_draft(&self, draft_id: &str) -> Result<Option<WorkflowDraft>, String> {
        Ok(self
            .drafts
            .lock()
            .map_err(|_| "lock")?
            .get(draft_id)
            .cloned())
    }
    fn set_draft_state(&self, draft_id: &str, state: DraftState) -> Result<(), String> {
        let mut drafts = self.drafts.lock().map_err(|_| "lock")?;
        let draft = drafts
            .get_mut(draft_id)
            .ok_or_else(|| format!("draft {draft_id} not found"))?;
        draft.state = state;
        Ok(())
    }
    fn register(&self, workflow: &RegisteredWorkflow) -> Result<(), String> {
        let key = (
            workflow.definition.id.clone(),
            workflow.definition.version.to_string(),
        );
        let mut registered = self.registered.lock().map_err(|_| "lock")?;
        if registered.contains_key(&key) {
            return Err(format!("{} v{} already registered", key.0, key.1));
        }
        registered.insert(key, workflow.clone());
        Ok(())
    }
    fn load_registered(
        &self,
        workflow_id: &str,
        version: Option<&str>,
    ) -> Result<Option<RegisteredWorkflow>, String> {
        let registered = self.registered.lock().map_err(|_| "lock")?;
        Ok(registered
            .iter()
            .filter(|((id, v), _)| id == workflow_id && version.is_none_or(|want| v == want))
            .max_by(|a, b| a.0.1.cmp(&b.0.1))
            .map(|(_, workflow)| workflow.clone()))
    }
    fn list_registered(&self) -> Result<Vec<RegisteredWorkflow>, String> {
        Ok(self
            .registered
            .lock()
            .map_err(|_| "lock")?
            .values()
            .cloned()
            .collect())
    }
}

/// Scripted llm.chat double: returns queued texts, records requests.
struct ScriptedChat {
    replies: Mutex<Vec<String>>,
    requests: Mutex<Vec<LlmChatRequest>>,
}

impl ScriptedChat {
    fn new(replies: Vec<String>) -> Self {
        Self {
            replies: Mutex::new(replies),
            requests: Mutex::new(Vec::new()),
        }
    }
}

impl LlmChat for ScriptedChat {
    fn chat<'a>(
        &'a self,
        request: LlmChatRequest,
    ) -> Pin<Box<dyn Future<Output = Result<LlmChatResponse, AuthoringError>> + Send + 'a>> {
        self.requests.lock().expect("lock").push(request);
        let text = {
            let mut replies = self.replies.lock().expect("lock");
            if replies.is_empty() {
                "{}".to_owned()
            } else {
                replies.remove(0)
            }
        };
        Box::pin(async move {
            Ok(LlmChatResponse {
                text,
                model: "test-double-1".to_owned(),
                input_tokens: 100,
                output_tokens: 50,
                cost_micros: 250,
            })
        })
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
    registry
        .register(offer("activity.session.read", SideEffect::Read))
        .expect("register");
    registry
        .register(offer("file.text.write", SideEffect::Write))
        .expect("register");
    registry
}

fn valid_definition_json(version: &str) -> String {
    json!({
        "id": "daily-report", "version": version, "title": "Daily report",
        "steps": [
            {"id": "read", "kind": "capability", "capability_id": "activity.session.read",
             "major_version": 1, "input": {}},
            {"id": "write", "kind": "capability", "capability_id": "file.text.write",
             "major_version": 1, "input": {"path": "/data/report.md", "content": "x"}}
        ]
    })
    .to_string()
}

#[tokio::test]
async fn draft_preview_approve_register() {
    let store = Arc::new(MemoryStore::default());
    let chat = Arc::new(ScriptedChat::new(vec![valid_definition_json("1.0.0")]));
    let service = AuthoringService::new(Some(chat), Arc::clone(&store));
    let snapshot = registry().snapshot();
    let policy = PolicyEngine::new();
    let draft = service
        .create_draft(
            "draft-1".to_owned(),
            "every evening write my daily report",
            None,
            &snapshot,
            &policy,
            1000,
        )
        .await
        .expect("draft");
    assert_eq!(draft.state, DraftState::PendingApproval);
    assert_eq!(draft.cost.attempts, 1);
    assert_eq!(draft.cost.cost_micros, 250);
    assert_eq!(draft.cost.model, "test-double-1");
    assert!(!draft.preview.non_deterministic);
    assert!(draft.preview.text.contains("file.text.write"));
    // Not registered yet: a draft cannot be loaded as executable.
    assert!(
        store
            .load_registered("daily-report", None)
            .expect("load")
            .is_none()
    );
    // Non-interactive approval is refused (model/agent cannot approve).
    assert!(
        service
            .approve_draft("draft-1", false, &snapshot, &policy, 2000)
            .is_err()
    );
    let registered = service
        .approve_draft("draft-1", true, &snapshot, &policy, 2000)
        .expect("approve");
    assert_eq!(registered.definition.version.to_string(), "1.0.0");
    assert_eq!(registered.approved_scope.steps.len(), 2);
    // Double approval refused.
    assert!(
        service
            .approve_draft("draft-1", true, &snapshot, &policy, 3000)
            .is_err()
    );
}

#[tokio::test]
async fn repair_loop_fixes_unknown_capability() {
    let bad = json!({
        "id": "daily-report", "version": "1.0.0", "title": "Daily report",
        "steps": [{"id": "read", "kind": "capability", "capability_id": "nope.nope.read",
                   "major_version": 1, "input": {}}]
    })
    .to_string();
    let store = Arc::new(MemoryStore::default());
    let chat = Arc::new(ScriptedChat::new(vec![bad, valid_definition_json("1.0.0")]));
    let service = AuthoringService::new(Some(Arc::clone(&chat) as Arc<dyn LlmChat>), store);
    let draft = service
        .create_draft(
            "draft-2".to_owned(),
            "daily report",
            None,
            &registry().snapshot(),
            &PolicyEngine::new(),
            1000,
        )
        .await
        .expect("draft after repair");
    assert_eq!(draft.cost.attempts, 2);
    assert_eq!(draft.cost.cost_micros, 500);
    // Repair feedback carried the structured error code.
    let requests = chat.requests.lock().expect("lock");
    assert!(requests[1].user.contains("unknown_capability"));
}

#[tokio::test]
async fn unrepairable_draft_rejected_with_structured_errors() {
    let bad = json!({
        "id": "x", "version": "1.0.0", "title": "x",
        "steps": [{"id": "a", "kind": "capability", "capability_id": "nope.nope.read",
                   "major_version": 1, "input": {}}]
    })
    .to_string();
    let store = Arc::new(MemoryStore::default());
    let chat = Arc::new(ScriptedChat::new(vec![bad.clone(), bad.clone(), bad.clone(), bad.clone(), bad.clone(), bad]));
    let service = AuthoringService::new(Some(chat), Arc::clone(&store));
    let error = service
        .create_draft(
            "draft-3".to_owned(),
            "do the thing",
            None,
            &registry().snapshot(),
            &PolicyEngine::new(),
            1000,
        )
        .await
        .expect_err("must reject");
    match error {
        AuthoringError::Validation(issues) => {
            assert!(
                issues
                    .iter()
                    .any(|issue| issue.code == "unknown_capability")
            );
        }
        other => panic!("expected validation error, got {other:?}"),
    }
    assert!(store.load_draft("draft-3").expect("load").is_none());
}

#[tokio::test]
async fn no_model_is_clear_unavailable() {
    let store = Arc::new(MemoryStore::default());
    let service: AuthoringService<MemoryStore> = AuthoringService::new(None, store);
    let error = service
        .create_draft(
            "draft-4".to_owned(),
            "daily report",
            None,
            &registry().snapshot(),
            &PolicyEngine::new(),
            1000,
        )
        .await
        .expect_err("unavailable");
    assert_eq!(error.kind(), veytron_core::ErrorKind::ModelUnavailable);
}

#[tokio::test]
async fn edit_creates_new_version_with_diff_and_keeps_old() {
    let store = Arc::new(MemoryStore::default());
    let chat = Arc::new(ScriptedChat::new(vec![
        valid_definition_json("1.0.0"),
        valid_definition_json("1.1.0"),
    ]));
    let service = AuthoringService::new(Some(chat), Arc::clone(&store));
    let snapshot = registry().snapshot();
    let policy = PolicyEngine::new();
    service
        .create_draft("d1".to_owned(), "daily report", None, &snapshot, &policy, 1)
        .await
        .expect("draft");
    let v1 = service
        .approve_draft("d1", true, &snapshot, &policy, 2)
        .expect("approve v1");
    let draft = service
        .create_draft(
            "d2".to_owned(),
            "also include weekends",
            Some(&v1),
            &snapshot,
            &policy,
            3,
        )
        .await
        .expect("edit draft");
    assert_eq!(draft.base_version.as_deref(), Some("1.0.0"));
    assert!(
        draft
            .preview
            .diff
            .iter()
            .any(|line| line.contains("1.0.0 -> 1.1.0"))
    );
    // Running version unchanged until approval.
    let current = store
        .load_registered("daily-report", None)
        .expect("load")
        .expect("registered");
    assert_eq!(current.definition.version.to_string(), "1.0.0");
    service
        .approve_draft("d2", true, &snapshot, &policy, 4)
        .expect("approve v2");
    let current = store
        .load_registered("daily-report", None)
        .expect("load")
        .expect("registered");
    assert_eq!(current.definition.version.to_string(), "1.1.0");
    // Pinned old version still loadable for in-flight runs.
    let pinned = store
        .load_registered("daily-report", Some("1.0.0"))
        .expect("load")
        .expect("pinned");
    assert_eq!(pinned.definition.version.to_string(), "1.0.0");
}

#[tokio::test]
async fn llm_step_marked_non_deterministic_in_preview() {
    let mut registry = registry();
    registry
        .register(offer("llm.chat", SideEffect::External))
        .expect("register");
    let definition = json!({
        "id": "summarize", "version": "1.0.0", "title": "Summarize",
        "steps": [{"id": "sum", "kind": "capability", "capability_id": "llm.chat",
                   "major_version": 1, "input": {"prompt": "hi"}}]
    })
    .to_string();
    let store = Arc::new(MemoryStore::default());
    let chat = Arc::new(ScriptedChat::new(vec![definition]));
    let service = AuthoringService::new(Some(chat), store);
    let draft = service
        .create_draft(
            "d-llm".to_owned(),
            "summarize with a model",
            None,
            &registry.snapshot(),
            &PolicyEngine::new(),
            1,
        )
        .await
        .expect("draft");
    assert!(draft.preview.non_deterministic);
    assert!(draft.preview.steps[0].non_deterministic);
    assert!(draft.preview.text.contains("NON-DETERMINISTIC"));
}
