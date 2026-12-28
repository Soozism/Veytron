//! Foreground-activity sessions (`activity.session.ended`).
//!
//! Privacy rules are structural, not conventional: window titles are
//! only retained when the user explicitly opts in (default off, and the
//! tracker does not even hold the title in memory otherwise), stored
//! sessions are purged after [`ACTIVITY_RETENTION_MS`], and a focus
//! source that cannot see the foreground app says so with an explicit
//! degraded label instead of fabricating activity.

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::events::NewEvent;
use crate::store::{LOCAL_DEVICE, LOCAL_OWNER, Store, StoreError};

/// Topic emitted when a foreground session ends.
pub const ACTIVITY_SESSION_ENDED_TOPIC: &str = "activity.session.ended";

/// Stored activity sessions are retained for 30 days.
pub const ACTIVITY_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// A finished foreground session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEnded {
    /// Application identifier (process/app name from the focus source).
    pub app: String,
    /// Window title, present only when title capture was opted in.
    pub title: Option<String>,
    /// Session start, unix milliseconds.
    pub started_at_ms: i64,
    /// Session end, unix milliseconds.
    pub ended_at_ms: i64,
    /// Session length in milliseconds (`ended - started`, floored at 0).
    pub duration_ms: i64,
}

struct CurrentSession {
    app: String,
    // Only ever populated when title capture is opted in.
    title: Option<String>,
    started_at_ms: i64,
}

/// Pure session tracker: feed it foreground observations, it emits a
/// [`SessionEnded`] whenever the foreground app changes.
pub struct SessionTracker {
    include_title: bool,
    current: Option<CurrentSession>,
}

impl SessionTracker {
    /// Tracker with title capture off unless `include_title` is set by
    /// an explicit user opt-in.
    #[must_use]
    pub fn new(include_title: bool) -> Self {
        Self {
            include_title,
            current: None,
        }
    }

    /// Whether window titles are captured.
    #[must_use]
    pub fn include_title(&self) -> bool {
        self.include_title
    }

    /// Observes the foreground app at `at_ms`. Returns the finished
    /// session when the app changed, otherwise `None`. A title change
    /// inside the same app updates the open session (opt-in only) and
    /// does not split it.
    pub fn observe(&mut self, app: &str, title: Option<&str>, at_ms: i64) -> Option<SessionEnded> {
        let kept_title = if self.include_title {
            title.map(str::to_owned)
        } else {
            None
        };
        match &mut self.current {
            Some(current) if current.app == app => {
                if kept_title.is_some() {
                    current.title = kept_title;
                }
                None
            }
            _ => {
                let finished = self.finish(at_ms);
                self.current = Some(CurrentSession {
                    app: app.to_owned(),
                    title: kept_title,
                    started_at_ms: at_ms,
                });
                finished
            }
        }
    }

    /// Ends the open session at `at_ms` (shutdown, idle, lock screen).
    pub fn finish(&mut self, at_ms: i64) -> Option<SessionEnded> {
        self.current.take().map(|current| SessionEnded {
            app: current.app,
            title: current.title,
            started_at_ms: current.started_at_ms,
            ended_at_ms: at_ms,
            duration_ms: (at_ms - current.started_at_ms).max(0),
        })
    }
}

/// Payload for an `activity.session.ended` event. The `title` key is
/// absent unless the session captured one under opt-in.
#[must_use]
pub fn session_ended_payload(session: &SessionEnded) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "app": session.app,
        "started_at_ms": session.started_at_ms,
        "ended_at_ms": session.ended_at_ms,
        "duration_ms": session.duration_ms,
    });
    if let (Some(title), Some(object)) = (&session.title, payload.as_object_mut()) {
        object.insert("title".to_owned(), serde_json::Value::String(title.clone()));
    }
    payload
}

/// Builds the durable event for a finished session.
#[must_use]
pub fn session_ended_event(
    session: &SessionEnded,
    event_id: String,
    publisher_id: String,
    publisher_epoch: String,
    publisher_seq: i64,
) -> NewEvent {
    NewEvent {
        event_id,
        topic: ACTIVITY_SESSION_ENDED_TOPIC.to_owned(),
        publisher_id,
        publisher_epoch,
        publisher_seq,
        occurred_at_ms: session.ended_at_ms,
        correlation_id: None,
        payload: session_ended_payload(session),
    }
}

/// One foreground observation from a platform source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusObservation {
    /// Foreground app, when the source can actually see it.
    pub app: Option<String>,
    /// Foreground window title, when visible. Callers must still apply
    /// the opt-in rule before retaining it.
    pub title: Option<String>,
    /// Stable label of the source that produced this observation.
    pub source_label: &'static str,
    /// Explicit degraded reason when the source cannot see the
    /// foreground app on this session; `None` only for a real reading.
    pub degraded: Option<String>,
}

/// A platform foreground-app source.
pub trait FocusSource {
    /// Reads the current foreground app.
    fn current_focus(&mut self) -> FocusObservation;
}

/// Fallback used where no native foreground source is available.
///
/// On Linux this is the honest default today: headless sessions expose
/// no foreground app at all, and Wayland compositors deliberately do
/// not let arbitrary clients enumerate other windows, so claiming an
/// app would be fabrication. The observation carries a degraded label
/// and no app, and activity tracking stays inactive until a real
/// per-desktop source (portal/compositor protocol) is wired in.
#[derive(Debug, Default)]
pub struct FallbackFocusSource;

impl FocusSource for FallbackFocusSource {
    fn current_focus(&mut self) -> FocusObservation {
        FocusObservation {
            app: None,
            title: None,
            source_label: "fallback",
            degraded: Some(
                "no foreground-app source on this session \
                 (headless or Wayland: foreground app is not observable); \
                 activity tracking inactive"
                    .to_owned(),
            ),
        }
    }
}

/// Real per-platform foreground source (#95):
/// - Windows: `GetForegroundWindow` + process image name.
/// - macOS: System Events frontmost application via `osascript`.
/// - Linux X11: `_NET_ACTIVE_WINDOW` via `xprop` (`WM_CLASS` + title).
/// - Linux Wayland/headless or missing tools: explicitly degraded,
///   never fabricated.
#[derive(Debug, Default)]
pub struct PlatformFocusSource;

impl FocusSource for PlatformFocusSource {
    fn current_focus(&mut self) -> FocusObservation {
        platform_focus()
    }
}

#[cfg(target_os = "linux")]
fn platform_focus() -> FocusObservation {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return FocusObservation {
            app: None,
            title: None,
            source_label: "linux-wayland",
            degraded: Some(
                "Wayland compositors do not expose the foreground app to                  arbitrary clients; activity tracking inactive on this session"
                    .to_owned(),
            ),
        };
    }
    if std::env::var_os("DISPLAY").is_none() {
        return FocusObservation {
            app: None,
            title: None,
            source_label: "linux-headless",
            degraded: Some(
                "headless session: no foreground app exists; activity tracking inactive".to_owned(),
            ),
        };
    }
    let root = run_capture("xprop", &["-root", "_NET_ACTIVE_WINDOW"]);
    let window = root.as_deref().and_then(|text| {
        text.split_whitespace()
            .last()
            .filter(|id| id.starts_with("0x"))
            .map(str::to_owned)
    });
    let Some(window) = window else {
        return FocusObservation {
            app: None,
            title: None,
            source_label: "linux-x11",
            degraded: Some(
                "xprop unavailable or no active X11 window; activity tracking inactive".to_owned(),
            ),
        };
    };
    let class = run_capture("xprop", &["-id", &window, "WM_CLASS"]);
    let app = class
        .as_deref()
        .and_then(|text| text.split('"').nth(3).map(str::to_owned));
    let title = run_capture("xprop", &["-id", &window, "_NET_WM_NAME"]).and_then(|text| {
        text.split_once("= ")
            .map(|(_, rest)| rest.trim().trim_matches('"').to_owned())
    });
    FocusObservation {
        degraded: app
            .is_none()
            .then(|| "active X11 window has no WM_CLASS; activity tracking inactive".to_owned()),
        app,
        title,
        source_label: "linux-x11",
    }
}

#[cfg(target_os = "macos")]
fn platform_focus() -> FocusObservation {
    let app = run_capture(
        "osascript",
        &[
            "-e",
            "tell application \"System Events\" to get name of first              application process whose frontmost is true",
        ],
    )
    .map(|text| text.trim().to_owned())
    .filter(|text| !text.is_empty());
    FocusObservation {
        degraded: app.is_none().then(|| {
            "frontmost application unavailable (osascript/permission);              activity tracking inactive"
                .to_owned()
        }),
        app,
        title: None,
        source_label: "macos-system-events",
    }
}

#[cfg(windows)]
#[allow(unsafe_code)] // GetForegroundWindow FFI, same class as host_windows
fn platform_focus() -> FocusObservation {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
    };
    // SAFETY: read-only window queries; handles closed below.
    unsafe {
        let window = GetForegroundWindow();
        if window.0.is_null() {
            return FocusObservation {
                app: None,
                title: None,
                source_label: "windows-foreground",
                degraded: Some("no foreground window".to_owned()),
            };
        }
        let mut title_buffer = [0_u16; 512];
        let title_len = GetWindowTextW(window, &mut title_buffer);
        let title =
            (title_len > 0).then(|| String::from_utf16_lossy(&title_buffer[..title_len as usize]));
        let mut pid = 0_u32;
        GetWindowThreadProcessId(window, Some(&mut pid));
        let mut app = None;
        if pid != 0
            && let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
        {
            let mut path_buffer = [0_u16; 1024];
            let mut path_len = path_buffer.len() as u32;
            if QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(path_buffer.as_mut_ptr()),
                &mut path_len,
            )
            .is_ok()
            {
                let path = String::from_utf16_lossy(&path_buffer[..path_len as usize]);
                app = path
                    .rsplit(['\\', '/'])
                    .next()
                    .map(|name| name.trim_end_matches(".exe").to_owned());
            }
            let _ = CloseHandle(process);
        }
        FocusObservation {
            degraded: app
                .is_none()
                .then(|| "foreground process name unavailable".to_owned()),
            app,
            title,
            source_label: "windows-foreground",
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn platform_focus() -> FocusObservation {
    FallbackFocusSource.current_focus()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_capture(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The focus source for this platform: real where the OS exposes
/// the foreground app, explicitly degraded where it does not.
#[must_use]
pub fn default_focus_source() -> PlatformFocusSource {
    PlatformFocusSource
}

/// Daily activity report over stored sessions: per-app totals for
/// sessions overlapping `[day_start_ms, day_start_ms + 24h)`.
#[must_use]
pub fn daily_report(sessions: &[SessionEnded], day_start_ms: i64) -> serde_json::Value {
    let day_end_ms = day_start_ms + 24 * 60 * 60 * 1000;
    let mut per_app: std::collections::BTreeMap<&str, i64> = std::collections::BTreeMap::new();
    let mut total = 0_i64;
    let mut count = 0_usize;
    for session in sessions {
        let start = session.started_at_ms.max(day_start_ms);
        let end = session.ended_at_ms.min(day_end_ms);
        if end > start {
            *per_app.entry(session.app.as_str()).or_insert(0) += end - start;
            total += end - start;
            count += 1;
        }
    }
    let mut apps: Vec<serde_json::Value> = per_app
        .into_iter()
        .map(|(app, ms)| {
            serde_json::json!({
                "app": app,
                "duration_ms": ms,
                "duration_minutes": ms / 60_000,
            })
        })
        .collect();
    apps.sort_by(|a, b| b["duration_ms"].as_i64().cmp(&a["duration_ms"].as_i64()));
    serde_json::json!({
        "day_start_ms": day_start_ms,
        "total_ms": total,
        "session_count": count,
        "apps": apps,
    })
}

impl Store {
    /// Stores one finished session. The title column stays `NULL`
    /// unless the session captured a title under opt-in.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn insert_activity_session(&self, session: &SessionEnded) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO activity_sessions(app, title, started_at_ms, ended_at_ms,
                duration_ms, owner_id, device_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                session.app,
                session.title,
                session.started_at_ms,
                session.ended_at_ms,
                session.duration_ms,
                LOCAL_OWNER,
                LOCAL_DEVICE,
            ],
        )?;
        Ok(())
    }

    /// All stored sessions, oldest first.
    ///
    /// # Errors
    /// [`StoreError`] on query failure.
    pub fn activity_sessions(&self) -> Result<Vec<SessionEnded>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT app, title, started_at_ms, ended_at_ms, duration_ms
             FROM activity_sessions ORDER BY ended_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SessionEnded {
                app: row.get(0)?,
                title: row.get(1)?,
                started_at_ms: row.get(2)?,
                ended_at_ms: row.get(3)?,
                duration_ms: row.get(4)?,
            })
        })?;
        let mut sessions = Vec::new();
        for row in rows {
            sessions.push(row?);
        }
        Ok(sessions)
    }

    /// Deletes sessions that ended before `cutoff_ms`. Returns the
    /// number deleted.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn purge_activity_sessions_before(&self, cutoff_ms: i64) -> Result<usize, StoreError> {
        let deleted = self.conn.execute(
            "DELETE FROM activity_sessions WHERE ended_at_ms < ?1",
            params![cutoff_ms],
        )?;
        Ok(deleted)
    }

    /// Retention purge relative to `now_ms`: sessions older than
    /// [`ACTIVITY_RETENTION_MS`] are deleted. Returns the number
    /// deleted.
    ///
    /// # Errors
    /// [`StoreError`] on write failure.
    pub fn purge_expired_activity_sessions(&self, now_ms: i64) -> Result<usize, StoreError> {
        self.purge_activity_sessions_before(now_ms - ACTIVITY_RETENTION_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_never_captured_by_default() {
        let mut tracker = SessionTracker::new(false);
        assert!(
            tracker
                .observe("editor", Some("secret-plan.md"), 1_000)
                .is_none()
        );
        let ended = tracker.observe("browser", Some("mail"), 4_500).unwrap();
        assert_eq!(ended.app, "editor");
        assert_eq!(ended.title, None);
        assert_eq!(ended.duration_ms, 3_500);
        let payload = session_ended_payload(&ended);
        assert!(payload.get("title").is_none());
    }

    #[test]
    fn title_captured_only_with_opt_in() {
        let mut tracker = SessionTracker::new(true);
        assert!(tracker.observe("editor", Some("notes.md"), 0).is_none());
        // Same app, new title: session continues, title updates.
        assert!(tracker.observe("editor", Some("plan.md"), 2_000).is_none());
        let ended = tracker.finish(5_000).unwrap();
        assert_eq!(ended.title.as_deref(), Some("plan.md"));
        assert_eq!(ended.duration_ms, 5_000);
        assert_eq!(session_ended_payload(&ended)["title"], "plan.md");
    }

    #[test]
    fn fallback_source_is_explicitly_degraded() {
        let mut source = FallbackFocusSource;
        let observation = source.current_focus();
        assert_eq!(observation.app, None);
        assert!(observation.degraded.is_some());
    }

    #[test]
    fn platform_source_never_fabricates() {
        // On this test machine (headless Linux) the source must say
        // degraded with no app; on a desktop it may report a real
        // app, but never an app together with a degraded label.
        let mut source = default_focus_source();
        let observation = source.current_focus();
        assert!(observation.app.is_none() || observation.degraded.is_none());
    }

    #[test]
    fn daily_report_clips_to_day() {
        let sessions = vec![
            SessionEnded {
                app: "editor".into(),
                title: None,
                started_at_ms: 0,
                ended_at_ms: 3_600_000,
                duration_ms: 3_600_000,
            },
            SessionEnded {
                app: "browser".into(),
                title: None,
                started_at_ms: 3_600_000,
                ended_at_ms: 5_400_000,
                duration_ms: 1_800_000,
            },
        ];
        let report = daily_report(&sessions, 0);
        assert_eq!(report["total_ms"], 5_400_000);
        assert_eq!(report["apps"][0]["app"], "editor");
        assert_eq!(report["session_count"], 2);
    }
}
