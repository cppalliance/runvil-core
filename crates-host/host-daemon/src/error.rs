//! Typed error hierarchy for loopback daemon discovery, probing, and lifecycle.

use std::io;

/// Failures returned by daemon discovery, loopback probing, lockfile
/// coordination, and auto-start operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DaemonError {
    /// Invalid daemon launch configuration.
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

    /// Refused to replace a daemon that has active jobs or a newer version.
    #[error("{0}")]
    ReplacementRefused(String),
}
