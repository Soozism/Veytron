//! First-party local providers for the daily-report vertical slice:
//! activity session read, daily report generation, scoped file
//! write/delete. They execute through the same executor, policy,
//! journal and audit as every other capability; the file provider
//! additionally refuses symlinks, `..` components and hash-mismatched
//! deletes so compensation can never remove a user's pre-existing file.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use semver::Version;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use veytron_core::{
    CapabilityDescriptor, CapabilityId, DataClassification, ErrorKind, Health, Idempotency,
    Lifecycle, ProviderId, SideEffect, Streaming, TrustTier,
};
use veytron_runtime::{ProviderOffer, local_date_range_ms};

use crate::store::Store;

/// Provider id of the first-party local provider.
pub const LOCAL_PROVIDER_ID: &str = "veytron-local";

fn descriptor(
    id: &str,
    title: &str,
    description: &str,
    input_schema: Value,
    output_schema: Value,
    side_effect: SideEffect,
    idempotency: Idempotency,
) -> CapabilityDescriptor {
    CapabilityDescriptor {
        // Allowlist ids are compile-time constants validated by tests.
        #[allow(clippy::expect_used)]
        id: CapabilityId::parse(id).expect("constant capability id"),
        version: Version::new(1, 0, 0),
        title: title.to_owned(),
        description: description.to_owned(),
        input_schema,
        output_schema,
        side_effect,
        idempotency,
        streaming: Streaming::None,
        errors: vec![
            ErrorKind::InvalidInput,
            ErrorKind::NotFound,
            ErrorKind::Conflict,
            ErrorKind::PermissionDenied,
        ],
        timeout_ms: 30_000,
        data_classification: DataClassification::Personal,
        deprecated: false,
        replaced_by: None,
    }
}

/// The local provider allowlist as registry offers (trust T1).
///
/// # Panics
/// Never in practice: capability/provider ids are compile-time constants.
#[must_use]
pub fn local_offers() -> Vec<ProviderOffer> {
    let descriptors = vec![
        descriptor(
            "activity.session.read",
            "Read activity sessions",
            "Reads stored foreground-activity sessions for one local date.",
            json!({
                "type": "object",
                "properties": {
                    "date": {"type": "string"},
                    "timezone": {"type": "string"}
                },
                "required": ["date"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "date": {"type": "string"},
                    "sessions": {"type": "array"},
                    "session_count": {"type": "integer"},
                    "total_duration_ms": {"type": "integer"}
                },
                "required": ["date", "sessions", "session_count", "total_duration_ms"],
                "additionalProperties": false
            }),
            SideEffect::Read,
            Idempotency::Idempotent,
        ),
        descriptor(
            "report.daily.generate",
            "Generate daily report",
            "Renders a deterministic Markdown daily report from activity sessions.",
            json!({
                "type": "object",
                "properties": {
                    "date": {"type": "string"},
                    "sessions": {"type": "array"},
                    "note": {}
                },
                "required": ["date", "sessions"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {"markdown": {"type": "string"}},
                "required": ["markdown"],
                "additionalProperties": false
            }),
            SideEffect::None,
            Idempotency::Idempotent,
        ),
        descriptor(
            "file.text.write",
            "Write text file",
            "Atomically writes a text file at an absolute path; reports whether it created the file and its SHA-256.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string", "maxLength": 1_048_576}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "sha256": {"type": "string"},
                    "created": {"type": "boolean"},
                    "bytes": {"type": "integer"}
                },
                "required": ["path", "sha256", "created", "bytes"],
                "additionalProperties": false
            }),
            SideEffect::Write,
            Idempotency::Keyed,
        ),
        descriptor(
            "file.text.delete",
            "Delete text file",
            "Deletes a file only when its SHA-256 matches expected_sha256; used by workflow compensation.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "expected_sha256": {"type": "string"}
                },
                "required": ["path", "expected_sha256"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {"deleted": {"type": "boolean"}, "path": {"type": "string"}},
                "required": ["deleted", "path"],
                "additionalProperties": false
            }),
            SideEffect::Destructive,
            Idempotency::Keyed,
        ),
    ];
    descriptors
        .into_iter()
        .map(|descriptor| ProviderOffer {
            #[allow(clippy::expect_used)]
            provider_id: ProviderId::new(LOCAL_PROVIDER_ID).expect("constant provider id"),
            descriptor,
            trust_tier: TrustTier::T1,
            lifecycle: Lifecycle::Ready,
            health: Health::Healthy,
        })
        .collect()
}

/// True when the capability belongs to the local provider.
#[must_use]
pub fn is_local(capability_id: &CapabilityId) -> bool {
    matches!(
        capability_id.as_str(),
        "activity.session.read" | "report.daily.generate" | "file.text.write" | "file.text.delete"
    )
}

/// Executes one local capability. `store` is required only for
/// `activity.session.read`.
///
/// # Errors
/// Normalized [`ErrorKind`] for invalid input, missing/conflicting
/// files and permission refusals.
pub fn invoke_local(
    store: Option<&Store>,
    capability_id: &CapabilityId,
    input: &Value,
) -> Result<Value, ErrorKind> {
    match capability_id.as_str() {
        "activity.session.read" => read_sessions(store, input),
        "report.daily.generate" => Ok(json!({"markdown": render_report(input)?})),
        "file.text.write" => write_file(input),
        "file.text.delete" => delete_file(input),
        _ => Err(ErrorKind::Unavailable),
    }
}

fn read_sessions(store: Option<&Store>, input: &Value) -> Result<Value, ErrorKind> {
    let store = store.ok_or(ErrorKind::Unavailable)?;
    let date = input
        .get("date")
        .and_then(Value::as_str)
        .ok_or(ErrorKind::InvalidInput)?;
    let timezone = input
        .get("timezone")
        .and_then(Value::as_str)
        .unwrap_or("Asia/Tehran");
    let (start_ms, end_ms) =
        local_date_range_ms(timezone, date).map_err(|_| ErrorKind::InvalidInput)?;
    let sessions = store.activity_sessions().map_err(|_| ErrorKind::Internal)?;
    let mut selected: Vec<Value> = sessions
        .iter()
        .filter(|session| session.ended_at_ms > start_ms && session.started_at_ms < end_ms)
        .map(|session| {
            let mut value = json!({
                "app": session.app,
                "started_at_ms": session.started_at_ms,
                "ended_at_ms": session.ended_at_ms,
                "duration_ms": session.duration_ms,
            });
            if let Some(title) = &session.title
                && let Some(object) = value.as_object_mut()
            {
                object.insert("title".to_owned(), Value::String(title.clone()));
            }
            value
        })
        .collect();
    selected.sort_by_key(|session| {
        session
            .get("started_at_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0)
    });
    let total: i64 = selected
        .iter()
        .filter_map(|session| session.get("duration_ms").and_then(Value::as_i64))
        .sum();
    Ok(json!({
        "date": date,
        "sessions": selected,
        "session_count": selected.len(),
        "total_duration_ms": total,
    }))
}

fn format_duration(duration_ms: i64) -> String {
    let total_seconds = duration_ms.max(0) / 1000;
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

fn render_report(input: &Value) -> Result<String, ErrorKind> {
    let date = input
        .get("date")
        .and_then(Value::as_str)
        .ok_or(ErrorKind::InvalidInput)?;
    let sessions = input
        .get("sessions")
        .and_then(Value::as_array)
        .ok_or(ErrorKind::InvalidInput)?;
    let mut per_app: BTreeMap<String, i64> = BTreeMap::new();
    let mut total_ms: i64 = 0;
    for session in sessions {
        let app = session
            .get("app")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let duration = session
            .get("duration_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        *per_app.entry(app).or_default() += duration;
        total_ms += duration;
    }
    let mut apps: Vec<(String, i64)> = per_app.into_iter().collect();
    apps.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut markdown = format!("# Daily report — {date}\n\n");
    let _ = writeln!(
        markdown,
        "Sessions: {} · Total focus: {}\n",
        sessions.len(),
        format_duration(total_ms)
    );
    if apps.is_empty() {
        markdown.push_str("No activity sessions recorded.\n");
    } else {
        markdown.push_str("## By application\n\n");
        for (app, duration) in &apps {
            let _ = writeln!(markdown, "- {app}: {}", format_duration(*duration));
        }
        markdown.push_str("\n## Sessions\n\n");
        for session in sessions {
            let app = session
                .get("app")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let duration = session
                .get("duration_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let _ = writeln!(markdown, "- {app} ({})", format_duration(duration));
        }
    }
    if let Some(note) = input.get("note") {
        let text = extract_note_text(note);
        if !text.is_empty() {
            let _ = writeln!(markdown, "\n## Note\n\n{text}");
        }
    }
    Ok(markdown)
}

/// Extracts display text from a note value; MCP tool output arrives as
/// `{content: [{type: "text", text}], untrusted: true, ...}` and is
/// quoted as data, never interpreted.
fn extract_note_text(note: &Value) -> String {
    if let Some(text) = note.as_str() {
        return text.to_owned();
    }
    if let Some(content) = note.get("content").and_then(Value::as_array) {
        let parts: Vec<&str> = content
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        return parts.join("\n");
    }
    String::new()
}

/// Validates a provider file path: absolute, no `..`, no symlink target.
fn checked_path(raw: &str) -> Result<PathBuf, ErrorKind> {
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(ErrorKind::InvalidInput);
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ErrorKind::PermissionDenied);
    }
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(ErrorKind::PermissionDenied);
    }
    // No symlink hop in any existing parent component either: the
    // approved directory cannot be swapped for a link elsewhere.
    let mut ancestor = path.parent();
    while let Some(dir) = ancestor {
        if let Ok(metadata) = std::fs::symlink_metadata(dir)
            && metadata.file_type().is_symlink()
        {
            return Err(ErrorKind::PermissionDenied);
        }
        ancestor = dir.parent();
    }
    Ok(path.to_path_buf())
}

fn write_file(input: &Value) -> Result<Value, ErrorKind> {
    let raw_path = input
        .get("path")
        .and_then(Value::as_str)
        .ok_or(ErrorKind::InvalidInput)?;
    let content = input
        .get("content")
        .and_then(Value::as_str)
        .ok_or(ErrorKind::InvalidInput)?;
    let path = checked_path(raw_path)?;
    let existed = path.exists();
    let hash = hex::encode(Sha256::digest(content.as_bytes()));
    if existed {
        let current = std::fs::read(&path).map_err(|_| ErrorKind::Internal)?;
        if current == content.as_bytes() {
            // Keyed retry of the same write: no rewrite, not created by
            // this invocation.
            return Ok(json!({
                "path": raw_path,
                "sha256": hash,
                "created": false,
                "bytes": content.len(),
            }));
        }
    }
    let parent = path.parent().ok_or(ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(parent).map_err(|_| ErrorKind::Internal)?;
    // Re-check after creating parents: the target must not have become
    // a symlink, and its parent must resolve to itself (no symlink hop
    // out of the approved directory).
    let _ = checked_path(raw_path)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(ErrorKind::InvalidInput)?;
    let temp = parent.join(format!(".{file_name}.veytron-tmp-{}", std::process::id()));
    std::fs::write(&temp, content).map_err(|_| ErrorKind::Internal)?;
    std::fs::rename(&temp, &path).map_err(|_| {
        let _ = std::fs::remove_file(&temp);
        ErrorKind::Internal
    })?;
    Ok(json!({
        "path": raw_path,
        "sha256": hash,
        "created": !existed,
        "bytes": content.len(),
    }))
}

fn delete_file(input: &Value) -> Result<Value, ErrorKind> {
    let raw_path = input
        .get("path")
        .and_then(Value::as_str)
        .ok_or(ErrorKind::InvalidInput)?;
    let expected = input
        .get("expected_sha256")
        .and_then(Value::as_str)
        .ok_or(ErrorKind::InvalidInput)?;
    let path = checked_path(raw_path)?;
    let current = std::fs::read(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ErrorKind::NotFound
        } else {
            ErrorKind::Internal
        }
    })?;
    let hash = hex::encode(Sha256::digest(&current));
    if hash != expected {
        // The file changed since the step created it (or was never
        // ours): compensation must not remove user data.
        return Err(ErrorKind::Conflict);
    }
    std::fs::remove_file(&path).map_err(|_| ErrorKind::Internal)?;
    Ok(json!({"deleted": true, "path": raw_path}))
}
