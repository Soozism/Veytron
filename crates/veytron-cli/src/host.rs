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
    /// `RLIMIT_NOFILE`: open file descriptors.
    pub open_files: u64,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            address_space_bytes: 1024 * 1024 * 1024,
            cpu_seconds: 120,
            open_files: 256,
        }
    }
}

/// Everything the sandbox helper needs to confine one launch. Passed
/// to the helper as JSON; contains grants and paths, never secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSpec {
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
            data_dir,
            package_dir: None,
            entrypoint: None,
            grants: GrantSet::default(),
            proxy_port: None,
            third_party: true,
            degraded_policy: DegradedPolicy::Deny,
            limits: ResourceLimits::default(),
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
fn provider_env(grants: &GrantSet, proxy_url: Option<&str>) -> Vec<(String, String)> {
    let mut env = vec![("PATH".to_owned(), PROVIDER_PATH.to_owned())];
    let lang = std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".to_owned());
    env.push(("LANG".to_owned(), lang));
    if !grants.network.is_empty()
        && let Some(url) = proxy_url
    {
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            env.push((key.to_owned(), url.to_owned()));
        }
        env.push(("NO_PROXY".to_owned(), String::new()));
        env.push(("no_proxy".to_owned(), String::new()));
    }
    env
}

/// Spawns `argv` (no shell) confined by `spec`, with piped
/// stdin/stdout/stderr, cleared allowlist environment and the data dir
/// as working directory. On Linux the spawn goes through the
/// `__sandbox-exec` helper in `helper_exe`; on platforms without a
/// confinement implementation a third-party launch fails closed per
/// policy instead of running unsandboxed.
///
/// The child is placed in its own process group on Unix so the whole
/// tree can be killed together.
///
/// # Errors
/// [`HostError::SandboxUnavailable`] when confinement is required but
/// unavailable, [`HostError::InvalidSpec`] for a malformed spec or
/// empty argv, [`HostError::Io`] when the spawn itself fails.
pub fn spawn_sandboxed(
    helper_exe: &Path,
    spec: &SandboxSpec,
    argv: &[String],
    proxy_url: Option<&str>,
) -> Result<tokio::process::Child, HostError> {
    if argv.is_empty() || argv[0].is_empty() {
        return Err(HostError::InvalidSpec("argv must not be empty".to_owned()));
    }
    spec.grants.validate().map_err(HostError::InvalidSpec)?;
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
    let mut command = {
        let spec_json =
            serde_json::to_string(&spec).map_err(|e| HostError::InvalidSpec(e.to_string()))?;
        let mut command = tokio::process::Command::new(helper_exe);
        command
            .arg(SANDBOX_EXEC_COMMAND)
            .arg(spec_json)
            .arg("--")
            .args(argv);
        command
    };
    #[cfg(not(target_os = "linux"))]
    let mut command = {
        let _ = helper_exe;
        if spec.third_party {
            #[cfg(windows)]
            {
                // Fail closed: AppContainer confinement is not
                // implemented yet, so a third-party provider must not
                // run unsandboxed on Windows.
                return Err(HostError::SandboxUnavailable(
                    "AppContainer sandbox is not implemented on Windows; \
                     refusing to launch a third-party provider unsandboxed"
                        .to_owned(),
                ));
            }
            #[cfg(not(windows))]
            if spec.degraded_policy == DegradedPolicy::Deny {
                return Err(HostError::SandboxUnavailable(
                    "no filesystem sandbox is available on this platform; \
                     refusing to launch a third-party provider unsandboxed"
                        .to_owned(),
                ));
            }
        }
        let mut command = tokio::process::Command::new(&argv[0]);
        command.args(&argv[1..]);
        command
    };

    command
        .current_dir(&spec.data_dir)
        .env_clear()
        .envs(provider_env(&spec.grants, proxy_url))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(false);
    #[cfg(unix)]
    command.process_group(0);
    Ok(command.spawn()?)
}

/// Entry point of the hidden `__sandbox-exec` helper. On Linux it
/// applies Landlock and rlimits to itself and then `exec`s the
/// provider argv (never returning on success); in probe mode it prints
/// the [`SandboxReport`] as JSON on stdout and exits. On other
/// platforms it refuses: there is no confinement to apply, and
/// pretending otherwise would be a false claim.
///
/// Returns the process exit code for every path that does not `exec`.
#[must_use]
pub fn sandbox_exec_main(spec_json: &str, argv: &[String]) -> i32 {
    let spec: SandboxSpec = match serde_json::from_str(spec_json) {
        Ok(spec) => spec,
        Err(error) => {
            eprintln!("{SANDBOX_DENIED_PREFIX}invalid sandbox spec: {error}");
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
/// other platforms it states plainly that no confinement is available.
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
        let _ = (helper_exe, data_dir);
        SandboxReport::unavailable(
            "AppContainer sandbox is not implemented on Windows; \
             third-party providers are refused rather than run unsandboxed"
                .to_owned(),
        )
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

/// Kills the provider's whole process group (Unix): SIGTERM, or
/// SIGKILL when `force`. Children that deliberately created their own
/// session escape the group; that is a documented limitation of
/// process-group supervision, mitigated on Linux by the sandbox
/// denying the provider any wider reach. On Windows this is a no-op
/// until Job Object supervision lands with `AppContainer` support.
pub fn kill_process_tree(pid: u32, force: bool) {
    #[cfg(unix)]
    kill_process_tree_unix(pid, force);
    #[cfg(not(unix))]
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
            Ok(json) => println!("{json}"),
            Err(error) => eprintln!("{SANDBOX_DENIED_PREFIX}report encoding: {error}"),
        }
        return 0;
    }
    if let Ok(json) = serde_json::to_string(&report) {
        eprintln!("{SANDBOX_REPORT_PREFIX}{json}");
    }
    if spec.third_party
        && spec.degraded_policy == DegradedPolicy::Deny
        && report.level != SandboxLevel::Enforced
    {
        eprintln!(
            "{SANDBOX_DENIED_PREFIX}required sandbox primitives are not enforced: {}",
            report.degraded.join("; ")
        );
        return 126;
    }
    if argv.is_empty() {
        eprintln!("{SANDBOX_DENIED_PREFIX}empty provider argv");
        return 126;
    }
    let error = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
    eprintln!("{SANDBOX_DENIED_PREFIX}exec of {} failed: {error}", argv[0]);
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

/// Launch specification for one provider instance.
#[derive(Debug, Clone)]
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
    stdin: tokio::sync::Mutex<tokio::process::ChildStdin>,
    pending: PendingMap,
    aliases: Arc<Mutex<HashMap<Uuid, Uuid>>>,
    stderr: Arc<Mutex<StderrState>>,
    alive: Arc<std::sync::atomic::AtomicBool>,
    child: Mutex<Option<tokio::process::Child>>,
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
    pub async fn start(spec: ProviderSpec) -> Result<Self, HostError> {
        let mut child = spawn_sandboxed(
            &spec.helper_exe,
            &spec.sandbox,
            &spec.argv,
            spec.proxy_url.as_deref(),
        )?;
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
        tokio::spawn(read_stdout(
            stdout,
            Arc::clone(&pending),
            Arc::clone(&aliases),
            Arc::clone(&alive),
            pid,
        ));

        let mut host = Self {
            provider_id: spec.provider_id.clone(),
            pid,
            stdin: tokio::sync::Mutex::new(stdin),
            pending,
            aliases,
            stderr,
            alive,
            child: Mutex::new(Some(child)),
            report: SandboxReport::unavailable("sandbox report not yet received".to_owned()),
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
        // collect it now that the provider is answering.
        for _ in 0..25 {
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
                            Ok(envelope) => dispatch(envelope, &pending, &aliases),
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
}
