//! MCP server hosting: command confirmation, sandboxed spawn through
//! the process host, and routing executor invocations to sessions.
//!
//! Discovery is code execution, so the exact command is shown to the
//! user and confirmed before the first spawn, and the handshake runs
//! in the same sandbox as execution: cleared environment (no secrets),
//! no network unless explicitly granted, filesystem limited to the
//! data dir plus approved path grants. The adapter itself lives in
//! `veytron_runtime::mcp`; this module only owns processes.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use thiserror::Error;
use tokio::io::AsyncReadExt;
use veytron_core::ErrorKind;
use veytron_runtime::mcp::{DiscoveryReport, McpCallbacks, McpError, McpServerConfig, McpSession};
use veytron_runtime::{CancellationToken, ProviderError, ProviderHandler, ProviderOffer, Registry};

use crate::host::{
    GrantSet, HostError, PathGrant, SandboxSpec, SandboxedChild, kill_process_tree, spawn_sandboxed,
};

/// MCP hosting failures, normalized to catalog kinds at the boundary.
#[derive(Debug, Error)]
pub enum McpHostError {
    /// The user did not confirm the server command; nothing spawned.
    #[error("policy_denied: mcp server command not confirmed by the user")]
    CommandNotConfirmed,
    /// Sandbox or spawn failure from the process host.
    #[error(transparent)]
    Host(#[from] HostError),
    /// Adapter failure (handshake, discovery, protocol pin).
    #[error(transparent)]
    Adapter(#[from] McpError),
}

impl McpHostError {
    /// Catalog kind for this failure.
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::CommandNotConfirmed => ErrorKind::PolicyDenied,
            Self::Host(_) => ErrorKind::ProviderUnavailable,
            Self::Adapter(error) => error.kind,
        }
    }
}

/// User confirmation of the exact server command before first spawn.
/// Implementations show `argv` verbatim; non-interactive channels
/// return `false`.
pub trait CommandConfirmer: Send + Sync {
    /// True only when the user approved exactly this command.
    fn confirm_command(&self, server_id: &str, argv: &[String]) -> bool;
}

/// Confirmer that always refuses (non-interactive default).
#[derive(Debug, Default)]
pub struct DenyCommandConfirmer;

impl CommandConfirmer for DenyCommandConfirmer {
    fn confirm_command(&self, _server_id: &str, _argv: &[String]) -> bool {
        false
    }
}

/// Everything needed to host one MCP server.
pub struct McpServerSpec {
    /// Adapter configuration (id, URI allowlist, sampling policy).
    pub config: McpServerConfig,
    /// Exact argv, no shell. Shown to the user for confirmation.
    pub argv: Vec<String>,
    /// The server's own data directory (cwd, always writable).
    pub data_dir: PathBuf,
    /// Sandbox helper executable (this binary).
    pub helper_exe: PathBuf,
    /// Filesystem grants beyond the data dir. Network grants are not
    /// part of this spec: discovery and execution share one process,
    /// so a network grant would also apply to the discovery handshake;
    /// servers needing egress get it through a future explicit grant
    /// flow, not silently here.
    pub path_grants: Vec<PathGrant>,
    /// Environment delivered only to this server process (secret
    /// delivery for registered servers; values come from the OS
    /// keychain at spawn and are never persisted).
    pub env: Vec<(String, String)>,
    /// Adapter callbacks (sampling router, elicitation, audit).
    pub callbacks: McpCallbacks,
}

struct HostedServer {
    session: McpSession,
    child: SandboxedChild,
    stderr_tail: Arc<Mutex<String>>,
}

/// Owns every hosted MCP session and child process, and routes
/// executor invocations by provider id.
#[derive(Default)]
pub struct McpHost {
    servers: Mutex<BTreeMap<String, HostedServer>>,
}

impl McpHost {
    /// Empty host.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Confirms the command, spawns the server sandboxed, runs the
    /// pinned-version handshake and discovery, and registers its
    /// offers. On any failure the child is killed and nothing is
    /// registered.
    ///
    /// # Errors
    /// [`McpHostError::CommandNotConfirmed`] before any spawn;
    /// sandbox/spawn errors from the process host; adapter errors
    /// including `protocol_unsupported`.
    pub async fn connect(
        &self,
        spec: McpServerSpec,
        confirmer: &dyn CommandConfirmer,
        registry: Option<Arc<Mutex<Registry>>>,
    ) -> Result<DiscoveryReport, McpHostError> {
        if !confirmer.confirm_command(&spec.config.server_id, &spec.argv) {
            return Err(McpHostError::CommandNotConfirmed);
        }
        let mut sandbox = SandboxSpec::new(spec.data_dir.clone());
        sandbox.provider_id.clone_from(&spec.config.server_id);
        sandbox.env.clone_from(&spec.env);
        sandbox.grants = GrantSet {
            paths: spec.path_grants.clone(),
            network: Vec::new(),
        };
        // The interpreter/entrypoint itself must be readable+executable
        // inside the sandbox; spawn_sandboxed derives it from argv[0]
        // when absolute. Relative commands resolve through the minimal
        // provider PATH and are granted by the sandbox's system trees.
        let mut child = spawn_sandboxed(&spec.helper_exe, &sandbox, &spec.argv, None)?;
        let stdin = child.stdin.take().ok_or_else(|| {
            HostError::ProviderUnavailable("mcp server stdin unavailable".to_owned())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            HostError::ProviderUnavailable("mcp server stdout unavailable".to_owned())
        })?;
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                let mut buffer = [0_u8; 4096];
                loop {
                    match stderr.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            if let Ok(mut tail) = tail.lock() {
                                tail.push_str(&String::from_utf8_lossy(&buffer[..read]));
                                if tail.len() > 64 * 1024 {
                                    let excess = tail.len() - 64 * 1024;
                                    tail.drain(..excess);
                                }
                            }
                        }
                    }
                }
            });
        }
        let session_result =
            McpSession::connect(spec.config.clone(), spec.callbacks, stdout, stdin).await;
        let (session, report) = match session_result {
            Ok(pair) => pair,
            Err(error) => {
                if let Some(pid) = child.id() {
                    kill_process_tree(pid, true);
                }
                let _ = child.kill().await;
                return Err(McpHostError::Adapter(error));
            }
        };
        if let Some(registry) = registry {
            session.bind_registry(registry).await;
        }
        let provider_id = session.provider_id();
        if let Ok(mut servers) = self.servers.lock() {
            servers.insert(
                provider_id,
                HostedServer {
                    session,
                    child,
                    stderr_tail,
                },
            );
        }
        Ok(report)
    }

    /// Session for a provider id, when hosted here.
    #[must_use]
    pub fn session(&self, provider_id: &str) -> Option<McpSession> {
        self.servers
            .lock()
            .ok()?
            .get(provider_id)
            .map(|hosted| hosted.session.clone())
    }

    /// Provider ids currently hosted.
    #[must_use]
    pub fn provider_ids(&self) -> Vec<String> {
        self.servers
            .lock()
            .map(|servers| servers.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Last stderr output of a hosted server (sandbox report included),
    /// masked and truncated by the adapter's masking helper.
    #[must_use]
    pub fn stderr_tail(&self, provider_id: &str) -> String {
        self.servers
            .lock()
            .ok()
            .and_then(|servers| {
                servers
                    .get(provider_id)
                    .and_then(|hosted| hosted.stderr_tail.lock().ok().map(|t| t.clone()))
            })
            .map(|tail| veytron_runtime::mcp::mask_and_truncate(&tail))
            .unwrap_or_default()
    }

    /// Closes one session and stops its process tree.
    pub async fn disconnect(&self, provider_id: &str) {
        let hosted = self
            .servers
            .lock()
            .ok()
            .and_then(|mut servers| servers.remove(provider_id));
        if let Some(mut hosted) = hosted {
            hosted.session.close().await;
            if let Some(pid) = hosted.child.id() {
                kill_process_tree(pid, false);
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), hosted.child.wait()).await;
            if let Some(pid) = hosted.child.id() {
                kill_process_tree(pid, true);
            }
            let _ = hosted.child.kill().await;
        }
    }

    /// Closes every hosted session.
    pub async fn shutdown(&self) {
        for provider_id in self.provider_ids() {
            self.disconnect(&provider_id).await;
        }
    }
}

impl ProviderHandler for McpHost {
    fn invoke<'a>(
        &'a self,
        offer: &'a ProviderOffer,
        input: Value,
        _context: veytron_runtime::InvokeContext,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProviderError>> + Send + 'a>> {
        let session = self.session(offer.provider_id.as_str());
        let capability_id = offer.descriptor.id.clone();
        let deadline = Duration::from_millis(offer.descriptor.timeout_ms);
        let expected = offer.descriptor.version.minor + 1;
        Box::pin(async move {
            let Some(session) = session else {
                return Err(ProviderError::new(
                    ErrorKind::ProviderUnavailable,
                    "provider_unavailable: mcp session is not hosted",
                ));
            };
            session
                .invoke_checked(&capability_id, input, cancel, deadline, Some(expected))
                .await
                .map_err(ProviderError::from)
        })
    }
}

/// Data directory for one MCP server under the application data root.
#[must_use]
pub fn server_data_dir(data_root: &Path, server_id: &str) -> PathBuf {
    data_root
        .join("mcp")
        .join(veytron_runtime::mcp::sanitize_segment(server_id))
}
