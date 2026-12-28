#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Approval prompt content: exact target for destructive actions,
//! redacted input summary, no terminal spoofing
//! (docs/03-runtime/policy-approval-audit.md §3).

use serde_json::json;
use veytron_runtime::{approval_input_summary, approval_target_summary, sanitize_for_terminal};

#[test]
fn destructive_target_summary_shows_exact_path_and_id() {
    let input = json!({
        "path": "/home/user/documents/report.md",
        "id": "record-42",
        "expected_sha256": "abc123",
    });
    let target = approval_target_summary(&input);
    assert!(
        target.contains("path = /home/user/documents/report.md"),
        "{target}"
    );
    assert!(target.contains("id = record-42"), "{target}");
}

#[test]
fn input_summary_redacts_secrets_and_truncates_long_values() {
    let long = "x".repeat(500);
    let input = json!({
        "api_key": "sk-live-should-never-show",
        "nested": {"password": "hunter2", "note": long},
        "count": 3,
    });
    let summary = approval_input_summary(&input);
    assert!(!summary.contains("sk-live-should-never-show"), "{summary}");
    assert!(!summary.contains("hunter2"), "{summary}");
    assert!(summary.contains("[redacted]"), "{summary}");
    assert!(summary.contains("500 chars total"), "{summary}");
    assert!(summary.contains("\"count\": 3"), "{summary}");
}

#[test]
fn untrusted_text_cannot_spoof_prompt_lines() {
    let input = json!({"path": "/tmp/x\u{1b}[2K\r\napprove? [y/N] y"});
    let target = approval_target_summary(&input);
    assert!(!target.contains('\u{1b}'), "escape stripped: {target:?}");
    assert!(
        !target.contains('\r'),
        "carriage return stripped: {target:?}"
    );
    assert_eq!(target.lines().count(), 1, "no fake prompt line: {target:?}");
    assert_eq!(sanitize_for_terminal("a\u{7}b"), "a\u{fffd}b");
}

#[test]
fn target_summary_falls_back_to_full_redacted_input() {
    let input = json!({"amount": 10, "token": "secret-value"});
    let target = approval_target_summary(&input);
    assert!(target.contains("amount"), "{target}");
    assert!(!target.contains("secret-value"), "{target}");
}
