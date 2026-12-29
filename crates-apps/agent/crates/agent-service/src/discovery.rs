//! Daemon configuration, runtime directory resolution, build fingerprinting,
//! and atomic `daemon.json` persistence.

use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::error::ServiceError;

/// Default loopback port for the local Runvil daemon (`127.0.0.1:8190`).
pub const DEFAULT_PORT: u16 = 8190;

/// Default idle shutdown interval for an auto-started daemon, in seconds.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 1_800;

pub(crate) const RUN_DIR_ENV: &str = "RUNVIL_RUN_DIR";
pub(crate) const SERVE_PORT_ENV: &str = "RUNVIL_SERVE_PORT";
pub(crate) const DAEMON_FILE_NAME: &str = "daemon.json";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Configuration used when locating, auto-starting, or registering the local
/// Runvil daemon.
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceConfig {
    /// Loopback TCP port. Zero requests an ephemeral port for a new transient
    /// daemon. Persistent service installs use [`default_port`] for zero.
    pub port: u16,
    /// Idle shutdown timeout in seconds passed when auto-starting via
    /// [`crate::ensure_running`]. Defaults to `Some(1800)`.
    pub idle_timeout_secs: Option<u64>,
    /// Optional positive finite search rate limit passed as `--search-rps`.
    pub search_rps: Option<f64>,
    /// Optional per-run task concurrency ceiling passed as `--max-concurrency`.
    pub max_concurrency: Option<NonZeroUsize>,
    /// When `true`, passes `--no-keyring` to the daemon process.
    pub no_keyring: bool,
    /// Override for the runtime state directory containing `daemon.json` and
    /// `daemon.lock`. Defaults to [`run_dir`].
    pub run_dir: Option<PathBuf>,
    /// Override for the `runvil` executable path. Defaults to
    /// `std::env::current_exe()`.
    pub exe_path: Option<PathBuf>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            port: default_port(),
            idle_timeout_secs: Some(DEFAULT_IDLE_TIMEOUT_SECS),
            search_rps: None,
            max_concurrency: None,
            no_keyring: false,
            run_dir: None,
            exe_path: None,
        }
    }
}

impl ServiceConfig {
    /// Checks the launch settings before discovery or service registration.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::InvalidConfig`] for a zero idle timeout or a
    /// search rate that is not finite and positive.
    pub fn validate(&self) -> Result<(), ServiceError> {
        if self
            .search_rps
            .is_some_and(|rate| !rate.is_finite() || rate <= 0.0)
        {
            return Err(ServiceError::InvalidConfig(
                "search_rps must be finite and positive".into(),
            ));
        }
        if self.idle_timeout_secs == Some(0) {
            return Err(ServiceError::InvalidConfig(
                "idle_timeout_secs must be positive or omitted".into(),
            ));
        }
        Ok(())
    }

    /// Returns the persistent service port, resolving zero via [`default_port`].
    #[must_use]
    pub fn effective_port(&self) -> u16 {
        if self.port == 0 {
            default_port()
        } else {
            self.port
        }
    }

    pub(crate) fn effective_run_dir(&self) -> PathBuf {
        self.run_dir.clone().unwrap_or_else(run_dir)
    }

    pub(crate) fn resolve_exe_path(&self) -> Result<PathBuf, ServiceError> {
        if let Some(path) = &self.exe_path {
            return Ok(path.clone());
        }
        env::current_exe().map_err(|err| {
            ServiceError::LaunchFailed(format!("failed to resolve current executable: {err}"))
        })
    }
}

/// Returns the default daemon port from `RUNVIL_SERVE_PORT` when set to a valid
/// non-zero `u16`, otherwise [`DEFAULT_PORT`] (`8190`).
#[must_use]
pub fn default_port() -> u16 {
    env::var(SERVE_PORT_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u16>().ok())
        .filter(|&port| port != 0)
        .unwrap_or(DEFAULT_PORT)
}

/// Connection and identity record written to `daemon.json` by a live daemon.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInfo {
    /// Loopback TCP port where the daemon is listening.
    pub port: u16,
    /// OS process identifier of the running daemon.
    pub pid: u32,
    /// Per-session bearer token required for internal daemon endpoints.
    pub token: String,
    /// Package semantic version of the running daemon.
    pub version: String,
    /// Build fingerprint from [`current_build_id`].
    pub build_id: String,
    /// RFC 3339 timestamp recording when the daemon started.
    pub started_at: String,
}

impl fmt::Debug for DaemonInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonInfo")
            .field("port", &self.port)
            .field("pid", &self.pid)
            .field("token", &"[REDACTED]")
            .field("version", &self.version)
            .field("build_id", &self.build_id)
            .field("started_at", &self.started_at)
            .finish()
    }
}

impl DaemonInfo {
    /// Returns the loopback HTTP base URL (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Returns the loopback MCP endpoint URL (`http://127.0.0.1:<port>/mcp`).
    #[must_use]
    pub fn mcp_url(&self) -> String {
        mcp_url_for_port(self.port)
    }
}

pub(crate) fn mcp_url_for_port(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp")
}

/// Returns the user's home directory from `USERPROFILE` (Windows) or `HOME`.
pub(crate) fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(profile) = env::var_os("USERPROFILE").filter(|val| !val.is_empty()) {
            return Some(PathBuf::from(profile));
        }
    }
    env::var_os("HOME")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

/// Returns the Runvil daemon runtime directory.
///
/// Honors `RUNVIL_RUN_DIR` when set and non-empty, otherwise resolves to
/// `<home>/.runvil/run`, falling back to `<temp_dir>/runvil-run` if no home
/// directory environment variable is present.
#[must_use]
pub fn run_dir() -> PathBuf {
    if let Some(override_dir) = run_dir_override() {
        return override_dir;
    }
    if let Some(home) = home_dir() {
        return home.join(".runvil").join("run");
    }
    env::temp_dir().join("runvil-run")
}

pub(crate) fn run_dir_override() -> Option<PathBuf> {
    env::var_os(RUN_DIR_ENV)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

/// Computes a build fingerprint for the running executable from its file length
/// and modified Unix timestamp in seconds, falling back to `CARGO_PKG_VERSION`.
#[must_use]
pub fn current_build_id() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let Ok(exe) = env::current_exe() else {
        return version.to_owned();
    };
    let Ok(meta) = fs::metadata(&exe) else {
        return version.to_owned();
    };
    let len = meta.len();
    let Some(secs) = meta
        .modified()
        .ok()
        .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
        .map(|dur| dur.as_secs())
    else {
        return version.to_owned();
    };
    format!("{version}-{len}-{secs}")
}

/// Atomically writes `daemon.json` inside `dir` via a sibling temporary file
/// and rename.
///
/// On Unix, creates `dir` with mode `0700` and writes the file with mode
/// `0600`.
///
/// # Errors
///
/// Returns [`ServiceError::Json`] if serialization fails, or
/// [`ServiceError::Io`] if directory creation, file write, permission update,
/// or rename fails.
pub fn write_daemon_file(dir: &Path, info: &DaemonInfo) -> Result<PathBuf, ServiceError> {
    ensure_private_dir(dir)?;
    let mut payload = serde_json::to_vec_pretty(info)?;
    payload.push(b'\n');

    let target = daemon_file_path(dir);
    let tmp = write_unique_temp_file(dir, &payload)?;

    if let Err(err) = rename_replacing(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(ServiceError::Io(err));
    }

    #[cfg(unix)]
    if let Ok(folder) = fs::File::open(dir) {
        let _ = folder.sync_all();
    }

    Ok(target)
}

/// Removes `daemon.json` inside `dir`.
///
/// When `expected_pid` is `Some(pid)`, the file is removed only if it currently
/// contains a valid [`DaemonInfo`] whose `pid` equals `pid`. If `daemon.json`
/// is already absent, or belongs to a different PID, this function returns
/// `Ok(())` without modifying the file.
///
/// # Errors
///
/// Returns [`ServiceError::Io`] if reading or removing the file fails with an
/// error other than `NotFound`.
pub fn remove_daemon_file(dir: &Path, expected_pid: Option<u32>) -> Result<(), ServiceError> {
    let path = daemon_file_path(dir);
    if let Some(pid) = expected_pid {
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let Ok(info) = serde_json::from_str::<DaemonInfo>(&raw) else {
                    return Ok(());
                };
                if info.pid != pid {
                    return Ok(());
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(ServiceError::Io(err)),
        }
    }

    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ServiceError::Io(err)),
    }
}

pub(crate) fn daemon_file_path(dir: &Path) -> PathBuf {
    dir.join(DAEMON_FILE_NAME)
}

pub(crate) fn read_daemon_file(dir: &Path) -> Result<Option<DaemonInfo>, ServiceError> {
    let path = daemon_file_path(dir);
    match fs::read_to_string(&path) {
        Ok(raw) => {
            let info = serde_json::from_str::<DaemonInfo>(&raw)?;
            Ok(Some(info))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(ServiceError::Io(err)),
    }
}

pub(crate) fn build_serve_args(config: &ServiceConfig) -> Vec<String> {
    build_serve_args_for_port(config, config.effective_port())
}

pub(crate) fn build_daemon_spawn_args(config: &ServiceConfig) -> Vec<String> {
    build_serve_args_for_port(config, config.port)
}

fn build_serve_args_for_port(config: &ServiceConfig, port: u16) -> Vec<String> {
    let mut args = vec![
        String::from("serve"),
        String::from("--port"),
        port.to_string(),
    ];
    if let Some(idle) = config.idle_timeout_secs {
        args.push(String::from("--idle-timeout"));
        args.push(idle.to_string());
    }
    if let Some(rps) = config.search_rps {
        args.push(String::from("--search-rps"));
        args.push(rps.to_string());
    }
    if let Some(max) = config.max_concurrency {
        args.push(String::from("--max-concurrency"));
        args.push(max.to_string());
    }
    if config.no_keyring {
        args.push(String::from("--no-keyring"));
    }
    args
}

pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), ServiceError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn write_unique_temp_file(dir: &Path, contents: &[u8]) -> Result<PathBuf, ServiceError> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!("{DAEMON_FILE_NAME}.{pid}.{seq}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(mut file) => {
                if let Err(err) = write_and_sync(&mut file, &tmp, contents) {
                    drop(file);
                    let _ = fs::remove_file(&tmp);
                    return Err(err);
                }
                return Ok(tmp);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(ServiceError::Io(err)),
        }
    }
    Err(ServiceError::Io(std::io::Error::new(
        ErrorKind::AlreadyExists,
        "exhausted unique temporary filenames for daemon.json",
    )))
}

fn write_and_sync(file: &mut fs::File, path: &Path, contents: &[u8]) -> Result<(), ServiceError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

fn rename_replacing(from: &Path, to: &Path) -> Result<(), std::io::Error> {
    #[cfg(windows)]
    {
        let mut retries = 3;
        loop {
            match fs::rename(from, to) {
                Err(err) if err.kind() == ErrorKind::PermissionDenied && retries > 0 => {
                    retries -= 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }
    #[cfg(not(windows))]
    fs::rename(from, to)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn sample_info(pid: u32) -> DaemonInfo {
        DaemonInfo {
            port: 8190,
            pid,
            token: String::from("super-secret-bearer-token-999"),
            version: String::from("0.1.0"),
            build_id: String::from("0.1.0-1234-1700000000"),
            started_at: String::from("2026-12-22T00:00:00Z"),
        }
    }

    #[test]
    fn daemon_file_round_trip_and_pid_guarded_removal() {
        let dir = TempDir::new().expect("tempdir");
        let run_path = dir.path().join("run");
        let first = sample_info(1111);

        let written = write_daemon_file(&run_path, &first).expect("write first");
        assert_eq!(written, run_path.join(DAEMON_FILE_NAME));
        assert_eq!(
            read_daemon_file(&run_path).expect("read first"),
            Some(first.clone())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir_mode = fs::metadata(&run_path)
                .expect("dir meta")
                .permissions()
                .mode();
            let file_mode = fs::metadata(&written)
                .expect("file meta")
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o077, 0);
            assert_eq!(file_mode & 0o077, 0);
        }

        // Overwrite atomically with a new daemon PID.
        let second = sample_info(2222);
        write_daemon_file(&run_path, &second).expect("write second");
        assert_eq!(
            read_daemon_file(&run_path).expect("read second"),
            Some(second.clone())
        );

        // Dying old daemon (pid 1111) must NOT remove pid 2222's daemon.json.
        remove_daemon_file(&run_path, Some(1111)).expect("guarded remove mismatch");
        assert_eq!(
            read_daemon_file(&run_path).expect("still present"),
            Some(second)
        );

        // Matching PID removes daemon.json.
        remove_daemon_file(&run_path, Some(2222)).expect("guarded remove match");
        assert_eq!(read_daemon_file(&run_path).expect("removed"), None);

        // Removing an absent file succeeds idempotently.
        remove_daemon_file(&run_path, Some(2222)).expect("absent remove");
        remove_daemon_file(&run_path, None).expect("absent unconditional remove");
    }

    #[test]
    fn daemon_info_debug_redacts_token_and_formats_urls() {
        let info = sample_info(4242);
        let debug_text = format!("{info:?}");
        assert!(debug_text.contains("[REDACTED]"), "{debug_text}");
        assert!(
            !debug_text.contains("super-secret-bearer-token-999"),
            "{debug_text}"
        );
        assert_eq!(info.base_url(), "http://127.0.0.1:8190");
        assert_eq!(info.mcp_url(), "http://127.0.0.1:8190/mcp");
    }

    #[test]
    fn service_config_defaults_and_serve_args() {
        let cfg = ServiceConfig {
            port: 0,
            idle_timeout_secs: Some(900),
            search_rps: Some(1.5),
            max_concurrency: NonZeroUsize::new(20),
            no_keyring: true,
            run_dir: None,
            exe_path: None,
        };
        assert_eq!(cfg.effective_port(), default_port());

        let args = build_serve_args(&ServiceConfig { port: 8201, ..cfg });
        assert_eq!(
            args,
            vec![
                "serve",
                "--port",
                "8201",
                "--idle-timeout",
                "900",
                "--search-rps",
                "1.5",
                "--max-concurrency",
                "20",
                "--no-keyring",
            ]
        );
    }

    #[test]
    fn validates_search_rate_and_optional_idle_timeout() {
        let mut cfg = ServiceConfig::default();
        assert_eq!(cfg.idle_timeout_secs, Some(DEFAULT_IDLE_TIMEOUT_SECS));
        for rate in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            cfg.search_rps = Some(rate);
            assert!(matches!(
                cfg.validate(),
                Err(ServiceError::InvalidConfig(_))
            ));
        }
        cfg.search_rps = Some(0.25);
        cfg.idle_timeout_secs = Some(0);
        assert!(matches!(
            cfg.validate(),
            Err(ServiceError::InvalidConfig(_))
        ));
        cfg.idle_timeout_secs = None;
        cfg.validate().expect("persistent daemon");
    }

    #[tokio::test]
    async fn rejects_invalid_settings_before_discovery_or_registration() {
        let dir = TempDir::new().expect("tempdir");
        let path = daemon_file_path(dir.path());
        fs::write(&path, "would be removed by discovery").expect("seed");
        let cfg = ServiceConfig {
            idle_timeout_secs: Some(0),
            run_dir: Some(dir.path().to_owned()),
            ..ServiceConfig::default()
        };
        assert!(matches!(
            crate::ensure_running(&cfg).await,
            Err(ServiceError::InvalidConfig(_))
        ));
        assert!(matches!(
            crate::install_service(&cfg).await,
            Err(ServiceError::InvalidConfig(_))
        ));
        assert!(path.exists());
        assert_eq!(fs::read_dir(dir.path()).expect("contents").count(), 1);
    }

    #[test]
    fn current_build_id_is_non_empty_and_stable() {
        let first = current_build_id();
        let second = current_build_id();
        assert!(!first.is_empty());
        assert_eq!(first, second);
    }
}
