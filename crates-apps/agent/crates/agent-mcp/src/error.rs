//! Error types for the MCP HTTP daemon and `stdio` bridge.

use agent_host::{Diagnostic, Redactor};
use agent_service::{DaemonError, ServiceError};
use serde_json::{Value, json};
use thiserror::Error;

/// Shared wire fields for immediate tool errors and detached job failures.
pub(crate) fn diagnostic_payload(diag: &Diagnostic, redactor: &Redactor) -> Value {
    json!({
        "diagnostic": diag.to_json_value(redactor),
        "error_text": diag.render_text(redactor),
        "next_step": redactor.redact_str(diag.fix()),
        "exit_code": diag.exit_kind().code(),
    })
}

/// Failure returned by [`crate::serve`], [`crate::start_server`],
/// [`crate::call_daemon`] or [`crate::run_stdio_bridge`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum McpError {
    /// Local filesystem or socket I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Daemon discovery, auto-start, or service lifecycle error.
    #[error("service error: {0}")]
    Service(#[from] ServiceError),
    /// HTTP client transport setup failed.
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),
    /// The daemon could not start or accept the requested operation.
    #[error("daemon unavailable: {0}")]
    Unavailable(String),
    /// Dispatch began, but the caller could not confirm the outcome.
    #[error("{tool} reply unavailable: {detail}")]
    ReplyUnavailable {
        /// MCP tool name.
        tool: String,
        /// Failure reported by the peer.
        detail: String,
    },
    /// Invalid configuration parameter (`--port`, `--search-rps`, `--url`).
    #[error("invalid configuration: {0}")]
    Config(String),
}

impl From<DaemonError> for McpError {
    fn from(error: DaemonError) -> Self {
        Self::Service(ServiceError::from(error))
    }
}
