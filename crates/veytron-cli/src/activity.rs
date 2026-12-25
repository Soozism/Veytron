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

/// The focus source for this platform. Currently the explicit fallback
/// everywhere: no native source is implemented yet, and the label says
/// so instead of pretending otherwise.
#[must_use]
pub fn default_focus_source() -> FallbackFocusSource {
    FallbackFocusSource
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
        let mut source = default_focus_source();
        let observation = source.current_focus();
        assert_eq!(observation.app, None);
        assert!(observation.degraded.is_some());
    }
}
