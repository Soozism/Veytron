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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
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
        Command::Status => {
            let status = daemon::status(&paths)?;
            println!("{}", serde_json::to_string_pretty(&status)?);
        }
    }
    Ok(())
}
