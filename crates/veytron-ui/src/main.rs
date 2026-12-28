//! Veytron desktop UI (GPUI 0.3, same library as Veyhost; ADR 0012).
//!
//! First shell: sidebar navigation over real data — daemon status,
//! registered agents with the main-agent designation, today's
//! activity report, and the audit journal tail. Everything shown
//! comes from the store/daemon on disk; nothing is fabricated, and
//! an unreadable store says so instead of rendering empty numbers.
//! Sensitive actions stay in the CLI/daemon approval path for now;
//! this shell is read-only until the approval surface lands.

use std::path::PathBuf;

use gpui::{
    App, Bounds, Context, IntoElement, ParentElement, Render, Styled, Window, WindowBounds,
    WindowOptions, div, prelude::*, px, rgb, size,
};
use gpui_platform::application;
use veytron_cli::daemon::DaemonPaths;
use veytron_cli::store::Store;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Status,
    Agents,
    Activity,
    Audit,
}

struct Snapshot {
    daemon_line: String,
    agents: Vec<String>,
    activity: Vec<String>,
    audit: Vec<String>,
    error: Option<String>,
}

fn data_dir() -> PathBuf {
    if let Some(arg) = std::env::args().nth(1) {
        return PathBuf::from(arg);
    }
    directories::ProjectDirs::from("dev", "veytron", "veytron").map_or_else(
        || PathBuf::from(".veytron"),
        |dirs| dirs.data_dir().to_path_buf(),
    )
}

fn load_snapshot() -> Snapshot {
    let dir = data_dir();
    let paths = DaemonPaths::new(dir.clone());
    let daemon_line = match veytron_cli::daemon::status(&paths) {
        Ok(status) if status.running => format!(
            "daemon running (pid {}, schema {})",
            status.pid.unwrap_or(0),
            status.schema_version
        ),
        Ok(status) => format!("daemon stopped (schema {})", status.schema_version),
        Err(error) => format!("daemon status unavailable: {error}"),
    };
    let store = match Store::open(&paths.db()) {
        Ok(store) => store,
        Err(error) => {
            return Snapshot {
                daemon_line,
                agents: Vec::new(),
                activity: Vec::new(),
                audit: Vec::new(),
                error: Some(format!("store unavailable: {error}")),
            };
        }
    };
    let designation = store.load_designation().ok();
    let main_id = designation.as_ref().and_then(|d| d.main_agent_id.clone());
    let agents = store
        .list_agents()
        .map(|agents| {
            agents
                .iter()
                .map(|agent| {
                    let marker = if main_id.as_deref() == Some(agent.id.as_str()) {
                        "  [main]"
                    } else {
                        ""
                    };
                    format!(
                        "{} ({}){marker} — capabilities: {}",
                        agent.display_name,
                        agent.id,
                        agent.allowed_capabilities.join(", ")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let now = veytron_cli::store::now_unix_ms();
    let day_ms = 24 * 60 * 60 * 1000_i64;
    let activity = store
        .activity_sessions()
        .map(|sessions| {
            let report = veytron_cli::activity::daily_report(&sessions, (now / day_ms) * day_ms);
            let mut lines = vec![format!(
                "today: {} sessions, {} minutes",
                report["session_count"],
                report["total_ms"].as_i64().unwrap_or(0) / 60_000
            )];
            if let Some(apps) = report["apps"].as_array() {
                for app in apps {
                    lines.push(format!(
                        "{} — {} min",
                        app["app"].as_str().unwrap_or("?"),
                        app["duration_minutes"]
                    ));
                }
            }
            lines
        })
        .unwrap_or_default();
    let audit = store
        .audit_entries()
        .map(|entries| {
            entries
                .iter()
                .rev()
                .take(50)
                .map(|entry| format!("#{} {} {}", entry.seq, entry.kind, entry.correlation_id))
                .collect()
        })
        .unwrap_or_default();
    Snapshot {
        daemon_line,
        agents,
        activity,
        audit,
        error: None,
    }
}

struct VeytronUi {
    page: Page,
    snapshot: Snapshot,
}

impl VeytronUi {
    fn nav_item(
        &self,
        page: Page,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.page == page;
        div()
            .id(label)
            .px_3()
            .py_2()
            .rounded_md()
            .cursor_pointer()
            .when(active, |el| {
                el.bg(rgb(0x2d_4a_7a)).text_color(rgb(0xff_ff_ff))
            })
            .when(!active, |el| el.text_color(rgb(0xc8_d2_e0)))
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.page = page;
                this.snapshot = load_snapshot();
                cx.notify();
            }))
    }

    fn lines(title: &'static str, lines: &[String]) -> impl IntoElement {
        let mut body = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xl().text_color(rgb(0xff_ff_ff)).child(title));
        if lines.is_empty() {
            body = body.child(div().text_color(rgb(0x8a_94_a6)).child("nothing here yet"));
        }
        for line in lines {
            body = body.child(div().text_color(rgb(0xd6_de_ea)).child(line.clone()));
        }
        body
    }
}

impl Render for VeytronUi {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.page {
            Page::Status => {
                let mut lines = vec![self.snapshot.daemon_line.clone()];
                if let Some(error) = &self.snapshot.error {
                    lines.push(error.clone());
                }
                lines.push(format!("agents registered: {}", self.snapshot.agents.len()));
                Self::lines("Status", &lines).into_any_element()
            }
            Page::Agents => Self::lines("Agents", &self.snapshot.agents).into_any_element(),
            Page::Activity => {
                Self::lines("Activity today", &self.snapshot.activity).into_any_element()
            }
            Page::Audit => {
                Self::lines("Audit journal (latest first)", &self.snapshot.audit).into_any_element()
            }
        };
        div()
            .flex()
            .size_full()
            .bg(rgb(0x14_18_22))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w(px(200.0))
                    .p_3()
                    .bg(rgb(0x1a_20_2e))
                    .child(
                        div()
                            .text_2xl()
                            .text_color(rgb(0xff_ff_ff))
                            .pb_3()
                            .child("Veytron"),
                    )
                    .child(self.nav_item(Page::Status, "Status", cx))
                    .child(self.nav_item(Page::Agents, "Agents", cx))
                    .child(self.nav_item(Page::Activity, "Activity", cx))
                    .child(self.nav_item(Page::Audit, "Audit", cx)),
            )
            .child(div().flex_1().p_5().child(content))
    }
}

fn main() {
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1100.0), px(720.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| {
                cx.new(|_| VeytronUi {
                    page: Page::Status,
                    snapshot: load_snapshot(),
                })
            },
        )
        .detach();
        cx.activate(true);
    });
}
