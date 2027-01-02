//! Loopback daemon discovery, raw HTTP/1.1 health and shutdown probing,
//! cross-process auto-start coordination, and cross-platform OS user-service
//! registration for Runvil.
//!
//! ## Invariants
//!
//! - Depends on zero agent workspace crates, zero HTTP client libraries, and
//!   zero TLS stacks; loopback probes communicate strictly over `127.0.0.1`
//!   through `host-daemon`.
//! - `daemon.json` is written atomically via sibling temp file and rename with
//!   owner-only permissions on Unix, and removal verifies `expected_pid` when
//!   supplied so an exiting daemon never deletes a successor's record.
//! - Auto-start reuses daemons with active jobs or a newer version. Service
//!   installation refuses to replace them.

mod daemon;
mod error;
mod os;
mod processes;
mod upgrade;

pub use crate::daemon::DEFAULT_IDLE_TIMEOUT_SECS;
pub use crate::daemon::DEFAULT_PORT;
pub use crate::daemon::DaemonConfig;
pub use crate::daemon::DaemonError;
pub use crate::daemon::DaemonInfo;
pub use crate::daemon::DaemonLock;
pub use crate::daemon::HealthSnapshot;
pub use crate::daemon::ROUTE_RELOAD;
pub use crate::daemon::ROUTE_SHUTDOWN;
pub use crate::daemon::ServiceConfig;
pub use crate::daemon::current_build_id;
pub use crate::daemon::default_port;
pub use crate::daemon::ensure_running;
pub use crate::daemon::probe_health;
pub use crate::daemon::read_daemon_file;
pub use crate::daemon::read_live_daemon;
pub use crate::daemon::reload_daemon;
pub use crate::daemon::remove_daemon_file;
pub use crate::daemon::request_reload;
pub use crate::daemon::request_shutdown;
pub use crate::daemon::resolve_runvil_binary;
pub use crate::daemon::run_dir;
pub use crate::daemon::stop_daemon;
pub use crate::daemon::wait_for_daemon_ready;
pub use crate::daemon::write_daemon_file;
pub use crate::error::ServiceError;
pub use crate::os::ServiceStatus;
pub use crate::os::cursor_http_mcp_snippet;
pub use crate::os::install_service;
pub use crate::os::service_status;
pub use crate::os::uninstall_service;
pub use crate::processes::kill_local_processes;
pub use crate::processes::wait_for_replacement;
pub use crate::upgrade::FinishUpgradeReport;
pub use crate::upgrade::PrepareUpgradeOptions;
pub use crate::upgrade::PrepareUpgradeReport;
pub use crate::upgrade::RunningApp;
pub use crate::upgrade::UpgradeState;
pub use crate::upgrade::finish_upgrade;
pub use crate::upgrade::prepare_upgrade;
