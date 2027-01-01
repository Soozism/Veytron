//! Provider lifecycle and health state machines
//! (docs/10-reference/state-machines.md §2-§4, summarized for the skeleton).

use serde::{Deserialize, Serialize};

use crate::DomainError;

/// Lifecycle of a provider instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    /// Registered, not started.
    Stopped,
    /// Process starting, handshake in progress.
    Starting,
    /// Handshake complete, descriptors registered, invokable.
    Ready,
    /// Graceful shutdown draining in-flight work.
    Stopping,
    /// Crashed or handshake failed; restart backoff applies.
    Failed,
    /// Quarantined by policy/health; not invokable until cleared.
    Quarantined,
}

impl Lifecycle {
    /// Applies a lifecycle event, rejecting illegal transitions.
    ///
    /// # Errors
    /// Returns [`DomainError::InvalidTransition`] for illegal moves.
    pub fn transition(self, event: LifecycleEvent) -> Result<Self, DomainError> {
        use Lifecycle::{Failed, Quarantined, Ready, Starting, Stopped, Stopping};
        use LifecycleEvent::{Crashed, HandshakeOk, Quarantine, Release, Start, Stop, StoppedAck};
        let next = match (self, event) {
            (Stopped | Failed, Start) => Starting,
            (Starting, HandshakeOk) => Ready,
            (Starting | Ready | Stopping, Crashed) => Failed,
            (Ready | Starting, Stop) => Stopping,
            (Stopping, StoppedAck) | (Quarantined, Release) => Stopped,
            (Ready | Failed, Quarantine) => Quarantined,
            _ => {
                return Err(DomainError::InvalidTransition {
                    from: self.as_str(),
                    event: event.as_str(),
                });
            }
        };
        Ok(next)
    }

    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Stopping => "stopping",
            Self::Failed => "failed",
            Self::Quarantined => "quarantined",
        }
    }
}

/// Events driving [`Lifecycle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleEvent {
    /// Start requested.
    Start,
    /// Handshake and describe succeeded.
    HandshakeOk,
    /// Process crashed or handshake failed.
    Crashed,
    /// Graceful stop requested.
    Stop,
    /// Process exited after stop.
    StoppedAck,
    /// Quarantine imposed.
    Quarantine,
    /// Quarantine cleared by the user.
    Release,
}

impl LifecycleEvent {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::HandshakeOk => "handshake_ok",
            Self::Crashed => "crashed",
            Self::Stop => "stop",
            Self::StoppedAck => "stopped_ack",
            Self::Quarantine => "quarantine",
            Self::Release => "release",
        }
    }
}

/// Health of a ready provider, separate from lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    /// Error rate below threshold.
    Healthy,
    /// Elevated provider-attributed errors; still invokable.
    Degraded,
    /// Circuit open; invocations fail fast until half-open probe.
    Unhealthy,
}
