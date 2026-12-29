//! Loopback daemon discovery, raw HTTP/1.1 health and shutdown probing,
//! cross-process auto-start coordination, and cross-platform OS user-service
//! registration for Runvil.
//!
//! ## Invariants
//!
//! - Depends on zero workspace crates, zero HTTP client libraries, and zero TLS
//!   stacks; loopback probes communicate strictly over `127.0.0.1` using raw
//!   `tokio::net::TcpStream`.
//! - `daemon.json` is written atomically via sibling temp file and rename with
//!   owner-only permissions on Unix, and removal verifies `expected_pid` when
//!   supplied so an exiting daemon never deletes a successor's record.
//! - Auto-start reuses daemons with active jobs or a newer version. Service
//!   installation refuses to replace them.

mod discovery;
mod error;
mod lifecycle;
mod os;
mod probe;
mod processes;

pub use crate::discovery::DEFAULT_IDLE_TIMEOUT_SECS;
pub use crate::discovery::DEFAULT_PORT;
pub use crate::discovery::DaemonInfo;
pub use crate::discovery::ServiceConfig;
pub use crate::discovery::current_build_id;
pub use crate::discovery::default_port;
pub use crate::discovery::remove_daemon_file;
pub use crate::discovery::run_dir;
pub use crate::discovery::write_daemon_file;
pub use crate::error::ServiceError;
pub use crate::lifecycle::ensure_running;
pub use crate::lifecycle::read_live_daemon;
pub use crate::lifecycle::stop_daemon;
pub use crate::os::ServiceStatus;
pub use crate::os::cursor_http_mcp_snippet;
pub use crate::os::install_service;
pub use crate::os::service_status;
pub use crate::os::uninstall_service;
pub use crate::probe::HealthSnapshot;
pub use crate::probe::probe_health;
pub use crate::probe::request_shutdown;
pub use crate::processes::kill_local_processes;
pub use crate::processes::wait_for_replacement;
