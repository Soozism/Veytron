#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Adapter argv/summary contracts and a real run against a fake
//! coding CLI script.

use serde_json::json;
use veytron_adapter::{Adapter, AdapterKind};
use veytron_sdk::Provider;

#[test]
fn argv_is_headless_and_task_is_one_entry() {
    assert_eq!(
        AdapterKind::OpenCode.argv("opencode", "fix; rm -rf /"),
        vec!["opencode", "run", "fix; rm -rf /"]
    );
    assert_eq!(
        AdapterKind::ClaudeCode.argv("claude", "task"),
        vec!["claude", "-p", "task", "--output-format", "json"]
    );
    assert_eq!(
        AdapterKind::Codex.argv("codex", "task"),
        vec!["codex", "exec", "task"]
    );
}

#[test]
fn claude_json_envelope_summary() {
    let stdout = r#"{"type":"result","result":"done the thing","usage":{}}"#;
    assert_eq!(AdapterKind::ClaudeCode.summary(stdout), "done the thing");
    assert_eq!(AdapterKind::Codex.summary(" plain text \n"), "plain text");
}

#[cfg(unix)]
#[test]
fn runs_fake_cli_and_enforces_deadline() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("veytron-adapter-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("fake-opencode");
    std::fs::write(&script, "#!/bin/sh\necho \"ran: $2\"\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut adapter = Adapter::new(
        AdapterKind::OpenCode,
        Some(script.to_string_lossy().into_owned()),
    );
    let output = adapter
        .invoke(
            "agent.run",
            json!({"task": "hello", "budget": {"max_time_ms": 5000}}),
        )
        .unwrap();
    assert_eq!(output["summary"], "ran: hello");
    assert_eq!(output["status"], "done");

    let slow = dir.join("slow-codex");
    std::fs::write(&slow, "#!/bin/sh\nsleep 5\n").unwrap();
    std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut adapter = Adapter::new(
        AdapterKind::Codex,
        Some(slow.to_string_lossy().into_owned()),
    );
    let error = adapter
        .invoke(
            "agent.run",
            json!({"task": "hello", "budget": {"max_time_ms": 1000}}),
        )
        .unwrap_err();
    assert_eq!(error.kind, "timeout");
}
