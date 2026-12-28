//! Veytron daemon and CLI library. `main.rs` is a thin clap shell over
//! this crate so integration tests can drive the logic without a process.

#![deny(unsafe_code)]

// Windows `AppContainer` confinement is raw Win32 FFI and the Windows
// Hello verifier is WinRT interop; those are the modules allowed
// unsafe code, each under its own explicit allow, and the workspace
// lint stays `deny` so nothing else can slip unsafe in without the
// same deliberate step.
#[cfg(windows)]
pub(crate) mod host_windows;

pub mod activity;
pub mod agent_host;
pub mod agent_store;
pub mod app;
pub mod audit_checkpoint;
pub mod automation;
pub mod automation_store;
pub mod daemon;
pub mod egress;
pub mod events;
pub mod host;
pub mod keychain;
pub mod mcp_host;
pub mod model_http;
pub mod providers;
pub mod reauth;
pub mod secret_input;
pub mod store;
pub mod surface;
pub mod terminal;
pub mod update;

/// Native protocol versions this build speaks (from `veytron-sdk`).
pub const PROTOCOL_VERSIONS: &[&str] = veytron_sdk::PROTOCOL_VERSIONS;
