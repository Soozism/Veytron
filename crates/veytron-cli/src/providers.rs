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

/// Why a path may never be granted to local file capabilities, or
/// `None` when it is grantable in shape. The caps (policy doc §4):
/// absolute and `..`-free, never the filesystem root, never the
/// home directory as a whole or an ancestor of it, and never
/// `~/.ssh` or anything under it. The manual grant gate and the
/// workflow preview derivation share this, so a workflow can never
/// even *suggest* a grant the manual gate would refuse.
#[must_use]
pub fn grant_path_rejection(path: &Path, home: Option<&Path>) -> Option<String> {
    if !path.is_absolute() {
        return Some(format!("path grant must be absolute: {}", path.display()));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Some(format!(
            "path grant must not contain ..: {}",
            path.display()
        ));
    }
    if path.parent().is_none() {
        return Some(format!(
            "granting the filesystem root is refused: {}",
            path.display()
        ));
    }
    if let Some(home) = home {
        if path == home {
            return Some(
                "granting the home directory as a whole is refused; grant a subdirectory"
                    .to_owned(),
            );
        }
        if home.starts_with(path) {
            return Some(format!(
                "granting {} would include the whole home directory; grant a subdirectory of it",
                path.display()
            ));
        }
        let ssh = home.join(".ssh");
        if path == ssh || path.starts_with(&ssh) {
            return Some(format!(
                "granting {} is refused: ~/.ssh holds private keys and is never grantable",
                path.display()
            ));
        }
    }
    None
}

/// Grant roots a workflow definition's `file.*` steps (including
/// compensation) would need, split into grantable roots and roots
/// the caps refuse (with the reason). Exact paths name the file
/// itself; templates name the fixed directory prefix before the
/// first variable; reference-fed paths name nothing (their value is
/// data). A template whose fixed part reaches the root or the home
/// directory lands in the refused list, never the grantable one.
fn derived_grant_roots(definition: &WorkflowDefinition) -> (Vec<PathBuf>, Vec<(PathBuf, String)>) {
    let home = std::env::home_dir();
    let mut grantable: Vec<PathBuf> = Vec::new();
    let mut refused: Vec<(PathBuf, String)> = Vec::new();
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
        let Some(root) = root else {
            return;
        };
        match grant_path_rejection(&root, home.as_deref()) {
            None => {
                if !grantable.contains(&root) {
                    grantable.push(root);
                }
            }
            Some(reason) => {
                if !refused.iter().any(|(existing, _)| existing == &root) {
                    refused.push((root, reason));
                }
            }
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
    (grantable, refused)
}

/// Path grants a workflow definition needs for its `file.*` steps,
/// for the registration preview only. Registration deliberately
/// does **not** persist these: a derived grant cannot be tied to
/// the workflow's lifecycle (there is no workflow deletion to
/// revoke it with, and one path may serve several workflows and
/// manual grants), so minting standing authority as a registration
/// side effect would outlive its justification. Fail-closed: the
/// user adds each grant explicitly with `policy path-grant-add`
/// (interactive confirmation + OS re-authentication), and until
/// then the file steps are denied. Roots the caps refuse (root,
/// home, `~/.ssh`) are never derived.
#[must_use]
pub fn derive_path_grants(definition: &WorkflowDefinition) -> Vec<PathGrant> {
    derived_grant_roots(definition)
        .0
        .into_iter()
        .map(|path| PathGrant { path, write: true })
        .collect()
}

/// Preview lines naming exactly which path grants registration
/// will *not* create and the user must add manually, plus any
/// derived root the caps refuse outright. Empty when the workflow
/// needs no file grant.
#[must_use]
pub fn required_path_grants_preview(definition: &WorkflowDefinition) -> String {
    let (grantable, refused) = derived_grant_roots(definition);
    if grantable.is_empty() && refused.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "path grants: registration creates NO path grant. file.* steps fail closed until          each grant below is added manually (interactive confirmation + OS re-authentication):\n",
    );
    for root in &grantable {
        let _ = writeln!(
            out,
            "  required grant (write): {} — add with: policy path-grant-add --write --confirm {}",
            root.display(),
            root.display()
        );
    }
    for (root, reason) in &refused {
        let _ = writeln!(
            out,
            "  REFUSED grant root {}: {reason}; narrow the workflow path — this step can never run as written",
            root.display()
        );
    }
    out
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
        let trimmed = fixed.trim_end_matches(['/', '\\']);
        // A template variable directly under the root (`/{date}.md`)
        // names the root itself, which the caps then refuse by name
        // instead of silently deriving nothing.
        return Some(if trimmed.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(trimmed)
        });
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
    #[test]
    fn derive_path_grants_refuses_root_home_and_ssh_templates() {
        let home = std::env::home_dir().expect("home dir in test env");
        let home_str = home.to_string_lossy().into_owned();
        let definition: WorkflowDefinition = serde_json::from_value(json!({
            "id": "greedy", "version": "1.0.0", "title": "Greedy",
            "steps": [
                {"id": "root-template", "kind": "capability",
                 "capability_id": "file.text.write", "major_version": 1,
                 "input": {"path": {"template": "/{date}.md",
                                    "vars": {"date": {"ref": "run.date"}}},
                           "content": "x"}},
                {"id": "root-exact", "kind": "capability",
                 "capability_id": "file.text.write", "major_version": 1,
                 "input": {"path": "/", "content": "x"}},
                {"id": "home-template", "kind": "capability",
                 "capability_id": "file.text.write", "major_version": 1,
                 "input": {"path": {"template": format!("{home_str}/{{date}}.md"),
                                    "vars": {"date": {"ref": "run.date"}}},
                           "content": "x"}},
                {"id": "ssh-template", "kind": "capability",
                 "capability_id": "file.text.write", "major_version": 1,
                 "input": {"path": {"template": format!("{home_str}/.ssh/{{name}}"),
                                    "vars": {"name": {"ref": "run.name"}}},
                           "content": "x"}},
                {"id": "ok", "kind": "capability",
                 "capability_id": "file.text.write", "major_version": 1,
                 "input": {"path": {"template": "/data/reports/{date}.md",
                                    "vars": {"date": {"ref": "run.date"}}},
                           "content": "x"}}
            ]
        }))
        .unwrap();
        // Only the narrow directory is even suggestible; root, home
        // and ~/.ssh roots are refused by the same caps as the
        // manual gate.
        assert_eq!(
            derive_path_grants(&definition),
            vec![PathGrant {
                path: PathBuf::from("/data/reports"),
                write: true,
            }]
        );
        let preview = required_path_grants_preview(&definition);
        assert!(
            preview.contains("registration creates NO path grant"),
            "{preview}"
        );
        assert!(
            preview.contains("required grant (write): /data/reports"),
            "{preview}"
        );
        assert!(
            preview.contains("policy path-grant-add --write --confirm /data/reports"),
            "{preview}"
        );
        assert!(preview.contains("REFUSED grant root /:"), "{preview}");
        assert!(
            preview.contains(&format!("REFUSED grant root {home_str}:")),
            "{preview}"
        );
        assert!(preview.contains(".ssh"), "{preview}");
    }

    #[test]
    fn grant_path_caps_refuse_root_home_ancestors_and_ssh() {
        let home = Path::new("/home/user");
        for refused in [
            "/",
            "/home",
            "/home/user",
            "/home/user/.ssh",
            "/home/user/.ssh/id_ed25519",
            "relative/path",
            "/data/../etc",
        ] {
            assert!(
                grant_path_rejection(Path::new(refused), Some(home)).is_some(),
                "{refused} must be refused"
            );
        }
        for allowed in ["/data/reports", "/home/user/reports", "/home/user/notes.md"] {
            assert_eq!(
                grant_path_rejection(Path::new(allowed), Some(home)),
                None,
                "{allowed} must be grantable"
            );
        }
    }
}
