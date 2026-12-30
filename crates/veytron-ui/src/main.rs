//! Veytron desktop UI (GPUI 0.3, same library as Veyhost; ADR 0012).
//!
//! Chat with the designated main agent over the authenticated
//! daemon IPC (approvals relayed into a modal here), agents with
//! designation, workflows/schedules, today's activity, facts,
//! audit journal, and config. Everything shown comes from the
//! store/daemon on disk; nothing is fabricated.

use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};

use gpui::{
    App, Bounds, Context, FocusHandle, IntoElement, KeyDownEvent, ParentElement, Render, Styled,
    Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
};
use gpui_platform::application;
use veytron_cli::daemon::DaemonPaths;
use veytron_cli::store::Store;
use veytron_runtime::{ApprovalRequest, Approver};

// Semantic theme tokens: raw values live only here; feature code
// references roles (design-system skill).
mod theme {
    use std::sync::atomic::{AtomicBool, Ordering};

    use gpui::{Rgba, rgb};

    static LIGHT: AtomicBool = AtomicBool::new(false);

    pub fn set_light(light: bool) {
        LIGHT.store(light, Ordering::Relaxed);
    }

    pub fn is_light() -> bool {
        LIGHT.load(Ordering::Relaxed)
    }

    fn pick(dark: u32, light: u32) -> Rgba {
        rgb(if is_light() { light } else { dark })
    }
    pub fn canvas() -> Rgba {
        pick(0x0a_0a_0b, 0xf7_f7_f8)
    }
    pub fn sidebar() -> Rgba {
        pick(0x10_10_12, 0xef_ef_f1)
    }
    pub fn surface() -> Rgba {
        pick(0x12_12_14, 0xff_ff_ff)
    }
    pub fn raised() -> Rgba {
        pick(0x16_16_18, 0xff_ff_ff)
    }
    pub fn selection() -> Rgba {
        pick(0x1c_1c_1f, 0xe8_e8_ec)
    }
    pub fn hover() -> Rgba {
        pick(0x1e_1e_21, 0xe2_e2_e8)
    }
    pub fn border() -> Rgba {
        pick(0x22_22_26, 0xdc_dc_e2)
    }
    pub fn border_strong() -> Rgba {
        pick(0x2a_2a_2e, 0xc9_c9_d2)
    }
    pub fn text() -> Rgba {
        pick(0xec_ec_ec, 0x1c_1c_1f)
    }
    pub fn text_strong() -> Rgba {
        pick(0xff_ff_ff, 0x0a_0a_0b)
    }
    pub fn muted() -> Rgba {
        pick(0x8e_8e_93, 0x6b_6b_72)
    }
    pub fn faint() -> Rgba {
        pick(0x6b_6b_72, 0x9a_9a_a2)
    }
    pub fn secondary() -> Rgba {
        pick(0xa1_a1_aa, 0x4a_4a_52)
    }
    pub fn body() -> Rgba {
        pick(0xd4_d4_d8, 0x2c_2c_31)
    }
    pub fn accent() -> Rgba {
        pick(0xe8_b3_4b, 0xb5_7f_1e)
    }
    pub fn on_accent() -> Rgba {
        pick(0x1a_14_05, 0xff_ff_ff)
    }
    pub fn accent_border() -> Rgba {
        pick(0x5a_4a_22, 0xd9_b9_6a)
    }
    pub fn success() -> Rgba {
        pick(0x4c_de_80, 0x1e_9e_4f)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Chat,
    Tools,
    Status,
    Agents,
    Workflows,
    Activity,
    Facts,
    Audit,
    Settings,
}

#[derive(Default)]
struct Snapshot {
    daemon_line: String,
    daemon_running: bool,
    agents: Vec<(String, String, String, Vec<String>, bool)>,
    workflows: Vec<String>,
    workflow_defs: Vec<veytron_runtime::WorkflowDefinition>,
    activity: Vec<String>,
    activity_bars: Vec<(String, f32)>,
    facts: Vec<String>,
    audit: Vec<String>,
    settings: Vec<String>,
    tools: Vec<(String, String, String, String, String)>,
    mcp: Vec<String>,
    instances: Vec<String>,
    policy: Vec<String>,
    error: Option<String>,
}

fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("VEYTRON_DATA_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(arg) = std::env::args().nth(1).filter(|arg| !arg.starts_with("--")) {
        return PathBuf::from(arg);
    }
    directories::ProjectDirs::from("dev", "veytron", "veytron").map_or_else(
        || PathBuf::from(".veytron"),
        |dirs| dirs.data_dir().to_path_buf(),
    )
}

#[allow(clippy::too_many_lines)]
fn load_snapshot() -> Snapshot {
    let paths = DaemonPaths::new(data_dir());
    let (daemon_line, daemon_running) = match veytron_cli::daemon::status(&paths) {
        Ok(status) if status.running => (
            format!(
                "daemon running (pid {}, schema {})",
                status.pid.unwrap_or(0),
                status.schema_version
            ),
            true,
        ),
        Ok(status) => (
            format!("daemon stopped (schema {})", status.schema_version),
            false,
        ),
        Err(error) => (format!("daemon status unavailable: {error}"), false),
    };
    let mut snapshot = Snapshot {
        daemon_line,
        daemon_running,
        ..Default::default()
    };
    let store = match Store::open(&paths.db()) {
        Ok(store) => store,
        Err(error) => {
            snapshot.error = Some(format!("store unavailable: {error}"));
            return snapshot;
        }
    };
    let main_id = store.load_designation().ok().and_then(|d| d.main_agent_id);
    snapshot.agents = store
        .list_agents()
        .map(|agents| {
            agents
                .iter()
                .map(|agent| {
                    (
                        agent.id.clone(),
                        agent.display_name.clone(),
                        format!("{:?}", agent.kind),
                        agent.allowed_capabilities.clone(),
                        main_id.as_deref() == Some(agent.id.as_str()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if let Ok(workflows) = store.list_workflows() {
        snapshot.workflow_defs = workflows.iter().map(|w| w.definition.clone()).collect();
        snapshot.workflows = workflows
            .iter()
            .map(|w| format!("workflow {}", w.definition.id))
            .collect();
    }
    if let Ok(schedules) = store.list_schedules() {
        for schedule in schedules {
            snapshot
                .workflows
                .push(format!("schedule {} -> {:?}", schedule.id, schedule.target));
        }
    }
    let now = veytron_cli::store::now_unix_ms();
    let day_ms = 24 * 60 * 60 * 1000_i64;
    if let Ok(sessions) = store.activity_sessions() {
        let report = veytron_cli::activity::daily_report(&sessions, (now / day_ms) * day_ms);
        snapshot.activity.push(format!(
            "today: {} sessions, {} minutes",
            report["session_count"],
            report["total_ms"].as_i64().unwrap_or(0) / 60_000
        ));
        if let Some(apps) = report["apps"].as_array() {
            let max = apps
                .iter()
                .filter_map(|a| a["duration_ms"].as_i64())
                .max()
                .unwrap_or(1)
                .max(1);
            for app in apps {
                let ms = app["duration_ms"].as_i64().unwrap_or(0);
                snapshot.activity.push(format!(
                    "{} — {} min",
                    app["app"].as_str().unwrap_or("?"),
                    app["duration_minutes"]
                ));
                #[allow(clippy::cast_precision_loss)]
                snapshot.activity_bars.push((
                    app["app"].as_str().unwrap_or("?").to_owned(),
                    ms as f32 / max as f32,
                ));
            }
        }
    }
    snapshot.facts = store
        .list_facts("shared", None)
        .map(|facts| {
            facts
                .iter()
                .map(|fact| {
                    format!(
                        "{} {} {} [{}]",
                        fact.subject, fact.predicate, fact.object, fact.status
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    snapshot.audit = store
        .audit_entries()
        .map(|entries| {
            entries
                .iter()
                .rev()
                .take(80)
                .map(|entry| format!("#{} {}", entry.seq, entry.kind))
                .collect()
        })
        .unwrap_or_default();
    if let Ok(registry) = store.load_registry() {
        snapshot.tools = registry
            .snapshot()
            .all_offers()
            .map(|offer| {
                (
                    offer.descriptor.id.as_str().to_owned(),
                    offer.descriptor.title.clone(),
                    offer.provider_id.as_str().to_owned(),
                    format!("{:?}", offer.trust_tier),
                    format!("{:?}", offer.health),
                )
            })
            .collect();
    }
    if let Ok(servers) = store.mcp_servers() {
        for server in servers {
            snapshot
                .mcp
                .push(format!("{} — {}", server.server_id, server.argv.join(" ")));
        }
    }
    if let Ok(servers) = store.remote_mcp_servers() {
        for server in servers {
            snapshot
                .mcp
                .push(format!("{} — {} (remote)", server.server_id, server.url));
        }
    }
    if let Ok(instances) = store.list_instances() {
        snapshot.instances = instances
            .iter()
            .map(|instance| {
                format!(
                    "{} — {} [{}] trigger {:?} runs {} state {}",
                    instance.instance_id,
                    instance.workflow_id,
                    instance.status,
                    instance.trigger,
                    instance.run_count,
                    instance.state
                )
            })
            .collect();
    }
    if let Ok(policy) = store.load_policy() {
        snapshot.policy = policy
            .rules()
            .iter()
            .map(|rule| {
                format!(
                    "{} / {:?} = {:?}",
                    rule.capability_id, rule.principal, rule.decision
                )
            })
            .collect();
    }
    if let Ok(config) = veytron_cli::config::Config::load(&paths.data_dir) {
        snapshot.settings = veytron_cli::config::CONFIG_KEYS
            .iter()
            .map(|key| {
                format!(
                    "{} = {} — {}",
                    key.name,
                    config.get(key.name),
                    key.description
                )
            })
            .collect();
    }
    snapshot
}

/// Approval bridge: the IPC thread blocks here while the UI shows
/// the modal; the user's click releases it.
#[derive(Default)]
struct ApprovalBridge {
    pending: Mutex<Option<(String, Option<bool>)>>,
    ready: Condvar,
}

struct UiApprover {
    bridge: Arc<ApprovalBridge>,
}

impl Approver for UiApprover {
    fn approve(&self, request: &ApprovalRequest) -> bool {
        let summary = format!(
            "{} via {} ({})\n{}",
            request.capability_id, request.provider_id, request.side_effect, request.input_summary
        );
        let mut guard = self
            .bridge
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some((summary, None));
        loop {
            if let Some((_, Some(decision))) = &*guard {
                let decision = *decision;
                *guard = None;
                return decision;
            }
            let (next, timeout) = self
                .bridge
                .ready
                .wait_timeout(guard, std::time::Duration::from_secs(110))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next;
            if timeout.timed_out() {
                *guard = None;
                return false;
            }
        }
    }
}

fn decide(bridge: &ApprovalBridge, decision: bool) {
    let mut guard = bridge
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, slot)) = &mut *guard {
        *slot = Some(decision);
    }
    bridge.ready.notify_all();
}

fn run_agent_task(task: &str, bridge: Arc<ApprovalBridge>) -> String {
    let paths = DaemonPaths::new(data_dir());
    if veytron_cli::daemon::status(&paths).map_or(true, |s| !s.running)
        && let Err(error) = veytron_cli::daemon::start(&paths)
    {
        return format!("could not start daemon: {error}");
    }
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => return format!("runtime error: {error}"),
    };
    runtime.block_on(async move {
        let approver: Arc<dyn Approver> = Arc::new(UiApprover { bridge });
        let mut client = match veytron_cli::ipc::IpcClient::connect(&paths, true, approver).await {
            Ok(client) => client,
            Err(error) => return format!("daemon connection failed: {error}"),
        };
        match client
            .request("agent.run", serde_json::json!({"task": task}))
            .await
        {
            Ok(output) => output["text"]
                .as_str()
                .map_or_else(|| output.to_string(), str::to_owned),
            Err(error) => format!("agent run failed: {error}"),
        }
    })
}

fn designate(agent_id: &str) -> String {
    let paths = DaemonPaths::new(data_dir());
    let store = match Store::open(&paths.db()) {
        Ok(store) => Arc::new(Mutex::new(store)),
        Err(error) => return format!("store unavailable: {error}"),
    };
    let service = veytron_cli::agent_host::AgentService::new(store);
    match service.designate(&veytron_core::Principal::user(), true, Some(agent_id), None) {
        Ok(_) => format!("{agent_id} is now the main agent"),
        Err(error) => format!("designation refused: {error}"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FormKind {
    McpRegister,
    RemoteMcp,
    ToolInstall,
    AgentJson,
    ModelJson,
    FactAdd,
    SettingSet,
}

impl FormKind {
    fn title(self) -> &'static str {
        match self {
            Self::McpRegister => "Connect MCP server",
            Self::RemoteMcp => "Connect remote MCP",
            Self::ToolInstall => "Install tool package",
            Self::AgentJson => "Register agent from JSON file",
            Self::ModelJson => "Register model provider from JSON file",
            Self::FactAdd => "Add shared fact",
            Self::SettingSet => "Change setting",
        }
    }
    fn fields(self) -> &'static [&'static str] {
        match self {
            Self::McpRegister => &["server id", "command (e.g. npx -y @scope/server)"],
            Self::RemoteMcp => &["server id", "https url"],
            Self::ToolInstall => &["package directory", "public key (hex)"],
            Self::AgentJson | Self::ModelJson => &["json file path"],
            Self::FactAdd => &["subject", "predicate", "object"],
            Self::SettingSet => &["key", "value"],
        }
    }
}

fn reauth_ok(reason: &str) -> Result<(), String> {
    use veytron_runtime::Reauthenticator as _;
    let authenticator = veytron_cli::reauth::OsReauthenticator::new();
    authenticator
        .reauthenticate(reason)
        .map(|_| ())
        .map_err(|error| format!("OS re-authentication refused: {error}"))
}

#[allow(clippy::too_many_lines)]
fn submit_form(kind: FormKind, values: &[String]) -> String {
    let paths = DaemonPaths::new(data_dir());
    let mut store = match Store::open(&paths.db()) {
        Ok(store) => store,
        Err(error) => return format!("store unavailable: {error}"),
    };
    let get = |index: usize| {
        values
            .get(index)
            .map_or("", String::as_str)
            .trim()
            .to_owned()
    };
    match kind {
        FormKind::McpRegister => {
            if let Err(error) = reauth_ok("register MCP server") {
                return error;
            }
            let argv: Vec<String> = get(1).split_whitespace().map(str::to_owned).collect();
            if get(0).is_empty() || argv.is_empty() {
                return "server id and command are required".into();
            }
            let record = veytron_cli::store::McpServerRecord {
                server_id: get(0),
                argv,
                schemes: Vec::new(),
                path_grants: Vec::new(),
                secret_env: Vec::new(),
                sampling_max_tokens: None,
                sampling_local_only: false,
                sampling_max_requests: None,
                sampling_max_cost_micros: None,
            };
            match store.register_mcp_server_with_audit(&record, "{\"source\":\"ui\"}") {
                Ok(()) => format!("MCP server {} registered", record.server_id),
                Err(error) => format!("registration failed: {error}"),
            }
        }
        FormKind::RemoteMcp => {
            if let Err(error) = reauth_ok("register remote MCP server") {
                return error;
            }
            let record = veytron_cli::store::RemoteMcpRecord {
                server_id: get(0),
                url: get(1),
                authorization_endpoint: None,
                token_endpoint: None,
                client_id: None,
            };
            match store.register_remote_mcp_with_audit(&record, "{\"source\":\"ui\"}") {
                Ok(()) => format!("remote MCP {} registered", record.server_id),
                Err(error) => format!("registration failed: {error}"),
            }
        }
        FormKind::ToolInstall => {
            if let Err(error) = reauth_ok("install tool package") {
                return error;
            }
            match veytron_cli::native_tool::install_package(
                &mut store,
                &paths.data_dir,
                std::path::Path::new(&get(0)),
                &get(1),
            ) {
                Ok(value) => format!("tool installed: {value}"),
                Err(error) => format!("install failed: {error}"),
            }
        }
        FormKind::AgentJson => {
            if let Err(error) = reauth_ok("register agent") {
                return error;
            }
            let text = match std::fs::read_to_string(get(0)) {
                Ok(text) => text,
                Err(error) => return format!("cannot read file: {error}"),
            };
            let manifest: veytron_runtime::AgentManifest =
                match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
                    Ok(manifest) => manifest,
                    Err(error) => return format!("invalid agent json: {error}"),
                };
            let grants: Vec<_> = manifest
                .allowed_capabilities
                .iter()
                .filter_map(|cap| {
                    veytron_core::CapabilityId::parse(cap)
                        .ok()
                        .map(|id| (id, veytron_core::PrincipalKind::Agent))
                })
                .collect();
            match store.register_agent_with_grants(
                &manifest,
                &grants,
                "agent_registered",
                "{\"source\":\"ui\"}",
            ) {
                Ok(()) => format!("agent {} registered", manifest.id),
                Err(error) => format!("registration failed: {error}"),
            }
        }
        FormKind::ModelJson => {
            if let Err(error) = reauth_ok("register model provider") {
                return error;
            }
            let text = match std::fs::read_to_string(get(0)) {
                Ok(text) => text,
                Err(error) => return format!("cannot read file: {error}"),
            };
            let config: veytron_runtime::ModelProviderConfig =
                match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
                    Ok(config) => config,
                    Err(error) => return format!("invalid model json: {error}"),
                };
            let grants: Vec<_> = ["llm.chat"]
                .iter()
                .filter_map(|cap| {
                    veytron_core::CapabilityId::parse(cap)
                        .ok()
                        .map(|id| (id, veytron_core::PrincipalKind::Agent))
                })
                .collect();
            match store.register_model_with_grants(
                &config,
                &grants,
                "model_registered",
                "{\"source\":\"ui\"}",
            ) {
                Ok(()) => format!("model provider {} registered", config.id),
                Err(error) => format!("registration failed: {error}"),
            }
        }
        FormKind::FactAdd => match store.record_fact(
            &get(0),
            &get(1),
            &get(2),
            "ui",
            "user",
            None,
            Some("shared"),
            false,
        ) {
            Ok(_) => "fact added".into(),
            Err(error) => format!("fact failed: {error}"),
        },
        FormKind::SettingSet => {
            let mut config = match veytron_cli::config::Config::load(&paths.data_dir) {
                Ok(config) => config,
                Err(error) => return format!("config unavailable: {error}"),
            };
            match config.set(&get(0), &get(1)) {
                Ok(_) => format!("{} updated", get(0)),
                Err(error) => format!("setting refused: {error}"),
            }
        }
    }
}

struct VeytronUi {
    page: Page,
    snapshot: Snapshot,
    focus: FocusHandle,
    input: String,
    chat: Vec<(bool, String)>,
    busy: bool,
    bridge: Arc<ApprovalBridge>,
    notice: Option<String>,
    form: Option<(FormKind, Vec<String>, usize)>,
}

impl VeytronUi {
    fn send_chat(&mut self, cx: &mut Context<Self>) {
        let task = self.input.trim().to_owned();
        if task.is_empty() || self.busy {
            return;
        }
        self.input.clear();
        self.chat.push((true, task.clone()));
        self.busy = true;
        let bridge = Arc::clone(&self.bridge);
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let _ = tx.send(run_agent_task(&task, bridge));
        });
        cx.spawn(async move |this, cx| {
            loop {
                match rx.try_recv() {
                    Ok(reply) => {
                        let _ = this.update(cx, |ui, cx| {
                            ui.chat.push((false, reply));
                            ui.busy = false;
                            ui.snapshot = load_snapshot();
                            cx.notify();
                        });
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(150))
                            .await;
                        let _ = this.update(cx, |_, cx| cx.notify());
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if let Some((_, values, focused)) = &mut self.form {
            match event.keystroke.key.as_str() {
                "backspace" => {
                    if let Some(value) = values.get_mut(*focused) {
                        value.pop();
                    }
                }
                "tab" => {
                    *focused = (*focused + 1) % values.len().max(1);
                }
                "space" => {
                    if let Some(value) = values.get_mut(*focused) {
                        value.push(' ');
                    }
                }
                _ => {
                    if let Some(text) = &event.keystroke.key_char
                        && !event.keystroke.modifiers.control
                        && !event.keystroke.modifiers.platform
                        && let Some(value) = values.get_mut(*focused)
                    {
                        value.push_str(text);
                    }
                }
            }
            cx.notify();
            return;
        }
        if self.page != Page::Chat {
            return;
        }
        match event.keystroke.key.as_str() {
            "enter" => self.send_chat(cx),
            "backspace" => {
                self.input.pop();
                cx.notify();
            }
            "space" => {
                self.input.push(' ');
                cx.notify();
            }
            _ => {
                if let Some(text) = &event.keystroke.key_char
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.platform
                {
                    self.input.push_str(text);
                    cx.notify();
                }
            }
        }
    }

    fn nav_item(
        &self,
        page: Page,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.page == page;
        let icon = match page {
            Page::Chat => "\u{25d0}",
            Page::Tools => "\u{2692}",
            Page::Agents => "\u{25ce}",
            Page::Workflows => "\u{29c9}",
            Page::Status => "\u{25c9}",
            Page::Activity => "\u{25a6}",
            Page::Facts => "\u{2726}",
            Page::Audit => "\u{2630}",
            Page::Settings => "\u{2699}",
        };
        div()
            .id(label)
            .flex()
            .items_center()
            .gap_3()
            .px_3()
            .py_2()
            .rounded_md()
            .cursor_pointer()
            .hover(|el| el.bg(theme::hover()))
            .when(active, |el| {
                el.bg(theme::selection()).text_color(theme::text_strong())
            })
            .when(!active, |el| el.text_color(theme::secondary()))
            .child(
                div()
                    .w(px(18.0))
                    .flex()
                    .justify_center()
                    .text_color(if active {
                        theme::accent()
                    } else {
                        theme::faint()
                    })
                    .child(icon),
            )
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.page = page;
                this.snapshot = load_snapshot();
                cx.notify();
            }))
    }

    fn button(
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px_3()
            .py_2()
            .rounded_md()
            .cursor_pointer()
            .bg(theme::accent())
            .text_color(theme::on_accent())
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
    }

    fn workflow_canvas(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let mut body = div().flex().flex_col().gap_2().child(
            div()
                .text_xl()
                .text_color(theme::text_strong())
                .child("Workflows"),
        );
        if self.snapshot.workflow_defs.is_empty() {
            body = body.child(
                div()
                    .text_color(theme::muted())
                    .child("No workflows registered yet. Schedules:"),
            );
            for line in &self.snapshot.workflows {
                body = body.child(div().text_color(theme::body()).child(line.clone()));
            }
            return body;
        }
        for definition in &self.snapshot.workflow_defs {
            body = body.child(
                div()
                    .text_lg()
                    .text_color(theme::text_strong())
                    .child(format!("{} ({})", definition.title, definition.id)),
            );
            let total = definition.steps.len();
            for (index, step) in definition.steps.iter().enumerate() {
                let (kind, detail, color) = match &step.body {
                    veytron_runtime::StepBody::Capability { capability_id, .. } => (
                        "capability",
                        capability_id.as_str().to_owned(),
                        0xe8_b3_4b_u32,
                    ),
                    veytron_runtime::StepBody::Condition {
                        reference, skip_to, ..
                    } => (
                        "condition",
                        format!("{reference} -> {}", skip_to.as_deref().unwrap_or("end")),
                        0x8a_6d_3b,
                    ),
                    veytron_runtime::StepBody::Delay { delay_ms } => {
                        ("delay", format!("{delay_ms} ms"), 0x2e_2e_33)
                    }
                    veytron_runtime::StepBody::WaitEvent { topic, .. } => {
                        ("wait event", topic.clone(), 0x2e_2e_33)
                    }
                    veytron_runtime::StepBody::Agent { agent, .. } => {
                        ("agent", agent.clone(), 0x5b_4a_8a)
                    }
                };
                body = body.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .w(px(34.0))
                                .h(px(34.0))
                                .rounded_full()
                                .bg(rgb(color))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(theme::text_strong())
                                .child(format!("{}", index + 1)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .bg(theme::raised())
                                .child(
                                    div()
                                        .text_color(theme::text_strong())
                                        .child(format!("{} \u{b7} {kind}", step.id)),
                                )
                                .child(div().text_color(theme::muted()).child(detail)),
                        ),
                );
                if index + 1 < total {
                    body = body.child(
                        div()
                            .ml(px(16.0))
                            .w(px(2.0))
                            .h(px(22.0))
                            .bg(theme::border_strong()),
                    );
                }
            }
        }
        body
    }

    fn lines(title: &'static str, lines: &[String]) -> impl IntoElement {
        let mut card = div()
            .flex()
            .flex_col()
            .rounded_2xl()
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .overflow_hidden();
        if lines.is_empty() {
            card = card.child(
                div()
                    .px_4()
                    .py_3()
                    .text_color(theme::muted())
                    .child("nothing here yet"),
            );
        }
        for (index, line) in lines.iter().enumerate() {
            card = card.child(
                div()
                    .px_4()
                    .py_3()
                    .when(index > 0, |el| el.border_t_1().border_color(theme::hover()))
                    .text_color(theme::body())
                    .child(line.clone()),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_xl()
                    .text_color(theme::text_strong())
                    .child(title),
            )
            .child(card)
    }

    fn chip(id: &'static str, label: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id(id)
            .px_3()
            .py_2()
            .rounded_full()
            .cursor_pointer()
            .bg(rgb(0x0014_1416))
            .border_1()
            .border_color(theme::border_strong())
            .text_sm()
            .text_color(theme::body())
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                label.clone_into(&mut this.input);
                cx.notify();
            }))
    }

    #[allow(clippy::too_many_lines)]
    fn chat_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut messages = div().flex().flex_col().gap_4().flex_1();
        if self.chat.is_empty() {
            messages = messages.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .pt_24()
                    .child(
                        div()
                            .text_3xl()
                            .text_color(theme::text_strong())
                            .child("What should the main agent do?"),
                    )
                    .child(
                        div()
                            .text_color(theme::muted())
                            .child("Approvals appear here before anything sensitive runs."),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .pt_4()
                            .child(Self::chip("chip-1", "Summarize my day", cx))
                            .child(Self::chip("chip-2", "What is running?", cx))
                            .child(Self::chip("chip-3", "Plan tomorrow", cx)),
                    ),
            );
        }
        for (mine, text) in &self.chat {
            messages = messages.child(
                div().flex().when(*mine, gpui::Styled::justify_end).child(
                    div()
                        .max_w(px(620.0))
                        .px_4()
                        .py_3()
                        .rounded_2xl()
                        .when(*mine, |el| {
                            el.bg(theme::selection())
                                .border_1()
                                .border_color(theme::border_strong())
                        })
                        .text_color(theme::text())
                        .child(text.clone()),
                ),
            );
        }
        if self.busy {
            messages = messages.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(8.0))
                            .h(px(8.0))
                            .rounded_full()
                            .bg(theme::accent()),
                    )
                    .child(div().text_color(theme::muted()).child("working\u{2026}")),
            );
        }
        div().flex().justify_center().size_full().child(
            div()
                .flex()
                .flex_col()
                .w(px(700.0))
                .size_full()
                .gap_3()
                .child(messages)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_3()
                        .rounded_2xl()
                        .bg(theme::raised())
                        .border_1()
                        .border_color(theme::border_strong())
                        .child(
                            div()
                                .id("chat-input")
                                .track_focus(&self.focus)
                                .px_2()
                                .py_1()
                                .text_color(if self.input.is_empty() {
                                    theme::faint()
                                } else {
                                    theme::text_strong()
                                })
                                .child(if self.input.is_empty() {
                                    "Ask the main agent\u{2026}".to_owned()
                                } else {
                                    self.input.clone()
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .px_2()
                                        .py_1()
                                        .rounded_full()
                                        .bg(theme::selection())
                                        .border_1()
                                        .border_color(theme::border_strong())
                                        .text_xs()
                                        .text_color(theme::secondary())
                                        .child("main agent"),
                                )
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::faint())
                                        .child("Enter to send"),
                                )
                                .child(Self::button("send", "Send", cx, |this, cx| {
                                    this.send_chat(cx);
                                })),
                        ),
                ),
        )
    }

    fn open_form_button(
        id: &'static str,
        label: &'static str,
        kind: FormKind,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px_3()
            .py_2()
            .rounded_full()
            .cursor_pointer()
            .bg(theme::selection())
            .border_1()
            .border_color(theme::border_strong())
            .text_sm()
            .text_color(theme::body())
            .hover(|el| el.bg(theme::hover()))
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.form = Some((kind, vec![String::new(); kind.fields().len()], 0));
                cx.notify();
            }))
    }

    fn form_panel(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (kind, values, focused) = self.form.clone()?;
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_3()
            .w(px(560.0))
            .p_5()
            .rounded_2xl()
            .bg(theme::raised())
            .border_1()
            .border_color(theme::border_strong())
            .child(
                div()
                    .text_lg()
                    .text_color(theme::text_strong())
                    .child(kind.title()),
            );
        for (index, label) in kind.fields().iter().enumerate() {
            let value = values.get(index).cloned().unwrap_or_default();
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().text_color(theme::faint()).child(*label))
                    .child(
                        div()
                            .id(format!("form-field-{index}"))
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(theme::surface())
                            .border_1()
                            .border_color(if index == focused {
                                theme::accent()
                            } else {
                                theme::border_strong()
                            })
                            .text_color(if value.is_empty() {
                                theme::faint()
                            } else {
                                theme::text_strong()
                            })
                            .child(if value.is_empty() {
                                label.to_string()
                            } else {
                                value
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some((_, _, focused)) = &mut this.form {
                                    *focused = index;
                                }
                                cx.notify();
                            })),
                    ),
            );
        }
        panel = panel.child(
            div()
                .flex()
                .gap_2()
                .justify_end()
                .child(Self::button("form-cancel", "Cancel", cx, |this, cx| {
                    this.form = None;
                    cx.notify();
                }))
                .child(Self::button("form-submit", "Submit", cx, |this, cx| {
                    if let Some((kind, values, _)) = this.form.take() {
                        this.notice = Some(submit_form(kind, &values));
                        this.snapshot = load_snapshot();
                    }
                    cx.notify();
                })),
        );
        Some(
            div()
                .absolute()
                .inset_0()
                .bg(gpui::rgba(0x0000_0099))
                .flex()
                .items_center()
                .justify_center()
                .child(panel),
        )
    }

    fn approval_modal(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let summary = {
            let guard = self
                .bridge
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &*guard {
                Some((summary, None)) => summary.clone(),
                _ => return None,
            }
        };
        Some(
            div()
                .absolute()
                .inset_0()
                .bg(gpui::rgba(0x0000_0099))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .w(px(520.0))
                        .p_5()
                        .rounded_lg()
                        .bg(theme::raised())
                        .border_1()
                        .border_color(theme::border_strong())
                        .child(
                            div()
                                .text_xl()
                                .text_color(theme::text_strong())
                                .child("Approval required"),
                        )
                        .child(div().text_color(theme::body()).child(summary))
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(Self::button("approve", "Approve", cx, |this, cx| {
                                    decide(&this.bridge, true);
                                    cx.notify();
                                }))
                                .child(Self::button("deny", "Deny", cx, |this, cx| {
                                    decide(&this.bridge, false);
                                    cx.notify();
                                })),
                        ),
                ),
        )
    }
}

impl Render for VeytronUi {
    #[allow(clippy::too_many_lines)]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.page {
            Page::Chat => self.chat_page(cx).into_any_element(),
            Page::Status => {
                let running = self.snapshot.daemon_running;
                let stat = |label: &'static str, value: String| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .flex_1()
                        .p_4()
                        .rounded_2xl()
                        .bg(theme::surface())
                        .border_1()
                        .border_color(theme::border())
                        .child(div().text_xs().text_color(theme::faint()).child(label))
                        .child(
                            div()
                                .text_2xl()
                                .text_color(theme::text_strong())
                                .child(value),
                        )
                };
                let mut body = div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .text_xl()
                            .text_color(theme::text_strong())
                            .child("Status"),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .child(stat(
                                "DAEMON",
                                if running { "Running" } else { "Stopped" }.to_owned(),
                            ))
                            .child(stat("AGENTS", format!("{}", self.snapshot.agents.len())))
                            .child(stat(
                                "WORKFLOWS",
                                format!("{}", self.snapshot.workflow_defs.len()),
                            ))
                            .child(stat(
                                "AUDIT ENTRIES",
                                format!("{}", self.snapshot.audit.len()),
                            )),
                    )
                    .child(Self::lines("Details", &{
                        let mut lines = vec![self.snapshot.daemon_line.clone()];
                        if let Some(error) = &self.snapshot.error {
                            lines.push(error.clone());
                        }
                        if let Some(notice) = &self.notice {
                            lines.push(notice.clone());
                        }
                        lines
                    }));
                body = body.child(div().flex().child(if running {
                    Self::button("daemon-stop", "Stop daemon", cx, |this, cx| {
                        let paths = DaemonPaths::new(data_dir());
                        this.notice = Some(match veytron_cli::daemon::stop(&paths) {
                            Ok(()) => "daemon stopped".into(),
                            Err(error) => format!("stop failed: {error}"),
                        });
                        this.snapshot = load_snapshot();
                        cx.notify();
                    })
                    .into_any_element()
                } else {
                    Self::button("daemon-start", "Start daemon", cx, |this, cx| {
                        let paths = DaemonPaths::new(data_dir());
                        this.notice = Some(match veytron_cli::daemon::start(&paths) {
                            Ok(pid) => format!("daemon started (pid {pid})"),
                            Err(error) => format!("start failed: {error}"),
                        });
                        this.snapshot = load_snapshot();
                        cx.notify();
                    })
                    .into_any_element()
                }));
                body.into_any_element()
            }
            Page::Agents => {
                let mut body = div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xl()
                                    .text_color(theme::text_strong())
                                    .child("Agents"),
                            )
                            .child(div().flex_1())
                            .child(Self::open_form_button(
                                "add-agent",
                                "+ Register agent",
                                FormKind::AgentJson,
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .text_color(theme::muted())
                            .child("Registered agents and the designated main agent."),
                    );
                if self.snapshot.agents.is_empty() {
                    body = body.child(
                        div()
                            .p_5()
                            .rounded_2xl()
                            .bg(theme::surface())
                            .border_1()
                            .border_color(theme::border())
                            .text_color(theme::muted())
                            .child("No agents registered yet. Register one from the CLI."),
                    );
                }
                for (id, name, kind, caps, is_main) in self.snapshot.agents.clone() {
                    let id_for_click = id.clone();
                    let initial = name.chars().next().unwrap_or('A').to_string();
                    let mut caps_row = div().flex().gap_2().flex_wrap();
                    for cap in &caps {
                        caps_row = caps_row.child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded_full()
                                .bg(theme::selection())
                                .border_1()
                                .border_color(theme::border_strong())
                                .text_xs()
                                .text_color(theme::secondary())
                                .child(cap.clone()),
                        );
                    }
                    body = body.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .p_4()
                            .rounded_2xl()
                            .bg(theme::surface())
                            .border_1()
                            .border_color(if is_main {
                                theme::accent_border()
                            } else {
                                theme::border()
                            })
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        div()
                                            .w(px(40.0))
                                            .h(px(40.0))
                                            .rounded_full()
                                            .bg(if is_main {
                                                theme::accent()
                                            } else {
                                                theme::border_strong()
                                            })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_lg()
                                            .text_color(if is_main {
                                                theme::on_accent()
                                            } else {
                                                theme::text()
                                            })
                                            .child(initial),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .text_lg()
                                                    .text_color(theme::text_strong())
                                                    .child(name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme::muted())
                                                    .child(format!("{id} · {kind}")),
                                            ),
                                    )
                                    .child(div().flex_1())
                                    .when(is_main, |el| {
                                        el.child(
                                            div()
                                                .px_2()
                                                .py_1()
                                                .rounded_full()
                                                .bg(theme::accent())
                                                .text_xs()
                                                .text_color(theme::on_accent())
                                                .child("main agent"),
                                        )
                                    })
                                    .when(!is_main, |el| {
                                        el.child(
                                            div()
                                                .id(format!("designate-{id}"))
                                                .px_3()
                                                .py_2()
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(theme::selection())
                                                .border_1()
                                                .border_color(theme::border_strong())
                                                .text_color(theme::body())
                                                .child("Make main")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.notice = Some(designate(&id_for_click));
                                                    this.snapshot = load_snapshot();
                                                    cx.notify();
                                                })),
                                        )
                                    }),
                            )
                            .child(caps_row),
                    );
                }
                if let Some(notice) = &self.notice {
                    body = body.child(div().text_color(theme::muted()).child(notice.clone()));
                }
                body.into_any_element()
            }
            Page::Tools => {
                let header = div()
                    .flex()
                    .px_4()
                    .py_2()
                    .gap_3()
                    .text_xs()
                    .text_color(theme::faint())
                    .child(div().w(px(220.0)).child("CAPABILITY"))
                    .child(div().flex_1().child("TITLE"))
                    .child(div().w(px(160.0)).child("PROVIDER"))
                    .child(div().w(px(90.0)).child("TRUST"))
                    .child(div().w(px(90.0)).child("HEALTH"));
                let mut table = div()
                    .flex()
                    .flex_col()
                    .rounded_2xl()
                    .bg(theme::surface())
                    .border_1()
                    .border_color(theme::border())
                    .overflow_hidden()
                    .child(header);
                if self.snapshot.tools.is_empty() {
                    table = table.child(
                        div()
                            .px_4()
                            .py_4()
                            .border_t_1()
                            .border_color(theme::hover())
                            .text_color(theme::muted())
                            .child("No tools registered yet. Install a tool package or register an MCP server from the CLI."),
                    );
                }
                for (capability, title, provider, trust, health) in &self.snapshot.tools {
                    let healthy = health == "Healthy";
                    table = table.child(
                        div()
                            .flex()
                            .items_center()
                            .px_4()
                            .py_3()
                            .gap_3()
                            .border_t_1()
                            .border_color(theme::hover())
                            .child(
                                div()
                                    .w(px(220.0))
                                    .text_sm()
                                    .text_color(theme::text_strong())
                                    .child(capability.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_sm()
                                    .text_color(theme::muted())
                                    .child(title.clone()),
                            )
                            .child(
                                div()
                                    .w(px(160.0))
                                    .text_sm()
                                    .text_color(theme::body())
                                    .child(provider.clone()),
                            )
                            .child(
                                div()
                                    .w(px(90.0))
                                    .text_xs()
                                    .text_color(theme::secondary())
                                    .child(trust.clone()),
                            )
                            .child(
                                div()
                                    .w(px(90.0))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(
                                        if healthy {
                                            theme::success()
                                        } else {
                                            theme::accent()
                                        },
                                    ))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::secondary())
                                            .child(health.clone()),
                                    ),
                            ),
                    );
                }
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xl()
                                    .text_color(theme::text_strong())
                                    .child("Tools"),
                            )
                            .child(div().flex_1())
                            .child(Self::open_form_button(
                                "add-mcp",
                                "+ MCP server",
                                FormKind::McpRegister,
                                cx,
                            ))
                            .child(Self::open_form_button(
                                "add-remote-mcp",
                                "+ Remote MCP",
                                FormKind::RemoteMcp,
                                cx,
                            ))
                            .child(Self::open_form_button(
                                "add-tool",
                                "+ Tool package",
                                FormKind::ToolInstall,
                                cx,
                            ))
                            .child(Self::open_form_button(
                                "add-model",
                                "+ Model provider",
                                FormKind::ModelJson,
                                cx,
                            )),
                    )
                    .child(div().text_color(theme::muted()).child(format!(
                        "{} capabilities from registered providers. Policy decides what may run.",
                        self.snapshot.tools.len()
                    )))
                    .child(table)
                    .child(Self::lines("MCP servers", &self.snapshot.mcp))
                    .child(Self::lines(
                        "Connect a service (MCP catalog)",
                        &veytron_runtime::MCP_PRESETS
                            .iter()
                            .map(|preset| {
                                format!(
                                    "{} — {} ({})",
                                    preset.name,
                                    preset.description,
                                    if preset.remote_url.is_some() {
                                        "remote"
                                    } else {
                                        "local"
                                    }
                                )
                            })
                            .collect::<Vec<_>>(),
                    ))
                    .child(Self::lines(
                        "Model providers",
                        &veytron_runtime::PROVIDER_PRESETS
                            .iter()
                            .map(|preset| format!("{} — {}", preset.name, preset.base_url))
                            .collect::<Vec<_>>(),
                    ))
                    .into_any_element()
            }
            Page::Workflows => div()
                .flex()
                .flex_col()
                .gap_3()
                .child(self.workflow_canvas(cx))
                .child(Self::lines(
                    "Live instances (continuous workflows)",
                    &self.snapshot.instances,
                ))
                .into_any_element(),
            Page::Activity => {
                let mut body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(Self::lines("Activity today", &self.snapshot.activity));
                for (app, fraction) in &self.snapshot.activity_bars {
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .w(px(140.0))
                                    .text_color(theme::body())
                                    .child(app.clone()),
                            )
                            .child(
                                div()
                                    .h(px(12.0))
                                    .w(px(420.0 * fraction))
                                    .rounded_md()
                                    .bg(theme::accent()),
                            ),
                    );
                }
                body.into_any_element()
            }
            Page::Facts => div()
                .flex()
                .flex_col()
                .gap_3()
                .child(Self::lines("Facts (shared)", &self.snapshot.facts))
                .child(div().flex().child(Self::open_form_button(
                    "add-fact",
                    "+ Add fact",
                    FormKind::FactAdd,
                    cx,
                )))
                .into_any_element(),
            Page::Audit => {
                Self::lines("Audit journal (latest first)", &self.snapshot.audit).into_any_element()
            }
            Page::Settings => div()
                .flex()
                .flex_col()
                .gap_3()
                .child(Self::lines(
                    "Settings (config.toml)",
                    &self.snapshot.settings,
                ))
                .child(Self::lines("Policy rules", &self.snapshot.policy))
                .child(div().flex().child(Self::open_form_button(
                    "set-setting",
                    "Change setting",
                    FormKind::SettingSet,
                    cx,
                )))
                .into_any_element(),
        };
        let modal = self
            .approval_modal(cx)
            .map(gpui::IntoElement::into_any_element);
        let form_panel = self.form_panel(cx).map(gpui::IntoElement::into_any_element);
        div()
            .flex()
            .size_full()
            .bg(theme::canvas())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.on_key(event, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .w(px(232.0))
                    .p_3()
                    .bg(theme::sidebar())
                    .border_r_1()
                    .border_color(theme::hover())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .pt_1()
                            .pb_4()
                            .child(
                                div()
                                    .w(px(22.0))
                                    .h(px(22.0))
                                    .rounded_md()
                                    .bg(theme::accent())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(theme::on_accent())
                                    .child("V"),
                            )
                            .child(
                                div()
                                    .text_lg()
                                    .text_color(theme::text_strong())
                                    .child("Veytron"),
                            ),
                    )
                    .child(self.nav_item(Page::Chat, "Chat", cx))
                    .child(self.nav_item(Page::Agents, "Agents", cx))
                    .child(self.nav_item(Page::Tools, "Tools", cx))
                    .child(self.nav_item(Page::Workflows, "Workflows", cx))
                    .child(
                        div()
                            .px_3()
                            .pt_4()
                            .pb_1()
                            .text_xs()
                            .text_color(theme::faint())
                            .child("SYSTEM"),
                    )
                    .child(self.nav_item(Page::Status, "Status", cx))
                    .child(self.nav_item(Page::Activity, "Activity", cx))
                    .child(self.nav_item(Page::Facts, "Facts", cx))
                    .child(self.nav_item(Page::Audit, "Audit", cx))
                    .child(self.nav_item(Page::Settings, "Settings", cx))
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("theme-toggle")
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|style| style.bg(theme::hover()))
                            .on_click(cx.listener(|_, _, _, cx| {
                                theme::set_light(!theme::is_light());
                                cx.notify();
                            }))
                            .child(div().text_xs().text_color(theme::muted()).child(
                                if theme::is_light() {
                                    "Dark theme"
                                } else {
                                    "Light theme"
                                },
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(
                                if self.snapshot.daemon_running {
                                    theme::success()
                                } else {
                                    theme::faint()
                                },
                            ))
                            .child(div().text_xs().text_color(theme::muted()).child(
                                if self.snapshot.daemon_running {
                                    "daemon running".to_owned()
                                } else {
                                    "daemon stopped".to_owned()
                                },
                            )),
                    ),
            )
            .child(div().flex_1().p_8().child(content))
            .children(modal)
            .children(form_panel)
    }
}

#[allow(clippy::expect_used)]
fn screenshot(path: &str) {
    let mut cx = gpui::HeadlessAppContext::with_platform(
        gpui_platform::bench_text_system(),
        std::sync::Arc::new(()),
        gpui_platform::current_headless_renderer,
    );
    let window = cx
        .open_window(size(px(1180.0), px(760.0)), |window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            cx.new(|_| VeytronUi {
                page: match std::env::var("VEYTRON_UI_PAGE").as_deref() {
                    Ok("workflows") => Page::Workflows,
                    Ok("agents") => Page::Agents,
                    Ok("tools") => Page::Tools,
                    Ok("status") => Page::Status,
                    Ok("activity") => Page::Activity,
                    Ok("facts") => Page::Facts,
                    Ok("audit") => Page::Audit,
                    Ok("settings") => Page::Settings,
                    _ => Page::Chat,
                },
                snapshot: load_snapshot(),
                focus,
                input: String::new(),
                chat: Vec::new(),
                busy: false,
                bridge: Arc::new(ApprovalBridge::default()),
                notice: None,
                form: None,
            })
        })
        .expect("headless window");
    cx.run_until_parked();
    let image = cx
        .capture_screenshot(window.into())
        .expect("screenshot capture");
    image.save(path).expect("save screenshot");
}

fn main() {
    if std::env::var("VEYTRON_UI_THEME").as_deref() == Ok("light") {
        theme::set_light(true);
    }
    let args: Vec<String> = std::env::args().collect();
    if let Some(position) = args.iter().position(|arg| arg == "--screenshot")
        && let Some(path) = args.get(position + 1)
    {
        screenshot(path);
        return;
    }
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1180.0), px(760.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |window, cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                cx.new(|_| VeytronUi {
                    page: Page::Chat,
                    snapshot: load_snapshot(),
                    focus,
                    input: String::new(),
                    chat: Vec::new(),
                    busy: false,
                    bridge: Arc::new(ApprovalBridge::default()),
                    notice: None,
                    form: None,
                })
            },
        )
        .detach();
        cx.activate(true);
    });
}
