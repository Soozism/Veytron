//! Process host: the only place provider processes are spawned
//! (docs/04-integration/process-host.md,
//! docs/06-security/sandbox-and-permissions.md).
//!
//! Every external provider — tool, external agent, managed model
//! provider — runs out of process under the same rules: argv without a
//! shell, cleared environment with an explicit allowlist, working
//! directory confined to its own data dir, and an OS sandbox where the
//! platform provides one. Where the platform cannot confine a
//! third-party provider, launching fails closed instead of silently
//! running unsandboxed, unless the user explicitly accepted the
//! degraded mode. The real sandbox level is always reported, never
//! implied.
//!
//! Linux confinement is applied by re-executing this binary as the
//! hidden `__sandbox-exec` helper, which restricts itself with Landlock
//! plus rlimits and then `exec`s the provider argv, so the provider
//! inherits the restrictions and the process identity (pid, process
//! group) the host supervises.
//!
//! Windows confinement is applied in-process by `host_windows`:
//! a per-provider `AppContainer` profile with zero capability SIDs
//! (no network, no device access), explicit ACL grants for exactly
//! the approved paths, and a Job Object carrying the resource
//! ceilings and process-tree kill. Any failure in that sequence
//! fails the launch closed; there is no unsandboxed fallback for
//! third-party providers on Windows, whatever the degraded policy.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;
use uuid::Uuid;
use veytron_sdk::{Envelope, FrameDecoder, MessageType, encode_frame, negotiate_version};

#[cfg(target_os = "linux")]
use crate::terminal::sanitize_json;
use crate::terminal::sanitize_text;

/// Marker line the sandbox helper writes to stderr before `exec`, so
/// the host learns the enforced level from the process that applied it.
pub const SANDBOX_REPORT_PREFIX: &str = "VEYTRON_SANDBOX_REPORT ";
/// Marker line written when the helper refuses to launch.
pub const SANDBOX_DENIED_PREFIX: &str = "VEYTRON_SANDBOX_DENIED ";
/// Hidden subcommand name for the sandbox helper.
pub const SANDBOX_EXEC_COMMAND: &str = "__sandbox-exec";

/// Stderr retained per provider; older bytes are dropped and counted.
const STDERR_CAP_BYTES: usize = 64 * 1024;
/// Minimal PATH handed to providers; the parent's PATH is not inherited.
#[cfg(not(windows))]
const PROVIDER_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// One filesystem grant: `path` (a file or directory tree) readable,
/// and writable only when `write` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathGrant {
    /// Granted absolute path.
    pub path: PathBuf,
    /// Whether writes inside the path are allowed.
    pub write: bool,
}

/// One network egress grant: `domain` (exact, or `*.suffix` for
/// subdomains) on `port`, reachable only through the egress proxy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkGrant {
    /// Exact domain or `*.suffix` wildcard.
    pub domain: String,
    /// Destination port.
    pub port: u16,
    /// Explicit allowance for loopback destinations (local services).
    /// Never extends to private LAN addresses.
    pub allow_localhost: bool,
}

/// The complete grant set for one provider. Anything not listed here
/// is denied: no paths, no network.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantSet {
    /// Filesystem grants.
    pub paths: Vec<PathGrant>,
    /// Network egress grants.
    pub network: Vec<NetworkGrant>,
}

impl GrantSet {
    /// Validates grant shapes at the boundary: absolute paths, sane
    /// domains, non-zero ports.
    ///
    /// # Errors
    /// A human-readable reason for the first invalid grant.
    pub fn validate(&self) -> Result<(), String> {
        for grant in &self.paths {
            if !grant.path.is_absolute() {
                return Err(format!(
                    "path grant must be absolute: {}",
                    grant.path.display()
                ));
            }
        }
        for grant in &self.network {
            if grant.port == 0 {
                return Err(format!("network grant for {} has port 0", grant.domain));
            }
            let domain = grant.domain.strip_prefix("*.").unwrap_or(&grant.domain);
            if domain.is_empty()
                || domain.starts_with('.')
                || domain.ends_with('.')
                || domain.contains('*')
                || !domain
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
            {
                return Err(format!("invalid network grant domain: {}", grant.domain));
            }
        }
        Ok(())
    }

    /// Whether `path` may be read (and written, when `write`) under
    /// these grants. Both sides are canonicalized first, so a symlink
    /// inside a granted tree that points outside it does not smuggle
    /// access: the resolved target is what is checked. This is a
    /// user-experience check; the kernel sandbox is the enforcement.
    #[must_use]
    pub fn allows_path(&self, path: &Path, write: bool) -> bool {
        let Some(candidate) = canonicalize_lenient(path) else {
            return false;
        };
        self.paths.iter().any(|grant| {
            if write && !grant.write {
                return false;
            }
            canonicalize_lenient(&grant.path)
                .is_some_and(|root| candidate == root || candidate.starts_with(&root))
        })
    }

    /// The network grant matching `host`:`port`, if any. Exact domains
    /// match only themselves; `*.suffix` matches subdomains at any
    /// depth but not the suffix itself. Matching is case-insensitive
    /// and ignores a trailing dot.
    #[must_use]
    pub fn network_grant_for(&self, host: &str, port: u16) -> Option<&NetworkGrant> {
        self.network
            .iter()
            .find(|grant| grant.port == port && domain_matches(&grant.domain, host))
    }

    /// Whether egress to `host`:`port` is granted at all.
    #[must_use]
    pub fn allows_network(&self, host: &str, port: u16) -> bool {
        self.network_grant_for(host, port).is_some()
    }
}

fn domain_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.trim_end_matches('.').to_ascii_lowercase();
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if let Some(suffix) = pattern.strip_prefix("*.") {
        host.len() > suffix.len() + 1
            && host.ends_with(suffix)
            && host[..host.len() - suffix.len()].ends_with('.')
    } else {
        pattern == host
    }
}

/// Canonicalizes as much of `path` as exists, then appends the
/// not-yet-existing tail. Returns `None` when the tail tries to climb
/// out with `..`, so a future file cannot be pre-approved outside the
/// resolved tree.
#[must_use]
pub fn canonicalize_lenient(path: &Path) -> Option<PathBuf> {
    let mut existing = path;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            let mut resolved = canonical;
            for part in tail.iter().rev() {
                resolved.push(part);
            }
            return Some(resolved);
        }
        let name = existing.file_name()?;
        tail.push(name.to_owned());
        existing = existing.parent()?;
    }
}

/// Real confinement level achieved for a provider launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxLevel {
    /// Required kernel confinement is enforced.
    Enforced,
    /// Some confinement is enforced, but a required primitive is
    /// missing; the report names it.
    Degraded,
    /// No kernel confinement; the provider would run with the user's
    /// full filesystem and network access.
    Unavailable,
}

/// Honest sandbox report: what is actually applied, and what is not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxReport {
    /// Achieved confinement level.
    pub level: SandboxLevel,
    /// Primitives actually applied (e.g. `landlock-fs`, `rlimit-as`).
    pub primitives: Vec<String>,
    /// Explicit degradations; empty only when nothing is missing.
    pub degraded: Vec<String>,
}

impl SandboxReport {
    fn unavailable(reason: String) -> Self {
        Self {
            level: SandboxLevel::Unavailable,
            primitives: Vec::new(),
            degraded: vec![reason],
        }
    }
}

/// What to do when required sandbox primitives are missing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DegradedPolicy {
    /// Refuse to launch third-party providers without enforcement.
    /// This is the default.
    #[default]
    Deny,
    /// Launch anyway, with the degraded level labeled in the report.
    /// Only meaningful as an explicit user acceptance.
    Warn,
}

/// Per-provider resource ceilings applied by the sandbox helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceLimits {
    /// `RLIMIT_AS`: virtual address space cap in bytes. This bounds
    /// allocation, it is not an RSS cap.
    pub address_space_bytes: u64,
    /// `RLIMIT_CPU`: CPU seconds before the kernel kills the process.
    pub cpu_seconds: u64,
    /// `RLIMIT_NOFILE`: open file descriptors. Windows Job Objects
    /// have no descriptor cap; the sandbox report says so instead of
    /// pretending this ceiling is enforced there.
    pub open_files: u64,
    /// Maximum processes in the provider tree (Windows Job Object
    /// active-process limit). Linux has no equivalent ceiling here:
    /// `RLIMIT_NPROC` is per-user, not per-provider, so it is not
    /// applied there.
    #[serde(default = "default_max_processes")]
    pub max_processes: u32,
    /// Sustained CPU ceiling as a percentage of one core (Windows
    /// Job Object CPU rate hard cap, scaled by processor count).
    /// Linux enforces `cpu_seconds` instead; a rate cap there needs
    /// cgroups v2 delegation, which is not applied.
    #[serde(default = "default_cpu_rate_percent_of_core")]
    pub cpu_rate_percent_of_core: u32,
}

fn default_max_processes() -> u32 {
    16
}

fn default_cpu_rate_percent_of_core() -> u32 {
    50
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            // 4 GiB: Node/V8 (most MCP servers) reserves more than
            // 1 GiB of virtual address space at startup and dies
            // under a 1 GiB cap before answering initialize (#130).
            address_space_bytes: 4 * 1024 * 1024 * 1024,
            cpu_seconds: 120,
            open_files: 256,
            max_processes: default_max_processes(),
            cpu_rate_percent_of_core: default_cpu_rate_percent_of_core(),
        }
    }
}

/// Everything the sandbox helper needs to confine one launch. Passed
/// to the helper as JSON; contains grants and paths, never secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSpec {
    /// Registered provider id. On Windows it scopes the
    /// `AppContainer` profile identity (with the data dir), so ACL
    /// grants for one provider never authorize another provider.
    /// Empty is allowed for direct host calls; the data dir alone
    /// then scopes the identity.
    #[serde(default)]
    pub provider_id: String,
    /// The provider's own data directory: working directory and the
    /// one always-writable tree.
    pub data_dir: PathBuf,
    /// Installed package tree, granted read+execute when set.
    pub package_dir: Option<PathBuf>,
    /// Entrypoint file, granted read+execute when set. Filled by the
    /// host from an absolute argv[0] when no package dir is given.
    pub entrypoint: Option<PathBuf>,
    /// User-approved grants.
    pub grants: GrantSet,
    /// Egress proxy port; the only TCP connect destination port the
    /// sandbox allows. `None` denies all TCP connect.
    pub proxy_port: Option<u16>,
    /// Third-party providers fail closed without enforcement.
    pub third_party: bool,
    /// Degraded-mode policy.
    pub degraded_policy: DegradedPolicy,
    /// Resource ceilings.
    pub limits: ResourceLimits,
    /// Extra environment delivered to the provider only (secret
    /// delivery for registered servers). Never serialized: the
    /// Linux helper receives the spec as an argument, and secrets
    /// must not appear in a command line; the helper inherits them
    /// through its own environment across `exec`.
    #[serde(skip)]
    pub env: Vec<(String, String)>,
    /// Probe mode: apply the sandbox to the helper itself, print the
    /// report as JSON on stdout and exit without executing anything.
    pub probe: bool,
}

impl SandboxSpec {
    /// Spec with secure defaults: third-party, deny degraded, default
    /// limits, no grants, no network.
    #[must_use]
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            provider_id: String::new(),
            data_dir,
            package_dir: None,
            entrypoint: None,
            grants: GrantSet::default(),
            proxy_port: None,
            third_party: true,
            degraded_policy: DegradedPolicy::Deny,
            limits: ResourceLimits::default(),
            env: Vec::new(),
            probe: false,
        }
    }
}

/// Process-host failures, structured so callers never parse strings.
#[derive(Debug, Error)]
pub enum HostError {
    /// The platform cannot confine this provider and policy refuses an
    /// unsandboxed launch.
    #[error("sandbox_unavailable: {0}")]
    SandboxUnavailable(String),
    /// The provider process died, never started, or its protocol
    /// channel closed. The host itself survives.
    #[error("provider_unavailable: {0}")]
    ProviderUnavailable(String),
    /// The provider answered with a structured error.
    #[error("provider_error {kind}: {message}")]
    Provider {
        /// Provider-declared error kind.
        kind: String,
        /// Provider-declared message.
        message: String,
    },
    /// Protocol violation by the provider (bad envelope, wrong id,
    /// unsupported version).
    #[error("protocol_error: {0}")]
    Protocol(String),
    /// The invocation deadline elapsed; a cancel was sent.
    #[error("invocation timed out")]
    Timeout,
    /// Invalid launch specification.
    #[error("invalid provider spec: {0}")]
    InvalidSpec(String),
    /// OS-level spawn/io failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Restart backoff and circuit breaker, as pure logic over injected
/// millisecond timestamps so the policy is testable without sleeping.
///
/// Backoff starts at 1 s and doubles per consecutive crash, capped at
/// 5 minutes. Five crashes inside 10 minutes open the breaker: no
/// automatic restart until a trial is allowed after 15 minutes or the
/// user resets it manually. Ten minutes of continuous healthy running
/// resets the counters.
#[derive(Debug, Clone, Default)]
pub struct RestartPolicy {
    crashes_ms: Vec<i64>,
    consecutive_crashes: u32,
    breaker_open_until_ms: Option<i64>,
    healthy_since_ms: Option<i64>,
}

/// What the supervisor should do after a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartDecision {
    /// Restart after this delay.
    RestartAfter(Duration),
    /// Breaker open; no automatic restart before this timestamp
    /// (manual user action may reset earlier).
    BreakerOpen {
        /// Earliest automatic trial restart, unix milliseconds.
        retry_at_ms: i64,
    },
}

const BACKOFF_BASE_MS: u64 = 1_000;
const BACKOFF_CAP_MS: u64 = 5 * 60 * 1_000;
const BREAKER_CRASH_LIMIT: usize = 5;
const BREAKER_WINDOW_MS: i64 = 10 * 60 * 1_000;
const BREAKER_OPEN_MS: i64 = 15 * 60 * 1_000;
const HEALTHY_RESET_MS: i64 = 10 * 60 * 1_000;

impl RestartPolicy {
    /// Fresh policy with no crash history.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Backoff for the `consecutive`-th crash (1-based): 1 s doubling,
    /// capped at 5 minutes.
    #[must_use]
    pub fn backoff_for(consecutive: u32) -> Duration {
        let shift = consecutive.saturating_sub(1).min(20);
        Duration::from_millis((BACKOFF_BASE_MS << shift).min(BACKOFF_CAP_MS))
    }

    /// Records a crash at `now_ms` and decides the restart.
    pub fn record_crash(&mut self, now_ms: i64) -> RestartDecision {
        self.healthy_since_ms = None;
        self.consecutive_crashes += 1;
        self.crashes_ms.push(now_ms);
        self.crashes_ms.retain(|at| now_ms - at < BREAKER_WINDOW_MS);
        if self.crashes_ms.len() >= BREAKER_CRASH_LIMIT {
            let retry_at_ms = now_ms + BREAKER_OPEN_MS;
            self.breaker_open_until_ms = Some(retry_at_ms);
            return RestartDecision::BreakerOpen { retry_at_ms };
        }
        RestartDecision::RestartAfter(Self::backoff_for(self.consecutive_crashes))
    }

    /// Marks the provider as running healthily from `now_ms`. Once it
    /// has run continuously for 10 minutes, crash counters and an open
    /// breaker reset (checked in [`RestartPolicy::note_healthy`]).
    pub fn mark_started(&mut self, now_ms: i64) {
        if self.healthy_since_ms.is_none() {
            self.healthy_since_ms = Some(now_ms);
        }
    }

    /// Observes continued healthy running at `now_ms`; resets counters
    /// after 10 continuous healthy minutes. Returns true on reset.
    pub fn note_healthy(&mut self, now_ms: i64) -> bool {
        match self.healthy_since_ms {
            Some(since) if now_ms - since >= HEALTHY_RESET_MS => {
                self.crashes_ms.clear();
                self.consecutive_crashes = 0;
                self.breaker_open_until_ms = None;
                self.healthy_since_ms = Some(now_ms);
                true
            }
            _ => false,
        }
    }

    /// Whether an automatic restart may happen at `now_ms`.
    #[must_use]
    pub fn may_restart(&self, now_ms: i64) -> bool {
        self.breaker_open_until_ms
            .is_none_or(|until| now_ms >= until)
    }

    /// Manual user reset: closes the breaker and clears counters.
    pub fn reset(&mut self) {
        self.crashes_ms.clear();
        self.consecutive_crashes = 0;
        self.breaker_open_until_ms = None;
        self.healthy_since_ms = None;
    }
}

/// Builds the provider environment from scratch: minimal `PATH`,
/// `LANG`, and proxy variables only when a network grant exists and a
/// proxy address is given. Nothing is inherited, so no secret from the
/// daemon's environment can leak into a provider.
pub(crate) fn provider_env(
    grants: &GrantSet,
    proxy_url: Option<&str>,
    data_dir: &Path,
) -> Vec<(String, String)> {
    #[cfg(windows)]
    {
        let system_root = std::env::var("SystemRoot")
            .ok()
            .filter(|root| Path::new(root).is_absolute())
            .unwrap_or_else(|| r"C:\Windows".to_owned());
        windows_provider_env(grants, proxy_url, data_dir, &system_root)
    }
    #[cfg(not(windows))]
    {
        let _ = data_dir;
        let mut env = vec![("PATH".to_owned(), PROVIDER_PATH.to_owned())];
        let lang = std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".to_owned());
        env.push(("LANG".to_owned(), lang));
        push_proxy_env(&mut env, grants, proxy_url);
        env
    }
}

fn push_proxy_env(env: &mut Vec<(String, String)>, grants: &GrantSet, proxy_url: Option<&str>) {
    if !grants.network.is_empty()
        && let Some(url) = proxy_url
    {
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            env.push((key.to_owned(), url.to_owned()));
        }
        env.push(("NO_PROXY".to_owned(), String::new()));
        env.push(("no_proxy".to_owned(), String::new()));
    }
}

/// Windows provider environment. Win32 runtimes expect `SystemRoot`
/// and a temp/profile location; every writable location points
/// inside the provider's own data dir, which is the one tree the
/// `AppContainer` ACL grants write access to, so nothing here widens
/// the sandbox. `PATH` is the system directories only, never the
/// daemon's inherited `PATH`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_provider_env(
    grants: &GrantSet,
    proxy_url: Option<&str>,
    data_dir: &Path,
    system_root: &str,
) -> Vec<(String, String)> {
    let root = system_root.trim_end_matches(['\\', '/']);
    let data = data_dir.to_string_lossy().into_owned();
    let tmp = format!(r"{}\tmp", data.trim_end_matches(['\\', '/']));
    let mut env = vec![
        ("PATH".to_owned(), format!(r"{root}\System32;{root}")),
        ("LANG".to_owned(), "C.UTF-8".to_owned()),
        ("SystemRoot".to_owned(), root.to_owned()),
        ("windir".to_owned(), root.to_owned()),
        ("TEMP".to_owned(), tmp.clone()),
        ("TMP".to_owned(), tmp),
        ("LOCALAPPDATA".to_owned(), data.clone()),
        ("APPDATA".to_owned(), data.clone()),
        ("USERPROFILE".to_owned(), data),
    ];
    push_proxy_env(&mut env, grants, proxy_url);
    env
}

/// Deterministic `AppContainer` profile name for one provider
/// instance. The profile identity scopes every ACL grant, so it must
/// be stable for the same provider and data dir (grants stay valid
/// across restarts) and distinct for any other provider or data dir
/// (one provider's grants never authorize another). The name itself
/// carries no provider id: profile names are visible to other
/// processes of the same user, and the id is not theirs to learn.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn appcontainer_profile_name(provider_id: &str, data_dir: &Path) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(b"veytron-appcontainer-v1\0");
    hasher.update(provider_id.as_bytes());
    hasher.update(b"\0");
    // Lowercase: Windows paths are case-insensitive, so the same
    // data dir spelled with different case is the same identity.
    hasher.update(data_dir.to_string_lossy().to_lowercase().as_bytes());
    let digest = hasher.finalize();
    format!("veytron.{}", hex::encode(&digest[..16]))
}

/// Quotes one argument for a Windows command line, as the inverse of
/// `CommandLineToArgvW` parsing: quote when the argument is empty or
/// contains space, tab or quote; double backslashes before a quote
/// or at the end of a quoted argument; escape embedded quotes.
/// Arguments are data, never shell text: there is no shell.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                quoted.push(ch);
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

/// Builds the full Windows command line from argv. `argv[0]` is the
/// resolved executable path, quoted by the same rule.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_command_line(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| windows_quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Job Object CPU rate hard cap, in hundredths of a percent of total
/// system capacity, for a ceiling expressed as a percentage of one
/// core. Clamped to the API range (1..=10000); a zero or absurd
/// request still yields a cap, never an uncapped job.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn job_cpu_rate_hundredths(percent_of_core: u32, processors: u32) -> u32 {
    let processors = processors.max(1);
    (percent_of_core.saturating_mul(100) / processors).clamp(1, 10_000)
}

/// A spawned provider process with piped stdio, whatever mechanism
/// the platform used to confine it. On Linux and other Unix it wraps
/// the Tokio child (the sandbox helper `exec`s the provider, so the
/// child is the provider); on Windows it wraps the raw process and
/// Job Object handles from `CreateProcessW`, which Tokio cannot
/// adopt. Callers see one shape either way.
pub struct SandboxedChild {
    /// Piped stdin: the protocol channel to the provider.
    pub stdin: Option<tokio::process::ChildStdin>,
    /// Piped stdout: the protocol channel from the provider.
    pub stdout: Option<tokio::process::ChildStdout>,
    /// Piped stderr: provider logs, capped by the reader.
    pub stderr: Option<tokio::process::ChildStderr>,
    report: Option<SandboxReport>,
    inner: SandboxedChildInner,
}

enum SandboxedChildInner {
    #[cfg(not(windows))]
    Tokio(tokio::process::Child),
    #[cfg(windows)]
    Windows(crate::host_windows::WindowsChild),
}

impl SandboxedChild {
    #[cfg(not(windows))]
    fn from_tokio(mut child: tokio::process::Child, report: Option<SandboxReport>) -> Self {
        Self {
            stdin: child.stdin.take(),
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            report,
            inner: SandboxedChildInner::Tokio(child),
        }
    }

    #[cfg(windows)]
    pub(crate) fn from_windows(
        inner: crate::host_windows::WindowsChild,
        stdin: tokio::process::ChildStdin,
        stdout: tokio::process::ChildStdout,
        stderr: tokio::process::ChildStderr,
        report: SandboxReport,
    ) -> Self {
        Self {
            stdin: Some(stdin),
            stdout: Some(stdout),
            stderr: Some(stderr),
            report: Some(report),
            inner: SandboxedChildInner::Windows(inner),
        }
    }

    /// OS pid of the provider process, when still known.
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        match &self.inner {
            #[cfg(not(windows))]
            SandboxedChildInner::Tokio(child) => child.id(),
            #[cfg(windows)]
            SandboxedChildInner::Windows(child) => Some(child.pid()),
        }
    }

    /// Sandbox level measured at spawn, when the platform reports it
    /// synchronously (Windows). On Linux the helper reports over
    /// stderr instead and this is `None`.
    #[must_use]
    pub fn sandbox_report(&self) -> Option<&SandboxReport> {
        self.report.as_ref()
    }

    /// Non-blocking exit check.
    ///
    /// # Errors
    /// OS error from the wait call.
    pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match &mut self.inner {
            #[cfg(not(windows))]
            SandboxedChildInner::Tokio(child) => child.try_wait(),
            #[cfg(windows)]
            SandboxedChildInner::Windows(child) => child.try_wait(),
        }
    }

    /// Waits for the provider to exit and returns its status.
    ///
    /// # Errors
    /// OS error from the wait call.
    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match &mut self.inner {
            #[cfg(not(windows))]
            SandboxedChildInner::Tokio(child) => child.wait().await,
            #[cfg(windows)]
            SandboxedChildInner::Windows(child) => child.wait().await,
        }
    }

    /// Kills the provider. On Windows this terminates the whole Job
    /// Object tree; on Unix it kills the main process only, and tree
    /// kill is [`kill_process_tree`]'s job.
    ///
    /// # Errors
    /// OS error from the kill call.
    // Async for the Unix arm (Tokio kill); the Windows arm is a
    // synchronous Job Object terminate.
    #[cfg_attr(windows, allow(clippy::unused_async, clippy::unused_async_trait_impl))]
    pub async fn kill(&mut self) -> std::io::Result<()> {
        match &mut self.inner {
            #[cfg(not(windows))]
            SandboxedChildInner::Tokio(child) => child.kill().await,
            #[cfg(windows)]
            SandboxedChildInner::Windows(child) => child.kill_tree(),
        }
    }

    /// Closes stdin, collects stdout and stderr to EOF, and waits for
    /// exit. Both pipes are drained concurrently so a provider
    /// filling one pipe cannot deadlock the other.
    ///
    /// # Errors
    /// OS error from reading a pipe or waiting.
    pub async fn wait_with_output(mut self) -> std::io::Result<std::process::Output> {
        use tokio::io::AsyncReadExt;

        drop(self.stdin.take());
        let mut stdout_pipe = self.stdout.take();
        let mut stderr_pipe = self.stderr.take();
        let read_stdout = async {
            let mut buf = Vec::new();
            if let Some(pipe) = stdout_pipe.as_mut() {
                pipe.read_to_end(&mut buf).await?;
            }
            Ok::<Vec<u8>, std::io::Error>(buf)
        };
        let read_stderr = async {
            let mut buf = Vec::new();
            if let Some(pipe) = stderr_pipe.as_mut() {
                pipe.read_to_end(&mut buf).await?;
            }
            Ok::<Vec<u8>, std::io::Error>(buf)
        };
        let (stdout, stderr) = tokio::join!(read_stdout, read_stderr);
        let status = self.wait().await?;
        Ok(std::process::Output {
            status,
            stdout: stdout?,
            stderr: stderr?,
        })
    }
}

/// Spawns `argv` (no shell) confined by `spec`, with piped
/// stdin/stdout/stderr, cleared allowlist environment and the data dir
/// as working directory. On Linux the spawn goes through the
/// `__sandbox-exec` helper in `helper_exe`; on Windows it goes
/// through the `AppContainer` + Job Object launcher; on platforms
/// without a confinement implementation a third-party launch fails
/// closed per policy instead of running unsandboxed.
///
/// The child is placed in its own process group on Unix, and in its
/// own Job Object on Windows, so the whole tree can be killed
/// together.
///
/// # Errors
/// [`HostError::SandboxUnavailable`] when confinement is required but
/// unavailable or any confinement step fails, [`HostError::InvalidSpec`]
/// for a malformed spec or empty argv, [`HostError::Io`] when the
/// spawn itself fails.
pub fn spawn_sandboxed(
    helper_exe: &Path,
    spec: &SandboxSpec,
    argv: &[String],
    proxy_url: Option<&str>,
) -> Result<SandboxedChild, HostError> {
    if argv.is_empty() || argv[0].is_empty() {
        return Err(HostError::InvalidSpec("argv must not be empty".to_owned()));
    }
    spec.grants.validate().map_err(HostError::InvalidSpec)?;
    validate_limits(&spec.limits)?;
    std::fs::create_dir_all(&spec.data_dir)?;
    let mut spec = spec.clone();
    // Canonicalize grant roots so a symlinked grant resolves to the
    // tree the user actually approved before rules are built from it.
    for grant in &mut spec.grants.paths {
        if let Some(resolved) = canonicalize_lenient(&grant.path) {
            grant.path = resolved;
        }
    }
    if spec.entrypoint.is_none() && spec.package_dir.is_none() {
        let program = Path::new(&argv[0]);
        if program.is_absolute() && program.exists() {
            spec.entrypoint = canonicalize_lenient(program);
        }
    }
    if !spec.grants.network.is_empty() && proxy_url.is_none() {
        return Err(HostError::InvalidSpec(
            "network grants require an egress proxy address".to_owned(),
        ));
    }

    #[cfg(target_os = "linux")]
    {
        let spec_json =
            serde_json::to_string(&spec).map_err(|e| HostError::InvalidSpec(e.to_string()))?;
        let mut command = tokio::process::Command::new(helper_exe);
        command
            .arg(SANDBOX_EXEC_COMMAND)
            .arg(spec_json)
            .arg("--")
            .args(argv);
        spawn_tokio(command, &spec, proxy_url)
    }
    #[cfg(windows)]
    {
        let _ = helper_exe;
        crate::host_windows::spawn(&spec, argv, proxy_url)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = helper_exe;
        if spec.third_party && spec.degraded_policy == DegradedPolicy::Deny {
            return Err(HostError::SandboxUnavailable(
                "no filesystem sandbox is available on this platform; \
                 refusing to launch a third-party provider unsandboxed"
                    .to_owned(),
            ));
        }
        let mut command = tokio::process::Command::new(&argv[0]);
        command.args(&argv[1..]);
        let report = SandboxReport::unavailable(
            "provider launched without OS filesystem confinement on this \
             platform (explicit degraded acceptance or first-party)"
                .to_owned(),
        );
        spawn_tokio(command, &spec, proxy_url).map(|mut child| {
            child.report = Some(report);
            child
        })
    }
}

fn validate_limits(limits: &ResourceLimits) -> Result<(), HostError> {
    let invalid =
        |what: &str| HostError::InvalidSpec(format!("resource limit {what} must not be 0"));
    if limits.address_space_bytes == 0 {
        return Err(invalid("address_space_bytes"));
    }
    if limits.cpu_seconds == 0 {
        return Err(invalid("cpu_seconds"));
    }
    if limits.open_files == 0 {
        return Err(invalid("open_files"));
    }
    if limits.max_processes == 0 {
        return Err(invalid("max_processes"));
    }
    if limits.cpu_rate_percent_of_core == 0 || limits.cpu_rate_percent_of_core > 400 {
        return Err(HostError::InvalidSpec(
            "resource limit cpu_rate_percent_of_core must be within 1..=400".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn spawn_tokio(
    mut command: tokio::process::Command,
    spec: &SandboxSpec,
    proxy_url: Option<&str>,
) -> Result<SandboxedChild, HostError> {
    command
        .current_dir(&spec.data_dir)
        .env_clear()
        .envs(provider_env(&spec.grants, proxy_url, &spec.data_dir))
        .envs(spec.env.iter().cloned())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(false);
    #[cfg(unix)]
    command.process_group(0);
    Ok(SandboxedChild::from_tokio(command.spawn()?, None))
}

/// Entry point of the hidden `__sandbox-exec` helper. On Linux it
/// applies Landlock and rlimits to itself and then `exec`s the
/// provider argv (never returning on success); in probe mode it prints
/// the [`SandboxReport`] as JSON on stdout and exits. On other
/// platforms it refuses: there is no confinement to apply in a helper
/// process there (Windows confines at `CreateProcessW` time, in the
/// daemon), and pretending otherwise would be a false claim.
///
/// Returns the process exit code for every path that does not `exec`.
#[must_use]
pub fn sandbox_exec_main(spec_json: &str, argv: &[String]) -> i32 {
    let spec: SandboxSpec = match serde_json::from_str(spec_json) {
        Ok(spec) => spec,
        Err(error) => {
            eprintln!(
                "{SANDBOX_DENIED_PREFIX}invalid sandbox spec: {}",
                sanitize_text(&error.to_string())
            );
            return 126;
        }
    };
    #[cfg(target_os = "linux")]
    {
        linux_sandbox_exec(&spec, argv)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (argv, &spec);
        eprintln!("{SANDBOX_DENIED_PREFIX}sandbox helper is not implemented on this platform");
        126
    }
}

/// Sandbox report for `veytron doctor`: on Linux it is measured by
/// running the helper in probe mode against a throwaway data dir; on
/// Windows it is measured by creating the doctor `AppContainer`
/// profile and a Job Object with the default ceilings; on other
/// platforms it states plainly that no confinement is available.
#[must_use]
pub fn sandbox_report(helper_exe: &Path, data_dir: &Path) -> SandboxReport {
    #[cfg(target_os = "linux")]
    {
        let mut spec = SandboxSpec::new(data_dir.to_path_buf());
        spec.probe = true;
        let spec_json = match serde_json::to_string(&spec) {
            Ok(json) => json,
            Err(error) => return SandboxReport::unavailable(error.to_string()),
        };
        let output = std::process::Command::new(helper_exe)
            .arg(SANDBOX_EXEC_COMMAND)
            .arg(spec_json)
            .arg("--")
            .output();
        match output {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                match serde_json::from_str::<SandboxReport>(stdout.trim()) {
                    Ok(report) => report,
                    Err(_) => SandboxReport::unavailable(format!(
                        "sandbox probe produced no report (exit {})",
                        output.status
                    )),
                }
            }
            Err(error) => {
                SandboxReport::unavailable(format!("sandbox probe failed to run: {error}"))
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = helper_exe;
        crate::host_windows::probe_report(data_dir)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (helper_exe, data_dir);
        SandboxReport::unavailable(
            "no filesystem sandbox is available on this platform; \
             third-party providers are refused under the default policy"
                .to_owned(),
        )
    }
}

/// Kills the provider's whole process tree. Unix: SIGTERM to the
/// process group, or SIGKILL when `force`; children that deliberately
/// created their own session escape the group, a documented
/// limitation of process-group supervision. Windows: terminates the
/// provider's Job Object, which contains every descendant (breakaway
/// is never granted); there is no graceful signal for a console-less
/// tree, so `force` makes no difference there — graceful stop is the
/// protocol shutdown / stdio close that precedes this call. A pid
/// this host did not spawn is left alone on Windows rather than
/// risking a reused pid.
pub fn kill_process_tree(pid: u32, force: bool) {
    #[cfg(unix)]
    kill_process_tree_unix(pid, force);
    #[cfg(windows)]
    {
        let _ = force;
        crate::host_windows::kill_tree(pid);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (pid, force);
}

#[cfg(unix)]
fn kill_process_tree_unix(pid: u32, force: bool) {
    let signal = if force {
        nix::sys::signal::Signal::SIGKILL
    } else {
        nix::sys::signal::Signal::SIGTERM
    };
    if let Ok(pid) = i32::try_from(pid) {
        let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid), signal);
    }
}

#[cfg(target_os = "linux")]
fn linux_sandbox_exec(spec: &SandboxSpec, argv: &[String]) -> i32 {
    use std::os::unix::process::CommandExt;

    let report = apply_linux_sandbox(spec);
    if spec.probe {
        match serde_json::to_string(&report) {
            Ok(json) => println!("{}", sanitize_json(&json)),
            Err(error) => eprintln!(
                "{SANDBOX_DENIED_PREFIX}report encoding: {}",
                sanitize_text(&error.to_string())
            ),
        }
        return 0;
    }
    if let Ok(json) = serde_json::to_string(&report) {
        eprintln!("{SANDBOX_REPORT_PREFIX}{}", sanitize_json(&json));
    }
    if spec.third_party
        && spec.degraded_policy == DegradedPolicy::Deny
        && report.level != SandboxLevel::Enforced
    {
        eprintln!(
            "{SANDBOX_DENIED_PREFIX}required sandbox primitives are not enforced: {}",
            sanitize_text(&report.degraded.join("; "))
        );
        return 126;
    }
    if argv.is_empty() {
        eprintln!("{SANDBOX_DENIED_PREFIX}empty provider argv");
        return 126;
    }
    let error = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
    eprintln!(
        "{SANDBOX_DENIED_PREFIX}exec of {} failed: {}",
        sanitize_text(&argv[0]),
        sanitize_text(&error.to_string())
    );
    127
}

/// Applies rlimits and the Landlock ruleset to the current process and
/// reports exactly what was enforced. Best-effort ABI handling: the
/// ruleset requests ABI v5 rights (filesystem plus TCP port rules);
/// older kernels enforce the subset they know, and the report labels
/// the difference instead of hiding it.
#[cfg(target_os = "linux")]
fn apply_linux_sandbox(spec: &SandboxSpec) -> SandboxReport {
    use landlock::{
        ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, NetPort, Ruleset, RulesetAttr,
        RulesetCreatedAttr,
    };

    let mut primitives: Vec<String> = Vec::new();
    let mut degraded: Vec<String> = Vec::new();
    apply_rlimits(spec, &mut primitives, &mut degraded);

    let abi = ABI::V5;
    let ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(abi))
        .and_then(|ruleset| ruleset.handle_access(AccessNet::from_all(abi)))
        .and_then(Ruleset::create);
    let created = match ruleset {
        Ok(created) => created,
        Err(error) => {
            degraded.push(format!("landlock ruleset could not be created: {error}"));
            return SandboxReport {
                level: SandboxLevel::Unavailable,
                primitives,
                degraded,
            };
        }
    };
    let Ok(created) = add_path_rules(created, linux_path_rules(spec, abi), &mut degraded) else {
        return SandboxReport {
            level: SandboxLevel::Unavailable,
            primitives,
            degraded,
        };
    };
    // Network: bind is never granted; connect is granted only to the
    // egress proxy port. Landlock filters by port, not address, so a
    // provider could still reach another host listening on that same
    // port number — a known, documented limitation of the primitive.
    let mut created = created;
    if let Some(port) = spec.proxy_port {
        let fallback = created.try_clone();
        match created.add_rule(NetPort::new(port, AccessNet::ConnectTcp)) {
            Ok(next) => created = next,
            Err(error) => {
                degraded.push(format!("landlock proxy-port rule failed: {error}"));
                match fallback {
                    Ok(previous) => created = previous,
                    Err(clone_error) => {
                        degraded.push(format!(
                            "landlock ruleset lost after rule failure: {clone_error}"
                        ));
                        return SandboxReport {
                            level: SandboxLevel::Unavailable,
                            primitives,
                            degraded,
                        };
                    }
                }
            }
        }
    }
    restrict_and_report(created, primitives, degraded)
}

/// Resource ceilings: they hold even if Landlock is absent.
#[cfg(target_os = "linux")]
fn apply_rlimits(spec: &SandboxSpec, primitives: &mut Vec<String>, degraded: &mut Vec<String>) {
    let limits = [
        (
            rlimit::Resource::AS,
            spec.limits.address_space_bytes,
            "rlimit-as",
        ),
        (rlimit::Resource::CPU, spec.limits.cpu_seconds, "rlimit-cpu"),
        (
            rlimit::Resource::NOFILE,
            spec.limits.open_files,
            "rlimit-nofile",
        ),
        (rlimit::Resource::CORE, 0, "rlimit-core"),
    ];
    for (resource, value, name) in limits {
        match rlimit::setrlimit(resource, value, value) {
            Ok(()) => primitives.push(name.to_owned()),
            Err(error) => degraded.push(format!("{name} could not be applied: {error}")),
        }
    }
}

/// (path, access, required) rules for one launch. System trees are
/// added when present; a missing optional tree is normal, a missing
/// grant is reported. Everything not listed is denied.
#[cfg(target_os = "linux")]
fn linux_path_rules(
    spec: &SandboxSpec,
    abi: landlock::ABI,
) -> Vec<(PathBuf, landlock::BitFlags<landlock::AccessFs>, bool)> {
    use landlock::{Access, AccessFs};

    let read = AccessFs::ReadFile | AccessFs::ReadDir;
    let read_exec = read | AccessFs::Execute;
    let write = AccessFs::from_write(abi) | read;
    let mut rules: Vec<(PathBuf, landlock::BitFlags<AccessFs>, bool)> = Vec::new();
    for dir in ["/usr", "/lib", "/lib64", "/bin", "/sbin"] {
        rules.push((PathBuf::from(dir), read_exec, false));
    }
    rules.push((PathBuf::from("/etc"), read, false));
    for device in [
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/urandom",
        "/dev/random",
    ] {
        rules.push((
            PathBuf::from(device),
            AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::IoctlDev,
            false,
        ));
    }
    // The provider's own /proc entry (same pid across exec): runtimes
    // read /proc/self/exe and fd links. No other process is exposed.
    rules.push((PathBuf::from("/proc/self"), read, false));
    rules.push((spec.data_dir.clone(), AccessFs::from_all(abi), true));
    if let Some(package_dir) = &spec.package_dir {
        rules.push((package_dir.clone(), read_exec, true));
    }
    if let Some(entrypoint) = &spec.entrypoint {
        rules.push((entrypoint.clone(), read_exec, true));
    }
    for grant in &spec.grants.paths {
        rules.push((
            grant.path.clone(),
            if grant.write { write } else { read },
            true,
        ));
    }
    rules
}

/// Adds path rules one by one. `add_rule` consumes the ruleset even
/// on failure, so a clone is kept: one bad rule must not drop the
/// whole sandbox. `Err(())` means the ruleset itself was lost.
#[cfg(target_os = "linux")]
fn add_path_rules(
    mut created: landlock::RulesetCreated,
    rules: Vec<(PathBuf, landlock::BitFlags<landlock::AccessFs>, bool)>,
    degraded: &mut Vec<String>,
) -> Result<landlock::RulesetCreated, ()> {
    use landlock::{PathBeneath, PathFd, RulesetCreatedAttr};

    for (path, access, required) in rules {
        match PathFd::new(&path) {
            Ok(fd) => {
                let fallback = created.try_clone();
                match created.add_rule(PathBeneath::new(fd, access)) {
                    Ok(next) => created = next,
                    Err(error) => {
                        degraded.push(format!(
                            "landlock rule for {} failed: {error}",
                            path.display()
                        ));
                        match fallback {
                            Ok(previous) => created = previous,
                            Err(clone_error) => {
                                degraded.push(format!(
                                    "landlock ruleset lost after rule failure: {clone_error}"
                                ));
                                return Err(());
                            }
                        }
                    }
                }
            }
            Err(error) => {
                if required {
                    degraded.push(format!(
                        "granted path {} is not accessible: {error}",
                        path.display()
                    ));
                }
            }
        }
    }
    Ok(created)
}

/// Restricts the current process and translates the kernel status
/// into an honest report level.
#[cfg(target_os = "linux")]
fn restrict_and_report(
    created: landlock::RulesetCreated,
    mut primitives: Vec<String>,
    mut degraded: Vec<String>,
) -> SandboxReport {
    use landlock::{ABI, LandlockStatus, RulesetStatus};

    match created.restrict_self() {
        Ok(status) => {
            let effective_abi = match status.landlock {
                LandlockStatus::Available { effective_abi, .. } => Some(effective_abi),
                LandlockStatus::NotEnabled | LandlockStatus::NotImplemented => None,
            };
            if status.no_new_privs {
                primitives.push("no-new-privs".to_owned());
            } else {
                degraded.push("no_new_privs could not be set".to_owned());
            }
            let level = match status.ruleset {
                RulesetStatus::NotEnforced => {
                    degraded.push(
                        "landlock is not enforced on this kernel; filesystem and \
                         network are unconfined"
                            .to_owned(),
                    );
                    SandboxLevel::Unavailable
                }
                RulesetStatus::FullyEnforced | RulesetStatus::PartiallyEnforced => {
                    primitives.push("landlock-fs".to_owned());
                    if effective_abi.is_some_and(|abi| abi >= ABI::V4) {
                        primitives.push("landlock-net".to_owned());
                        if status.ruleset == RulesetStatus::PartiallyEnforced {
                            degraded.push(
                                "some requested Landlock rights are not enforced by \
                                 this kernel (best-effort ABI); filesystem and TCP \
                                 port confinement are enforced"
                                    .to_owned(),
                            );
                        }
                        SandboxLevel::Enforced
                    } else {
                        degraded.push(
                            "landlock network confinement unavailable (kernel ABI \
                             below v4); direct TCP connect is not blocked"
                                .to_owned(),
                        );
                        SandboxLevel::Degraded
                    }
                }
            };
            SandboxReport {
                level,
                primitives,
                degraded,
            }
        }
        Err(error) => {
            degraded.push(format!("landlock restrict_self failed: {error}"));
            SandboxReport {
                level: SandboxLevel::Unavailable,
                primitives,
                degraded,
            }
        }
    }
}

/// Handler for provider-initiated `capability_request` messages
/// (external agents calling capabilities from inside `agent.run`).
/// The payload is `{capability_id, input}`; the returned value is
/// sent back as `capability_result` payload, errors as
/// `{error: {kind, message}}`. Routing through policy/executor is
/// the handler's job; the host only transports.
pub type CapabilityRequestHandler = Arc<
    dyn Fn(
            serde_json::Value,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<serde_json::Value, (String, String)>>
                    + Send,
            >,
        > + Send
        + Sync,
>;

/// Launch specification for one provider instance.
#[derive(Clone)]
pub struct ProviderSpec {
    /// Registered provider id; the handshake must confirm it.
    pub provider_id: String,
    /// Provider argv, executed without a shell.
    pub argv: Vec<String>,
    /// Sandbox configuration for the launch.
    pub sandbox: SandboxSpec,
    /// Path of the `veytron` binary used as sandbox helper (Linux).
    pub helper_exe: PathBuf,
    /// Egress proxy URL, required when network grants exist.
    pub proxy_url: Option<String>,
    /// Deadline for hello/describe during startup.
    pub handshake_timeout: Duration,
    /// Grace period after the shutdown message before the process
    /// tree is killed.
    pub shutdown_drain: Duration,
    /// Capability-request handler (external agents); `None`
    /// refuses provider-initiated capability requests.
    pub capability_handler: Option<CapabilityRequestHandler>,
}

impl ProviderSpec {
    /// Spec with secure defaults (third-party, deny degraded, no
    /// grants) and the documented 10 s handshake/drain deadlines.
    #[must_use]
    pub fn new(
        provider_id: String,
        argv: Vec<String>,
        data_dir: PathBuf,
        helper_exe: PathBuf,
    ) -> Self {
        Self {
            provider_id,
            argv,
            sandbox: SandboxSpec::new(data_dir),
            helper_exe,
            proxy_url: None,
            handshake_timeout: Duration::from_secs(10),
            shutdown_drain: Duration::from_secs(10),
            capability_handler: None,
        }
    }
}

#[derive(Default)]
struct StderrState {
    tail: Vec<u8>,
    dropped_bytes: u64,
    report: Option<SandboxReport>,
    denied: Option<String>,
}

type PendingMap = Arc<Mutex<HashMap<Uuid, oneshot::Sender<Result<Envelope, String>>>>>;

/// A running provider process under host supervision. The host
/// survives provider crashes: pending invocations fail with
/// [`HostError::ProviderUnavailable`] and later invocations fail fast
/// until the supervisor restarts the provider.
pub struct ProviderHost {
    provider_id: String,
    pid: u32,
    stdin: Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>,
    pending: PendingMap,
    aliases: Arc<Mutex<HashMap<Uuid, Uuid>>>,
    stderr: Arc<Mutex<StderrState>>,
    alive: Arc<std::sync::atomic::AtomicBool>,
    child: Mutex<Option<SandboxedChild>>,
    report: SandboxReport,
    negotiated_version: String,
    describe_result: serde_json::Value,
    shutdown_drain: Duration,
}

impl ProviderHost {
    /// Spawns the provider, runs the `hello`/`hello_ack` handshake with
    /// version negotiation and provider-id confirmation, then fetches
    /// descriptors with describe. Any failure kills the process tree
    /// and returns a structured error; nothing is left running.
    ///
    /// # Errors
    /// [`HostError::SandboxUnavailable`] when confinement is required
    /// but not enforced, [`HostError::ProviderUnavailable`] when the
    /// provider dies during startup, [`HostError::Protocol`] on
    /// handshake violations.
    pub async fn start(mut spec: ProviderSpec) -> Result<Self, HostError> {
        // The sandbox identity is scoped to this provider; a caller
        // that set it explicitly in the sandbox spec keeps theirs.
        if spec.sandbox.provider_id.is_empty() {
            spec.sandbox.provider_id.clone_from(&spec.provider_id);
        }
        let mut child = spawn_sandboxed(
            &spec.helper_exe,
            &spec.sandbox,
            &spec.argv,
            spec.proxy_url.as_deref(),
        )?;
        // Windows measures confinement at spawn and reports it on
        // the child; Linux reports over stderr from the helper.
        let spawn_report = child.sandbox_report().cloned();
        let pid = child.id().unwrap_or(0);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HostError::ProviderUnavailable("no stdin pipe".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HostError::ProviderUnavailable("no stdout pipe".to_owned()))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| HostError::ProviderUnavailable("no stderr pipe".to_owned()))?;

        let stderr = Arc::new(Mutex::new(StderrState::default()));
        tokio::spawn(read_stderr(stderr_pipe, Arc::clone(&stderr)));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let aliases: Arc<Mutex<HashMap<Uuid, Uuid>>> = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
        tokio::spawn(read_stdout(
            stdout,
            Arc::clone(&pending),
            Arc::clone(&aliases),
            Arc::clone(&alive),
            pid,
            spec.capability_handler.clone(),
            Arc::clone(&stdin),
        ));

        let mut host = Self {
            provider_id: spec.provider_id.clone(),
            pid,
            stdin,
            pending,
            aliases,
            stderr,
            alive,
            child: Mutex::new(Some(child)),
            report: spawn_report.unwrap_or_else(|| {
                SandboxReport::unavailable("sandbox report not yet received".to_owned())
            }),
            negotiated_version: String::new(),
            describe_result: serde_json::Value::Null,
            shutdown_drain: spec.shutdown_drain,
        };

        let handshake = host.handshake(&spec).await;
        if let Err(error) = handshake {
            // Give the stderr reader a moment to surface a sandbox
            // denial, which is the more precise diagnosis.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let denied = host
                .stderr
                .lock()
                .ok()
                .and_then(|state| state.denied.clone());
            host.kill_tree().await;
            return Err(match denied {
                Some(reason) => HostError::SandboxUnavailable(reason),
                None => error,
            });
        }
        // The helper reports the enforced level on stderr before exec;
        // collect it now that the provider is answering. A report
        // measured at spawn (Windows) already settled the level.
        for _ in 0..25 {
            if host.report.level != SandboxLevel::Unavailable || !host.report.primitives.is_empty()
            {
                break;
            }
            let report = host
                .stderr
                .lock()
                .ok()
                .and_then(|state| state.report.clone());
            if let Some(report) = report {
                host.report = report;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if host.report.primitives.is_empty() && host.report.level == SandboxLevel::Unavailable {
            host.report = if cfg!(target_os = "linux") {
                SandboxReport {
                    level: SandboxLevel::Degraded,
                    primitives: Vec::new(),
                    degraded: vec![
                        "sandbox helper report was not received; enforced level \
                         is unconfirmed"
                            .to_owned(),
                    ],
                }
            } else {
                SandboxReport::unavailable(
                    "provider launched without OS filesystem confinement on this \
                     platform (explicit degraded acceptance or first-party)"
                        .to_owned(),
                )
            };
        }
        Ok(host)
    }

    async fn handshake(&mut self, spec: &ProviderSpec) -> Result<(), HostError> {
        let hello = self
            .request(
                MessageType::Hello,
                serde_json::json!({
                    "protocol_versions": veytron_sdk::PROTOCOL_VERSIONS,
                    "runtime_version": env!("CARGO_PKG_VERSION"),
                    "instance_id": Uuid::now_v7().to_string(),
                    "provider_id": spec.provider_id,
                }),
                Uuid::now_v7(),
                spec.handshake_timeout,
            )
            .await?;
        if hello.message_type != MessageType::HelloAck {
            return Err(HostError::Protocol(format!(
                "expected hello_ack, got {:?}",
                hello.message_type
            )));
        }
        if let Some(claimed) = hello.payload.get("provider_id").and_then(|v| v.as_str())
            && claimed != spec.provider_id
        {
            return Err(HostError::Protocol(format!(
                "provider claimed id {claimed:?}, expected {:?}",
                spec.provider_id
            )));
        }
        let offered: Vec<String> = if let Some(list) = hello
            .payload
            .get("protocol_versions")
            .and_then(|v| v.as_array())
        {
            list.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        } else if let Some(single) = hello
            .payload
            .get("protocol_version")
            .and_then(|v| v.as_str())
        {
            vec![single.to_owned()]
        } else {
            return Err(HostError::Protocol(
                "hello_ack carries no protocol version".to_owned(),
            ));
        };
        let offered_refs: Vec<&str> = offered.iter().map(String::as_str).collect();
        let negotiated = negotiate_version(veytron_sdk::PROTOCOL_VERSIONS, &offered_refs)
            .map_err(|e| HostError::Protocol(e.to_string()))?;
        self.negotiated_version = format!("{}.{}", negotiated.major, negotiated.minor);

        let describe = self
            .request(
                MessageType::Describe,
                serde_json::json!({}),
                Uuid::now_v7(),
                spec.handshake_timeout,
            )
            .await?;
        if describe.message_type != MessageType::DescribeResult {
            return Err(HostError::Protocol(format!(
                "expected describe_result, got {:?}",
                describe.message_type
            )));
        }
        self.describe_result = describe.payload;
        Ok(())
    }

    async fn send(&self, envelope: &Envelope) -> Result<(), HostError> {
        let value =
            serde_json::to_value(envelope).map_err(|e| HostError::Protocol(e.to_string()))?;
        let frame = encode_frame(&value).map_err(|e| HostError::Protocol(e.to_string()))?;
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(&frame).await.map_err(|error| {
            HostError::ProviderUnavailable(format!("protocol channel write failed: {error}"))
        })?;
        stdin.flush().await.map_err(|error| {
            HostError::ProviderUnavailable(format!("protocol channel flush failed: {error}"))
        })
    }

    async fn request(
        &self,
        message_type: MessageType,
        payload: serde_json::Value,
        request_id: Uuid,
        timeout: Duration,
    ) -> Result<Envelope, HostError> {
        if !self.is_alive() {
            return Err(HostError::ProviderUnavailable(format!(
                "provider {} is not running",
                self.provider_id
            )));
        }
        let mut envelope = Envelope::new(message_type, self.provider_id.clone(), payload);
        envelope.request_id = Some(request_id);
        envelope.timeout_ms = u64::try_from(timeout.as_millis()).ok();
        let (sender, receiver) = oneshot::channel();
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(request_id, sender);
        }
        if let Ok(mut aliases) = self.aliases.lock() {
            aliases.insert(envelope.message_id, request_id);
        }
        if let Err(error) = self.send(&envelope).await {
            self.forget(request_id, envelope.message_id);
            return Err(error);
        }
        match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(Ok(envelope))) => Ok(envelope),
            Ok(Ok(Err(reason))) => Err(HostError::ProviderUnavailable(reason)),
            Ok(Err(_)) => Err(HostError::ProviderUnavailable(
                "provider channel closed".to_owned(),
            )),
            Err(_) => {
                self.forget(request_id, envelope.message_id);
                Err(HostError::Timeout)
            }
        }
    }

    fn forget(&self, request_id: Uuid, message_id: Uuid) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&request_id);
        }
        if let Ok(mut aliases) = self.aliases.lock() {
            aliases.remove(&message_id);
        }
    }

    /// Invokes one capability and returns its output. A provider crash
    /// mid-invocation yields [`HostError::ProviderUnavailable`]; the
    /// invocation is never silently retried or replayed.
    ///
    /// # Errors
    /// [`HostError::Provider`] for a structured provider error,
    /// [`HostError::Timeout`] after sending cancel,
    /// [`HostError::ProviderUnavailable`] when the provider is down.
    pub async fn invoke(
        &self,
        capability_id: &str,
        input: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, HostError> {
        self.invoke_with_id(Uuid::now_v7(), capability_id, input, timeout)
            .await
    }

    /// [`ProviderHost::invoke`] with a caller-chosen request id, so the
    /// caller can cancel through [`ProviderHost::cancel`].
    ///
    /// # Errors
    /// Same as [`ProviderHost::invoke`].
    pub async fn invoke_with_id(
        &self,
        request_id: Uuid,
        capability_id: &str,
        input: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, HostError> {
        let response = match self
            .request(
                MessageType::Invoke,
                serde_json::json!({
                    "capability_id": capability_id,
                    "input": input,
                }),
                request_id,
                timeout,
            )
            .await
        {
            Ok(response) => response,
            Err(HostError::Timeout) => {
                let _ = self.cancel(request_id).await;
                return Err(HostError::Timeout);
            }
            Err(other) => return Err(other),
        };
        if response.message_type != MessageType::InvokeResult
            && response.message_type != MessageType::Error
        {
            return Err(HostError::Protocol(format!(
                "expected invoke_result, got {:?}",
                response.message_type
            )));
        }
        if let Some(error) = response.payload.get("error") {
            return Err(HostError::Provider {
                kind: error
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("provider_error")
                    .to_owned(),
                message: error
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("provider returned an error")
                    .to_owned(),
            });
        }
        Ok(response
            .payload
            .get("output")
            .cloned()
            .unwrap_or(serde_json::Value::Null))
    }

    /// Sends a protocol cancel for one in-flight request.
    ///
    /// # Errors
    /// [`HostError::ProviderUnavailable`] when the channel is closed.
    pub async fn cancel(&self, request_id: Uuid) -> Result<(), HostError> {
        let mut envelope = Envelope::new(
            MessageType::Cancel,
            self.provider_id.clone(),
            serde_json::json!({ "request_id": request_id.to_string() }),
        );
        envelope.request_id = Some(request_id);
        self.send(&envelope).await
    }

    /// Graceful shutdown: sends the shutdown message, waits the drain
    /// period, then terminates the whole process tree (TERM, then
    /// KILL). No orphaned children are left behind.
    pub async fn shutdown(&mut self) {
        if self.is_alive() {
            let envelope = Envelope::new(
                MessageType::Shutdown,
                self.provider_id.clone(),
                serde_json::json!({
                    "drain_ms": u64::try_from(self.shutdown_drain.as_millis()).unwrap_or(0),
                }),
            );
            let _ = self.send(&envelope).await;
            if self.wait_exit(self.shutdown_drain).await {
                self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
                return;
            }
        }
        self.kill_tree().await;
    }

    /// Immediate process-tree kill (TERM, short grace, KILL) and reap.
    pub async fn kill_tree(&mut self) {
        kill_process_tree(self.pid, false);
        if !self.wait_exit(Duration::from_secs(1)).await {
            kill_process_tree(self.pid, true);
            let _ = self.wait_exit(Duration::from_secs(2)).await;
        }
        self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    async fn wait_exit(&mut self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let mut guard = match self.child.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                match guard.as_mut() {
                    Some(child) => match child.try_wait() {
                        Ok(Some(_status)) => {
                            *guard = None;
                            return true;
                        }
                        Ok(None) => {}
                        Err(_) => return true,
                    },
                    None => return true,
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Whether the provider process is still running.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        if !self.alive.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let mut guard = match self.child.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        match guard.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(Some(_)) => {
                    self.alive.store(false, std::sync::atomic::Ordering::SeqCst);
                    false
                }
                _ => true,
            },
            None => false,
        }
    }

    /// Provider id this host supervises.
    #[must_use]
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    /// OS pid of the provider process (its process-group id on Unix).
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Sandbox level actually enforced for this instance.
    #[must_use]
    pub fn sandbox_report(&self) -> &SandboxReport {
        &self.report
    }

    /// Negotiated native-protocol version, e.g. `1.0`.
    #[must_use]
    pub fn negotiated_version(&self) -> &str {
        &self.negotiated_version
    }

    /// Descriptor payload returned by describe.
    #[must_use]
    pub fn describe_result(&self) -> &serde_json::Value {
        &self.describe_result
    }

    /// Retained stderr tail (capped; see `stderr_dropped_bytes`).
    #[must_use]
    pub fn stderr_tail(&self) -> String {
        self.stderr.lock().map_or_else(
            |_| String::new(),
            |state| String::from_utf8_lossy(&state.tail).into_owned(),
        )
    }

    /// Stderr bytes dropped because the retained tail is capped.
    #[must_use]
    pub fn stderr_dropped_bytes(&self) -> u64 {
        self.stderr.lock().map_or(0, |state| state.dropped_bytes)
    }
}

/// Capped stderr reader: keeps the last [`STDERR_CAP_BYTES`], counts
/// dropped bytes, and extracts the sandbox helper's report/denial
/// marker lines instead of mixing them into provider logs.
async fn read_stderr(mut pipe: tokio::process::ChildStderr, state: Arc<Mutex<StderrState>>) {
    let mut chunk = [0u8; 8192];
    let mut partial_line: Vec<u8> = Vec::new();
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let bytes = &chunk[..n];
                partial_line.extend_from_slice(bytes);
                let mut complete_lines: Vec<Vec<u8>> = Vec::new();
                while let Some(pos) = partial_line.iter().position(|b| *b == b'\n') {
                    complete_lines.push(partial_line.drain(..=pos).collect());
                }
                if partial_line.len() > STDERR_CAP_BYTES {
                    // A single endless line must not grow memory.
                    let excess = partial_line.len() - STDERR_CAP_BYTES;
                    partial_line.drain(..excess);
                }
                if let Ok(mut state) = state.lock() {
                    for line in complete_lines {
                        let text = String::from_utf8_lossy(&line);
                        let trimmed = text.trim_end();
                        if let Some(json) = trimmed.strip_prefix(SANDBOX_REPORT_PREFIX) {
                            if let Ok(report) = serde_json::from_str::<SandboxReport>(json) {
                                state.report = Some(report);
                            }
                            continue;
                        }
                        if let Some(reason) = trimmed.strip_prefix(SANDBOX_DENIED_PREFIX) {
                            state.denied = Some(reason.to_owned());
                            continue;
                        }
                        append_capped(&mut state, &line);
                    }
                }
            }
        }
    }
    if !partial_line.is_empty()
        && let Ok(mut state) = state.lock()
    {
        append_capped(&mut state, &partial_line);
    }
}

fn append_capped(state: &mut StderrState, bytes: &[u8]) {
    state.tail.extend_from_slice(bytes);
    if state.tail.len() > STDERR_CAP_BYTES {
        let excess = state.tail.len() - STDERR_CAP_BYTES;
        state.tail.drain(..excess);
        state.dropped_bytes += excess as u64;
    }
}

/// Protocol reader: dispatches envelopes to pending requests by
/// request id (or `in_reply_to` alias). EOF or a framing violation
/// fails every pending request as provider-unavailable; a framing
/// violation also kills the tree, because message boundaries are lost.
async fn read_stdout(
    mut pipe: tokio::process::ChildStdout,
    pending: PendingMap,
    aliases: Arc<Mutex<HashMap<Uuid, Uuid>>>,
    alive: Arc<std::sync::atomic::AtomicBool>,
    pid: u32,
    capability_handler: Option<CapabilityRequestHandler>,
    stdin: Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>,
) {
    let mut decoder = FrameDecoder::new();
    let mut chunk = [0u8; 8192];
    let failure: String = 'read: loop {
        match pipe.read(&mut chunk).await {
            Ok(0) => break "provider closed its protocol channel".to_owned(),
            Ok(n) => match decoder.push(&chunk[..n]) {
                Ok(frames) => {
                    for frame in frames {
                        match serde_json::from_value::<Envelope>(frame) {
                            Ok(envelope) => {
                                if envelope.message_type == MessageType::CapabilityRequest {
                                    let handler = capability_handler.clone();
                                    let stdin = Arc::clone(&stdin);
                                    tokio::spawn(async move {
                                        answer_capability_request(envelope, handler, stdin).await;
                                    });
                                } else {
                                    dispatch(envelope, &pending, &aliases);
                                }
                            }
                            Err(error) => {
                                kill_process_tree(pid, true);
                                break 'read format!("provider sent an invalid envelope: {error}");
                            }
                        }
                    }
                }
                Err(error) => {
                    kill_process_tree(pid, true);
                    break format!("provider framing violation: {error}");
                }
            },
            Err(error) => break format!("provider protocol read failed: {error}"),
        }
    };
    alive.store(false, std::sync::atomic::Ordering::SeqCst);
    if let Ok(mut pending) = pending.lock() {
        for (_, sender) in pending.drain() {
            let _ = sender.send(Err(failure.clone()));
        }
    }
}

/// Answers one provider-initiated capability request through the
/// registered handler (or refuses when none is registered).
async fn answer_capability_request(
    request: Envelope,
    handler: Option<CapabilityRequestHandler>,
    stdin: Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>,
) {
    let payload = match handler {
        Some(handler) => match handler(request.payload.clone()).await {
            Ok(output) => serde_json::json!({ "output": output }),
            Err((kind, message)) => {
                serde_json::json!({ "error": { "kind": kind, "message": message } })
            }
        },
        None => serde_json::json!({
            "error": {
                "kind": "policy_denied",
                "message": "capability requests are not accepted from this provider"
            }
        }),
    };
    let mut reply = Envelope::new(
        MessageType::CapabilityResult,
        request.correlation_id.clone(),
        payload,
    );
    reply.request_id = request.request_id;
    reply.in_reply_to = Some(request.message_id);
    if let Ok(value) = serde_json::to_value(&reply)
        && let Ok(frame) = encode_frame(&value)
    {
        let mut guard = stdin.lock().await;
        let _ = guard.write_all(&frame).await;
        let _ = guard.flush().await;
    }
}

fn dispatch(envelope: Envelope, pending: &PendingMap, aliases: &Arc<Mutex<HashMap<Uuid, Uuid>>>) {
    if envelope.message_type == MessageType::InvokeProgress {
        return;
    }
    let mut key = envelope.request_id;
    if key.is_none()
        && let Some(in_reply_to) = envelope.in_reply_to
        && let Ok(aliases) = aliases.lock()
    {
        key = aliases.get(&in_reply_to).copied();
    }
    let Some(key) = key else {
        // Unsolicited message (event, health): not a response. Event
        // ingestion is wired by the supervisor, not the host reader.
        return;
    };
    let sender = pending.lock().ok().and_then(|mut map| map.remove(&key));
    if let Some(sender) = sender {
        let _ = sender.send(Ok(envelope));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_path_canonical_check_denies_symlink_escape() {
        let base = std::env::temp_dir().join(format!("veytron-grant-{}", std::process::id()));
        let inside = base.join("inside");
        let outside = base.join("outside");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "x").unwrap();
        std::fs::write(inside.join("ok.txt"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, inside.join("escape")).unwrap();
        let grants = GrantSet {
            paths: vec![PathGrant {
                path: inside.clone(),
                write: false,
            }],
            network: Vec::new(),
        };
        assert!(grants.allows_path(&inside.join("ok.txt"), false));
        assert!(!grants.allows_path(&inside.join("ok.txt"), true));
        assert!(!grants.allows_path(&outside.join("secret.txt"), false));
        #[cfg(unix)]
        assert!(!grants.allows_path(&inside.join("escape/secret.txt"), false));
        // A not-yet-existing file inside the grant is fine; climbing
        // out of it is not.
        assert!(grants.allows_path(&inside.join("new.txt"), false));
        assert!(!grants.allows_path(&inside.join("../outside/secret.txt"), false));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn grant_domain_matching() {
        let grants = GrantSet {
            paths: Vec::new(),
            network: vec![
                NetworkGrant {
                    domain: "api.example.com".to_owned(),
                    port: 443,
                    allow_localhost: false,
                },
                NetworkGrant {
                    domain: "*.example.org".to_owned(),
                    port: 8443,
                    allow_localhost: false,
                },
            ],
        };
        assert!(grants.allows_network("api.example.com", 443));
        assert!(grants.allows_network("API.Example.COM.", 443));
        assert!(!grants.allows_network("api.example.com", 80));
        assert!(!grants.allows_network("other.example.com", 443));
        assert!(grants.allows_network("a.example.org", 8443));
        assert!(grants.allows_network("a.b.example.org", 8443));
        assert!(!grants.allows_network("example.org", 8443));
        assert!(!grants.allows_network("badexample.org", 8443));
        assert!(!grants.allows_network("a.example.org.evil.com", 8443));
    }

    #[test]
    fn restart_backoff_and_breaker() {
        assert_eq!(RestartPolicy::backoff_for(1), Duration::from_secs(1));
        assert_eq!(RestartPolicy::backoff_for(2), Duration::from_secs(2));
        assert_eq!(RestartPolicy::backoff_for(3), Duration::from_secs(4));
        assert_eq!(RestartPolicy::backoff_for(30), Duration::from_secs(300));

        let mut policy = RestartPolicy::new();
        let t0 = 1_000_000;
        for i in 0..4 {
            assert!(matches!(
                policy.record_crash(t0 + i * 1_000),
                RestartDecision::RestartAfter(_)
            ));
        }
        // Fifth crash inside 10 minutes opens the breaker.
        match policy.record_crash(t0 + 4_000) {
            RestartDecision::BreakerOpen { retry_at_ms } => {
                assert_eq!(retry_at_ms, t0 + 4_000 + 15 * 60 * 1_000);
            }
            other @ RestartDecision::RestartAfter(_) => {
                panic!("expected breaker open, got {other:?}")
            }
        }
        assert!(!policy.may_restart(t0 + 60_000));
        assert!(policy.may_restart(t0 + 4_000 + 15 * 60 * 1_000));
        policy.reset();
        assert!(policy.may_restart(t0));
    }

    #[test]
    fn restart_counters_reset_after_healthy_run() {
        let mut policy = RestartPolicy::new();
        let t0 = 5_000_000;
        policy.record_crash(t0);
        policy.record_crash(t0 + 1_000);
        policy.mark_started(t0 + 2_000);
        assert!(!policy.note_healthy(t0 + 2_000 + 9 * 60 * 1_000));
        assert!(policy.note_healthy(t0 + 2_000 + 10 * 60 * 1_000));
        // Backoff starts over after the healthy reset.
        assert_eq!(
            policy.record_crash(t0 + 700_000),
            RestartDecision::RestartAfter(Duration::from_secs(1))
        );
    }
    #[test]
    fn windows_command_line_quoting() {
        // Inverse of CommandLineToArgvW: plain args stay plain,
        // spaces and quotes force quoting, backslashes double only
        // before a quote or the closing quote.
        assert_eq!(windows_quote_arg("plain"), "plain");
        assert_eq!(
            windows_quote_arg(r"C:\tools\helper.exe"),
            r"C:\tools\helper.exe"
        );
        assert_eq!(windows_quote_arg(""), "\"\"");
        assert_eq!(windows_quote_arg("two words"), "\"two words\"");
        assert_eq!(windows_quote_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(windows_quote_arg(r"C:\my dir\"), r#""C:\my dir\\""#);
        assert_eq!(windows_quote_arg(r"a\\b c"), r#""a\\b c""#);
        assert_eq!(
            windows_command_line(&[
                r"C:\Program Files\tool.exe".to_owned(),
                "--name".to_owned(),
                "a b".to_owned(),
            ]),
            r#""C:\Program Files\tool.exe" --name "a b""#
        );
    }

    #[test]
    fn appcontainer_profile_name_is_stable_and_scoped() {
        let data = Path::new(r"C:\Users\sooz\veytron\data\tool-a");
        let name = appcontainer_profile_name("tool-a", data);
        assert_eq!(name, appcontainer_profile_name("tool-a", data));
        // Windows paths are case-insensitive: same identity.
        assert_eq!(
            name,
            appcontainer_profile_name("tool-a", Path::new(r"c:\users\sooz\veytron\data\tool-a"))
        );
        // Another provider, or the same provider with another data
        // dir, is another identity: grants never cross providers.
        assert_ne!(name, appcontainer_profile_name("tool-b", data));
        assert_ne!(
            name,
            appcontainer_profile_name("tool-a", Path::new(r"C:\Users\sooz\veytron\data\tool-b"))
        );
        assert!(name.starts_with("veytron."));
        assert!(name.len() <= 64, "profile name too long: {name}");
        assert!(
            name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.'),
            "profile name has unsafe characters: {name}"
        );
        assert!(!name.contains("tool-a"), "profile name leaks provider id");
    }

    #[test]
    fn windows_env_is_allowlist_with_data_dir_locations() {
        let grants = GrantSet::default();
        let env = windows_provider_env(&grants, None, Path::new(r"C:\data\tool-a"), r"C:\Windows");
        let keys: Vec<&str> = env.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "PATH",
                "LANG",
                "SystemRoot",
                "windir",
                "TEMP",
                "TMP",
                "LOCALAPPDATA",
                "APPDATA",
                "USERPROFILE"
            ]
        );
        let value = |key: &str| {
            env.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
                .unwrap()
        };
        assert_eq!(value("PATH"), r"C:\Windows\System32;C:\Windows");
        assert_eq!(value("TEMP"), r"C:\data\tool-a\tmp");
        assert_eq!(value("USERPROFILE"), r"C:\data\tool-a");
        // Proxy variables appear only with a network grant and a
        // proxy address, exactly like the Unix environment.
        let network = GrantSet {
            paths: Vec::new(),
            network: vec![NetworkGrant {
                domain: "example.com".to_owned(),
                port: 443,
                allow_localhost: false,
            }],
        };
        let env = windows_provider_env(
            &network,
            Some("http://127.0.0.1:9"),
            Path::new(r"C:\data\tool-a"),
            r"C:\Windows",
        );
        assert!(
            env.iter()
                .any(|(key, value)| key == "HTTPS_PROXY" && value == "http://127.0.0.1:9")
        );
    }

    #[test]
    fn job_cpu_rate_scales_by_processor_count() {
        // 50% of one core on 8 processors is 6.25% of total
        // capacity: 625 hundredths of a percent.
        assert_eq!(job_cpu_rate_hundredths(50, 8), 625);
        assert_eq!(job_cpu_rate_hundredths(50, 1), 5_000);
        assert_eq!(job_cpu_rate_hundredths(400, 4), 10_000);
        // Never uncapped, never above the API maximum.
        assert_eq!(job_cpu_rate_hundredths(1, 64), 1);
        assert_eq!(job_cpu_rate_hundredths(400, 1), 10_000);
        assert_eq!(job_cpu_rate_hundredths(50, 0), 5_000);
    }

    #[test]
    fn resource_limits_reject_zero_ceilings() {
        assert!(validate_limits(&ResourceLimits::default()).is_ok());
        let limits = ResourceLimits {
            max_processes: 0,
            ..ResourceLimits::default()
        };
        assert!(validate_limits(&limits).is_err());
        let limits = ResourceLimits {
            cpu_rate_percent_of_core: 401,
            ..ResourceLimits::default()
        };
        assert!(validate_limits(&limits).is_err());
    }
}
