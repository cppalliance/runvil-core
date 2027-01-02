//! Loopback daemon discovery, raw HTTP/1.1 health and shutdown probing,
//! cross-process lockfile coordination, binary resolution, and detached
//! auto-start for Runvil.
//!
//! ## Invariants
//!
//! - Depends on zero workspace crates, zero HTTP client libraries, and zero TLS
//!   stacks; loopback probes communicate strictly over `127.0.0.1` using raw
//!   `tokio::net::TcpStream`.
//! - `daemon.json` is written atomically via sibling temp file and rename with
//!   owner-only permissions on Unix, and removal verifies `expected_pid` when
//!   supplied so an exiting daemon never deletes a successor's record.
//! - Auto-start reuses daemons with active jobs or a newer semantic version.

mod discovery;
mod error;
mod lifecycle;
mod probe;

pub use crate::discovery::DEFAULT_IDLE_TIMEOUT_SECS;
pub use crate::discovery::DEFAULT_PORT;
pub use crate::discovery::DaemonConfig;
pub use crate::discovery::DaemonInfo;
pub use crate::discovery::RUN_DIR_ENV;
pub use crate::discovery::build_daemon_spawn_args;
pub use crate::discovery::build_serve_args;
pub use crate::discovery::current_build_id;
pub use crate::discovery::default_port;
pub use crate::discovery::ensure_private_dir;
pub use crate::discovery::home_dir;
pub use crate::discovery::read_daemon_file;
pub use crate::discovery::remove_daemon_file;
pub use crate::discovery::resolve_runvil_binary;
pub use crate::discovery::run_dir;
pub use crate::discovery::run_dir_override;
pub use crate::discovery::write_daemon_file;
pub use crate::error::DaemonError;
pub use crate::lifecycle::DaemonLock;
pub use crate::lifecycle::ensure_running;
pub use crate::lifecycle::prepare_service_install;
pub use crate::lifecycle::process_running;
pub use crate::lifecycle::read_live_daemon;
pub use crate::lifecycle::reload_daemon;
pub use crate::lifecycle::spawn_detached_daemon;
pub use crate::lifecycle::stop_daemon;
pub use crate::lifecycle::wait_for_daemon_ready;
pub use crate::probe::HealthSnapshot;
pub use crate::probe::ROUTE_RELOAD;
pub use crate::probe::ROUTE_SHUTDOWN;
pub use crate::probe::probe_health;
pub use crate::probe::request_reload;
pub use crate::probe::request_shutdown;
