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

#[test]
fn secret_key_spellings_are_all_redacted() {
    let input = json!({
        "X-Api-Key": "v1-secret",
        "Cookie": "session=abc123",
        "session_id": "v3-secret",
        "bearer": "v4-secret",
        "pwd": "v5-secret",
        "otp": "123456",
        "otp_code": "654321",
        "signing_key": "v8-secret",
        "encryption_key": "v9-secret",
        "signingKey": "v10-secret",
        "client_secret": "v11-secret",
        "headers": {"Authorization": "Bearer v12-secret", "X-Custom": "visible"},
        "author": "visible-author",
        "key_id": "visible-key-id",
    });
    let summary = approval_input_summary(&input);
    for secret in [
        "v1-secret",
        "abc123",
        "v3-secret",
        "v4-secret",
        "v5-secret",
        "123456",
        "654321",
        "v8-secret",
        "v9-secret",
        "v10-secret",
        "v11-secret",
        "v12-secret",
    ] {
        assert!(!summary.contains(secret), "{secret} leaked: {summary}");
    }
    assert!(summary.contains("visible-author"), "{summary}");
    assert!(summary.contains("visible-key-id"), "{summary}");
    assert!(summary.contains("visible"), "{summary}");
}

#[test]
fn credentials_embedded_in_urls_and_text_are_redacted() {
    let input = json!({
        "url": "https://user:hunter2@example.com/path?api_key=query-secret&ok=1",
        "note": "Authorization: Bearer text-secret and pwd=hunter3 done",
        "plain_url": "https://example.com/files/report.md",
    });
    let summary = approval_input_summary(&input);
    for secret in ["hunter2", "query-secret", "text-secret", "hunter3"] {
        assert!(!summary.contains(secret), "{secret} leaked: {summary}");
    }
    assert!(summary.contains("example.com/path"), "{summary}");
    assert!(summary.contains("ok=1"), "{summary}");
    assert!(
        summary.contains("https://example.com/files/report.md"),
        "{summary}"
    );
    // Target rendering redacts URL credentials too.
    let target = approval_target_summary(&json!({
        "url": "postgres://admin:dbpass@db.internal:5432/prod"
    }));
    assert!(!target.contains("dbpass"), "{target}");
    assert!(target.contains("db.internal"), "{target}");
}

#[test]
fn nested_target_object_and_array_are_redacted_before_printing() {
    let input = json!({
        "target": {
            "path": "/home/user/vault",
            "api_key": "nested-secret",
            "options": {"session_id": "nested-session"}
        },
        "paths": ["/a/one", "/b/two"],
        "files": [{"name": "x.md", "token": "file-secret"}],
    });
    let target = approval_target_summary(&input);
    assert!(target.contains("/home/user/vault"), "{target}");
    assert!(target.contains("/a/one"), "{target}");
    assert!(target.contains("/b/two"), "{target}");
    assert!(target.contains("x.md"), "{target}");
    for secret in ["nested-secret", "nested-session", "file-secret"] {
        assert!(!target.contains(secret), "{secret} leaked: {target}");
    }
    assert!(target.contains("[redacted]"), "{target}");
}

#[test]
fn target_named_key_never_prints_its_value() {
    let target = approval_target_summary(&json!({
        "key": "key-material-value",
        "path": "/home/user/file.md"
    }));
    assert!(!target.contains("key-material-value"), "{target}");
    assert!(target.contains("key = [redacted]"), "{target}");
    assert!(target.contains("/home/user/file.md"), "{target}");
}

#[test]
fn plural_and_source_destination_targets_are_shown() {
    let input = json!({
        "source_path": "/data/from.db",
        "destination_path": "/data/to.db",
        "options": {"target": {"id": "record-9"}},
        "batch": [{"paths": ["/x/1", "/x/2"]}],
    });
    let target = approval_target_summary(&input);
    assert!(target.contains("source_path = /data/from.db"), "{target}");
    assert!(
        target.contains("destination_path = /data/to.db"),
        "{target}"
    );
    assert!(target.contains("options.target"), "{target}");
    assert!(target.contains("record-9"), "{target}");
    assert!(target.contains("/x/1"), "{target}");
    assert!(target.contains("/x/2"), "{target}");
}

#[test]
fn destructive_fallback_does_not_truncate_exact_target() {
    // No known target field: a long value deep in the input must
    // survive the destructive fallback instead of hiding behind
    // the ordinary 200-char / 2000-char summary truncation.
    let filler = "f".repeat(1500);
    let input = json!({
        "filler": filler,
        "detail": {"deep": {"deeper": {"exact": "/very/exact/target/path.db"}}},
        "long_value": "y".repeat(1000),
    });
    let target = approval_target_summary(&input);
    assert!(
        target.contains("/very/exact/target/path.db"),
        "exact target visible: {}",
        &target[..target.len().min(400)]
    );
    assert!(target.contains(&"y".repeat(1000)), "long value not cut");
    // Known targets are never truncated at all.
    let long_path = format!("/{}", "segment/".repeat(200));
    let target = approval_target_summary(&json!({"path": long_path}));
    assert!(target.contains(&long_path), "known target shown in full");
}

#[test]
fn bidi_and_zero_width_characters_are_escaped() {
    // U+202E right-to-left override can make "evil.txt" display as
    // a different name; zero-width chars can hide text entirely.
    let input = json!({"path": "/tmp/report\u{202e}fdp.exe\u{200b}\u{2066}hidden\u{feff}"});
    let target = approval_target_summary(&input);
    for ch in ['\u{202e}', '\u{200b}', '\u{2066}', '\u{feff}'] {
        assert!(!target.contains(ch), "{ch:?} not escaped: {target:?}");
    }
    assert!(target.contains("\\u{202e}"), "{target:?}");
    assert!(target.contains("\\u{200b}"), "{target:?}");
    assert_eq!(
        sanitize_for_terminal("a\u{202a}b\u{200d}c"),
        "a\\u{202a}b\\u{200d}c"
    );
    // Ordinary Persian/RTL text is untouched.
    assert_eq!(sanitize_for_terminal("گزارش نهایی"), "گزارش نهایی");
}
