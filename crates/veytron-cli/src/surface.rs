//! CLI surface for audit, journal, events and grants (issue #74,
//! docs/07-product/ui-and-cli.md §2): `audit list|verify|checkpoint`,
//! `journal list`, `events list|subscribe|ack|offsets`, and
//! `grant list|revoke`. Read commands open the store directly (no
//! registry mutation); the one mutating family, grant revocation,
//! requires an interactive terminal, explicit confirmation, and OS
//! re-authentication, and is audited + checkpointed. Callers print
//! results through the shared terminal sanitizer; nothing here
//! formats untrusted text for display.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use thiserror::Error;
use veytron_core::{CapabilityId, PrincipalKind};
use veytron_runtime::{Decision, PolicyRule, Reauthenticator};

use crate::audit_checkpoint::{AuditCheckpoint, AuditVerification, CheckpointError};
use crate::events::{EventOffset, EventRecord};
use crate::store::{JournalRow, Store, StoreError};

/// Surface failures.
#[derive(Debug, Error)]
pub enum SurfaceError {
    /// Store failure.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Checkpoint/verification failure (fail-closed).
    #[error(transparent)]
    Checkpoint(#[from] CheckpointError),
    /// Invalid user input at the CLI boundary.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// Re-authentication refused or unavailable.
    #[error("re-authentication refused: {0}")]
    Reauth(String),
}

fn open(db_path: &Path) -> Result<Store, SurfaceError> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| SurfaceError::InvalidInput(format!("data dir: {e}")))?;
    }
    Ok(Store::open(db_path)?)
}

fn data_dir(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// One audit entry as listed by `veytron audit list`. `detail` is the
/// parsed detail payload (audit details never carry secrets; the
/// executor redacts before recording).
#[derive(Debug, Clone, Serialize)]
pub struct AuditListEntry {
    /// Sequence number.
    pub seq: u64,
    /// Entry time, unix milliseconds.
    pub at_unix_ms: i64,
    /// Event kind.
    pub kind: String,
    /// Correlation id.
    pub correlation_id: String,
    /// Parsed detail payload.
    pub detail: serde_json::Value,
    /// Entry hash (chain link).
    pub hash: String,
}

/// Filters for [`audit_list`].
#[derive(Debug, Clone, Default)]
pub struct AuditListFilter {
    /// Only entries at or after this unix-ms instant.
    pub since_unix_ms: Option<i64>,
    /// Only entries whose detail names this capability.
    pub capability_id: Option<String>,
    /// Only entries of this kind.
    pub kind: Option<String>,
    /// Maximum entries returned (most recent matching, ascending).
    pub limit: usize,
}

/// Lists audit entries matching `filter`, ascending by sequence.
/// Read-only: listing never checkpoints or otherwise blesses the
/// chain (that is `audit verify` / `audit checkpoint`).
///
/// # Errors
/// [`SurfaceError`] when the store cannot be opened or read.
pub fn audit_list(
    db_path: &Path,
    filter: &AuditListFilter,
) -> Result<Vec<AuditListEntry>, SurfaceError> {
    let store = open(db_path)?;
    let mut entries: Vec<AuditListEntry> = store
        .audit_entries()?
        .into_iter()
        .filter(|entry| {
            filter
                .since_unix_ms
                .is_none_or(|since| entry.at_unix_ms >= since)
                && filter.kind.as_deref().is_none_or(|kind| entry.kind == kind)
        })
        .filter_map(|entry| {
            let detail: serde_json::Value =
                serde_json::from_str(&entry.detail_json).unwrap_or(serde_json::Value::Null);
            if let Some(capability) = &filter.capability_id
                && detail.get("capability_id").and_then(|v| v.as_str()) != Some(capability.as_str())
            {
                return None;
            }
            Some(AuditListEntry {
                seq: entry.seq,
                at_unix_ms: entry.at_unix_ms,
                kind: entry.kind,
                correlation_id: entry.correlation_id,
                detail,
                hash: entry.hash,
            })
        })
        .collect();
    let limit = if filter.limit == 0 { 100 } else { filter.limit };
    if entries.len() > limit {
        entries.drain(..entries.len() - limit);
    }
    Ok(entries)
}

/// Verifies the audit chain and its signed checkpoint anchor,
/// fail-closed (see [`crate::audit_checkpoint`]).
///
/// # Errors
/// [`SurfaceError::Checkpoint`] on any tamper/truncation signal.
pub fn audit_verify(db_path: &Path) -> Result<AuditVerification, SurfaceError> {
    let store = open(db_path)?;
    Ok(crate::audit_checkpoint::verify_audit(
        &store,
        &data_dir(db_path),
    )?)
}

/// Manually anchors the current head. This blesses whatever chain
/// exists, so it is interactive-only, needs explicit confirmation,
/// and requires OS re-authentication; the act itself is audited
/// (which re-anchors over the audit entry, so the returned
/// checkpoint covers it).
///
/// # Errors
/// [`SurfaceError`] when non-interactive, unconfirmed,
/// re-authentication is refused, or anchoring fails.
pub fn audit_checkpoint(
    db_path: &Path,
    confirmed: bool,
    interactive: bool,
    reauth: &Arc<dyn Reauthenticator>,
) -> Result<AuditCheckpoint, SurfaceError> {
    if !interactive {
        return Err(SurfaceError::InvalidInput(
            "audit checkpoint requires an interactive terminal".into(),
        ));
    }
    if !confirmed {
        return Err(SurfaceError::InvalidInput(
            "audit checkpoint not confirmed: it anchors the current head as-is; \
             verify first and investigate any mismatch"
                .into(),
        ));
    }
    let mut store = open(db_path)?;
    let shared = Arc::new(std::sync::Mutex::new(open(db_path)?));
    let audited =
        crate::reauth::AuditedReauthenticator::new(Arc::clone(reauth), shared, "audit-checkpoint");
    let proof = audited
        .reauthenticate("anchor the current audit chain head")
        .map_err(|e| SurfaceError::Reauth(e.to_string()))?;
    store.append_audit(
        "audit.checkpoint_manual",
        "cli",
        &serde_json::json!({
            "channel": "interactive_cli",
            "auth_method": proof.method,
        })
        .to_string(),
    )?;
    // append_audit already anchored the new head; return that anchor
    // by checkpointing once more (idempotent, same head).
    Ok(crate::audit_checkpoint::checkpoint_now(
        &store,
        &data_dir(db_path),
    )?)
}

/// Lists execution-journal rows, newest first.
///
/// # Errors
/// [`SurfaceError`] when the store cannot be opened or read, or the
/// state filter is unknown.
pub fn journal_list(
    db_path: &Path,
    limit: usize,
    capability_id: Option<&str>,
    state: Option<&str>,
    since_unix_ms: Option<i64>,
) -> Result<Vec<JournalRow>, SurfaceError> {
    if let Some(state) = state
        && !matches!(
            state,
            "intent" | "running" | "succeeded" | "failed" | "unknown" | "cancelled"
        )
    {
        return Err(SurfaceError::InvalidInput(format!(
            "unknown journal state: {state}"
        )));
    }
    let store = open(db_path)?;
    let limit = if limit == 0 { 100 } else { limit };
    Ok(store.list_journal(limit, capability_id, state, since_unix_ms)?)
}

fn validate_subscriber(subscriber: &str, publisher_id: &str) -> Result<(), SurfaceError> {
    for (name, value) in [("subscriber", subscriber), ("publisher", publisher_id)] {
        if value.is_empty() || value.len() > 128 {
            return Err(SurfaceError::InvalidInput(format!(
                "{name} must be 1..=128 bytes"
            )));
        }
    }
    Ok(())
}

/// One events poll result: delivered events plus the offset they were
/// delivered after (delivery never advances it; only ack does).
#[derive(Debug, Clone, Serialize)]
pub struct EventsPoll {
    /// Subscriber id.
    pub subscriber: String,
    /// Topic.
    pub topic: String,
    /// Publisher id.
    pub publisher_id: String,
    /// Stored offset the poll started after.
    pub offset_seq: i64,
    /// Events after the offset, in publisher sequence order.
    pub events: Vec<EventRecord>,
    /// Sequence acked by this call (`events subscribe --ack`), when
    /// the caller asked to ack what was delivered.
    pub acked_seq: Option<i64>,
}

/// Polls durable events after the subscriber's stored offset
/// (at-least-once: unacked events are redelivered on the next poll).
/// With `ack`, the offset advances to the last delivered sequence —
/// the CLI subscription act; without it nothing is consumed.
///
/// # Errors
/// [`SurfaceError`] on invalid topic/subscriber, an expired offset
/// (retention purged past it — explicit, never a silent gap), or
/// store failure.
pub fn events_poll(
    db_path: &Path,
    subscriber: &str,
    topic: &str,
    publisher_id: &str,
    limit: usize,
    ack: bool,
) -> Result<EventsPoll, SurfaceError> {
    validate_subscriber(subscriber, publisher_id)?;
    crate::events::validate_topic(topic).map_err(SurfaceError::InvalidInput)?;
    let store = open(db_path)?;
    let offset_seq = store.event_offset(subscriber, topic, publisher_id)?;
    let limit = if limit == 0 { 100 } else { limit };
    let events = store.poll_events(subscriber, topic, publisher_id, limit)?;
    let acked_seq = if ack {
        match events.last() {
            Some(last) => {
                store.ack_event(subscriber, topic, publisher_id, last.publisher_seq)?;
                Some(last.publisher_seq)
            }
            None => None,
        }
    } else {
        None
    };
    Ok(EventsPoll {
        subscriber: subscriber.to_owned(),
        topic: topic.to_owned(),
        publisher_id: publisher_id.to_owned(),
        offset_seq,
        events,
        acked_seq,
    })
}

/// Acknowledges processing up to `seq` for one
/// (subscriber, topic, publisher): the offset only moves forward.
/// Returns the stored offset after the ack.
///
/// # Errors
/// [`SurfaceError`] on invalid input or store failure.
pub fn events_ack(
    db_path: &Path,
    subscriber: &str,
    topic: &str,
    publisher_id: &str,
    seq: i64,
) -> Result<i64, SurfaceError> {
    validate_subscriber(subscriber, publisher_id)?;
    crate::events::validate_topic(topic).map_err(SurfaceError::InvalidInput)?;
    if seq < 0 {
        return Err(SurfaceError::InvalidInput("seq must be >= 0".into()));
    }
    let store = open(db_path)?;
    store.ack_event(subscriber, topic, publisher_id, seq)?;
    Ok(store.event_offset(subscriber, topic, publisher_id)?)
}

/// Lists durable subscriber offsets (all, or one subscriber's).
///
/// # Errors
/// [`SurfaceError`] when the store cannot be opened or read.
pub fn events_offsets(
    db_path: &Path,
    subscriber: Option<&str>,
) -> Result<Vec<EventOffset>, SurfaceError> {
    let store = open(db_path)?;
    Ok(store.list_event_offsets(subscriber)?)
}

/// All standing grants: policy rules (with their decision; only
/// `allow` is a grant) and local path grants.
#[derive(Debug, Clone, Serialize)]
pub struct GrantList {
    /// Policy version the rules were read at.
    pub policy_version: u64,
    /// Grant version the path grants were read at.
    pub grant_version: u64,
    /// Persisted policy rules.
    pub policy_rules: Vec<PolicyGrant>,
    /// Persisted local path grants.
    pub path_grants: Vec<PathGrantView>,
}

/// One persisted policy rule as a grant view.
#[derive(Debug, Clone, Serialize)]
pub struct PolicyGrant {
    /// Capability id.
    pub capability_id: String,
    /// Principal class wire name.
    pub principal: String,
    /// Decision wire name (`allow` is the grant; `ask`/`deny` are
    /// listed for completeness and are not revocable as grants).
    pub decision: String,
    /// Registration time, when known.
    pub created_at_unix_ms: Option<i64>,
    /// Expiry time, when bounded.
    pub expires_at_unix_ms: Option<i64>,
    /// Trigger scope wire names; `None` covers every trigger.
    pub triggers: Option<Vec<String>>,
}

/// One persisted path grant as a view.
#[derive(Debug, Clone, Serialize)]
pub struct PathGrantView {
    /// Granted path (untrusted text; sanitize before display).
    pub path: String,
    /// Whether writes/deletes are allowed under the path.
    pub write: bool,
}

fn principal_name(principal: PrincipalKind) -> &'static str {
    match principal {
        PrincipalKind::User => "user",
        PrincipalKind::Agent => "agent",
        PrincipalKind::WorkflowRun => "workflow-run",
        PrincipalKind::Tool => "tool",
    }
}

fn rule_view(rule: &PolicyRule) -> PolicyGrant {
    PolicyGrant {
        capability_id: rule.capability_id.as_str().to_owned(),
        principal: principal_name(rule.principal).to_owned(),
        decision: rule.decision.as_str().to_owned(),
        created_at_unix_ms: rule.created_at_unix_ms,
        expires_at_unix_ms: rule.expires_at_unix_ms,
        triggers: rule.triggers.as_ref().map(|triggers| {
            triggers
                .iter()
                .map(|trigger| match trigger {
                    veytron_core::TriggerSource::Manual => "manual".to_owned(),
                    veytron_core::TriggerSource::Schedule => "schedule".to_owned(),
                    veytron_core::TriggerSource::Event => "event".to_owned(),
                })
                .collect()
        }),
    }
}

/// Lists every standing grant (policy rules + path grants).
///
/// # Errors
/// [`SurfaceError`] when the store cannot be opened or read.
pub fn grant_list(db_path: &Path) -> Result<GrantList, SurfaceError> {
    let store = open(db_path)?;
    let policy = store.load_policy()?;
    let mut rules: Vec<PolicyGrant> = policy.rules().iter().map(rule_view).collect();
    rules.sort_by(|a, b| {
        (a.capability_id.as_str(), a.principal.as_str())
            .cmp(&(b.capability_id.as_str(), b.principal.as_str()))
    });
    Ok(GrantList {
        policy_version: policy.version(),
        grant_version: policy.grant_version(),
        policy_rules: rules,
        path_grants: store
            .list_local_path_grants()?
            .iter()
            .map(|grant| PathGrantView {
                path: grant.path.to_string_lossy().into_owned(),
                write: grant.write,
            })
            .collect(),
    })
}

fn require_revoke_gate(confirmed: bool, interactive: bool, what: &str) -> Result<(), SurfaceError> {
    if !interactive {
        return Err(SurfaceError::InvalidInput(format!(
            "{what} revocation requires an interactive terminal"
        )));
    }
    if !confirmed {
        return Err(SurfaceError::InvalidInput(format!(
            "{what} revocation not confirmed"
        )));
    }
    Ok(())
}

/// Revokes one standing policy grant (`allow` rule). Interactive +
/// confirm + OS re-authentication, audited in the same transaction
/// as the deletion, then checkpointed. `ask`/`deny` rules are not
/// grants and are refused (deleting one would widen authority).
/// Returns the new policy version.
///
/// # Errors
/// [`SurfaceError`] when the gate fails, re-authentication is
/// refused, no such grant exists, or the store fails; refusal
/// persists no revocation (the re-auth attempt itself is audited).
#[allow(clippy::too_many_arguments)]
pub fn grant_revoke_policy(
    db_path: &Path,
    capability_id: &str,
    principal: PrincipalKind,
    confirmed: bool,
    interactive: bool,
    reauth: &Arc<dyn Reauthenticator>,
) -> Result<u64, SurfaceError> {
    require_revoke_gate(confirmed, interactive, "policy grant")?;
    let capability_id = CapabilityId::parse(capability_id)
        .map_err(|e| SurfaceError::InvalidInput(e.to_string()))?;
    let mut store = open(db_path)?;
    // Refuse before prompting when there is nothing revocable.
    match store.policy_rule(&capability_id, principal)? {
        None => {
            return Err(SurfaceError::InvalidInput(format!(
                "no policy grant recorded for {} ({}); nothing revoked \
                 (list grants with `veytron grant list`)",
                capability_id.as_str(),
                principal_name(principal)
            )));
        }
        Some(rule) if rule.decision != Decision::Allow => {
            return Err(SurfaceError::InvalidInput(format!(
                "rule for {} ({}) is {}, not a grant; change it with policy set",
                capability_id.as_str(),
                principal_name(principal),
                rule.decision.as_str()
            )));
        }
        Some(_) => {}
    }
    let shared = Arc::new(std::sync::Mutex::new(open(db_path)?));
    let audited = crate::reauth::AuditedReauthenticator::new(
        Arc::clone(reauth),
        shared,
        capability_id.as_str(),
    );
    let proof = audited
        .reauthenticate(&format!(
            "revoke standing grant {} ({})",
            capability_id.as_str(),
            principal_name(principal)
        ))
        .map_err(|e| SurfaceError::Reauth(e.to_string()))?;
    let version = store
        .delete_policy_grant_with_audit(
            &capability_id,
            principal,
            "policy_grant_revoked",
            "cli",
            |version| {
                serde_json::json!({
                    "capability_id": capability_id.as_str(),
                    "principal": principal_name(principal),
                    "policy_version": version,
                    "channel": "interactive_cli",
                    "auth_method": proof.method,
                })
                .to_string()
            },
        )?
        .ok_or_else(|| SurfaceError::InvalidInput("grant disappeared before revocation".into()))?;
    store.checkpoint_audit()?;
    Ok(version)
}

/// Revokes one standing path grant. Interactive + confirm + OS
/// re-authentication, audited atomically with the removal, then
/// checkpointed. (The older `policy path-grant-remove` tightening
/// path remains re-auth-free by design so a path can always be
/// locked down; this grant surface follows the stricter gate.)
///
/// # Errors
/// [`SurfaceError`] when the gate fails, re-authentication is
/// refused, no such grant exists, or the store fails.
pub fn grant_revoke_path(
    db_path: &Path,
    path: &Path,
    confirmed: bool,
    interactive: bool,
    reauth: &Arc<dyn Reauthenticator>,
) -> Result<(), SurfaceError> {
    require_revoke_gate(confirmed, interactive, "path grant")?;
    let path = crate::store::normalize_grant_path(path);
    let mut store = open(db_path)?;
    if !store
        .list_local_path_grants()?
        .iter()
        .any(|grant| crate::store::normalize_grant_path(&grant.path) == path)
    {
        return Err(SurfaceError::InvalidInput(format!(
            "no path grant recorded for {}; nothing revoked \
             (list grants with `veytron grant list`)",
            path.display()
        )));
    }
    let shared = Arc::new(std::sync::Mutex::new(open(db_path)?));
    let audited =
        crate::reauth::AuditedReauthenticator::new(Arc::clone(reauth), shared, "local-path-grant");
    let proof = audited
        .reauthenticate(&format!("revoke standing path grant {}", path.display()))
        .map_err(|e| SurfaceError::Reauth(e.to_string()))?;
    let removed = store.remove_local_path_grant_with_audit(
        &path,
        "local_path_grant_revoked",
        "cli",
        &serde_json::json!({
            "path": path.to_string_lossy(),
            "channel": "interactive_cli",
            "auth_method": proof.method,
        })
        .to_string(),
    )?;
    if !removed {
        return Err(SurfaceError::InvalidInput(
            "path grant disappeared before revocation".into(),
        ));
    }
    store.checkpoint_audit()?;
    Ok(())
}
