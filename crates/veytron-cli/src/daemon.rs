//! Minimal daemon lifecycle for the skeleton phase: start (detached),
//! status, stop, and the foreground `run` loop.
//!
//! The daemon owns the store, recovers unknown executions at startup and
//! records lifecycle audit entries. IPC with providers arrives in the
//! process-host phase; the control channel here is deliberately just
//! pid/status/stop files in the data directory.

use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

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

/// Runs the daemon in the foreground until a stop file appears or
/// Ctrl-C is received. Returns the status it published at startup.
///
/// # Errors
/// [`DaemonError`] on store/io failure or when already running.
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
    let status = DaemonStatus {
        running: true,
        pid: Some(std::process::id()),
        schema_version: store.schema_version()?,
        recovered_unknown,
        started_at_unix_ms: Some(started_at),
    };
    std::fs::write(
        paths.status_file(),
        serde_json::to_string(&status).unwrap_or_default(),
    )?;
    tracing::info!(
        pid = std::process::id(),
        recovered_unknown,
        "veytron daemon ready"
    );

    // Scheduler + workflow recovery: resume incomplete runs, then tick
    // when the next occurrence is due, on a 30 s clock-check wake, or
    // immediately when a wall/monotonic jump shows sleep/wake. Idle
    // CPU budget: no polling loop beyond the stop-file check.
    let automation = match crate::automation::Automation::open(
        &paths.db(),
        None,
        std::sync::Arc::new(veytron_runtime::DenyApprover),
    ) {
        Ok(automation) => Some(automation),
        Err(error) => {
            tracing::error!(
                error = %crate::terminal::sanitize_text(&error.to_string()),
                "automation unavailable; scheduler not running"
            );
            None
        }
    };
    if let Some(automation) = &automation {
        let resumed = automation.resume_incomplete().await;
        if resumed > 0 {
            tracing::info!(resumed, "resumed incomplete workflow runs");
        }
        let _ = automation.reconcile_occurrences();
        // Catch up missed occurrences from downtime right away.
        automation.tick(now_unix_ms()).await;
    }
    let mono_start = std::time::Instant::now();
    let mut last_wall_ms = now_unix_ms();
    let mut last_mono_ms = 0_i64;
    let mut last_tick = std::time::Instant::now();
    let mut last_checkpoint = std::time::Instant::now();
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
                if let Some(automation) = &automation {
                    let wall_ms = now_unix_ms();
                    let mono_ms = i64::try_from(mono_start.elapsed().as_millis()).unwrap_or(i64::MAX);
                    let jumped = veytron_runtime::clock_jump_ms(
                        last_wall_ms, last_mono_ms, wall_ms, mono_ms, 2_000,
                    );
                    last_wall_ms = wall_ms;
                    last_mono_ms = mono_ms;
                    let due = automation
                        .next_wake_ms()
                        .is_some_and(|next| next <= wall_ms);
                    if jumped.is_some() || due || last_tick.elapsed() >= Duration::from_secs(30) {
                        if let Some(jump) = jumped {
                            tracing::info!(jump_ms = jump, "clock jump detected; applying missed-run policies");
                        }
                        automation.tick(wall_ms).await;
                        last_tick = std::time::Instant::now();
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }

    store.append_audit("daemon.stopped", "daemon", "{}")?;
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
        if read_pid(&paths.pid_file()) == Some(child.id()) {
            return Ok(child.id());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(child.id())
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

/// Reports daemon status without requiring it to be running.
///
/// # Errors
/// [`DaemonError`] when the store cannot be opened for inspection.
pub fn status(paths: &DaemonPaths) -> Result<DaemonStatus, DaemonError> {
    let pid = read_pid(&paths.pid_file()).filter(|pid| process_alive(*pid));
    let published: Option<DaemonStatus> = std::fs::read_to_string(paths.status_file())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok());
    let schema_version = if paths.db().exists() {
        Store::open(&paths.db())?.schema_version()?
    } else {
        0
    };
    Ok(DaemonStatus {
        running: pid.is_some(),
        pid,
        schema_version,
        recovered_unknown: published.as_ref().map_or(0, |s| s.recovered_unknown),
        started_at_unix_ms: published.and_then(|s| s.started_at_unix_ms),
    })
}
