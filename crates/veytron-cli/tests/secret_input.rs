#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Secret entry without echo and no sensitive CLI input
//! (docs/07-product/ui-and-cli.md).

use std::process::Command;

use veytron_cli::secret_input::{read_secret_line, read_sensitive_json, read_sensitive_text};

#[test]
fn secret_entry_refuses_non_terminal_instead_of_echoing() {
    // Test stdin is not a terminal: entry must fail closed.
    let error = read_secret_line("key: ").expect_err("non-terminal refused");
    assert!(
        error.to_string().contains("interactive terminal"),
        "{error}"
    );
}

#[test]
fn sensitive_text_requires_file_or_stdin_source() {
    assert!(read_sensitive_text(None, false, "task").is_err());
    let dir = std::env::temp_dir().join(format!("veytron-secret-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("task.txt");
    std::fs::write(&file, "do the thing").unwrap();
    assert_eq!(
        read_sensitive_text(Some(&file), false, "task").unwrap(),
        "do the thing"
    );
    assert!(
        read_sensitive_text(Some(&file), true, "task").is_err(),
        "both sources rejected"
    );
}

#[test]
fn sensitive_json_defaults_empty_and_reads_file() {
    assert_eq!(
        read_sensitive_json(None, false).unwrap(),
        serde_json::json!({})
    );
    let dir = std::env::temp_dir().join(format!("veytron-secret-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("input.json");
    std::fs::write(&file, "{\"text\":\"hi\"}").unwrap();
    assert_eq!(
        read_sensitive_json(Some(&file), false).unwrap(),
        serde_json::json!({"text": "hi"})
    );
}

#[test]
fn cli_has_no_sensitive_argv_input() {
    let bin = env!("CARGO_BIN_EXE_veytron");
    for args in [
        vec!["capability", "run", "text.trim.generate", "--help"],
        vec!["agent", "run", "--help"],
        vec!["workflow", "run", "daily-report", "--help"],
        vec!["mcp", "run", "mcp.alpha.echo", "--help"],
    ] {
        let output = Command::new(bin).args(&args).output().unwrap();
        let help = String::from_utf8_lossy(&output.stdout);
        assert!(
            !help.contains("--input <"),
            "no --input argv in {args:?}: {help}"
        );
        assert!(
            help.contains("-file") || help.contains("-stdin"),
            "file/stdin source offered in {args:?}: {help}"
        );
    }
    // Positional task text is rejected.
    let output = Command::new(bin)
        .args(["agent", "run", "my secret task"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "positional task must be rejected");
}
