//! Re-exports of shared loopback daemon discovery, probing, and lifecycle
//! primitives from `host-daemon`.

pub use host_daemon::DEFAULT_IDLE_TIMEOUT_SECS;
pub use host_daemon::DEFAULT_PORT;
pub use host_daemon::DaemonConfig;
pub use host_daemon::DaemonConfig as ServiceConfig;
pub use host_daemon::DaemonError;
pub use host_daemon::DaemonInfo;
pub use host_daemon::DaemonLock;
pub use host_daemon::HealthSnapshot;
pub use host_daemon::ROUTE_RELOAD;
pub use host_daemon::ROUTE_SHUTDOWN;
pub use host_daemon::current_build_id;
pub use host_daemon::default_port;
pub use host_daemon::ensure_running;
pub use host_daemon::probe_health;
pub use host_daemon::read_daemon_file;
pub use host_daemon::read_live_daemon;
pub use host_daemon::reload_daemon;
pub use host_daemon::remove_daemon_file;
pub use host_daemon::request_reload;
pub use host_daemon::request_shutdown;
pub use host_daemon::resolve_runvil_binary;
pub use host_daemon::run_dir;
pub use host_daemon::stop_daemon;
pub use host_daemon::wait_for_daemon_ready;
pub use host_daemon::write_daemon_file;
