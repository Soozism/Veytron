//! First-party local providers for the daily-report vertical slice:
//! activity session read, daily report generation, scoped file
//! write/delete. They execute through the same executor, policy,
//! journal and audit as every other capability.
//!
//! The file provider is IO inside the host process, so it is not a
//! pure built-in transform (ADR 0007): every `file.*` path must fall
//! under an explicit [`PathGrant`] the user approved (policy doc §4:
//! only `{data}`/`{config}`/`{cache}` placeholders or paths the user
//! explicitly gave; no implicit grant is minted here, in particular
//! not over Veytron's own data dir, which holds the store and audit
//! chain). With no matching grant the call fails closed with
//! [`ErrorKind::PermissionDenied`]. Symlinks, `..` components and
//! hash-mismatched deletes are refused as before, so compensation can
//! never remove a user's pre-existing file. A panic in any local
//! provider is contained with `catch_unwind` (ADR 0007) and surfaced
//! as [`ErrorKind::Internal`]; it never takes the host down.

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
use veytron_runtime::{ProviderOffer, StepBody, WorkflowDefinition, local_date_range_ms};

use crate::host::PathGrant;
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

/// Runs `operation` under `catch_unwind`: a panic becomes
/// [`ErrorKind::Internal`] instead of unwinding into the host
/// (ADR 0007; the workspace profile locks `panic = "unwind"`).
/// The panic payload is dropped, never logged: it may carry input
/// data. Callers must not hold state whose invariants a panic could
/// have broken; local providers keep none between calls.
pub(crate) fn catch_panic<T>(
    operation: impl FnOnce() -> Result<T, ErrorKind>,
) -> Result<T, ErrorKind> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation))
        .unwrap_or(Err(ErrorKind::Internal))
}

/// Executes one local capability. `store` is required only for
/// `activity.session.read`; `grants` bounds every `file.*` path and
/// an empty slice denies all file access (fail-closed).
///
/// # Errors
/// Normalized [`ErrorKind`] for invalid input, missing/conflicting
/// files and permission refusals. A provider panic is contained and
/// returned as [`ErrorKind::Internal`].
pub fn invoke_local(
    store: Option<&Store>,
    grants: &[PathGrant],
    capability_id: &CapabilityId,
    input: &Value,
) -> Result<Value, ErrorKind> {
    catch_panic(|| match capability_id.as_str() {
        "activity.session.read" => read_sessions(store, input),
        "report.daily.generate" => Ok(json!({"markdown": render_report(input)?})),
        "file.text.write" => write_file(grants, input),
        "file.text.delete" => delete_file(grants, input),
        _ => Err(ErrorKind::Unavailable),
    })
}

/// Path grants a workflow definition needs for its `file.*` steps
/// (including compensation), derived from the input scope the user
/// previews and approves at registration (policy doc §10):
///
/// - an exact `path` string grants that file itself;
/// - a `path` template grants the fixed directory prefix before the
///   first variable (the approved-scope template constraint still
///   bounds the variable part at run time);
/// - a `path` fed by reference grants nothing: its value is data, so
///   the user must add an explicit grant or the step fails closed.
///
/// Only absolute, `..`-free roots are derived; anything else yields
/// no grant. Registration persists these after OS re-authentication;
/// derivation alone grants nothing.
#[must_use]
pub fn derive_path_grants(definition: &WorkflowDefinition) -> Vec<PathGrant> {
    let mut grants: Vec<PathGrant> = Vec::new();
    let mut consider = |capability_id: &str, input: &Value| {
        if !matches!(capability_id, "file.text.write" | "file.text.delete") {
            return;
        }
        let Some(path) = input.get("path") else {
            return;
        };
        let root = if let Some(exact) = path.as_str() {
            Some(PathBuf::from(exact))
        } else if let Some(template) = path.get("template").and_then(Value::as_str) {
            template_grant_root(template)
        } else {
            None
        };
        if let Some(root) = root
            && root.is_absolute()
            && !root
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            && !grants.iter().any(|grant| grant.path == root)
        {
            grants.push(PathGrant {
                path: root,
                write: true,
            });
        }
    };
    for step in &definition.steps {
        if let StepBody::Capability {
            capability_id,
            input,
            ..
        } = &step.body
        {
            consider(capability_id.as_str(), input);
        }
        if let Some(compensate) = &step.compensate {
            consider(compensate.capability_id.as_str(), &compensate.input);
        }
    }
    grants
}

/// Directory root fixed by a path template: everything up to the
/// last separator before the first `{variable}`. A template whose
/// fixed part names a partial file component (e.g.
/// `/data/report-{date}.md`) grants its parent directory; the
/// template scope constraint still pins the file-name shape.
fn template_grant_root(template: &str) -> Option<PathBuf> {
    let fixed = &template[..template.find('{').unwrap_or(template.len())];
    if fixed.is_empty() {
        return None;
    }
    if fixed.ends_with('/') || fixed.ends_with('\\') {
        return Some(PathBuf::from(fixed.trim_end_matches(['/', '\\'])));
    }
    Path::new(fixed).parent().map(Path::to_path_buf)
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

/// Resolves `path` for containment checks: the deepest existing
/// ancestor is canonicalized (resolving any symlink in it) and the
/// not-yet-existing remainder appended lexically. Callers reject
/// `..` first, so the remainder cannot climb out.
fn resolved_for_containment(path: &Path) -> PathBuf {
    let mut ancestor = path;
    let mut remainder: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(ancestor) {
            let mut resolved = canonical;
            for component in remainder.iter().rev() {
                resolved.push(component);
            }
            return resolved;
        }
        match (ancestor.parent(), ancestor.file_name()) {
            (Some(parent), Some(name)) => {
                remainder.push(name.to_os_string());
                ancestor = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Validates a provider file path: absolute, no `..`, no symlink
/// target or parent hop, and inside a write [`PathGrant`]. Both
/// `file.*` operations mutate, so a read-only grant never suffices.
/// Containment compares canonicalized forms, so a grant root or
/// target reached through a symlink cannot smuggle the path outside
/// the approved tree. No grant, no access (fail-closed).
fn checked_path(raw: &str, grants: &[PathGrant]) -> Result<PathBuf, ErrorKind> {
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
    let resolved = resolved_for_containment(path);
    let granted = grants.iter().any(|grant| {
        grant.write
            && grant.path.is_absolute()
            && !grant
                .path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            && resolved.starts_with(resolved_for_containment(&grant.path))
    });
    if !granted {
        return Err(ErrorKind::PermissionDenied);
    }
    Ok(path.to_path_buf())
}

fn write_file(grants: &[PathGrant], input: &Value) -> Result<Value, ErrorKind> {
    let raw_path = input
        .get("path")
        .and_then(Value::as_str)
        .ok_or(ErrorKind::InvalidInput)?;
    let content = input
        .get("content")
        .and_then(Value::as_str)
        .ok_or(ErrorKind::InvalidInput)?;
    let path = checked_path(raw_path, grants)?;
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
    let _ = checked_path(raw_path, grants)?;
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

fn delete_file(grants: &[PathGrant], input: &Value) -> Result<Value, ErrorKind> {
    let raw_path = input
        .get("path")
        .and_then(Value::as_str)
        .ok_or(ErrorKind::InvalidInput)?;
    let expected = input
        .get("expected_sha256")
        .and_then(Value::as_str)
        .ok_or(ErrorKind::InvalidInput)?;
    let path = checked_path(raw_path, grants)?;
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("veytron-providers-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_grant(root: &Path) -> Vec<PathGrant> {
        vec![PathGrant {
            path: root.to_path_buf(),
            write: true,
        }]
    }

    fn capability(id: &str) -> CapabilityId {
        CapabilityId::parse(id).unwrap()
    }

    #[test]
    fn file_write_outside_path_grant_is_denied() {
        let root = temp_root("outside");
        let granted = root.join("granted");
        let outside = root.join("outside").join("report.md");
        std::fs::create_dir_all(&granted).unwrap();

        // No grant at all: fail-closed.
        let denied = invoke_local(
            None,
            &[],
            &capability("file.text.write"),
            &json!({"path": outside.to_string_lossy(), "content": "x"}),
        );
        assert_eq!(denied, Err(ErrorKind::PermissionDenied));

        // Grant over a sibling tree does not cover the target.
        let denied = invoke_local(
            None,
            &write_grant(&granted),
            &capability("file.text.write"),
            &json!({"path": outside.to_string_lossy(), "content": "x"}),
        );
        assert_eq!(denied, Err(ErrorKind::PermissionDenied));

        // A read-only grant never suffices for a mutating operation.
        let read_only = vec![PathGrant {
            path: root.clone(),
            write: false,
        }];
        let denied = invoke_local(
            None,
            &read_only,
            &capability("file.text.write"),
            &json!({"path": outside.to_string_lossy(), "content": "x"}),
        );
        assert_eq!(denied, Err(ErrorKind::PermissionDenied));
        assert!(!outside.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn file_write_parent_dir_escape_from_grant_is_denied() {
        let root = temp_root("dotdot");
        let granted = root.join("granted");
        std::fs::create_dir_all(&granted).unwrap();
        let escape = format!("{}/../escape.md", granted.to_string_lossy());
        let denied = invoke_local(
            None,
            &write_grant(&granted),
            &capability("file.text.write"),
            &json!({"path": escape, "content": "x"}),
        );
        assert_eq!(denied, Err(ErrorKind::PermissionDenied));
        assert!(!root.join("escape.md").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn file_write_symlink_escape_from_grant_is_denied() {
        let root = temp_root("symlink");
        let granted = root.join("granted");
        let outside = root.join("outside");
        std::fs::create_dir_all(&granted).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // A directory inside the grant that links out of it.
        std::os::unix::fs::symlink(&outside, granted.join("link")).unwrap();
        let target = granted.join("link").join("escape.md");
        let denied = invoke_local(
            None,
            &write_grant(&granted),
            &capability("file.text.write"),
            &json!({"path": target.to_string_lossy(), "content": "x"}),
        );
        assert_eq!(denied, Err(ErrorKind::PermissionDenied));
        assert!(!outside.join("escape.md").exists());

        // A symlinked file target inside the grant is refused too.
        let victim = outside.join("victim.md");
        std::fs::write(&victim, "original").unwrap();
        std::os::unix::fs::symlink(&victim, granted.join("file-link.md")).unwrap();
        let denied = invoke_local(
            None,
            &write_grant(&granted),
            &capability("file.text.write"),
            &json!({
                "path": granted.join("file-link.md").to_string_lossy(),
                "content": "overwritten"
            }),
        );
        assert_eq!(denied, Err(ErrorKind::PermissionDenied));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "original");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn file_write_and_delete_inside_path_grant_succeed() {
        let root = temp_root("inside");
        let target = root.join("nested").join("report.md");
        let grants = write_grant(&root);
        let written = invoke_local(
            None,
            &grants,
            &capability("file.text.write"),
            &json!({"path": target.to_string_lossy(), "content": "hello"}),
        )
        .unwrap();
        assert_eq!(written["created"], json!(true));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello");

        let deleted = invoke_local(
            None,
            &grants,
            &capability("file.text.delete"),
            &json!({
                "path": target.to_string_lossy(),
                "expected_sha256": written["sha256"],
            }),
        )
        .unwrap();
        assert_eq!(deleted["deleted"], json!(true));
        assert!(!target.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn panicking_provider_is_contained_and_host_survives() {
        // The containment primitive turns a panic into a structured
        // error instead of unwinding into the host.
        let contained: Result<Value, ErrorKind> =
            catch_panic(|| panic!("provider exploded with input data"));
        assert_eq!(contained, Err(ErrorKind::Internal));

        // And the provider surface keeps serving afterwards.
        let rendered = invoke_local(
            None,
            &[],
            &capability("report.daily.generate"),
            &json!({"date": "2026-12-26", "sessions": []}),
        )
        .unwrap();
        assert!(
            rendered["markdown"]
                .as_str()
                .unwrap()
                .contains("2026-12-26")
        );
    }

    #[test]
    fn derive_path_grants_from_approved_workflow_scope() {
        let definition: WorkflowDefinition = serde_json::from_value(json!({
            "id": "daily-report",
            "version": "1.0.0",
            "title": "Daily report",
            "steps": [
                {
                    "id": "write", "kind": "capability",
                    "capability_id": "file.text.write", "major_version": 1,
                    "input": {
                        "path": {"template": "/data/reports/{date}.md",
                                 "vars": {"date": {"ref": "run.date"}}},
                        "content": {"ref": "steps.generate.output.markdown"}
                    },
                    "compensate": {
                        "capability_id": "file.text.delete", "major_version": 1,
                        "input": {"path": {"ref": "steps.write.input.path"}},
                        "precondition": "created_by_this_step"
                    }
                },
                {
                    "id": "exact", "kind": "capability",
                    "capability_id": "file.text.write", "major_version": 1,
                    "input": {"path": "/data/notes/today.md", "content": "x"}
                },
                {
                    "id": "by-ref", "kind": "capability",
                    "capability_id": "file.text.delete", "major_version": 1,
                    "input": {
                        "path": {"ref": "run.path"},
                        "expected_sha256": "00"
                    }
                }
            ]
        }))
        .unwrap();
        let grants = derive_path_grants(&definition);
        assert_eq!(
            grants,
            vec![
                PathGrant {
                    path: PathBuf::from("/data/reports"),
                    write: true,
                },
                PathGrant {
                    path: PathBuf::from("/data/notes/today.md"),
                    write: true,
                },
            ],
            "template grants its directory, exact grants the file, \
             reference-fed paths grant nothing"
        );
    }
}
