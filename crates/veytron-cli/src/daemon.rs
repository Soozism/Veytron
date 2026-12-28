//! Daemon lifecycle: start (detached), status, stop, and the
//! foreground `run` loop.
//!
//! The daemon owns the store, recovers unknown executions at startup,
//! records lifecycle audit entries, and serves the authenticated IPC
//! channel (`crate::ipc`) through which the CLI requests capability
//! and agent execution. Execution happens here, in the daemon
//! process, never in the CLI process (issue #72). Pid/status/stop
//! files remain the lifecycle control surface; the session token
//! file and Unix socket / named pipe are the execution channel.

use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

use crate::activity::FocusSource as _;
use crate::store::{Store, StoreError, now_unix_ms};

/// Daemon failures.
#[derive(Debug, Error)]
pub enum DaemonError {
    /// Store failure.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Filesystem failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// Daemon already running (pid file present and process alive).
    #[error("daemon already running (pid {0})")]
    AlreadyRunning(u32),
    /// No running daemon found.
    #[error("daemon is not running")]
    NotRunning,
    /// Daemon did not exit within the stop deadline.
    #[error("daemon did not stop within 5 seconds (pid {0})")]
    StopTimeout(u32),
}

/// Paths inside the data directory.
#[derive(Debug, Clone)]
pub struct DaemonPaths {
    /// Data directory root.
    pub data_dir: PathBuf,
}

impl DaemonPaths {
    /// Builds paths for a data directory.
    #[must_use]
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    /// SQLite database path.
    #[must_use]
    pub fn db(&self) -> PathBuf {
        self.data_dir.join("veytron.db")
    }

    /// Pid file path.
    #[must_use]
    pub fn pid_file(&self) -> PathBuf {
        self.data_dir.join("daemon.pid")
    }

    /// Stop-request file path.
    #[must_use]
    pub fn stop_file(&self) -> PathBuf {
        self.data_dir.join("daemon.stop")
    }

    /// Status JSON path written by the running daemon.
    #[must_use]
    pub fn status_file(&self) -> PathBuf {
        self.data_dir.join("daemon.status.json")
    }

    /// Unix domain socket path for daemon IPC (Unix only; Windows
    /// uses a named pipe derived from the data directory).
    #[must_use]
    pub fn ipc_socket(&self) -> PathBuf {
        self.data_dir.join("daemon.sock")
    }

    /// Per-session IPC token file (user-only, written by the daemon
    /// at startup, removed at shutdown).
    #[must_use]
    pub fn session_token_file(&self) -> PathBuf {
        self.data_dir.join("daemon.session")
    }
}

/// Status snapshot reported by `veytron status`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DaemonStatus {
    /// Whether a daemon process is alive.
    pub running: bool,
    /// Daemon pid when running.
    pub pid: Option<u32>,
    /// Schema version of the store.
    pub schema_version: i64,
    /// Executions recovered as `unknown` at last startup.
    pub recovered_unknown: usize,
    /// Daemon start time, unix milliseconds.
    pub started_at_unix_ms: Option<i64>,
    /// Most recent scheduler failure (refresh, tick, resume or
    /// startup), with sanitized message. Historical: it stays
    /// until a newer failure replaces it, so `status`/`doctor`
    /// never hide that the scheduler failed.
    #[serde(default)]
    pub scheduler_last_error: Option<crate::automation::SchedulerFailure>,
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // Signal 0 probes existence without delivering a signal. The
        // workspace forbids unsafe, so probe via /proc instead.
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(windows)]
    {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(&pid.to_string()))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// Publishes the status snapshot the running daemon reports.
fn publish_status(paths: &DaemonPaths, status: &DaemonStatus) {
    if let Err(error) = std::fs::write(
        paths.status_file(),
        serde_json::to_string(status).unwrap_or_default(),
    ) {
        tracing::error!(
            error = %crate::terminal::sanitize_bounded(&error.to_string(), 1024),
            "publishing daemon status failed"
        );
    }
}

/// Records a scheduler failure in the published status so
/// `veytron status`/`doctor` show it while the daemon runs. The
/// audit record (written by the automation service, or by the
/// daemon for startup failures) keeps it visible after shutdown.
fn note_scheduler_failure(
    paths: &DaemonPaths,
    status: &mut DaemonStatus,
    failure: crate::automation::SchedulerFailure,
) {
    tracing::error!(error = %failure.message, "scheduler failure");
    status.scheduler_last_error = Some(failure);
    publish_status(paths, status);
}

/// Audits a scheduler failure the automation service could not
/// record itself (it failed to open at all).
fn audit_scheduler_failure(store: &mut Store, failure: &crate::automation::SchedulerFailure) {
    let detail = serde_json::json!({
        "at_unix_ms": failure.at_unix_ms,
        "phase": "startup",
        "message": failure.message,
    });
    if let Err(error) = store.append_audit(
        crate::automation::SCHEDULER_FAILURE_AUDIT_KIND,
        "scheduler",
        &detail.to_string(),
    ) {
        tracing::error!(
            error = %crate::terminal::sanitize_bounded(&error.to_string(), 1024),
            "auditing scheduler failure failed"
        );
    }
}

/// Opens the automation service for the daemon, mapping failure to
/// a publishable scheduler failure instead of a log line.
fn open_automation(
    paths: &DaemonPaths,
) -> Result<crate::automation::Automation, crate::automation::SchedulerFailure> {
    crate::automation::Automation::open(
        &paths.db(),
        None,
        std::sync::Arc::new(veytron_runtime::DenyApprover),
    )
    .map_err(|error| {
        crate::automation::SchedulerFailure::new(
            now_unix_ms(),
            "startup",
            &format!("automation unavailable; scheduler not running: {error}"),
        )
    })
}

/// Startup recovery once the automation service is open: resume
/// incomplete runs, reconcile claimed occurrences, then catch up
/// missed occurrences from downtime right away. Each failure is
/// published in the daemon status (and audited by the service).
async fn startup_scheduler(
    paths: &DaemonPaths,
    status: &mut DaemonStatus,
    automation: &mut crate::automation::Automation,
) {
    let resume = automation.resume_incomplete().await;
    if resume.resumed > 0 {
        tracing::info!(resumed = resume.resumed, "resumed incomplete workflow runs");
    }
    if let Some(failure) = resume.error {
        note_scheduler_failure(paths, status, failure);
    }
    let reconcile = automation.reconcile_occurrences();
    if let Some(failure) = reconcile.error {
        note_scheduler_failure(paths, status, failure);
    }
    let report = automation.tick(now_unix_ms()).await;
    if let Some(failure) = report.error {
        note_scheduler_failure(paths, status, failure);
    }
}

/// Opens the automation service and runs startup recovery, or
/// publishes and audits the failure. Used at daemon startup and
/// when retrying a scheduler that never opened, so fixing the
/// cause recovers without a daemon restart. An identical repeated
/// failure is audited once; it stays published meanwhile.
async fn open_scheduler(
    paths: &DaemonPaths,
    status: &mut DaemonStatus,
    store: &mut Store,
    last_startup_failure: &mut Option<String>,
) -> Result<crate::automation::Automation, crate::automation::SchedulerFailure> {
    let mut automation = open_automation(paths);
    match &mut automation {
        Ok(automation) => {
            *last_startup_failure = None;
            startup_scheduler(paths, status, automation).await;
        }
        Err(failure) => {
            if last_startup_failure.as_deref() != Some(failure.message.as_str()) {
                audit_scheduler_failure(store, failure);
                *last_startup_failure = Some(failure.message.clone());
            }
            note_scheduler_failure(paths, status, failure.clone());
        }
    }
    automation
}

/// Runs the daemon in the foreground until a stop file appears or
/// Ctrl-C is received. Returns the status it published at startup.
///
/// # Errors
/// [`DaemonError`] on store/io failure or when already running.
#[allow(clippy::too_many_lines)]
pub async fn run(paths: &DaemonPaths) -> Result<DaemonStatus, DaemonError> {
    std::fs::create_dir_all(&paths.data_dir)?;
    // Exclusive ownership BEFORE opening the store or recovering unknown
    // executions: create_new is atomic, so exactly one daemon wins.
    let lock_path = paths.data_dir.join("daemon.lock");
    let lock_open = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path);
    let _lock = if let Ok(file) = lock_open {
        file
    } else {
        let pid = read_pid(&paths.pid_file()).unwrap_or(0);
        if pid != 0 && process_alive(pid) {
            return Err(DaemonError::AlreadyRunning(pid));
        }
        // Stale lock from a crashed daemon: take over.
        let _ = std::fs::remove_file(&lock_path);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)?
    };
    let mut store = Store::open(&paths.db())?;
    verify_audit_at_startup(&store, paths)?;
    let recovered_unknown = store.recover_unknown()?;
    let started_at = now_unix_ms();
    store.append_audit(
        "daemon.started",
        "daemon",
        &format!("{{\"recovered_unknown\":{recovered_unknown}}}"),
    )?;
    std::fs::write(paths.pid_file(), std::process::id().to_string())?;
    let _ = std::fs::remove_file(paths.stop_file());
    // Authenticated IPC: fresh 256-bit session token in a user-only
    // file, endpoint bound before readiness is published. Any
    // failure aborts startup: a daemon without its control channel
    // would leave the CLI unable to execute anything, and silently
    // falling back to in-CLI execution is exactly what #72 removes.
    let token = crate::ipc::SessionToken::generate()?;
    crate::ipc::write_token_file(&paths.session_token_file(), &token)?;
    let ipc_listener = crate::ipc::bind(paths, token)?;
    let ipc_task = tokio::spawn(ipc_listener.serve());
    let mut status = DaemonStatus {
        running: true,
        pid: Some(std::process::id()),
        schema_version: store.schema_version()?,
        recovered_unknown,
        started_at_unix_ms: Some(started_at),
        scheduler_last_error: None,
    };
    publish_status(paths, &status);
    tracing::info!(
        pid = std::process::id(),
        recovered_unknown,
        "veytron daemon ready"
    );

    // Scheduler + workflow recovery: resume incomplete runs, then tick
    // when the next occurrence is due, on a 30 s clock-check wake, or
    // immediately when a wall/monotonic jump shows sleep/wake. Idle
    // CPU budget: no polling loop beyond the stop-file check.
    // Every tick refreshes registry/policy from the store first, so
    // policy changes and agent removals apply without a restart;
    // every scheduler failure is published in the status and
    // audited, never swallowed.
    let mut last_startup_failure: Option<String> = None;
    let mut automation =
        open_scheduler(paths, &mut status, &mut store, &mut last_startup_failure).await;
    let mono_start = std::time::Instant::now();
    let mut last_wall_ms = now_unix_ms();
    let mut last_mono_ms = 0_i64;
    let mut last_tick = std::time::Instant::now();
    let mut last_checkpoint = std::time::Instant::now();
    // Activity collection (#95): poll the real foreground source
    // every 5 s; titles only under explicit config opt-in. A
    // degraded source records nothing and says so once in the log.
    let include_titles = crate::config::Config::load(&paths.data_dir)
        .is_ok_and(|config| config.get("activity_window_titles") == "true");
    let mut activity_tracker = crate::activity::SessionTracker::new(include_titles);
    let mut activity_source = crate::activity::default_focus_source();
    let mut last_activity_poll = std::time::Instant::now()
        .checked_sub(Duration::from_secs(10))
        .unwrap_or_else(std::time::Instant::now);
    let mut activity_degraded_logged = false;
    loop {
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(200)) => {
                if paths.stop_file().exists() {
                    break;
                }
                if last_checkpoint.elapsed() >= Duration::from_secs(60) {
                    periodic_checkpoint(&store);
                    last_checkpoint = std::time::Instant::now();
                }
                if last_activity_poll.elapsed() >= Duration::from_secs(5) {
                    last_activity_poll = std::time::Instant::now();
                    let observation = activity_source.current_focus();
                    if let Some(app) = observation.app {
                            if let Some(ended) = activity_tracker.observe(
                                &app,
                                observation.title.as_deref(),
                                now_unix_ms(),
                            ) {
                                let _ = store.insert_activity_session(&ended);
                            }
                    } else {
                            if !activity_degraded_logged {
                                tracing::info!(
                                    source = observation.source_label,
                                    degraded = observation.degraded.as_deref().unwrap_or(""),
                                    "activity tracking inactive on this session"
                                );
                                activity_degraded_logged = true;
                            }
                            if let Some(ended) = activity_tracker.finish(now_unix_ms()) {
                                let _ = store.insert_activity_session(&ended);
                            }
                    }
                }
                let wall_ms = now_unix_ms();
                let mono_ms = i64::try_from(mono_start.elapsed().as_millis()).unwrap_or(i64::MAX);
                let jumped = veytron_runtime::clock_jump_ms(
                    last_wall_ms, last_mono_ms, wall_ms, mono_ms, 2_000,
                );
                last_wall_ms = wall_ms;
                last_mono_ms = mono_ms;
                match &mut automation {
                    Ok(automation) => {
                        let due = automation
                            .next_wake_ms()
                            .is_some_and(|next| next <= wall_ms);
                        if jumped.is_some() || due || last_tick.elapsed() >= Duration::from_secs(30) {
                            if let Some(jump) = jumped {
                                tracing::info!(jump_ms = jump, "clock jump detected; applying missed-run policies");
                            }
                            let report = automation.tick(wall_ms).await;
                            if let Some(failure) = report.error {
                                note_scheduler_failure(paths, &mut status, failure);
                            }
                            last_tick = std::time::Instant::now();
                        }
                    }
                    Err(_) => {
                        // Scheduler never opened: retry on the
                        // tick cadence (see `open_scheduler`).
                        if last_tick.elapsed() >= Duration::from_secs(30) {
                            last_tick = std::time::Instant::now();
                            automation = open_scheduler(
                                paths,
                                &mut status,
                                &mut store,
                                &mut last_startup_failure,
                            )
                            .await;
                        }
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }

    if let Some(ended) = activity_tracker.finish(now_unix_ms()) {
        let _ = store.insert_activity_session(&ended);
    }
    let _ = store.purge_expired_activity_sessions(now_unix_ms());
    ipc_task.abort();
    store.append_audit("daemon.stopped", "daemon", "{}")?;
    let _ = std::fs::remove_file(paths.session_token_file());
    #[cfg(unix)]
    let _ = std::fs::remove_file(paths.ipc_socket());
    let _ = std::fs::remove_file(paths.pid_file());
    let _ = std::fs::remove_file(paths.stop_file());
    let _ = std::fs::remove_file(paths.status_file());
    let _ = std::fs::remove_file(paths.data_dir.join("daemon.lock"));
    Ok(status)
}

/// Fail closed on a tampered/truncated audit chain: when an anchor
/// exists it must verify before the daemon appends anything
/// (appending would re-anchor over the evidence). No anchor yet is
/// trust-on-first-use initialization, anchored by the
/// `daemon.started` append.
fn verify_audit_at_startup(store: &Store, paths: &DaemonPaths) -> Result<(), DaemonError> {
    if crate::audit_checkpoint::anchor_exists(&paths.data_dir) {
        crate::audit_checkpoint::verify_audit(store, &paths.data_dir).map_err(|error| {
            DaemonError::Io(std::io::Error::other(format!(
                "audit verification failed, refusing to start: {error}"
            )))
        })?;
    }
    Ok(())
}

/// Periodic checkpoint (60 s in the daemon loop): covers audit
/// appends committed transactionally by other processes since the
/// last anchor. Failure is logged, not fatal to the loop; the next
/// append/verify fails closed.
fn periodic_checkpoint(store: &Store) {
    if let Err(error) = store.checkpoint_audit() {
        tracing::error!(
            error = %crate::terminal::sanitize_text(&error.to_string()),
            "periodic audit checkpoint failed"
        );
    }
}

/// Starts the daemon detached by re-executing this binary with `daemon run`.
/// Returns the child pid.
///
/// # Errors
/// [`DaemonError`] when already running or spawn fails.
pub fn start(paths: &DaemonPaths) -> Result<u32, DaemonError> {
    std::fs::create_dir_all(&paths.data_dir)?;
    if let Some(pid) = read_pid(&paths.pid_file())
        && process_alive(pid)
    {
        return Err(DaemonError::AlreadyRunning(pid));
    }
    let exe = std::env::current_exe()?;
    let mut command = std::process::Command::new(exe);
    command
        .args(["daemon", "run", "--data-dir"])
        .arg(&paths.data_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        command.creation_flags(0x0000_0008 | 0x0000_0200);
    }
    let _ = std::fs::remove_file(paths.stop_file());
    let mut child = command.spawn()?;
    // Wait for readiness (status file with our child pid) or early exit.
    for _ in 0..100 {
        if let Some(status) = child.try_wait()? {
            return Err(DaemonError::Io(std::io::Error::other(format!(
                "daemon exited during startup: {status}"
            ))));
        }
        if read_pid(&paths.pid_file()) == Some(child.id()) && paths.session_token_file().exists() {
            #[cfg(unix)]
            if !paths.ipc_socket().exists() {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            return Ok(child.id());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(child.id())
}

/// Returns the running daemon's pid, starting the daemon detached
/// first when none is alive. This is the CLI execution path's
/// entry: capability/agent runs go to the daemon over IPC, so a
/// missing daemon is started (same behavior as `daemon start`)
/// rather than executing in the CLI process or failing opaquely.
///
/// # Errors
/// [`DaemonError`] when the daemon cannot be started.
pub fn ensure_running(paths: &DaemonPaths) -> Result<u32, DaemonError> {
    if let Some(pid) = read_pid(&paths.pid_file())
        && process_alive(pid)
    {
        if paths.session_token_file().exists() {
            return Ok(pid);
        }
        // A live daemon without a session token predates IPC (or
        // failed to publish it): executing locally instead would
        // silently undo #72, so refuse with the remedy.
        return Err(DaemonError::Io(std::io::Error::other(format!(
            "daemon (pid {pid}) is running but published no IPC session token;              restart it with `veytron daemon stop` then `veytron daemon start`"
        ))));
    }
    match start(paths) {
        // AlreadyRunning: lost a start race, another CLI started
        // the daemon first; its pid is the one to talk to.
        Ok(pid) | Err(DaemonError::AlreadyRunning(pid)) => Ok(pid),
        Err(error) => Err(error),
    }
}

/// Requests graceful stop via the stop file and waits briefly for exit.
///
/// # Errors
/// [`DaemonError::NotRunning`] when no daemon is alive.
pub fn stop(paths: &DaemonPaths) -> Result<(), DaemonError> {
    let Some(pid) = read_pid(&paths.pid_file()) else {
        return Err(DaemonError::NotRunning);
    };
    if !process_alive(pid) {
        let _ = std::fs::remove_file(paths.pid_file());
        return Err(DaemonError::NotRunning);
    }
    std::fs::write(paths.stop_file(), "stop")?;
    for _ in 0..50 {
        if !process_alive(pid) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(DaemonError::StopTimeout(pid))
}

/// Latest audited scheduler failure, parsed from its audit detail.
/// The message is re-sanitized on the way out: audit content is
/// data, not trusted terminal text.
fn audited_scheduler_failure(
    store: &Store,
) -> Result<Option<crate::automation::SchedulerFailure>, DaemonError> {
    let Some(entry) = store.latest_audit_entry(crate::automation::SCHEDULER_FAILURE_AUDIT_KIND)?
    else {
        return Ok(None);
    };
    let detail: serde_json::Value =
        serde_json::from_str(&entry.detail_json).unwrap_or(serde_json::Value::Null);
    let at_unix_ms = detail
        .get("at_unix_ms")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(entry.at_unix_ms);
    let message = detail
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("scheduler failure (detail unreadable)");
    Ok(Some(crate::automation::SchedulerFailure {
        at_unix_ms,
        message: crate::terminal::sanitize_bounded(message, 1024),
    }))
}

/// Reports daemon status without requiring it to be running. The
/// last scheduler failure comes from whichever is newer: the
/// running daemon's published status or the audit log, so it
/// remains visible after the daemon stops.
///
/// # Errors
/// [`DaemonError`] when the store cannot be opened for inspection.
pub fn status(paths: &DaemonPaths) -> Result<DaemonStatus, DaemonError> {
    let pid = read_pid(&paths.pid_file()).filter(|pid| process_alive(*pid));
    let published: Option<DaemonStatus> = std::fs::read_to_string(paths.status_file())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok());
    let (schema_version, audited_failure) = if paths.db().exists() {
        let store = Store::open(&paths.db())?;
        (store.schema_version()?, audited_scheduler_failure(&store)?)
    } else {
        (0, None)
    };
    let published_failure = published
        .as_ref()
        .and_then(|s| s.scheduler_last_error.clone());
    let scheduler_last_error = match (published_failure, audited_failure) {
        (Some(published), Some(audited)) => {
            if published.at_unix_ms >= audited.at_unix_ms {
                Some(published)
            } else {
                Some(audited)
            }
        }
        (published, audited) => published.or(audited),
    };
    Ok(DaemonStatus {
        running: pid.is_some(),
        pid,
        schema_version,
        recovered_unknown: published.as_ref().map_or(0, |s| s.recovered_unknown),
        started_at_unix_ms: published.and_then(|s| s.started_at_unix_ms),
        scheduler_last_error,
    })
}

/// Report behind `veytron doctor`: platform, sandbox probe, daemon
/// status and the last scheduler failure at top level, so a broken
/// scheduler is visible in doctor output, not only in logs. A
/// store that cannot be inspected is reported as an explicit
/// error field instead of hiding the rest of the report.
#[must_use]
pub fn doctor_report(paths: &DaemonPaths, helper_exe: &Path) -> serde_json::Value {
    let probe_dir = paths.data_dir.join("sandbox-probe");
    let sandbox = match std::fs::create_dir_all(&probe_dir) {
        Ok(()) => serde_json::to_value(crate::host::sandbox_report(helper_exe, &probe_dir))
            .unwrap_or(serde_json::Value::Null),
        Err(error) => serde_json::json!({
            "error": crate::terminal::sanitize_bounded(&error.to_string(), 1024),
        }),
    };
    let (daemon, scheduler_last_error) = match status(paths) {
        Ok(status) => {
            let failure = status.scheduler_last_error.clone();
            (
                serde_json::to_value(&status).unwrap_or(serde_json::Value::Null),
                failure,
            )
        }
        Err(error) => (
            serde_json::json!({
                "error": crate::terminal::sanitize_bounded(&error.to_string(), 1024),
            }),
            None,
        ),
    };
    serde_json::json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "sandbox": sandbox,
        "daemon": daemon,
        "scheduler_last_error": scheduler_last_error,
    })
}
