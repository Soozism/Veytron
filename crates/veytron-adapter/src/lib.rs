//! External coding-agent adapters: `OpenCode`, Claude Code, and
//! Codex run as controlled Veytron external agents.
//!
//! The adapter is a native-protocol provider offering `agent.run`.
//! Register it as an external agent whose entrypoint is
//! `veytron-adapter --kind <kind> [--command <path>]`; the runtime
//! sandboxes this process, and the coding CLI it spawns inherits
//! that sandbox, the run budget deadline, and no Veytron
//! capabilities of its own. Output is untrusted by construction
//! (the runtime marks external-agent output `untrusted: true`).

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use veytron_sdk::{CapabilityDecl, Provider, ProviderFailure};

/// Which coding CLI this adapter drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterKind {
    /// `opencode run <task>`.
    OpenCode,
    /// `claude -p <task> --output-format json`.
    ClaudeCode,
    /// `codex exec <task>`.
    Codex,
}

impl AdapterKind {
    /// Parses `--kind` values.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "opencode" => Some(Self::OpenCode),
            "claude-code" | "claude" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    /// Default executable name on PATH.
    #[must_use]
    pub const fn default_command(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode",
            Self::ClaudeCode => "claude",
            Self::Codex => "codex",
        }
    }

    /// Headless argv for one task. The task is a single argv entry,
    /// never a shell string.
    #[must_use]
    pub fn argv(self, command: &str, task: &str) -> Vec<String> {
        match self {
            Self::OpenCode => vec![command.to_owned(), "run".to_owned(), task.to_owned()],
            Self::ClaudeCode => vec![
                command.to_owned(),
                "-p".to_owned(),
                task.to_owned(),
                "--output-format".to_owned(),
                "json".to_owned(),
            ],
            Self::Codex => vec![command.to_owned(), "exec".to_owned(), task.to_owned()],
        }
    }

    /// Extracts the human summary from CLI stdout. Claude Code's
    /// JSON envelope carries `result`; the others print text.
    #[must_use]
    pub fn summary(self, stdout: &str) -> String {
        if self == Self::ClaudeCode
            && let Ok(value) = serde_json::from_str::<Value>(stdout.trim())
            && let Some(result) = value.get("result").and_then(Value::as_str)
        {
            return truncate(result);
        }
        truncate(stdout.trim())
    }
}

fn truncate(text: &str) -> String {
    const MAX: usize = 32 * 1024;
    if text.len() <= MAX {
        return text.to_owned();
    }
    let mut end = MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[truncated]", &text[..end])
}

/// One adapter provider instance.
pub struct Adapter {
    kind: AdapterKind,
    command: String,
    provider_id: String,
}

impl Adapter {
    /// Builds an adapter for `kind`, optionally overriding the
    /// executable path.
    #[must_use]
    pub fn new(kind: AdapterKind, command: Option<String>) -> Self {
        Self {
            kind,
            command: command.unwrap_or_else(|| kind.default_command().to_owned()),
            provider_id: format!("adapter-{}", kind.default_command()),
        }
    }

    fn run_task(&self, task: &str, deadline: Duration) -> Result<Value, ProviderFailure> {
        let argv = self.kind.argv(&self.command, task);
        let mut child: Child = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                ProviderFailure::new(
                    "agent_unavailable",
                    format!("cannot start {}: {error}", self.command),
                )
            })?;
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if started.elapsed() > deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(ProviderFailure::new(
                            "timeout",
                            format!("{} exceeded the run budget deadline", self.command),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => {
                    return Err(ProviderFailure::new("internal", error.to_string()));
                }
            }
        };
        let mut stdout = String::new();
        if let Some(mut pipe) = child.stdout.take() {
            let _ = pipe.read_to_string(&mut stdout);
        }
        if !status.success() {
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            return Err(ProviderFailure::new(
                "agent_unavailable",
                format!(
                    "{} exited with {status}: {}",
                    self.command,
                    truncate(stderr.trim())
                ),
            ));
        }
        Ok(json!({
            "summary": self.kind.summary(&stdout),
            "status": "done",
            "usage": {},
        }))
    }
}

impl Provider for Adapter {
    fn provider_id(&self) -> &str {
        &self.provider_id
    }

    fn capabilities(&self) -> Vec<CapabilityDecl> {
        vec![CapabilityDecl {
            id: "agent.run".to_owned(),
            input_schema: json!({"type": "object"}),
            output_schema: json!({"type": "object"}),
            side_effect: "write".to_owned(),
            idempotency: "non_idempotent".to_owned(),
        }]
    }

    fn invoke(&mut self, capability_id: &str, input: Value) -> Result<Value, ProviderFailure> {
        if capability_id != "agent.run" {
            return Err(ProviderFailure::new(
                "invalid_input",
                format!("unknown capability {capability_id}"),
            ));
        }
        let task = input
            .get("task")
            .and_then(Value::as_str)
            .filter(|task| !task.trim().is_empty())
            .ok_or_else(|| ProviderFailure::new("invalid_input", "task is required"))?;
        let max_time_ms = input
            .get("budget")
            .and_then(|budget| budget.get("max_time_ms"))
            .and_then(Value::as_u64)
            .unwrap_or(600_000)
            .clamp(1_000, 3_600_000);
        self.run_task(task, Duration::from_millis(max_time_ms))
    }
}
