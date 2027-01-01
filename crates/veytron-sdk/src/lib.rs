//! Public wire contract for external Veytron tools and agents.
//!
//! This crate is the only surface external providers may depend on. It has
//! no dependency on `veytron-core`/`veytron-runtime` so internal changes
//! cannot break the public contract (docs/08-engineering/repository-and-crates.md §3.3).
//! It is not a security boundary: the daemon re-validates every input.

#![forbid(unsafe_code)]

mod framing;
mod manifest;
mod protocol;
mod provider;

pub use framing::{FrameDecoder, FrameError, MAX_FRAME_BYTES, encode_frame};
pub use manifest::{AgentManifest, BudgetCaps, DelegationRights, ToolManifest};
pub use protocol::{Envelope, HandshakeError, MessageType, PROTOCOL_VERSIONS, negotiate_version};
pub use provider::{CapabilityDecl, Provider, ProviderFailure, serve, serve_stdio};
