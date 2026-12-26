//! Veytron daemon and CLI library. `main.rs` is a thin clap shell over
//! this crate so integration tests can drive the logic without a process.

#![forbid(unsafe_code)]

pub mod activity;
pub mod agent_host;
pub mod agent_store;
pub mod app;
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
pub mod store;

/// Native protocol versions this build speaks (from `veytron-sdk`).
pub const PROTOCOL_VERSIONS: &[&str] = veytron_sdk::PROTOCOL_VERSIONS;
