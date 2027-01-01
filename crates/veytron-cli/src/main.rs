//! Thin CLI shell over `veytron_cli` (clap parse, then library calls).

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use veytron_cli::daemon::{self, DaemonPaths};
use veytron_cli::terminal::{
    sanitize_bounded, sanitize_json, sanitize_multiline, sanitize_parser_error, sanitize_text,
};

/// Veytron: local-first runtime where a user-designated main agent
/// orchestrates registered agents, models and tools under policy and audit.
#[derive(Debug, Parser)]
#[command(name = "veytron", version, about)]
struct Cli {
    /// Data directory (default: platform data dir / veytron).
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Manage the daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Show daemon and store status.
    Status,
    /// Report the real sandbox level available on this machine.
    Doctor,
    /// Inspect and run capabilities.
    Capability {
        #[command(subcommand)]
        action: CapabilityAction,
    },
    /// Inspect and change policy rules.
    Policy {
        #[command(subcommand)]
        action: PolicyAction,
    },
    /// Discover or run one stdio MCP server (command confirmed first).
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Install and run signed native tool packages.
    Tool {
        #[command(subcommand)]
        action: ToolAction,
    },
    /// Manage schedules (IANA timezone, DST and missed-run policies).
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// Manage deterministic workflows and natural-language drafts.
    Workflow {
        #[command(subcommand)]
        action: WorkflowAction,
    },
    /// Manage registered agents and main-agent designation.
    Agent {
        #[command(subcommand)]
        action: AgentAction,
    },
    /// Manage llm.chat model providers and routing.
    Model {
        #[command(subcommand)]
        action: ModelAction,
    },
    /// Show model token/cost accounting per principal chain.
    Budget {
        #[command(subcommand)]
        action: BudgetAction,
    },
    /// Audit journal: list entries, verify the signed checkpoint
    /// chain, or anchor the current head.
    Audit {
        #[command(subcommand)]
        action: AuditAction,
    },
    /// Execution journal (intent/outcome records).
    Journal {
        #[command(subcommand)]
        action: JournalAction,
    },
    /// Durable event subscription (offset + ack, at-least-once).
    Events {
        #[command(subcommand)]
        action: EventsAction,
    },
    /// Standing grants: policy allow rules and path grants.
    Grant {
        #[command(subcommand)]
        action: GrantAction,
    },
    /// Side-by-side update and rollback of the installed binary.
    Update {
        #[command(subcommand)]
        action: UpdateAction,
    },
    /// Encrypted backup and restore (passphrase prompted, no echo).
    Backup {
        #[command(subcommand)]
        action: BackupAction,
    },
    /// Facts memory with provenance and quarantine.
    Facts {
        #[command(subcommand)]
        action: FactsAction,
    },
    /// config.toml registry: show and set registered keys.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Structured rotating trace log.
    Trace {
        #[command(subcommand)]
        action: TraceAction,
    },
    /// Foreground activity sessions and daily report.
    Activity {
        #[command(subcommand)]
        action: ActivityAction,
    },
}

#[derive(Debug, Subcommand)]
enum ActivityAction {
    /// Daily per-app report (day offset: 0 = today UTC).
    Report {
        /// Days before today.
        #[arg(long, default_value_t = 0)]
        days_ago: i64,
    },
    /// Current foreground source reading (real or explicitly degraded).
    Status,
}

#[derive(Debug, Subcommand)]
enum BackupAction {
    /// Create an encrypted backup file.
    Create {
        /// Output file path.
        #[arg(long)]
        output: std::path::PathBuf,
    },
    /// Verify a backup (decrypt + manifest + hash) without restoring.
    Verify {
        /// Backup file path.
        #[arg(long)]
        input: std::path::PathBuf,
    },
    /// Restore a backup over the data directory (daemon must be stopped).
    Restore {
        /// Backup file path.
        #[arg(long)]
        input: std::path::PathBuf,
        /// Explicit confirmation.
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Debug, Subcommand)]
enum FactsAction {
    /// Record a user-asserted fact (confirmed, shared by default).
    Add {
        /// Subject.
        subject: String,
        /// Predicate.
        predicate: String,
        /// Object.
        object: String,
        /// Scope override (shared or agent:<id>).
        #[arg(long)]
        scope: Option<String>,
    },
    /// List facts in a scope.
    List {
        /// Scope to list.
        #[arg(long, default_value = "shared")]
        scope: String,
        /// Status filter.
        #[arg(long)]
        status: Option<String>,
    },
    /// Confirm a quarantined fact (optionally promote to shared).
    Confirm {
        /// Fact id.
        id: String,
        /// Promote to shared scope.
        #[arg(long)]
        shared: bool,
    },
    /// Reject a fact (kept in history).
    Reject {
        /// Fact id.
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// Show effective config with definitions and warnings.
    Show,
    /// Set one registered key (atomic file rewrite).
    Set {
        /// Key name.
        name: String,
        /// New value.
        value: String,
    },
}

#[derive(Debug, Subcommand)]
enum TraceAction {
    /// Show the last trace records.
    Tail {
        /// Maximum records.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

#[derive(Debug, Subcommand)]
enum AuditAction {
    /// List audit entries (execution + policy decisions), ascending.
    List {
        /// Only entries at or after this unix-ms instant.
        #[arg(long)]
        since: Option<i64>,
        /// Only entries whose detail names this capability.
        #[arg(long)]
        capability: Option<String>,
        /// Only entries of this kind.
        #[arg(long)]
        kind: Option<String>,
        /// Maximum entries (most recent matching).
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// JSON output (the default and only format; accepted for
        /// script compatibility).
        #[arg(long)]
        json: bool,
    },
    /// Verify the hash chain and signed checkpoint anchor;
    /// fail-closed on tampering or tail truncation.
    Verify {
        /// JSON output (accepted; output is always JSON).
        #[arg(long)]
        json: bool,
    },
    /// Anchor the current head with a signed checkpoint
    /// (interactive terminal, --confirm, OS re-authentication).
    Checkpoint {
        /// Confirm anchoring the current head as-is.
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Debug, Subcommand)]
enum JournalAction {
    /// List execution-journal rows, newest first.
    List {
        /// Maximum rows.
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Only this capability.
        #[arg(long)]
        capability: Option<String>,
        /// Only this state: intent, running, succeeded, failed,
        /// unknown or cancelled.
        #[arg(long)]
        state: Option<String>,
        /// Only rows created at or after this unix-ms instant.
        #[arg(long)]
        since: Option<i64>,
        /// JSON output (accepted; output is always JSON).
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum EventsAction {
    /// Poll events after the stored offset without consuming them
    /// (unacked events are redelivered).
    List {
        /// Subscriber id.
        #[arg(long)]
        subscriber: String,
        /// Topic, e.g. activity.session.ended.
        #[arg(long)]
        topic: String,
        /// Publisher id.
        #[arg(long)]
        publisher: String,
        /// Maximum events.
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// JSON output (accepted; output is always JSON).
        #[arg(long)]
        json: bool,
    },
    /// Poll events after the stored offset; with --ack, advance the
    /// offset past everything delivered (at-least-once: dedupe on
    /// `event_id`).
    Subscribe {
        /// Subscriber id.
        #[arg(long)]
        subscriber: String,
        /// Topic, e.g. activity.session.ended.
        #[arg(long)]
        topic: String,
        /// Publisher id.
        #[arg(long)]
        publisher: String,
        /// Maximum events.
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Ack everything delivered by this call.
        #[arg(long)]
        ack: bool,
        /// JSON output (accepted; output is always JSON).
        #[arg(long)]
        json: bool,
    },
    /// Acknowledge processing up to a publisher sequence (offset
    /// only moves forward).
    Ack {
        /// Subscriber id.
        #[arg(long)]
        subscriber: String,
        /// Topic.
        #[arg(long)]
        topic: String,
        /// Publisher id.
        #[arg(long)]
        publisher: String,
        /// Publisher sequence acked up to.
        #[arg(long)]
        seq: i64,
    },
    /// List durable subscriber offsets.
    Offsets {
        /// Only this subscriber.
        #[arg(long)]
        subscriber: Option<String>,
        /// JSON output (accepted; output is always JSON).
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum GrantAction {
    /// List standing grants: policy rules and path grants.
    List {
        /// JSON output (accepted; output is always JSON).
        #[arg(long)]
        json: bool,
    },
    /// Revoke a standing grant (interactive terminal, --confirm and
    /// OS re-authentication; audited).
    Revoke {
        #[command(subcommand)]
        target: GrantRevokeTarget,
    },
}

#[derive(Debug, Subcommand)]
enum GrantRevokeTarget {
    /// Revoke a policy allow grant for one capability/principal.
    Policy {
        /// Capability id.
        capability_id: String,
        /// Principal class: user, agent, workflow-run or tool.
        #[arg(long)]
        principal: String,
        /// Confirm the revocation explicitly.
        #[arg(long)]
        confirm: bool,
    },
    /// Revoke a local file path grant.
    Path {
        /// Granted path to revoke.
        path: PathBuf,
        /// Confirm the revocation explicitly.
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Debug, Subcommand)]
enum UpdateAction {
    /// Show installed versions, pointer, sequence and floor.
    Status {
        /// Install root (default: <data-dir>/install).
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Verify TUF-lite metadata against the update public key
    /// pinned in this binary, install side by side, flip the
    /// pointer and self-test (automatic rollback on failure).
    /// Requires an interactive terminal, --confirm after reviewing
    /// the verified metadata, and OS re-authentication (Windows
    /// Hello or polkit). There is no signer option: the pinned key
    /// is the only accepted signer.
    Install {
        /// Artifact binary to install.
        #[arg(long)]
        artifact: PathBuf,
        /// Update metadata JSON file.
        #[arg(long)]
        metadata: PathBuf,
        /// Confirm installation after reviewing the verified
        /// metadata printed by a run without --confirm.
        #[arg(long)]
        confirm: bool,
        /// Install root (default: <data-dir>/install).
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Flip the pointer back to the previous version. Requires an
    /// interactive terminal, --confirm, and OS re-authentication
    /// (Windows Hello or polkit).
    Rollback {
        /// Accept restoring the pre-migration backup (data written
        /// since a contract migration would be lost).
        #[arg(long)]
        accept_backup_restore: bool,
        /// Confirm the rollback after reviewing the versions
        /// printed by a run without --confirm.
        #[arg(long)]
        confirm: bool,
        /// Install root (default: <data-dir>/install).
        #[arg(long)]
        root: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum AgentAction {
    /// List registered agents and the current designation.
    List,
    /// Register an agent from a manifest JSON file (interactive +
    /// confirm; registration never designates it as main).
    Add {
        /// Agent manifest JSON file.
        #[arg(long)]
        file: PathBuf,
        /// Confirm registration after reviewing the manifest.
        #[arg(long)]
        confirm: bool,
    },
    /// Remove a registered agent (interactive + confirm).
    Remove {
        /// Agent id.
        agent_id: String,
        /// Confirm removal.
        #[arg(long)]
        confirm: bool,
    },
    /// Designate the main agent (interactive + OS re-authentication:
    /// Windows Hello or polkit; refused when verification fails or
    /// is unavailable).
    Designate {
        /// Agent id, or `none` to clear the designation.
        agent_id: String,
        /// Fallback agent id, or `none` to clear the fallback.
        #[arg(long)]
        fallback: Option<String>,
    },
    /// Run the designated main agent (or a named agent) on a task.
    /// Task text comes from a file or stdin, never argv.
    Run {
        /// Task instruction file.
        #[arg(long)]
        task_file: Option<PathBuf>,
        /// Read the task instruction from stdin.
        #[arg(long)]
        task_stdin: bool,
        /// Agent id (default: designated main agent).
        #[arg(long)]
        agent: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ModelAction {
    /// List model providers and models (never keys).
    List,
    /// List ready provider presets (all major LLM APIs).
    Presets,
    /// Register a provider from a preset: pick provider, give model
    /// name, enter key in terminal (keychain only).
    AddPreset {
        /// Preset id from `model presets`, e.g. openai.
        preset: String,
        /// Model name, e.g. gpt-5.
        #[arg(long)]
        model: String,
        /// Confirm registration.
        #[arg(long)]
        confirm: bool,
    },
    /// Register a model provider from a config JSON file; the API key
    /// is read from the terminal and stored only in the OS keychain.
    Add {
        /// Provider config JSON file (no key material).
        #[arg(long)]
        file: PathBuf,
        /// Read the API key from the terminal into the OS keychain.
        #[arg(long)]
        key_from_terminal: bool,
        /// Confirm registration.
        #[arg(long)]
        confirm: bool,
    },
    /// Remove a model provider and its keychain entry.
    Remove {
        /// Provider id.
        provider_id: String,
        /// Confirm removal.
        #[arg(long)]
        confirm: bool,
    },
    /// Routing inspection (`model route test`).
    Route {
        /// Route subcommand.
        #[command(subcommand)]
        action: RouteAction,
    },
}

#[derive(Debug, Subcommand)]
enum RouteAction {
    /// Dry-run deterministic routing without sending any context.
    Test {
        /// Require a local provider.
        #[arg(long)]
        local_only: bool,
        /// Treat the (unsent) context as sensitive.
        #[arg(long)]
        sensitive: bool,
        /// Pinned provider id.
        #[arg(long)]
        provider: Option<String>,
        /// Pinned model name.
        #[arg(long)]
        model: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum BudgetAction {
    /// Show recent model usage and totals per principal chain.
    Show,
}

#[derive(Debug, Subcommand)]
enum ScheduleAction {
    /// Create a schedule from a JSON definition file (interactive;
    /// OS re-authentication required).
    Create {
        /// JSON schedule definition file.
        #[arg(long)]
        file: PathBuf,
        /// Confirm explicitly.
        #[arg(long)]
        confirm: bool,
    },
    /// List schedules with next fire times.
    List,
    /// Enable a schedule (recomputes next fire).
    Enable {
        /// Schedule id.
        schedule_id: String,
    },
    /// Disable a schedule (history remains).
    Disable {
        /// Schedule id.
        schedule_id: String,
    },
    /// Delete a schedule definition (occurrence history remains).
    Delete {
        /// Schedule id.
        schedule_id: String,
        /// Confirm explicitly.
        #[arg(long)]
        confirm: bool,
    },
    /// Fire everything due now (also runs in the daemon).
    Tick,
    /// Show occurrence history of a schedule.
    Occurrences {
        /// Schedule id.
        schedule_id: String,
    },
}

#[derive(Debug, Subcommand)]
enum WorkflowAction {
    /// Validate, preview and register a workflow definition JSON file
    /// (interactive terminal + explicit confirmation + OS
    /// re-authentication).
    Register {
        /// JSON workflow definition file.
        #[arg(long)]
        file: PathBuf,
        /// Confirm registration of the previewed sensitive scope.
        #[arg(long)]
        confirm: bool,
    },
    /// List registered workflows.
    List,
    /// Show one registered workflow with its approved scope.
    Show {
        /// Workflow id.
        workflow_id: String,
        /// Pinned version (default latest).
        #[arg(long)]
        version: Option<String>,
    },
    /// Run a registered workflow now.
    Run {
        /// Workflow id.
        workflow_id: String,
        /// Pinned version (default latest).
        #[arg(long)]
        version: Option<String>,
        /// JSON run input file (never argv).
        #[arg(long)]
        input_file: Option<PathBuf>,
        /// Read JSON run input from stdin.
        #[arg(long)]
        input_stdin: bool,
    },
    /// Resume an incomplete run after a crash/restart.
    Resume {
        /// Run id.
        run_id: String,
    },
    /// List recent runs.
    Runs,
    /// Create a live instance of a registered workflow template with
    /// per-instance variables and a trigger (#132).
    InstanceCreate {
        /// Instance id.
        instance_id: String,
        /// Template workflow id.
        workflow_id: String,
        /// JSON variables file for this instance.
        #[arg(long)]
        variables_file: Option<PathBuf>,
        /// Trigger: manual, interval:<ms>, event:<topic>,
        /// loop form with pause and max iterations.
        #[arg(long, default_value = "manual")]
        trigger: String,
        /// Resource cap: maximum runs per hour (0 = no cap).
        #[arg(long, default_value_t = 0)]
        max_runs_per_hour: u64,
    },
    /// List live workflow instances.
    InstanceList,
    /// Run one instance now.
    InstanceRun {
        /// Instance id.
        instance_id: String,
    },
    /// Stop a live instance (state and history remain).
    InstanceStop {
        /// Instance id.
        instance_id: String,
    },
    /// Register the daily-report workflow and its workday schedule
    /// (interactive terminal + explicit confirmation + OS
    /// re-authentication).
    DailyReportSetup {
        /// Directory reports are written to (approved scope).
        #[arg(long)]
        report_dir: PathBuf,
        /// IANA timezone.
        #[arg(long, default_value = "Asia/Tehran")]
        timezone: String,
        /// Optional MCP capability step, e.g. mcp.alpha.echo.
        #[arg(long)]
        mcp_capability: Option<String>,
        /// Confirm registration of the previewed sensitive scope.
        #[arg(long)]
        confirm: bool,
    },
    /// Draft a workflow from natural language (needs a configured
    /// model; drafts never execute without approval).
    Draft {
        /// Natural-language instruction file (never argv).
        #[arg(long)]
        instruction_file: Option<PathBuf>,
        /// Read the instruction from stdin.
        #[arg(long)]
        instruction_stdin: bool,
        /// Base workflow id to edit.
        #[arg(long)]
        edit: Option<String>,
    },
    /// List drafts awaiting approval.
    Drafts,
    /// Show a draft preview.
    DraftShow {
        /// Draft id.
        draft_id: String,
    },
    /// Approve a draft and register it (interactive + confirm + OS
    /// re-authentication).
    DraftApprove {
        /// Draft id.
        draft_id: String,
        /// Confirm approval of the previewed sensitive scope.
        #[arg(long)]
        confirm: bool,
    },
    /// Reject a draft (interactive + confirm).
    DraftReject {
        /// Draft id.
        draft_id: String,
        /// Confirm rejection.
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CapabilityAction {
    /// List the catalog visible to the local user.
    List,
    /// Run one capability with JSON input.
    Run {
        /// Capability id, e.g. text.trim.generate.
        capability_id: String,
        /// JSON input file (never argv).
        #[arg(long)]
        input_file: Option<PathBuf>,
        /// Read JSON input from stdin.
        #[arg(long)]
        input_stdin: bool,
    },
}

#[derive(Debug, Subcommand)]
enum PolicyAction {
    /// List policy overrides.
    List,
    /// Set one override (interactive terminal; widening to allow/ask
    /// also requires OS re-authentication).
    Set {
        /// Capability id.
        capability_id: String,
        /// Principal class: user, agent, workflow-run or tool.
        #[arg(long)]
        principal: String,
        /// Decision: allow, ask or deny.
        #[arg(long)]
        decision: String,
        /// Confirm the change explicitly.
        #[arg(long)]
        confirm: bool,
        /// Rule lifetime in days (required, at most 90, to open a
        /// destructive/external capability to non-manual triggers).
        #[arg(long)]
        expires_days: Option<u32>,
        /// Trigger scope: manual, schedule or event (repeatable;
        /// default covers every trigger).
        #[arg(long = "trigger")]
        triggers: Vec<String>,
        /// Second confirmation for opening a destructive/external
        /// capability to non-manual triggers.
        #[arg(long)]
        confirm_again: bool,
    },
    /// List local file path grants (empty denies every file.* call).
    PathGrantList,
    /// Grant a path to local file capabilities: interactive
    /// terminal, confirmation and OS re-authentication required;
    /// absolute path, never the root, the home directory as a
    /// whole, ~/.ssh, or Veytron's own data directory.
    PathGrantAdd {
        /// Absolute directory or file path to grant.
        path: PathBuf,
        /// Allow writes/deletes under the path (file.* requires it).
        #[arg(long)]
        write: bool,
        /// Confirm the grant explicitly.
        #[arg(long)]
        confirm: bool,
    },
    /// Revoke a local file path grant (interactive terminal +
    /// confirm; tightening needs no re-authentication).
    PathGrantRemove {
        /// Granted path to revoke.
        path: PathBuf,
        /// Confirm the removal explicitly.
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Debug, Subcommand)]
enum McpAction {
    /// Register a remote MCP server (streamable HTTP); with OAuth
    /// endpoints, runs the authorization-code + PKCE flow and
    /// stores tokens in the OS keychain only.
    RemoteRegister {
        /// Stable server id.
        #[arg(long)]
        server_id: String,
        /// Remote MCP endpoint URL (https; loopback http allowed).
        #[arg(long)]
        url: String,
        /// OAuth authorization endpoint.
        #[arg(long)]
        authorization_endpoint: Option<String>,
        /// OAuth token endpoint.
        #[arg(long)]
        token_endpoint: Option<String>,
        /// OAuth client id (public client, PKCE).
        #[arg(long)]
        client_id: Option<String>,
        /// Confirm registering this remote endpoint.
        #[arg(long)]
        confirm: bool,
    },
    /// List registered remote MCP servers.
    RemoteList,
    /// List ready MCP connector presets for important services.
    Catalog,
    /// Connect a catalog preset: registers the remote endpoint or
    /// local command under confirmation and policy.
    Connect {
        /// Preset id from `mcp catalog`, e.g. github.
        preset: String,
        /// Confirm connecting this service.
        #[arg(long)]
        confirm: bool,
    },
    /// Discover a remote MCP server and run one tool through
    /// policy and approval.
    RemoteRun {
        /// Capability id, e.g. mcp.remote1.echo.
        capability_id: String,
        /// Stable server id.
        #[arg(long)]
        server_id: String,
        /// JSON input file (never argv).
        #[arg(long)]
        input_file: Option<PathBuf>,
        /// Read JSON input from stdin.
        #[arg(long)]
        input_stdin: bool,
    },
    /// Initialize a registered remote MCP server and list its tools.
    RemoteDiscover {
        /// Stable server id.
        #[arg(long)]
        server_id: String,
    },
    /// Confirm the command, discover tools/resources, print the catalog.
    Discover {
        /// Stable server install id.
        #[arg(long)]
        server_id: String,
        /// Approved resource URI scheme (repeatable).
        #[arg(long = "scheme")]
        schemes: Vec<String>,
        /// Read-only filesystem grant (repeatable).
        #[arg(long = "path-grant")]
        path_grants: Vec<PathBuf>,
        /// Allow MCP sampling via llm.chat with this output-token cap
        /// (default: sampling denied; bounded cost/rate caps apply;
        /// requires --sampling-confirm and OS re-authentication,
        /// scoped to this run).
        #[arg(long)]
        sampling_max_tokens: Option<u32>,
        /// Sampling content is sensitive: local models only.
        /// Requires --sampling-max-tokens.
        #[arg(long, requires = "sampling_max_tokens")]
        sampling_local_only: bool,
        /// Sampling request cap for this session (default 20).
        /// Requires --sampling-max-tokens.
        #[arg(long, requires = "sampling_max_tokens")]
        sampling_max_requests: Option<u32>,
        /// Sampling cost cap in micro-units (default 1000000).
        /// Requires --sampling-max-tokens.
        #[arg(long, requires = "sampling_max_tokens")]
        sampling_max_cost_micros: Option<u64>,
        /// Confirm the sampling allowance explicitly.
        #[arg(long)]
        sampling_confirm: bool,
        /// Server command after `--` (omit to use the registered
        /// server with this id).
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// Discover, then run one capability through policy and approval.
    Run {
        /// Capability id, e.g. mcp.alpha.echo.
        capability_id: String,
        /// JSON input file (never argv).
        #[arg(long)]
        input_file: Option<PathBuf>,
        /// Read JSON input from stdin.
        #[arg(long)]
        input_stdin: bool,
        /// Stable server install id.
        #[arg(long)]
        server_id: String,
        /// Approved resource URI scheme (repeatable).
        #[arg(long = "scheme")]
        schemes: Vec<String>,
        /// Read-only filesystem grant (repeatable).
        #[arg(long = "path-grant")]
        path_grants: Vec<PathBuf>,
        /// Allow MCP sampling via llm.chat with this output-token cap
        /// (default: sampling denied; bounded cost/rate caps apply;
        /// requires --sampling-confirm and OS re-authentication,
        /// scoped to this run).
        #[arg(long)]
        sampling_max_tokens: Option<u32>,
        /// Sampling content is sensitive: local models only.
        /// Requires --sampling-max-tokens.
        #[arg(long, requires = "sampling_max_tokens")]
        sampling_local_only: bool,
        /// Sampling request cap for this session (default 20).
        /// Requires --sampling-max-tokens.
        #[arg(long, requires = "sampling_max_tokens")]
        sampling_max_requests: Option<u32>,
        /// Sampling cost cap in micro-units (default 1000000).
        /// Requires --sampling-max-tokens.
        #[arg(long, requires = "sampling_max_tokens")]
        sampling_max_cost_micros: Option<u64>,
        /// Confirm the sampling allowance explicitly.
        #[arg(long)]
        sampling_confirm: bool,
        /// Server command after `--` (omit to use the registered
        /// server with this id).
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// Register a server persistently (interactive confirm + OS
    /// re-authentication). Later discover/run need only --server-id.
    Register {
        /// Stable server install id.
        #[arg(long)]
        server_id: String,
        /// Approved resource URI scheme (repeatable).
        #[arg(long = "scheme")]
        schemes: Vec<String>,
        /// Read-only filesystem grant (repeatable).
        #[arg(long = "path-grant")]
        path_grants: Vec<PathBuf>,
        /// Environment name delivered from the OS keychain entry
        /// `mcp:<server-id>:<NAME>` at spawn (repeatable; values
        /// are never stored or passed on the command line).
        #[arg(long = "secret-env")]
        secret_env: Vec<String>,
        /// Persistent sampling output-token cap (default: denied).
        #[arg(long)]
        sampling_max_tokens: Option<u32>,
        /// Sampling restricted to local models.
        #[arg(long, requires = "sampling_max_tokens")]
        sampling_local_only: bool,
        /// Sampling request cap per session.
        #[arg(long, requires = "sampling_max_tokens")]
        sampling_max_requests: Option<u32>,
        /// Sampling cost cap in micro-units.
        #[arg(long, requires = "sampling_max_tokens")]
        sampling_max_cost_micros: Option<u64>,
        /// Confirm the persistent registration explicitly.
        #[arg(long)]
        confirm: bool,
        /// Server command after `--`.
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// List persistently registered servers.
    List,
    /// Remove one persistent registration.
    Remove {
        /// Stable server install id.
        #[arg(long)]
        server_id: String,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonAction {
    /// Start the daemon detached.
    Start,
    /// Stop the daemon gracefully.
    Stop,
    /// Run the daemon in the foreground.
    Run,
}

fn default_data_dir() -> PathBuf {
    directories::ProjectDirs::from("dev", "veytron", "veytron").map_or_else(
        || PathBuf::from(".veytron"),
        |dirs| dirs.data_dir().to_path_buf(),
    )
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(veytron_cli::host::SANDBOX_EXEC_COMMAND) {
        // Hidden helper: `__sandbox-exec <spec-json> -- <argv...>` applies
        // the sandbox to itself and execs the provider. Handled before
        // clap so it stays out of help and out of the async runtime.
        let spec_json = args.get(2).map_or("", String::as_str);
        let separator = args.iter().position(|arg| arg == "--");
        let provider_argv: Vec<String> =
            separator.map_or_else(Vec::new, |index| args[index + 1..].to_vec());
        std::process::exit(veytron_cli::host::sandbox_exec_main(
            spec_json,
            &provider_argv,
        ));
    }
    if let Err(error) = run() {
        // Error text can carry untrusted server/model/file content;
        // print it sanitized to one line instead of anyhow's raw
        // Debug termination output.
        eprintln!("error: {}", sanitize_bounded(&format!("{error:#}"), 4096));
        std::process::exit(1);
    }
}

/// Pretty JSON for terminal display, sanitized through the shared
/// terminal module (bidi/format characters escaped as `\uXXXX`,
/// parsed value unchanged).
fn json_pretty<T: serde::Serialize>(value: &T) -> anyhow::Result<String> {
    Ok(sanitize_json(&serde_json::to_string_pretty(value)?))
}

/// Prints a workflow/draft preview. Preview text embeds untrusted
/// titles and constraint values: it is sanitized (escapes rendered
/// visibly) and every line is prefixed, so no preview line can
/// impersonate a prompt or status line of the CLI itself.
fn print_preview(text: &str) {
    for line in sanitize_multiline(text).lines() {
        println!("  | {line}");
    }
}

/// Prints the manual path-grant guidance for a workflow definition.
/// Grant roots come from the (untrusted) definition, so they go
/// through the same sanitized, line-prefixed preview path as the
/// workflow preview itself; an empty preview prints nothing.
fn print_path_grants_preview(definition: &veytron_runtime::WorkflowDefinition) {
    let text = veytron_cli::providers::required_path_grants_preview(definition);
    if !text.is_empty() {
        print_preview(text.trim_end());
    }
}

#[tokio::main]
async fn run() -> anyhow::Result<()> {
    // Clap errors echo the offending argument; a crafted argument
    // with a newline/tab must not forge a fake prompt line inside
    // the parser's own error output, so errors are collapsed to one
    // sanitized, bounded line. Help/version are static text (no
    // echoed argument) and keep their multi-line layout.
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            if error.use_stderr() {
                eprintln!("{}", sanitize_parser_error(&error.render().to_string()));
            } else {
                print!("{}", sanitize_multiline(&error.render().to_string()));
            }
            std::process::exit(error.exit_code());
        }
    };
    let paths = DaemonPaths::new(cli.data_dir.unwrap_or_else(default_data_dir));
    // Structured rotating trace (JSON lines) plus stderr. Config
    // caps apply when config.toml loads cleanly; defaults otherwise.
    {
        let config = veytron_cli::config::Config::load(&paths.data_dir).ok();
        let max_mb = config
            .as_ref()
            .and_then(|c| c.get("trace_max_file_mb").parse().ok())
            .unwrap_or(10);
        let keep = config
            .as_ref()
            .and_then(|c| c.get("trace_keep_files").parse().ok())
            .unwrap_or(7);
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        match veytron_cli::trace::TraceWriter::open(&paths.data_dir, max_mb, keep) {
            Ok(writer) => {
                tracing_subscriber::fmt()
                    .json()
                    .with_env_filter(filter)
                    .with_writer(move || writer.clone())
                    .init();
            }
            Err(_) => {
                tracing_subscriber::fmt().with_env_filter(filter).init();
            }
        }
    }
    match cli.command {
        Command::Daemon { action } => match action {
            DaemonAction::Start => {
                let pid = daemon::start(&paths)?;
                println!("veytron daemon started (pid {pid})");
            }
            DaemonAction::Stop => {
                daemon::stop(&paths)?;
                println!("veytron daemon stopped");
            }
            DaemonAction::Run => {
                daemon::run(&paths).await?;
            }
        },
        Command::Doctor => {
            let helper_exe = std::env::current_exe()?;
            let report = daemon::doctor_report(&paths, &helper_exe);
            println!("{}", json_pretty(&report)?);
        }
        Command::Status => {
            let status = daemon::status(&paths)?;
            println!("{}", json_pretty(&status)?);
        }
        Command::Capability { action } => match action {
            CapabilityAction::List => {
                let catalog = veytron_cli::app::capability_list(&paths.db())?;
                println!("{}", json_pretty(&catalog)?);
            }
            CapabilityAction::Run {
                capability_id,
                input_file,
                input_stdin,
            } => {
                let input = veytron_cli::secret_input::read_sensitive_json(
                    input_file.as_deref(),
                    input_stdin,
                )
                .map_err(anyhow::Error::msg)?;
                // Execution happens in the daemon over authenticated
                // IPC (issue #72), never in this CLI process. The
                // daemon is started detached when not running.
                let mut client = ipc_client(&paths).await?;
                let output = client
                    .request(
                        "capability.run",
                        serde_json::json!({
                            "capability_id": capability_id,
                            "input": input,
                        }),
                    )
                    .await?;
                println!("{}", json_pretty(&output)?);
            }
        },
        Command::Mcp { action } => run_mcp(&paths, action).await?,
        Command::Tool { action } => run_tool(&paths, action).await?,
        Command::Agent { action } => run_agent(&paths, action).await?,
        Command::Model { action } => run_model(&paths, action)?,
        Command::Budget { action } => run_budget(&paths, &action)?,
        Command::Update { action } => run_update(&paths, &action)?,
        Command::Schedule { action } => run_schedule(&paths, action).await?,
        Command::Workflow { action } => run_workflow(&paths, action).await?,
        Command::Policy { action } => run_policy(&paths, action)?,
        Command::Audit { action } => run_audit(&paths, action)?,
        Command::Journal { action } => run_journal(&paths, action)?,
        Command::Events { action } => run_events(&paths, action)?,
        Command::Grant { action } => run_grant(&paths, action)?,
        Command::Backup { action } => run_backup(&paths, action)?,
        Command::Facts { action } => run_facts(&paths, action)?,
        Command::Config { action } => run_config(&paths, action)?,
        Command::Trace { action } => run_trace(&paths, &action)?,
        Command::Activity { action } => run_activity(&paths, &action)?,
    }
    Ok(())
}

fn run_backup(paths: &DaemonPaths, action: BackupAction) -> anyhow::Result<()> {
    let passphrase = veytron_cli::secret_input::read_secret_line("backup passphrase: ")?;
    match action {
        BackupAction::Create { output } => {
            let store = veytron_cli::store::Store::open(&paths.db())?;
            let manifest =
                veytron_cli::backup::create_backup(&store, &output, passphrase.as_str())?;
            println!("{}", json_pretty(&manifest)?);
        }
        BackupAction::Verify { input } => {
            let manifest = veytron_cli::backup::verify_backup(&input, passphrase.as_str())?;
            println!("{}", json_pretty(&manifest)?);
        }
        BackupAction::Restore { input, confirm } => {
            if !confirm {
                anyhow::bail!("restore requires --confirm");
            }
            let manifest =
                veytron_cli::backup::restore_backup(&input, passphrase.as_str(), &paths.data_dir)?;
            println!("{}", json_pretty(&manifest)?);
        }
    }
    Ok(())
}

fn run_facts(paths: &DaemonPaths, action: FactsAction) -> anyhow::Result<()> {
    let mut store = veytron_cli::store::Store::open(&paths.db())?;
    match action {
        FactsAction::Add {
            subject,
            predicate,
            object,
            scope,
        } => {
            let fact = store.record_fact(
                &subject,
                &predicate,
                &object,
                "manual",
                "user",
                None,
                scope.as_deref(),
                false,
            )?;
            println!("{}", json_pretty(&serde_json::to_value(&fact)?)?);
        }
        FactsAction::List { scope, status } => {
            let facts = store.list_facts(&scope, status.as_deref())?;
            println!("{}", json_pretty(&serde_json::to_value(&facts)?)?);
        }
        FactsAction::Confirm { id, shared } => {
            store.decide_fact(&id, true, shared)?;
            println!("fact confirmed");
        }
        FactsAction::Reject { id } => {
            store.decide_fact(&id, false, false)?;
            println!("fact rejected");
        }
    }
    Ok(())
}

fn run_config(paths: &DaemonPaths, action: ConfigAction) -> anyhow::Result<()> {
    let mut config = veytron_cli::config::Config::load(&paths.data_dir)?;
    for warning in &config.warnings {
        eprintln!("warning: {}", sanitize_multiline(warning));
    }
    match action {
        ConfigAction::Show => println!("{}", json_pretty(&config.to_json())?),
        ConfigAction::Set { name, value } => {
            let restart_needed = config.set(&name, &value)?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "set": name,
                    "value": value,
                    "restart_needed": restart_needed,
                }))?
            );
        }
    }
    Ok(())
}

fn run_trace(paths: &DaemonPaths, action: &TraceAction) -> anyhow::Result<()> {
    match action {
        TraceAction::Tail { limit } => {
            for line in veytron_cli::trace::tail_trace(&paths.data_dir, *limit)? {
                println!("{}", sanitize_multiline(&line));
            }
        }
    }
    Ok(())
}

fn run_activity(paths: &DaemonPaths, action: &ActivityAction) -> anyhow::Result<()> {
    match action {
        ActivityAction::Status => {
            use veytron_cli::activity::FocusSource as _;
            let mut source = veytron_cli::activity::default_focus_source();
            let observation = source.current_focus();
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "source": observation.source_label,
                    "app": observation.app,
                    "degraded": observation.degraded,
                }))?
            );
        }
        ActivityAction::Report { days_ago } => {
            let store = veytron_cli::store::Store::open(&paths.db())?;
            let sessions = store.activity_sessions()?;
            let now = veytron_cli::store::now_unix_ms();
            let day_ms = 24 * 60 * 60 * 1000_i64;
            let day_start = (now / day_ms - *days_ago) * day_ms;
            let report = veytron_cli::activity::daily_report(&sessions, day_start);
            println!("{}", json_pretty(&report)?);
        }
    }
    Ok(())
}

/// Reads a JSON file tolerating a UTF-8 BOM (PowerShell
/// `Set-Content -Encoding utf8` writes one; `serde_json` rejects it).
fn read_json_file<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> anyhow::Result<T> {
    let text = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(text.trim_start_matches('\u{feff}'))?)
}

fn os_reauth() -> std::sync::Arc<dyn veytron_runtime::Reauthenticator> {
    std::sync::Arc::new(veytron_cli::reauth::OsReauthenticator::new())
}

fn run_audit(paths: &DaemonPaths, action: AuditAction) -> anyhow::Result<()> {
    match action {
        AuditAction::List {
            since,
            capability,
            kind,
            limit,
            json: _,
        } => {
            let entries = veytron_cli::surface::audit_list(
                &paths.db(),
                &veytron_cli::surface::AuditListFilter {
                    since_unix_ms: since,
                    capability_id: capability,
                    kind,
                    limit,
                },
            )?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "schema_version": 1,
                    "entries": entries,
                }))?
            );
        }
        AuditAction::Verify { json: _ } => {
            let verification = veytron_cli::surface::audit_verify(&paths.db())?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "schema_version": 1,
                    "ok": true,
                    "verification": verification,
                }))?
            );
        }
        AuditAction::Checkpoint { confirm } => {
            let checkpoint = veytron_cli::surface::audit_checkpoint(
                &paths.db(),
                confirm,
                interactive(),
                &os_reauth(),
            )?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "schema_version": 1,
                    "checkpoint_seq": checkpoint.seq,
                    "head_hash": checkpoint.head_hash,
                    "key_fingerprint": checkpoint.public_key_hex.chars().take(16).collect::<String>(),
                }))?
            );
        }
    }
    Ok(())
}

fn run_journal(paths: &DaemonPaths, action: JournalAction) -> anyhow::Result<()> {
    match action {
        JournalAction::List {
            limit,
            capability,
            state,
            since,
            json: _,
        } => {
            let rows = veytron_cli::surface::journal_list(
                &paths.db(),
                limit,
                capability.as_deref(),
                state.as_deref(),
                since,
            )?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "schema_version": 1,
                    "journal": rows,
                }))?
            );
        }
    }
    Ok(())
}

fn run_events(paths: &DaemonPaths, action: EventsAction) -> anyhow::Result<()> {
    match action {
        EventsAction::List {
            subscriber,
            topic,
            publisher,
            limit,
            json: _,
        } => {
            let poll = veytron_cli::surface::events_poll(
                &paths.db(),
                &subscriber,
                &topic,
                &publisher,
                limit,
                false,
            )?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "schema_version": 1,
                    "poll": poll,
                }))?
            );
        }
        EventsAction::Subscribe {
            subscriber,
            topic,
            publisher,
            limit,
            ack,
            json: _,
        } => {
            let poll = veytron_cli::surface::events_poll(
                &paths.db(),
                &subscriber,
                &topic,
                &publisher,
                limit,
                ack,
            )?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "schema_version": 1,
                    "poll": poll,
                }))?
            );
        }
        EventsAction::Ack {
            subscriber,
            topic,
            publisher,
            seq,
        } => {
            let offset = veytron_cli::surface::events_ack(
                &paths.db(),
                &subscriber,
                &topic,
                &publisher,
                seq,
            )?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "schema_version": 1,
                    "subscriber": subscriber,
                    "topic": topic,
                    "publisher_id": publisher,
                    "offset_seq": offset,
                }))?
            );
        }
        EventsAction::Offsets {
            subscriber,
            json: _,
        } => {
            let offsets = veytron_cli::surface::events_offsets(&paths.db(), subscriber.as_deref())?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "schema_version": 1,
                    "offsets": offsets,
                }))?
            );
        }
    }
    Ok(())
}

fn run_grant(paths: &DaemonPaths, action: GrantAction) -> anyhow::Result<()> {
    match action {
        GrantAction::List { json: _ } => {
            let grants = veytron_cli::surface::grant_list(&paths.db())?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "schema_version": 1,
                    "grants": grants,
                }))?
            );
        }
        GrantAction::Revoke { target } => match target {
            GrantRevokeTarget::Policy {
                capability_id,
                principal,
                confirm,
            } => {
                let principal = parse_principal(&principal)?;
                let version = veytron_cli::surface::grant_revoke_policy(
                    &paths.db(),
                    &capability_id,
                    principal,
                    confirm,
                    interactive(),
                    &os_reauth(),
                )?;
                println!(
                    "policy grant revoked for {} (policy version {version})",
                    sanitize_text(&capability_id)
                );
            }
            GrantRevokeTarget::Path { path, confirm } => {
                veytron_cli::surface::grant_revoke_path(
                    &paths.db(),
                    &path,
                    confirm,
                    interactive(),
                    &os_reauth(),
                )?;
                println!(
                    "path grant revoked for {}",
                    sanitize_text(&path.to_string_lossy())
                );
            }
        },
    }
    Ok(())
}

fn run_policy(paths: &DaemonPaths, action: PolicyAction) -> anyhow::Result<()> {
    match action {
        PolicyAction::List => {
            let (version, rules) = veytron_cli::app::policy_list(&paths.db())?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "policy_version": version,
                    "rules": rules.iter().map(|r| serde_json::json!({
                        "capability_id": r.capability_id.as_str(),
                        "principal": format!("{:?}", r.principal),
                        "decision": r.decision.as_str(),
                        "created_at_unix_ms": r.created_at_unix_ms,
                        "expires_at_unix_ms": r.expires_at_unix_ms,
                        "triggers": r.triggers,
                    })).collect::<Vec<_>>(),
                }))?
            );
        }
        PolicyAction::Set {
            capability_id,
            principal,
            decision,
            confirm,
            expires_days,
            triggers,
            confirm_again,
        } => {
            let principal = parse_principal(&principal)?;
            let decision = parse_decision(&decision)?;
            let triggers = if triggers.is_empty() {
                None
            } else {
                Some(
                    triggers
                        .iter()
                        .map(|trigger| parse_trigger(trigger))
                        .collect::<anyhow::Result<Vec<_>>>()?,
                )
            };
            let version = veytron_cli::app::policy_set(
                &paths.db(),
                &capability_id,
                principal,
                decision,
                confirm,
                &veytron_cli::app::PolicySetOptions {
                    expires_days,
                    triggers,
                    double_confirmed: confirm_again,
                },
            )?;
            println!("policy updated (version {version})");
        }
        PolicyAction::PathGrantList => {
            let grants = veytron_cli::app::path_grant_list(&paths.db())?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "path_grants": grants.iter().map(|g| serde_json::json!({
                        "path": g.path.to_string_lossy(),
                        "write": g.write,
                    })).collect::<Vec<_>>(),
                }))?
            );
        }
        PolicyAction::PathGrantAdd {
            path,
            write,
            confirm,
        } => {
            let version = veytron_cli::app::path_grant_add(&paths.db(), &path, write, confirm)?;
            println!("path grant added (grant version {version})");
        }
        PolicyAction::PathGrantRemove { path, confirm } => {
            let removed = veytron_cli::app::path_grant_remove(&paths.db(), &path, confirm)?;
            println!(
                "{}",
                if removed {
                    "path grant removed"
                } else {
                    "no such path grant"
                }
            );
        }
    }
    Ok(())
}

fn parse_trigger(raw: &str) -> anyhow::Result<veytron_core::TriggerSource> {
    match raw {
        "manual" => Ok(veytron_core::TriggerSource::Manual),
        "schedule" => Ok(veytron_core::TriggerSource::Schedule),
        "event" => Ok(veytron_core::TriggerSource::Event),
        other => anyhow::bail!("unknown trigger: {other} (manual, schedule or event)"),
    }
}

fn parse_principal(raw: &str) -> anyhow::Result<veytron_core::PrincipalKind> {
    match raw {
        "user" => Ok(veytron_core::PrincipalKind::User),
        "agent" => Ok(veytron_core::PrincipalKind::Agent),
        "workflow-run" => Ok(veytron_core::PrincipalKind::WorkflowRun),
        "tool" => Ok(veytron_core::PrincipalKind::Tool),
        other => anyhow::bail!("unknown principal class: {other}"),
    }
}

fn parse_decision(raw: &str) -> anyhow::Result<veytron_runtime::Decision> {
    match raw {
        "allow" => Ok(veytron_runtime::Decision::Allow),
        "ask" => Ok(veytron_runtime::Decision::Ask),
        "deny" => Ok(veytron_runtime::Decision::Deny),
        other => anyhow::bail!("unknown decision: {other}"),
    }
}

#[derive(Debug, Subcommand)]
enum ToolAction {
    /// Verify and install a signed package directory (interactive
    /// confirm + OS re-authentication; the public key is pinned).
    Install {
        /// Package directory containing veytron-tool.json,
        /// SHA256SUMS and signature.hex.
        package_dir: PathBuf,
        /// Ed25519 public key (hex) the package signature must
        /// verify under; pinned for every later load.
        #[arg(long)]
        public_key: String,
        /// Confirm the install explicitly after reviewing grants.
        #[arg(long)]
        confirm: bool,
    },
    /// List installed native tools.
    List,
    /// Remove one installed native tool and its install tree.
    Remove {
        /// Tool id.
        tool_id: String,
    },
    /// Run one capability of an installed tool in the sandbox.
    Run {
        /// Tool id.
        tool_id: String,
        /// Capability id.
        capability_id: String,
        /// JSON input file (never argv).
        #[arg(long)]
        input_file: Option<PathBuf>,
        /// Read JSON input from stdin.
        #[arg(long)]
        input_stdin: bool,
    },
}

async fn run_tool(paths: &DaemonPaths, action: ToolAction) -> anyhow::Result<()> {
    match action {
        ToolAction::Install {
            package_dir,
            public_key,
            confirm,
        } => {
            // Verify first so the user confirms the real manifest
            // and grants, then re-authenticate the persistent grant.
            let manifest = veytron_cli::native_tool::verify_package(&package_dir, &public_key)?;
            eprintln!(
                "install tool {} {} capabilities={:?} path_permissions={:?} network_permissions={:?} secrets={:?}",
                manifest.id,
                manifest.version,
                manifest
                    .capabilities
                    .iter()
                    .map(|c| &c.id)
                    .collect::<Vec<_>>(),
                manifest.path_permissions,
                manifest.network_permissions,
                manifest.secrets,
            );
            let interactive = interactive();
            if !interactive || !confirm {
                anyhow::bail!(
                    "installing a native tool requires an interactive terminal and --confirm"
                );
            }
            let store = std::sync::Arc::new(std::sync::Mutex::new(
                veytron_cli::store::Store::open(&paths.db())?,
            ));
            let audited = veytron_cli::reauth::AuditedReauthenticator::new(
                std::sync::Arc::new(veytron_cli::reauth::OsReauthenticator::new())
                    as std::sync::Arc<dyn veytron_runtime::Reauthenticator>,
                std::sync::Arc::clone(&store),
                &manifest.id,
            );
            veytron_runtime::Reauthenticator::reauthenticate(
                &audited,
                &format!("install native tool {} {}", manifest.id, manifest.version),
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
            let mut guard = store
                .lock()
                .map_err(|_| anyhow::anyhow!("store lock poisoned"))?;
            let output = veytron_cli::native_tool::install_package(
                &mut guard,
                &paths.data_dir,
                &package_dir,
                &public_key,
            )?;
            println!("{}", json_pretty(&output)?);
        }
        ToolAction::List => {
            let store = veytron_cli::store::Store::open(&paths.db())?;
            let tools: Vec<_> = store
                .native_tools()?
                .iter()
                .map(|record| {
                    serde_json::json!({
                        "tool_id": record.tool_id,
                        "version": record.version,
                        "install_dir": record.install_dir,
                    })
                })
                .collect();
            println!("{}", json_pretty(&serde_json::json!({ "tools": tools }))?);
        }
        ToolAction::Remove { tool_id } => {
            let mut store = veytron_cli::store::Store::open(&paths.db())?;
            let record = store.native_tool(&tool_id)?;
            if !store.remove_native_tool_with_audit(&tool_id)? {
                anyhow::bail!("no native tool installed as {tool_id}");
            }
            if let Some(record) = record {
                // Install files are read-only; restore writability
                // for removal of exactly the recorded tree.
                fn make_writable(dir: &std::path::Path) {
                    if let Ok(entries) = std::fs::read_dir(dir) {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if path.is_dir() {
                                make_writable(&path);
                            } else if let Ok(meta) = std::fs::metadata(&path) {
                                let mut permissions = meta.permissions();
                                #[allow(clippy::permissions_set_readonly_false)]
                                permissions.set_readonly(false);
                                let _ = std::fs::set_permissions(&path, permissions);
                            }
                        }
                    }
                }
                make_writable(&record.install_dir);
                std::fs::remove_dir_all(&record.install_dir)?;
            }
            println!(
                "{}",
                json_pretty(&serde_json::json!({ "removed": tool_id }))?
            );
        }
        ToolAction::Run {
            tool_id,
            capability_id,
            input_file,
            input_stdin,
        } => {
            let input =
                veytron_cli::secret_input::read_sensitive_json(input_file.as_deref(), input_stdin)
                    .map_err(anyhow::Error::msg)?;
            let store = veytron_cli::store::Store::open(&paths.db())?;
            let record = store
                .native_tool(&tool_id)?
                .ok_or_else(|| anyhow::anyhow!("no native tool installed as {tool_id}"))?;
            let output =
                veytron_cli::native_tool::run_tool(&record, &paths.data_dir, &capability_id, input)
                    .await?;
            println!("{}", json_pretty(&output)?);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn run_mcp(paths: &DaemonPaths, action: McpAction) -> anyhow::Result<()> {
    match action {
        McpAction::RemoteRegister {
            server_id,
            url,
            authorization_endpoint,
            token_endpoint,
            client_id,
            confirm,
        } => {
            if !confirm {
                anyhow::bail!("remote registration requires --confirm");
            }
            veytron_cli::remote_mcp::validate_remote_url(&url)?;
            let record = veytron_cli::store::RemoteMcpRecord {
                server_id: server_id.clone(),
                url: url.clone(),
                authorization_endpoint: authorization_endpoint.clone(),
                token_endpoint: token_endpoint.clone(),
                client_id: client_id.clone(),
            };
            if let (Some(auth), Some(token), Some(client)) =
                (&authorization_endpoint, &token_endpoint, &client_id)
            {
                let (listener, redirect_uri) = veytron_cli::remote_mcp::bind_callback().await?;
                let pkce = veytron_cli::remote_mcp::pkce();
                let state = veytron_cli::remote_mcp::oauth_state();
                let auth_url = veytron_cli::remote_mcp::authorization_url(
                    auth,
                    client,
                    &redirect_uri,
                    &state,
                    &pkce.challenge,
                    &url,
                );
                eprintln!("open this URL to authorize:\n{auth_url}");
                let code = veytron_cli::remote_mcp::wait_callback(listener, &state).await?;
                let tokens = veytron_cli::remote_mcp::exchange_code(
                    token,
                    client,
                    &code,
                    &redirect_uri,
                    &pkce.verifier,
                    &url,
                )
                .await?;
                let secrets = veytron_cli::keychain::KeychainSecretStore;
                veytron_runtime::SecretStore::set(
                    &secrets,
                    &format!("mcp-remote:{server_id}:access"),
                    &veytron_runtime::SecretValue::new(tokens.access_token.into_bytes()),
                )?;
                if let Some(refresh) = tokens.refresh_token {
                    veytron_runtime::SecretStore::set(
                        &secrets,
                        &format!("mcp-remote:{server_id}:refresh"),
                        &veytron_runtime::SecretValue::new(refresh.into_bytes()),
                    )?;
                }
            }
            let mut store = veytron_cli::store::Store::open(&paths.db())?;
            store.register_remote_mcp_with_audit(
                &record,
                &serde_json::json!({"url": url}).to_string(),
            )?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({"registered": server_id, "url": url}))?
            );
        }
        McpAction::RemoteList => {
            let store = veytron_cli::store::Store::open(&paths.db())?;
            println!(
                "{}",
                json_pretty(&serde_json::to_value(store.remote_mcp_servers()?)?)?
            );
        }
        McpAction::RemoteDiscover { server_id } => {
            let store = veytron_cli::store::Store::open(&paths.db())?;
            let record = store
                .remote_mcp_servers()?
                .into_iter()
                .find(|record| record.server_id == server_id)
                .ok_or_else(|| anyhow::anyhow!("no remote MCP server {server_id}"))?;
            let secrets = veytron_cli::keychain::KeychainSecretStore;
            let bearer = veytron_runtime::SecretStore::get(
                &secrets,
                &format!("mcp-remote:{server_id}:access"),
            )
            .ok()
            .map(|secret| secret.expose().to_owned());
            let mut client =
                veytron_cli::remote_mcp::RemoteMcpClient::new(record.url.clone(), bearer);
            let server = client.initialize().await?;
            let tools = client.list_tools().await?;
            println!(
                "{}",
                json_pretty(&serde_json::json!({"server": server, "tools": tools}))?
            );
        }
        McpAction::Catalog => {
            let presets: Vec<_> = veytron_runtime::MCP_PRESETS
                .iter()
                .map(|preset| {
                    serde_json::json!({
                        "id": preset.id,
                        "name": preset.name,
                        "kind": if preset.remote_url.is_some() { "remote" } else { "local" },
                        "endpoint": preset.remote_url.or(preset.local_command),
                        "description": preset.description,
                    })
                })
                .collect();
            println!("{}", json_pretty(&presets)?);
        }
        McpAction::Connect { preset, confirm } => {
            if !confirm {
                anyhow::bail!("connecting a service requires --confirm");
            }
            let preset = veytron_runtime::MCP_PRESETS
                .iter()
                .find(|candidate| candidate.id == preset)
                .ok_or_else(|| anyhow::anyhow!("unknown MCP preset {preset}; see mcp catalog"))?;
            if let Some(url) = preset.remote_url {
                let mut store = veytron_cli::store::Store::open(&paths.db())?;
                let record = veytron_cli::store::RemoteMcpRecord {
                    server_id: preset.id.to_owned(),
                    url: url.to_owned(),
                    authorization_endpoint: None,
                    token_endpoint: None,
                    client_id: None,
                };
                store.register_remote_mcp_with_audit(&record, "{\"source\":\"catalog\"}")?;
                println!(
                    "connected {} (remote {}); run mcp remote-discover --server-id {}",
                    preset.name, url, preset.id
                );
            } else if let Some(command) = preset.local_command {
                let record = veytron_cli::store::McpServerRecord {
                    server_id: preset.id.to_owned(),
                    argv: command.split_whitespace().map(str::to_owned).collect(),
                    schemes: Vec::new(),
                    path_grants: Vec::new(),
                    secret_env: Vec::new(),
                    sampling_max_tokens: None,
                    sampling_local_only: false,
                    sampling_max_requests: None,
                    sampling_max_cost_micros: None,
                };
                let output = veytron_cli::app::mcp_register(
                    &paths.db(),
                    &record,
                    confirm,
                    &(std::sync::Arc::new(veytron_cli::reauth::OsReauthenticator::new())
                        as std::sync::Arc<dyn veytron_runtime::Reauthenticator>),
                )?;
                println!("{}", json_pretty(&output)?);
            }
        }
        McpAction::RemoteRun {
            capability_id,
            server_id,
            input_file,
            input_stdin,
        } => {
            let input =
                veytron_cli::secret_input::read_sensitive_json(input_file.as_deref(), input_stdin)
                    .map_err(anyhow::Error::msg)?;
            let output =
                veytron_cli::app::remote_mcp_run(&paths.db(), &server_id, &capability_id, input)
                    .await?;
            println!("{}", json_pretty(&output)?);
        }
        McpAction::Register {
            server_id,
            schemes,
            path_grants,
            secret_env,
            sampling_max_tokens,
            sampling_local_only,
            sampling_max_requests,
            sampling_max_cost_micros,
            confirm,
            argv,
        } => {
            let record = veytron_cli::store::McpServerRecord {
                server_id,
                argv,
                schemes,
                path_grants,
                secret_env,
                sampling_max_tokens,
                sampling_local_only,
                sampling_max_requests,
                sampling_max_cost_micros,
            };
            let output = veytron_cli::app::mcp_register(
                &paths.db(),
                &record,
                confirm,
                &(std::sync::Arc::new(veytron_cli::reauth::OsReauthenticator::new())
                    as std::sync::Arc<dyn veytron_runtime::Reauthenticator>),
            )?;
            println!("{}", json_pretty(&output)?);
        }
        McpAction::List => {
            let output = veytron_cli::app::mcp_list(&paths.db())?;
            println!("{}", json_pretty(&output)?);
        }
        McpAction::Remove { server_id } => {
            let output = veytron_cli::app::mcp_remove(&paths.db(), &server_id)?;
            println!("{}", json_pretty(&output)?);
        }

        McpAction::Discover {
            server_id,
            schemes,
            path_grants,
            sampling_max_tokens,
            sampling_local_only,
            sampling_max_requests,
            sampling_max_cost_micros,
            sampling_confirm,
            argv,
        } => {
            let output = veytron_cli::app::mcp_run(
                &paths.db(),
                &paths.data_dir,
                &server_id,
                argv,
                schemes,
                path_grants,
                None,
                serde_json::json!({}),
                sampling_max_tokens,
                sampling_local_only,
                sampling_max_requests,
                sampling_max_cost_micros,
                sampling_confirm,
                &(std::sync::Arc::new(veytron_cli::reauth::OsReauthenticator::new())
                    as std::sync::Arc<dyn veytron_runtime::Reauthenticator>),
            )
            .await?;
            println!("{}", json_pretty(&output)?);
        }
        McpAction::Run {
            capability_id,
            input_file,
            input_stdin,
            server_id,
            schemes,
            path_grants,
            sampling_max_tokens,
            sampling_local_only,
            sampling_max_requests,
            sampling_max_cost_micros,
            sampling_confirm,
            argv,
        } => {
            let input =
                veytron_cli::secret_input::read_sensitive_json(input_file.as_deref(), input_stdin)
                    .map_err(anyhow::Error::msg)?;
            let output = veytron_cli::app::mcp_run(
                &paths.db(),
                &paths.data_dir,
                &server_id,
                argv,
                schemes,
                path_grants,
                Some(&capability_id),
                input,
                sampling_max_tokens,
                sampling_local_only,
                sampling_max_requests,
                sampling_max_cost_micros,
                sampling_confirm,
                &(std::sync::Arc::new(veytron_cli::reauth::OsReauthenticator::new())
                    as std::sync::Arc<dyn veytron_runtime::Reauthenticator>),
            )
            .await?;
            println!("{}", json_pretty(&output)?);
        }
    }
    Ok(())
}

fn interactive() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn automation(paths: &DaemonPaths) -> anyhow::Result<veytron_cli::automation::Automation> {
    let approver: std::sync::Arc<dyn veytron_runtime::Approver> = if interactive() {
        std::sync::Arc::new(veytron_cli::app::TtyApprover)
    } else {
        std::sync::Arc::new(veytron_runtime::DenyApprover)
    };
    Ok(veytron_cli::automation::Automation::open(
        &paths.db(),
        None,
        approver,
    )?)
}

async fn run_schedule(paths: &DaemonPaths, action: ScheduleAction) -> anyhow::Result<()> {
    let mut automation = automation(paths)?;
    let now = veytron_cli::store::now_unix_ms();
    match action {
        ScheduleAction::Create { file, confirm } => {
            let schedule: veytron_runtime::Schedule = read_json_file(&file)?;
            let created = automation.create_schedule(schedule, now, confirm)?;
            println!("{}", json_pretty(&created)?);
        }
        ScheduleAction::List => {
            let store = automation.store();
            let guard = store.lock().map_err(|_| anyhow::anyhow!("store lock"))?;
            println!("{}", json_pretty(&guard.list_schedules()?)?);
        }
        ScheduleAction::Enable { schedule_id } => {
            let schedule = automation.set_schedule_state(&schedule_id, true, now)?;
            println!("{}", json_pretty(&schedule)?);
        }
        ScheduleAction::Disable { schedule_id } => {
            let schedule = automation.set_schedule_state(&schedule_id, false, now)?;
            println!("{}", json_pretty(&schedule)?);
        }
        ScheduleAction::Delete {
            schedule_id,
            confirm,
        } => {
            if !interactive() || !confirm {
                anyhow::bail!("schedule deletion requires an interactive terminal and --confirm");
            }
            let store = automation.store();
            let guard = store.lock().map_err(|_| anyhow::anyhow!("store lock"))?;
            println!("deleted: {}", guard.delete_schedule(&schedule_id)?);
        }
        ScheduleAction::Tick => {
            let report = automation.tick(now).await;
            println!("{}", json_pretty(&report)?);
        }
        ScheduleAction::Occurrences { schedule_id } => {
            let store = automation.store();
            let guard = store.lock().map_err(|_| anyhow::anyhow!("store lock"))?;
            println!("{}", json_pretty(&guard.list_occurrences(&schedule_id)?)?);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)] // one arm per CLI action
async fn run_workflow(paths: &DaemonPaths, action: WorkflowAction) -> anyhow::Result<()> {
    let mut automation = automation(paths)?;
    match action {
        WorkflowAction::Register { file, confirm } => {
            let definition: veytron_runtime::WorkflowDefinition = read_json_file(&file)?;
            let scope = veytron_runtime::validate_definition(
                &definition,
                automation.snapshot(),
                automation.policy(),
                veytron_core::TriggerSource::Schedule,
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
            let preview = veytron_runtime::build_preview(&definition, &scope, None);
            print_preview(&preview.text);
            print_path_grants_preview(&definition);
            if !interactive() || !confirm {
                anyhow::bail!(
                    "registration requires an interactive terminal and --confirm after reviewing the preview"
                );
            }
            let registered = automation.register_workflow(definition, true)?;
            println!(
                "registered {} v{}",
                sanitize_text(&registered.definition.id),
                registered.definition.version
            );
        }
        WorkflowAction::List => {
            let store = automation.store();
            let guard = store.lock().map_err(|_| anyhow::anyhow!("store lock"))?;
            let workflows: Vec<_> = guard
                .list_workflows()?
                .iter()
                .map(|workflow| {
                    serde_json::json!({
                        "id": workflow.definition.id,
                        "version": workflow.definition.version.to_string(),
                        "title": workflow.definition.title,
                        "non_deterministic": workflow.definition.non_deterministic(),
                        "steps": workflow.definition.steps.len(),
                    })
                })
                .collect();
            println!("{}", json_pretty(&workflows)?);
        }
        WorkflowAction::Show {
            workflow_id,
            version,
        } => {
            let workflow = automation.load_workflow(&workflow_id, version.as_deref())?;
            println!("{}", json_pretty(&workflow)?);
        }
        WorkflowAction::Run {
            workflow_id,
            version,
            input_file,
            input_stdin,
        } => {
            let input =
                veytron_cli::secret_input::read_sensitive_json(input_file.as_deref(), input_stdin)
                    .map_err(anyhow::Error::msg)?;
            let run = automation
                .run_workflow(&workflow_id, version.as_deref(), input)
                .await?;
            println!(
                "{}",
                json_pretty(&veytron_cli::automation::summarize_run(&run))?
            );
        }
        WorkflowAction::Resume { run_id } => {
            let run = automation.resume_run(&run_id).await?;
            println!(
                "{}",
                json_pretty(&veytron_cli::automation::summarize_run(&run))?
            );
        }
        WorkflowAction::Runs => {
            let store = automation.store();
            let runs = {
                let guard = store.lock().map_err(|_| anyhow::anyhow!("store lock"))?;
                guard.list_runs(20)?
            };
            let summaries: Vec<_> = runs
                .iter()
                .map(veytron_cli::automation::summarize_run)
                .collect();
            println!("{}", json_pretty(&summaries)?);
        }
        WorkflowAction::InstanceCreate {
            instance_id,
            workflow_id,
            variables_file,
            trigger,
            max_runs_per_hour,
        } => {
            let variables = match &variables_file {
                Some(file) => read_json_file::<serde_json::Value>(file)?,
                None => serde_json::json!({}),
            };
            let trigger = parse_workflow_trigger(&trigger)?;
            let instance = automation.create_instance(
                &instance_id,
                &workflow_id,
                variables,
                trigger,
                max_runs_per_hour,
            )?;
            println!("{}", json_pretty(&instance)?);
        }
        WorkflowAction::InstanceList => {
            let store = automation.store();
            let guard = store.lock().map_err(|_| anyhow::anyhow!("store lock"))?;
            println!("{}", json_pretty(&guard.list_instances()?)?);
        }
        WorkflowAction::InstanceRun { instance_id } => {
            let run = automation
                .run_instance(&instance_id, serde_json::json!({"manual": true}))
                .await?;
            println!(
                "{}",
                json_pretty(&veytron_cli::automation::summarize_run(&run))?
            );
        }
        WorkflowAction::InstanceStop { instance_id } => {
            automation.stop_instance(&instance_id)?;
            println!("stopped {}", sanitize_text(&instance_id));
        }
        WorkflowAction::DailyReportSetup {
            report_dir,
            timezone,
            mcp_capability,
            confirm,
        } => {
            let report_dir = std::fs::canonicalize(&report_dir)
                .unwrap_or(report_dir)
                .to_string_lossy()
                .into_owned();
            let definition = veytron_cli::automation::daily_report_definition(
                &report_dir,
                &timezone,
                mcp_capability.as_deref(),
            );
            let scope = veytron_runtime::validate_definition(
                &definition,
                automation.snapshot(),
                automation.policy(),
                veytron_core::TriggerSource::Schedule,
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
            print_preview(&veytron_runtime::build_preview(&definition, &scope, None).text);
            print_path_grants_preview(&definition);
            if !interactive() || !confirm {
                anyhow::bail!(
                    "daily-report setup requires an interactive terminal and --confirm after reviewing the preview"
                );
            }
            let registered = automation.register_workflow(definition, true)?;
            let schedule = automation.create_schedule(
                veytron_cli::automation::daily_report_schedule(&timezone),
                veytron_cli::store::now_unix_ms(),
                confirm,
            )?;
            println!(
                "registered {} v{}; schedule {} next fire {:?}",
                sanitize_text(&registered.definition.id),
                registered.definition.version,
                sanitize_text(&schedule.id),
                schedule.next_fire_at_ms
            );
        }
        WorkflowAction::Draft {
            instruction_file,
            instruction_stdin,
            edit,
        } => {
            let instruction = veytron_cli::secret_input::read_sensitive_text(
                instruction_file.as_deref(),
                instruction_stdin,
                "instruction",
            )?;
            // Real authoring path: designated main agent, else direct
            // llm.chat, else model_unavailable (deterministic
            // workflows keep running either way).
            let service = automation.authoring(None);
            let base = match &edit {
                Some(workflow_id) => Some(automation.load_workflow(workflow_id, None)?),
                None => None,
            };
            let draft = service
                .create_draft(
                    uuid::Uuid::now_v7().to_string(),
                    &instruction,
                    base.as_ref(),
                    automation.snapshot(),
                    automation.policy(),
                    veytron_cli::store::now_unix_ms(),
                )
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            print_preview(&draft.preview.text);
            print_path_grants_preview(&draft.definition);
            println!("draft {} pending approval", sanitize_text(&draft.draft_id));
        }
        WorkflowAction::Drafts => {
            let store = automation.store();
            let guard = store.lock().map_err(|_| anyhow::anyhow!("store lock"))?;
            let drafts: Vec<_> = guard
                .list_drafts()?
                .iter()
                .map(|draft| {
                    serde_json::json!({
                        "draft_id": draft.draft_id,
                        "state": draft.state.as_str(),
                        "workflow": draft.definition.id,
                        "version": draft.definition.version.to_string(),
                        "cost_micros": draft.cost.cost_micros,
                    })
                })
                .collect();
            println!("{}", json_pretty(&drafts)?);
        }
        WorkflowAction::DraftShow { draft_id } => {
            let store = automation.store();
            let guard = store.lock().map_err(|_| anyhow::anyhow!("store lock"))?;
            let draft = guard
                .load_draft(&draft_id)?
                .ok_or_else(|| anyhow::anyhow!("draft {draft_id} not found"))?;
            print_preview(&draft.preview.text);
            print_path_grants_preview(&draft.definition);
            println!("{}", json_pretty(&draft.cost)?);
        }
        WorkflowAction::DraftApprove { draft_id, confirm } => {
            if !interactive() || !confirm {
                anyhow::bail!("draft approval requires an interactive terminal and --confirm");
            }
            {
                let store = automation.store();
                let guard = store.lock().map_err(|_| anyhow::anyhow!("store lock"))?;
                if let Some(draft) = guard.load_draft(&draft_id)? {
                    print_preview(&draft.preview.text);
                    print_path_grants_preview(&draft.definition);
                }
            }
            let registered = automation.approve_draft(&draft_id, true)?;
            println!(
                "registered {} v{}",
                sanitize_text(&registered.definition.id),
                registered.definition.version
            );
        }
        WorkflowAction::DraftReject { draft_id, confirm } => {
            if !interactive() || !confirm {
                anyhow::bail!("draft rejection requires an interactive terminal and --confirm");
            }
            automation
                .authoring(None)
                .reject_draft(&draft_id, true)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            println!("draft {} rejected", sanitize_text(&draft_id));
        }
    }
    Ok(())
}

fn open_agents(
    paths: &DaemonPaths,
) -> anyhow::Result<(
    std::sync::Arc<veytron_cli::agent_host::AgentService>,
    veytron_runtime::RegistrySnapshot,
    veytron_runtime::PolicyEngine,
    veytron_cli::app::SharedStore,
)> {
    let automation = automation(paths)?;
    Ok((
        automation.agents(),
        automation.snapshot().clone(),
        automation.policy().clone(),
        automation.store(),
    ))
}

/// Connects to the daemon's authenticated IPC channel, starting
/// the daemon detached first when it is not running. Approval
/// prompts are relayed to this terminal only when it is
/// interactive; otherwise the session declares non-interactive and
/// the daemon denies `ask` decisions without prompting.
async fn ipc_client(paths: &DaemonPaths) -> anyhow::Result<veytron_cli::ipc::IpcClient> {
    daemon::ensure_running(paths)?;
    let approver: std::sync::Arc<dyn veytron_runtime::Approver> = if interactive() {
        std::sync::Arc::new(veytron_cli::app::TtyApprover)
    } else {
        std::sync::Arc::new(veytron_runtime::DenyApprover)
    };
    // The daemon may still be publishing its token/socket right
    // after a start race; retry briefly before giving up.
    let mut last_error = None;
    for _ in 0..20 {
        match veytron_cli::ipc::IpcClient::connect(paths, interactive(), approver.clone()).await {
            Ok(client) => return Ok(client),
            Err(error @ veytron_cli::ipc::IpcError::DaemonNotRunning(_)) => {
                last_error = Some(error);
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(last_error.map_or_else(
        || anyhow::anyhow!("daemon ipc unavailable"),
        anyhow::Error::from,
    ))
}

#[allow(clippy::too_many_lines)] // one arm per CLI action
async fn run_agent(paths: &DaemonPaths, action: AgentAction) -> anyhow::Result<()> {
    // `agent run` executes in the daemon over authenticated IPC
    // (issue #72): the CLI does not even open the store for it.
    // Registry management actions below remain local store
    // operations gated by their own interactive/reauth checks.
    if let AgentAction::Run {
        task_file,
        task_stdin,
        agent,
    } = action
    {
        let task = veytron_cli::secret_input::read_sensitive_text(
            task_file.as_deref(),
            task_stdin,
            "task",
        )?;
        let mut client = ipc_client(paths).await?;
        let output = client
            .request(
                "agent.run",
                serde_json::json!({ "agent": agent, "task": task }),
            )
            .await?;
        println!("{}", json_pretty(&output)?);
        return Ok(());
    }
    let (agents, _snapshot, _policy, _store) = open_agents(paths)?;
    match action {
        AgentAction::List => {
            let registry = agents.registry()?;
            let designation = registry.designation();
            let list: Vec<_> = registry
                .list()
                .iter()
                .map(|manifest| {
                    serde_json::json!({
                        "id": manifest.id,
                        "display_name": manifest.display_name,
                        "kind": format!("{:?}", manifest.kind),
                        "enabled": manifest.enabled,
                        "main": designation.main_agent_id.as_deref() == Some(manifest.id.as_str()),
                        "fallback": designation.fallback_agent_id.as_deref() == Some(manifest.id.as_str()),
                        "model_binding": manifest.model_binding,
                        "allowed_capabilities": manifest.allowed_capabilities,
                        "allowed_delegatees": manifest.allowed_delegatees,
                        "budget": manifest.budget,
                        "locality_pin": manifest.effective_locality().as_str(),
                    })
                })
                .collect();
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "agents": list,
                    "main_agent_id": designation.main_agent_id,
                    "fallback_agent_id": designation.fallback_agent_id,
                }))?
            );
        }
        AgentAction::Add { file, confirm } => {
            let value: serde_json::Value = read_json_file(&file)?;
            let manifest = veytron_runtime::parse_agent_manifest(&value)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            println!(
                "{}",
                sanitize_text(&format!(
                    "register agent {} ({}) capabilities={:?} delegatees={:?} locality={}",
                    manifest.id,
                    manifest.display_name,
                    manifest.allowed_capabilities,
                    manifest.allowed_delegatees,
                    manifest.effective_locality().as_str()
                ))
            );
            agents.add_agent(&manifest, interactive(), confirm)?;
            println!(
                "registered agent {} (not designated main; designation is a separate user act)",
                sanitize_text(&manifest.id)
            );
        }
        AgentAction::Remove { agent_id, confirm } => {
            agents.remove_agent(&agent_id, interactive(), confirm)?;
            println!("removed agent {}", sanitize_text(&agent_id));
        }
        AgentAction::Designate { agent_id, fallback } => {
            let main = (agent_id != "none").then_some(agent_id.as_str());
            let fallback = fallback
                .as_deref()
                .map(|value| (value != "none").then_some(value));
            let designation = agents.designate(
                &veytron_core::Principal::user(),
                interactive(),
                main,
                fallback,
            )?;
            println!(
                "{}",
                sanitize_text(&format!(
                    "designation updated: main={:?} fallback={:?} (auth: {:?})",
                    designation.main_agent_id,
                    designation.fallback_agent_id,
                    designation.auth_method
                ))
            );
        }
        AgentAction::Run { .. } => unreachable!("handled above"),
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn run_model(paths: &DaemonPaths, action: ModelAction) -> anyhow::Result<()> {
    let (agents, _snapshot, _policy, _store) = open_agents(paths)?;
    match action {
        ModelAction::List => {
            let providers: Vec<_> = agents
                .providers()?
                .iter()
                .map(|provider| {
                    serde_json::json!({
                        "id": provider.id,
                        "kind": format!("{:?}", provider.kind),
                        "base_url": provider.base_url,
                        "locality": provider.locality.as_str(),
                        "enabled": provider.enabled,
                        "secret_backend": agents.secret_backend(),
                        "models": provider.models,
                    })
                })
                .collect();
            println!("{}", json_pretty(&providers)?);
        }
        ModelAction::Presets => {
            let presets: Vec<_> = veytron_runtime::PROVIDER_PRESETS
                .iter()
                .map(|preset| {
                    serde_json::json!({
                        "id": preset.id,
                        "name": preset.name,
                        "kind": format!("{:?}", preset.kind),
                        "base_url": preset.base_url,
                        "local": preset.local,
                    })
                })
                .collect();
            println!("{}", json_pretty(&presets)?);
        }
        ModelAction::AddPreset {
            preset,
            model,
            confirm,
        } => {
            let preset = veytron_runtime::PROVIDER_PRESETS
                .iter()
                .find(|candidate| candidate.id == preset)
                .ok_or_else(|| {
                    anyhow::anyhow!("unknown provider preset {preset}; see model presets")
                })?;
            let config = veytron_runtime::ModelProviderConfig {
                id: preset.id.to_owned(),
                kind: preset.kind,
                base_url: preset.base_url.to_owned(),
                locality: if preset.local {
                    veytron_runtime::Locality::Local
                } else {
                    veytron_runtime::Locality::Cloud
                },
                secret_name: None,
                models: vec![veytron_runtime::ModelTrait {
                    model,
                    context_window_tokens: 128_000,
                    modalities: vec!["text".into()],
                    input_cost_micros_per_1k: 0,
                    output_cost_micros_per_1k: 0,
                    latency_class: veytron_runtime::LatencyClass::Medium,
                    tool_calling: true,
                    streaming: false,
                }],
                enabled: true,
            };
            let key = if preset.local {
                None
            } else {
                if !interactive() {
                    anyhow::bail!("API key entry requires an interactive terminal");
                }
                let line = veytron_cli::secret_input::read_secret_line(&format!(
                    "API key for {} (stored only in {}, input hidden): ",
                    preset.name,
                    sanitize_text(agents.secret_backend())
                ))?;
                let trimmed = line.as_str().trim();
                if trimmed.is_empty() {
                    anyhow::bail!("empty API key");
                }
                Some(veytron_runtime::SecretValue::new(
                    trimmed.as_bytes().to_vec(),
                ))
            };
            agents.add_model_provider(&config, key.as_ref(), interactive(), confirm)?;
            println!("registered {} from preset", preset.name);
        }
        ModelAction::Add {
            file,
            key_from_terminal,
            confirm,
        } => {
            let config: veytron_runtime::ModelProviderConfig = read_json_file(&file)?;
            let key = if key_from_terminal {
                if !interactive() {
                    anyhow::bail!("API key entry requires an interactive terminal");
                }
                let line = veytron_cli::secret_input::read_secret_line(&format!(
                    "API key for provider {} (stored only in {}, input hidden): ",
                    sanitize_text(&config.id),
                    sanitize_text(agents.secret_backend())
                ))?;
                let trimmed = line.as_str().trim();
                if trimmed.is_empty() {
                    anyhow::bail!("empty API key");
                }
                // Copy once, directly into the zeroizing
                // SecretValue; `line` itself is overwritten on drop.
                Some(veytron_runtime::SecretValue::new(
                    trimmed.as_bytes().to_vec(),
                ))
            } else {
                None
            };
            agents.add_model_provider(&config, key.as_ref(), interactive(), confirm)?;
            println!(
                "registered model provider {} ({})",
                sanitize_text(&config.id),
                config.locality.as_str()
            );
        }
        ModelAction::Remove {
            provider_id,
            confirm,
        } => {
            agents.remove_model_provider(&provider_id, interactive(), confirm)?;
            println!(
                "removed model provider {} and its keychain entry",
                sanitize_text(&provider_id)
            );
        }
        ModelAction::Route {
            action:
                RouteAction::Test {
                    local_only,
                    sensitive,
                    provider,
                    model,
                },
        } => {
            let request = veytron_runtime::ChatRequest {
                messages: vec![veytron_runtime::ChatMessage::user("route test")],
                tools: Vec::new(),
                provider_id: provider,
                model,
                locality_pin: if local_only {
                    veytron_runtime::LocalityPin::LocalOnly
                } else {
                    veytron_runtime::LocalityPin::Any
                },
                classification: if sensitive {
                    veytron_core::DataClassification::Sensitive
                } else {
                    veytron_core::DataClassification::Personal
                },
                max_output_tokens: 16,
                min_context_window_tokens: 0,
                stream: false,
                max_cost_micros: None,
            };
            let decision = agents.route_test(&request)?;
            println!("{}", json_pretty(&decision)?);
        }
    }
    Ok(())
}

fn run_budget(paths: &DaemonPaths, action: &BudgetAction) -> anyhow::Result<()> {
    let (agents, _snapshot, _policy, _store) = open_agents(paths)?;
    match action {
        BudgetAction::Show => {
            let usage = agents.model_usage(100)?;
            let mut totals: std::collections::BTreeMap<String, (u64, u64, u64)> =
                std::collections::BTreeMap::new();
            for record in &usage {
                let chain = record.principal_chain.join(" -> ");
                let entry = totals.entry(chain).or_default();
                entry.0 += record.input_tokens;
                entry.1 += record.output_tokens;
                entry.2 += record.cost_micros;
            }
            println!(
                "{}",
                json_pretty(&serde_json::json!({
                    "recent": usage,
                    "totals_by_principal_chain": totals.iter().map(|(chain, (input, output, cost))| {
                        serde_json::json!({
                            "chain": chain,
                            "input_tokens": input,
                            "output_tokens": output,
                            "cost_micros": cost,
                        })
                    }).collect::<Vec<_>>(),
                }))?
            );
        }
    }
    Ok(())
}

fn run_update(paths: &DaemonPaths, action: &UpdateAction) -> anyhow::Result<()> {
    use veytron_cli::update;
    let root_of = |root: &Option<PathBuf>| {
        root.clone()
            .unwrap_or_else(|| paths.data_dir.join("install"))
    };
    match action {
        UpdateAction::Status { root } => {
            let root = root_of(root);
            match update::read_state(&root)? {
                Some(state) => println!("{}", json_pretty(&state)?),
                None => println!(
                    "no version installed under {}",
                    sanitize_text(&root.display().to_string())
                ),
            }
        }
        UpdateAction::Install {
            artifact,
            metadata,
            confirm,
            root,
        } => {
            let metadata: update::UpdateMetadata =
                serde_json::from_str(&std::fs::read_to_string(metadata)?)?;
            let root = root_of(root);
            let now_unix = i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs(),
            )?;
            // Verify against the pinned key and show the result
            // before asking for confirmation, so --confirm is given
            // over authenticated metadata, never over a claim. The
            // install below re-verifies and then requires OS
            // re-authentication through the gate.
            let state = update::read_state(&root)?;
            for line in update::verify_metadata(&metadata, state.as_ref(), artifact, now_unix)? {
                println!("{}", sanitize_text(&line));
            }
            println!(
                "update {} (sequence {}, expires {}, floor {}, artifact sha256 {})",
                sanitize_text(&metadata.version),
                metadata.sequence,
                metadata.expires_at_unix,
                sanitize_text(&metadata.floor_version),
                sanitize_text(&metadata.artifact_sha256)
            );
            if !interactive() || !confirm {
                anyhow::bail!(
                    "review the verified metadata above, then re-run in an interactive \
                     terminal with --confirm; OS re-authentication will follow"
                );
            }
            std::fs::create_dir_all(&paths.data_dir)?;
            let store = veytron_cli::store::Store::open(&paths.db())?;
            let reauth =
                audited_update_reauth(store, &format!("update-install-{}", metadata.version));
            let gate = update::UpdateGate::new(interactive(), *confirm, &reauth);
            let report = update::install_update(&root, artifact, &metadata, now_unix, &gate)?;
            for line in &report.log {
                println!("{}", sanitize_text(line));
            }
            println!("active version: {}", sanitize_text(&report.state.current));
        }
        UpdateAction::Rollback {
            accept_backup_restore,
            confirm,
            root,
        } => {
            let root = root_of(root);
            match update::read_state(&root)? {
                Some(state) => println!(
                    "rollback {} -> {} (floor {})",
                    sanitize_text(&state.current),
                    sanitize_text(state.previous.as_deref().unwrap_or("(no previous version)")),
                    sanitize_text(&state.floor_version)
                ),
                None => println!(
                    "no version installed under {}",
                    sanitize_text(&root.display().to_string())
                ),
            }
            if !interactive() || !confirm {
                anyhow::bail!(
                    "review the versions above, then re-run in an interactive \
                     terminal with --confirm; OS re-authentication will follow"
                );
            }
            std::fs::create_dir_all(&paths.data_dir)?;
            let store = veytron_cli::store::Store::open(&paths.db())?;
            let db_schema = store.schema_version()?;
            let reauth = audited_update_reauth(store, "update-rollback");
            let gate = update::UpdateGate::new(interactive(), *confirm, &reauth);
            let report = update::rollback(&root, db_schema, *accept_backup_restore, &gate)?;
            for line in &report.log {
                println!("{}", sanitize_text(line));
            }
            println!("active version: {}", sanitize_text(&report.state.current));
        }
    }
    Ok(())
}

/// Audited OS re-authenticator for update install/rollback: the
/// platform verifier (Windows Hello or polkit) wrapped so every
/// attempt and outcome lands in the audit store, refusing the
/// operation when the audit write fails.
fn audited_update_reauth(
    store: veytron_cli::store::Store,
    correlation_id: &str,
) -> veytron_cli::reauth::AuditedReauthenticator {
    veytron_cli::reauth::AuditedReauthenticator::new(
        std::sync::Arc::new(veytron_cli::reauth::OsReauthenticator::new()),
        std::sync::Arc::new(std::sync::Mutex::new(store)),
        correlation_id,
    )
}

fn parse_workflow_trigger(raw: &str) -> anyhow::Result<veytron_runtime::WorkflowTrigger> {
    use veytron_runtime::WorkflowTrigger;
    let parts: Vec<&str> = raw.split(':').collect();
    match parts.as_slice() {
        ["manual"] => Ok(WorkflowTrigger::Manual),
        ["interval", ms] => Ok(WorkflowTrigger::Interval {
            interval_ms: ms.parse()?,
        }),
        ["event", topic] => Ok(WorkflowTrigger::Event {
            topic: (*topic).to_owned(),
        }),
        ["stream", topic] => Ok(WorkflowTrigger::Stream {
            topic: (*topic).to_owned(),
        }),
        ["loop", pause, max] => Ok(WorkflowTrigger::Loop {
            pause_ms: pause.parse()?,
            max_iterations: max.parse()?,
        }),
        _ => anyhow::bail!(
            "trigger must be manual, interval:<ms>, event:<topic> or loop:<pause_ms>:<max>"
        ),
    }
}
