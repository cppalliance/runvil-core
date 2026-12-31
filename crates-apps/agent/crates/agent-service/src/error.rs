//! Typed error hierarchy for `agent-service`.

use std::io;

use host_daemon::DaemonError;

/// Failures returned by daemon discovery, loopback probing, auto-start, and OS
/// service lifecycle operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ServiceError {
    /// Invalid daemon launch or service registration settings.
    #[error("invalid service configuration: {0}")]
    InvalidConfig(String),

    /// Filesystem, process, or loopback socket I/O failure.
    #[error("{0}")]
    Io(#[from] io::Error),

    /// JSON serialization or deserialization failure (`daemon.json` or `/health`).
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Malformed HTTP response or unexpected status from the local daemon.
    #[error("daemon protocol error: {0}")]
    Protocol(String),

    /// Timed out waiting for a lock, health check, startup, or shutdown.
    #[error("timed out: {0}")]
    Timeout(String),

    /// Failed to resolve, spawn, or verify a newly started daemon process.
    #[error("failed to launch daemon: {0}")]
    LaunchFailed(String),

    /// An OS service manager command (`schtasks`, `launchctl`, `systemctl`) failed.
    #[error("service command failed: {0}")]
    ServiceCommandFailed(String),

    /// OS service registration is not supported on the current target platform.
    #[error("service management is not supported on platform `{0}`")]
    UnsupportedPlatform(String),
}

impl From<DaemonError> for ServiceError {
    fn from(error: DaemonError) -> Self {
        match error {
            DaemonError::InvalidConfig(msg) => Self::InvalidConfig(msg),
            DaemonError::Io(err) => Self::Io(err),
            DaemonError::Json(err) => Self::Json(err),
            DaemonError::Protocol(msg) => Self::Protocol(msg),
            DaemonError::Timeout(msg) => Self::Timeout(msg),
            DaemonError::LaunchFailed(msg) => Self::LaunchFailed(msg),
            DaemonError::ReplacementRefused(msg) => Self::ServiceCommandFailed(msg),
            other => Self::Protocol(other.to_string()),
        }
    }
}
