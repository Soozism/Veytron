//! Thin CLI shell over `veytron_cli` (clap parse, then library calls).

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use veytron_cli::daemon::{self, DaemonPaths};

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
}

#[derive(Debug, Subcommand)]
enum CapabilityAction {
    /// List the catalog visible to the local user.
    List,
    /// Run one capability with JSON input.
    Run {
        /// Capability id, e.g. text.trim.generate.
        capability_id: String,
        /// JSON input object.
        #[arg(long, default_value = "{}")]
        input: String,
    },
}

#[derive(Debug, Subcommand)]
enum PolicyAction {
    /// List policy overrides.
    List,
    /// Set one override (interactive terminal only).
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
    },
}

#[derive(Debug, Subcommand)]
enum McpAction {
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
        /// Server command after `--`.
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Discover, then run one capability through policy and approval.
    Run {
        /// Capability id, e.g. mcp.alpha.echo.
        capability_id: String,
        /// JSON input object.
        #[arg(long, default_value = "{}")]
        input: String,
        /// Stable server install id.
        #[arg(long)]
        server_id: String,
        /// Approved resource URI scheme (repeatable).
        #[arg(long = "scheme")]
        schemes: Vec<String>,
        /// Read-only filesystem grant (repeatable).
        #[arg(long = "path-grant")]
        path_grants: Vec<PathBuf>,
        /// Server command after `--`.
        #[arg(last = true, required = true)]
        argv: Vec<String>,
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

fn main() -> anyhow::Result<()> {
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
    run()
}

#[tokio::main]
async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let cli = Cli::parse();
    let paths = DaemonPaths::new(cli.data_dir.unwrap_or_else(default_data_dir));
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
            let probe_dir = paths.data_dir.join("sandbox-probe");
            std::fs::create_dir_all(&probe_dir)?;
            let report = veytron_cli::host::sandbox_report(&helper_exe, &probe_dir);
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "os": std::env::consts::OS,
                    "arch": std::env::consts::ARCH,
                    "sandbox": report,
                }))?
            );
        }
        Command::Status => {
            let status = daemon::status(&paths)?;
            println!("{}", serde_json::to_string_pretty(&status)?);
        }
        Command::Capability { action } => match action {
            CapabilityAction::List => {
                let catalog = veytron_cli::app::capability_list(&paths.db())?;
                println!("{}", serde_json::to_string_pretty(&catalog)?);
            }
            CapabilityAction::Run {
                capability_id,
                input,
            } => {
                let input: serde_json::Value = serde_json::from_str(&input)?;
                let output =
                    veytron_cli::app::capability_run(&paths.db(), &capability_id, input).await?;
                println!("{}", serde_json::to_string_pretty(&output)?);
            }
        },
        Command::Mcp { action } => run_mcp(&paths, action).await?,
        Command::Policy { action } => match action {
            PolicyAction::List => {
                let (version, rules) = veytron_cli::app::policy_list(&paths.db())?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "policy_version": version,
                        "rules": rules.iter().map(|r| serde_json::json!({
                            "capability_id": r.capability_id.as_str(),
                            "principal": format!("{:?}", r.principal),
                            "decision": r.decision.as_str(),
                        })).collect::<Vec<_>>(),
                    }))?
                );
            }
            PolicyAction::Set {
                capability_id,
                principal,
                decision,
                confirm,
            } => {
                let principal = parse_principal(&principal)?;
                let decision = parse_decision(&decision)?;
                let version = veytron_cli::app::policy_set(
                    &paths.db(),
                    &capability_id,
                    principal,
                    decision,
                    confirm,
                )?;
                println!("policy updated (version {version})");
            }
        },
    }
    Ok(())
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

async fn run_mcp(paths: &DaemonPaths, action: McpAction) -> anyhow::Result<()> {
    match action {
        McpAction::Discover {
            server_id,
            schemes,
            path_grants,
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
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        McpAction::Run {
            capability_id,
            input,
            server_id,
            schemes,
            path_grants,
            argv,
        } => {
            let input: serde_json::Value = serde_json::from_str(&input)?;
            let output = veytron_cli::app::mcp_run(
                &paths.db(),
                &paths.data_dir,
                &server_id,
                argv,
                schemes,
                path_grants,
                Some(&capability_id),
                input,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
    }
    Ok(())
}
