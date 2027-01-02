//! Daemon configuration, runtime directory resolution, binary lookup, build
//! fingerprinting, and atomic `daemon.json` persistence.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::error::DaemonError;

/// Default loopback port for the local Runvil daemon (`127.0.0.1:8190`).
pub const DEFAULT_PORT: u16 = 8190;

/// Default idle shutdown interval for an auto-started daemon, in seconds.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 1_800;

/// Environment variable overriding the daemon runtime directory.
pub const RUN_DIR_ENV: &str = "RUNVIL_RUN_DIR";

const SERVE_PORT_ENV: &str = "RUNVIL_SERVE_PORT";
const RUNVIL_BIN_ENV: &str = "RUNVIL_BIN";
const DAEMON_FILE_NAME: &str = "daemon.json";

#[cfg(windows)]
const RUNVIL_BINARY_NAME: &str = "runvil.exe";
#[cfg(not(windows))]
const RUNVIL_BINARY_NAME: &str = "runvil";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Configuration used when locating or auto-starting the local Runvil daemon.
#[derive(Debug, Clone, PartialEq)]
pub struct DaemonConfig {
    /// Loopback TCP port. Zero requests an ephemeral port for a new transient
    /// daemon. Persistent launches use [`default_port`] for zero.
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
    /// Override for the `runvil` executable path. When `None`, resolved via
    /// [`resolve_runvil_binary`].
    pub exe_path: Option<PathBuf>,
}

impl Default for DaemonConfig {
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

impl DaemonConfig {
    /// Checks the launch settings before discovery or daemon startup.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::InvalidConfig`] for a zero idle timeout or a
    /// search rate that is not finite and positive.
    pub fn validate(&self) -> Result<(), DaemonError> {
        if self
            .search_rps
            .is_some_and(|rate| !rate.is_finite() || rate <= 0.0)
        {
            return Err(DaemonError::InvalidConfig(
                "search_rps must be finite and positive".into(),
            ));
        }
        if self.idle_timeout_secs == Some(0) {
            return Err(DaemonError::InvalidConfig(
                "idle_timeout_secs must be positive or omitted".into(),
            ));
        }
        Ok(())
    }

    /// Returns the persistent port, resolving zero via [`default_port`].
    #[must_use]
    pub fn effective_port(&self) -> u16 {
        if self.port == 0 {
            default_port()
        } else {
            self.port
        }
    }

    /// Returns the runtime directory for `daemon.json` and `daemon.lock`.
    #[must_use]
    pub fn effective_run_dir(&self) -> PathBuf {
        self.run_dir.clone().unwrap_or_else(run_dir)
    }

    /// Resolves the `runvil` executable path from `exe_path` or
    /// [`resolve_runvil_binary`].
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::LaunchFailed`] when no `runvil` executable can be
    /// located.
    pub fn resolve_exe_path(&self) -> Result<PathBuf, DaemonError> {
        if let Some(path) = &self.exe_path {
            return Ok(path.clone());
        }
        resolve_runvil_binary()
    }
}

/// Resolves the `runvil` executable used to spawn `runvil serve`.
///
/// Checks in order:
/// 1. `RUNVIL_BIN` environment variable when set and non-empty.
/// 2. `std::env::current_exe()` when its filename is `runvil` (or `runvil.exe`
///    on Windows), then a direct sibling in `current_exe().parent()`.
/// 3. macOS `.app` bundle sibling `bin/` (`<App>.app/../bin/runvil`) when
///    `current_exe()` is inside `<App>.app/Contents/MacOS/`.
/// 4. Linux AppImage sibling (`<APPIMAGE_DIR>/runvil` or
///    `<APPIMAGE_DIR>/bin/runvil`) when `APPIMAGE` points to an existing file.
/// 5. `PATH` lookup for `runvil` (`runvil.exe` on Windows).
///
/// # Errors
///
/// Returns [`DaemonError::LaunchFailed`] if none of the candidates yield a
/// usable `runvil` binary.
pub fn resolve_runvil_binary() -> Result<PathBuf, DaemonError> {
    let env_bin = env::var_os(RUNVIL_BIN_ENV);
    let current = env::current_exe().ok();
    let appimage = env::var_os("APPIMAGE");
    let path_var = env::var_os("PATH");
    resolve_runvil_binary_with(
        env_bin,
        current.as_deref(),
        appimage.as_deref(),
        path_var.as_deref(),
    )
}

fn resolve_runvil_binary_with(
    env_bin: Option<OsString>,
    current_exe: Option<&Path>,
    appimage: Option<&OsStr>,
    path_var: Option<&OsStr>,
) -> Result<PathBuf, DaemonError> {
    if let Some(override_bin) = env_bin
        && !override_bin.is_empty()
        && !override_bin.to_string_lossy().trim().is_empty()
    {
        return Ok(PathBuf::from(override_bin));
    }

    if let Some(current) = current_exe {
        if is_runvil_exe_name(current) {
            return Ok(current.to_path_buf());
        }
        if let Some(parent) = current.parent() {
            let sibling = parent.join(RUNVIL_BINARY_NAME);
            if is_executable_file(&sibling) {
                return Ok(sibling);
            }
        }
        if let Some(bin_dir) = macos_app_sibling_bin_dir(current) {
            let candidate = bin_dir.join(RUNVIL_BINARY_NAME);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }

    if let Some(parent) = appimage_dir(appimage) {
        for candidate in [
            parent.join(RUNVIL_BINARY_NAME),
            parent.join("bin").join(RUNVIL_BINARY_NAME),
        ] {
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }

    if let Some(paths) = path_var {
        for dir in env::split_paths(paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(RUNVIL_BINARY_NAME);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }

    Err(DaemonError::LaunchFailed(format!(
        "could not locate `{RUNVIL_BINARY_NAME}` via {RUNVIL_BIN_ENV}, next to the current executable, or on PATH; set {RUNVIL_BIN_ENV} or install `runvil` on PATH"
    )))
}

fn macos_app_sibling_bin_dir(current_exe: &Path) -> Option<PathBuf> {
    let macos_dir = current_exe.parent()?;
    if macos_dir.file_name() != Some(OsStr::new("MacOS")) {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name() != Some(OsStr::new("Contents")) {
        return None;
    }
    let app_bundle = contents_dir.parent()?;
    let ext = app_bundle.extension()?.to_str()?;
    if !ext.eq_ignore_ascii_case("app") {
        return None;
    }
    Some(app_bundle.parent()?.join("bin"))
}

fn appimage_dir(appimage: Option<&OsStr>) -> Option<PathBuf> {
    let raw = appimage.filter(|val| !val.is_empty())?;
    let path = Path::new(raw);
    if !path.is_file() {
        return None;
    }
    path.parent().map(Path::to_path_buf)
}

fn is_runvil_exe_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    #[cfg(windows)]
    {
        name.eq_ignore_ascii_case("runvil.exe") || name.eq_ignore_ascii_case("runvil")
    }
    #[cfg(not(windows))]
    {
        name == "runvil"
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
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
    /// OS start time in seconds since the Unix epoch, absent on legacy records.
    #[serde(default)]
    pub process_start_time: Option<u64>,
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
            .field("process_start_time", &self.process_start_time)
            .field("token", &"[REDACTED]")
            .field("version", &self.version)
            .field("build_id", &self.build_id)
            .field("started_at", &self.started_at)
            .finish()
    }
}

impl DaemonInfo {
    /// Return the OS start time for the publishing process.
    #[must_use]
    pub fn current_start_time() -> Option<u64> {
        crate::lifecycle::process_start_time(std::process::id())
    }

    /// True only when the recorded process identity can be verified.
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.process_start_time.is_some()
            && self.process_start_time == crate::lifecycle::process_start_time(self.pid)
    }

    /// Returns the loopback HTTP base URL (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Returns the loopback MCP endpoint URL (`http://127.0.0.1:<port>/mcp`).
    #[must_use]
    pub fn mcp_url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }
}

/// Returns the user's home directory from `USERPROFILE` (Windows) or `HOME`.
#[must_use]
pub fn home_dir() -> Option<PathBuf> {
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

/// Returns the explicit `RUNVIL_RUN_DIR` environment override when set and
/// non-empty.
#[must_use]
pub fn run_dir_override() -> Option<PathBuf> {
    env::var_os(RUN_DIR_ENV)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

/// Computes a build fingerprint for the running executable from its file length
/// and modified Unix timestamp in seconds, falling back to `CARGO_PKG_VERSION`.
#[must_use]
pub fn current_build_id() -> String {
    env::current_exe()
        .ok()
        .as_deref()
        .and_then(build_id_for_path)
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned())
}

pub(crate) fn target_build_id(config: &DaemonConfig) -> Option<String> {
    let resolved = config.resolve_exe_path().ok()?;
    build_id_for_path(&resolved)
}

fn build_id_for_path(exe: &Path) -> Option<String> {
    let version = env!("CARGO_PKG_VERSION");
    let meta = fs::metadata(exe).ok()?;
    let len = meta.len();
    let secs = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(format!("{version}-{len}-{secs}"))
}

/// Atomically writes `daemon.json` inside `dir` via a sibling temporary file
/// and rename.
///
/// On Unix, creates `dir` with mode `0700` and writes the file with mode
/// `0600`.
///
/// # Errors
///
/// Returns [`DaemonError::Json`] if serialization fails, or
/// [`DaemonError::Io`] if directory creation, file write, permission update,
/// or rename fails.
pub fn write_daemon_file(dir: &Path, info: &DaemonInfo) -> Result<PathBuf, DaemonError> {
    ensure_private_dir(dir)?;
    let mut payload = serde_json::to_vec_pretty(info)?;
    payload.push(b'\n');

    let target = daemon_file_path(dir);
    let tmp = write_unique_temp_file(dir, &payload)?;

    if let Err(err) = rename_replacing(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(DaemonError::Io(err));
    }

    #[cfg(unix)]
    if let Ok(folder) = fs::File::open(dir) {
        let _ = folder.sync_all();
    }

    Ok(target)
}

/// Removes `daemon.json` inside `dir`.
///
/// When `expected` is `Some(owner)`, the file is removed only if it currently
/// contains a valid [`DaemonInfo`] equal to `owner`. If `daemon.json`
/// is already absent, or belongs to a different PID, this function returns
/// `Ok(())` without modifying the file.
///
/// # Errors
///
/// Returns [`DaemonError::Io`] if reading or removing the file fails with an
/// error other than `NotFound`.
pub fn remove_daemon_file(dir: &Path, expected: Option<&DaemonInfo>) -> Result<(), DaemonError> {
    let path = daemon_file_path(dir);
    if let Some(owner) = expected {
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let Ok(info) = serde_json::from_str::<DaemonInfo>(&raw) else {
                    return Ok(());
                };
                if &info != owner {
                    return Ok(());
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(DaemonError::Io(err)),
        }
    }

    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(DaemonError::Io(err)),
    }
}

pub(crate) fn daemon_file_path(dir: &Path) -> PathBuf {
    dir.join(DAEMON_FILE_NAME)
}

/// Reads and deserializes `daemon.json` from `dir` without probing `/health`.
///
/// Returns `Ok(None)` when `daemon.json` does not exist.
///
/// # Errors
///
/// Returns [`DaemonError::Json`] if the file is malformed, or
/// [`DaemonError::Io`] on filesystem errors other than `NotFound`.
pub fn read_daemon_file(dir: &Path) -> Result<Option<DaemonInfo>, DaemonError> {
    let path = daemon_file_path(dir);
    match fs::read_to_string(&path) {
        Ok(raw) => {
            let info = serde_json::from_str::<DaemonInfo>(&raw)?;
            Ok(Some(info))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(DaemonError::Io(err)),
    }
}

/// Builds `runvil serve` arguments for a persistent launch using
/// [`DaemonConfig::effective_port`].
#[must_use]
pub fn build_serve_args(config: &DaemonConfig) -> Vec<String> {
    build_serve_args_for_port(config, config.effective_port())
}

/// Builds `runvil serve` arguments for a detached auto-start, preserving port
/// `0` when an ephemeral port was requested.
#[must_use]
pub fn build_daemon_spawn_args(config: &DaemonConfig) -> Vec<String> {
    build_serve_args_for_port(config, config.port)
}

fn build_serve_args_for_port(config: &DaemonConfig, port: u16) -> Vec<String> {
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

/// Creates `dir` recursively with owner-only permissions (`0700`) on Unix.
///
/// # Errors
///
/// Returns [`DaemonError::Io`] if creating the directory or updating its
/// permissions fails.
pub fn ensure_private_dir(dir: &Path) -> Result<(), DaemonError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir).map_err(|err| {
            DaemonError::io_context(
                format!("create runtime directory `{}`", dir.display()),
                &err,
            )
        })?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|err| {
            DaemonError::io_context(
                format!("set permissions on runtime directory `{}`", dir.display()),
                &err,
            )
        })?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir).map_err(|err| {
            DaemonError::io_context(
                format!("create runtime directory `{}`", dir.display()),
                &err,
            )
        })?;
    }
    Ok(())
}

fn write_unique_temp_file(dir: &Path, contents: &[u8]) -> Result<PathBuf, DaemonError> {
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
            Err(err) => return Err(DaemonError::Io(err)),
        }
    }
    Err(DaemonError::Io(std::io::Error::new(
        ErrorKind::AlreadyExists,
        "exhausted unique temporary filenames for daemon.json",
    )))
}

fn write_and_sync(file: &mut fs::File, path: &Path, contents: &[u8]) -> Result<(), DaemonError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|err| {
            DaemonError::io_context(
                format!("set permissions on daemon file `{}`", path.display()),
                &err,
            )
        })?;
    }
    file.write_all(contents).map_err(|err| {
        DaemonError::io_context(format!("write daemon file `{}`", path.display()), &err)
    })?;
    file.sync_all().map_err(|err| {
        DaemonError::io_context(format!("sync daemon file `{}`", path.display()), &err)
    })?;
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

    #[test]
    fn process_identity_requires_matching_start_time() {
        let mut info = sample_info(std::process::id());
        assert!(info.is_current());
        info.process_start_time = Some(1);
        assert!(!info.is_current());
        info.process_start_time = None;
        assert!(!info.is_current());
        assert!(!sample_info(0).is_current());
    }

    fn sample_info(pid: u32) -> DaemonInfo {
        DaemonInfo {
            process_start_time: DaemonInfo::current_start_time(),
            port: 8190,
            pid,
            token: String::from("super-secret-bearer-token-999"),
            version: String::from("0.1.0"),
            build_id: String::from("0.1.0-1234-1700000000"),
            started_at: String::from("2026-12-22T00:00:00Z"),
        }
    }

    fn create_fake_executable(path: &Path) {
        fs::write(path, b"fixture").expect("write fake executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))
                .expect("set executable mode");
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
        remove_daemon_file(&run_path, Some(&sample_info(1111))).expect("guarded remove mismatch");
        assert_eq!(
            read_daemon_file(&run_path).expect("still present"),
            Some(second)
        );

        // Matching PID removes daemon.json.
        remove_daemon_file(&run_path, Some(&sample_info(2222))).expect("guarded remove match");
        assert_eq!(read_daemon_file(&run_path).expect("removed"), None);

        // Removing an absent file succeeds idempotently.
        remove_daemon_file(&run_path, Some(&sample_info(2222))).expect("absent remove");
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
    fn daemon_config_defaults_and_serve_args() {
        let cfg = DaemonConfig {
            port: 0,
            idle_timeout_secs: Some(900),
            search_rps: Some(1.5),
            max_concurrency: NonZeroUsize::new(20),
            no_keyring: true,
            run_dir: None,
            exe_path: None,
        };
        assert_eq!(cfg.effective_port(), default_port());

        let args = build_serve_args(&DaemonConfig { port: 8201, ..cfg });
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
        let mut cfg = DaemonConfig::default();
        assert_eq!(cfg.idle_timeout_secs, Some(DEFAULT_IDLE_TIMEOUT_SECS));
        for rate in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            cfg.search_rps = Some(rate);
            assert!(matches!(cfg.validate(), Err(DaemonError::InvalidConfig(_))));
        }
        cfg.search_rps = Some(0.25);
        cfg.idle_timeout_secs = Some(0);
        assert!(matches!(cfg.validate(), Err(DaemonError::InvalidConfig(_))));
        cfg.idle_timeout_secs = None;
        cfg.validate().expect("persistent daemon");
    }

    #[tokio::test]
    async fn rejects_invalid_settings_before_discovery() {
        let dir = TempDir::new().expect("tempdir");
        let path = daemon_file_path(dir.path());
        fs::write(&path, "would be removed by discovery").expect("seed");
        let cfg = DaemonConfig {
            idle_timeout_secs: Some(0),
            run_dir: Some(dir.path().to_owned()),
            ..DaemonConfig::default()
        };
        assert!(matches!(
            crate::ensure_running(&cfg).await,
            Err(DaemonError::InvalidConfig(_))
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

    #[test]
    fn resolve_runvil_binary_follows_priority_order() {
        let dir = TempDir::new().expect("tempdir");
        let app_dir = dir.path().join("app");
        let path_dir_a = dir.path().join("path-a");
        let path_dir_b = dir.path().join("path-b");
        fs::create_dir_all(&app_dir).expect("app dir");
        fs::create_dir_all(&path_dir_a).expect("path-a dir");
        fs::create_dir_all(&path_dir_b).expect("path-b dir");

        let explicit_env = dir.path().join("custom-runvil");
        let self_runvil = app_dir.join(RUNVIL_BINARY_NAME);
        let other_app = app_dir.join(if cfg!(windows) {
            "rv-assistant.exe"
        } else {
            "rv-assistant"
        });
        let path_runvil_b = path_dir_b.join(RUNVIL_BINARY_NAME);

        create_fake_executable(&explicit_env);
        create_fake_executable(&self_runvil);
        create_fake_executable(&other_app);
        create_fake_executable(&path_runvil_b);

        let path_env =
            env::join_paths([path_dir_a.as_path(), path_dir_b.as_path()]).expect("join PATH");

        // 1. Explicit exe_path on DaemonConfig always wins.
        let explicit_cfg = DaemonConfig {
            exe_path: Some(dir.path().join("explicit-exe")),
            ..DaemonConfig::default()
        };
        assert_eq!(
            explicit_cfg.resolve_exe_path().expect("explicit exe"),
            dir.path().join("explicit-exe")
        );

        // 2. RUNVIL_BIN wins over current_exe, sibling, and PATH.
        let resolved = resolve_runvil_binary_with(
            Some(explicit_env.as_os_str().to_owned()),
            Some(&self_runvil),
            None,
            Some(path_env.as_os_str()),
        )
        .expect("RUNVIL_BIN");
        assert_eq!(resolved, explicit_env);

        // Blank RUNVIL_BIN is ignored and falls through.
        let resolved = resolve_runvil_binary_with(
            Some(OsString::from("   ")),
            Some(&self_runvil),
            None,
            Some(path_env.as_os_str()),
        )
        .expect("current_exe after blank RUNVIL_BIN");
        assert_eq!(resolved, self_runvil);

        // 3. current_exe named `runvil` (or `runvil.exe`) wins over PATH.
        let resolved =
            resolve_runvil_binary_with(None, Some(&self_runvil), None, Some(path_env.as_os_str()))
                .expect("current_exe");
        assert_eq!(resolved, self_runvil);

        // 4. Sibling `runvil` beside another binary (e.g. rv-assistant) wins over PATH.
        let resolved =
            resolve_runvil_binary_with(None, Some(&other_app), None, Some(path_env.as_os_str()))
                .expect("sibling");
        assert_eq!(resolved, self_runvil);

        // 5. PATH lookup finds `runvil` when no sibling exists.
        fs::remove_file(&self_runvil).expect("remove sibling");
        let resolved =
            resolve_runvil_binary_with(None, Some(&other_app), None, Some(path_env.as_os_str()))
                .expect("PATH lookup");
        assert_eq!(resolved, path_runvil_b);

        // 6. Missing everywhere returns LaunchFailed naming RUNVIL_BIN and PATH.
        let empty_path = env::join_paths([path_dir_a.as_path()]).expect("join empty PATH");
        let err =
            resolve_runvil_binary_with(None, Some(&other_app), None, Some(empty_path.as_os_str()))
                .expect_err("must fail when missing");
        assert!(
            matches!(err, DaemonError::LaunchFailed(ref msg) if msg.contains(RUNVIL_BIN_ENV) && msg.contains("PATH")),
            "{err:?}"
        );
    }

    #[test]
    fn resolve_runvil_binary_checks_macos_app_sibling_bin_and_appimage_dir() {
        let dir = TempDir::new().expect("tempdir");
        let install_root = dir.path().join("Runvil");
        let macos_bin_dir = install_root
            .join("Runvil Workshop.app")
            .join("Contents")
            .join("MacOS");
        let sibling_bin_dir = install_root.join("bin");
        let appimage_dir = dir.path().join("appimage-dir");
        let path_dir = dir.path().join("path-dir");
        fs::create_dir_all(&macos_bin_dir).expect("macos dir");
        fs::create_dir_all(&sibling_bin_dir).expect("bin dir");
        fs::create_dir_all(&appimage_dir).expect("appimage dir");
        fs::create_dir_all(&path_dir).expect("path dir");

        let app_exe = macos_bin_dir.join("rv-workshop");
        let bundle_sibling_runvil = sibling_bin_dir.join(RUNVIL_BINARY_NAME);
        let appimage_file = appimage_dir.join("rv-workshop.AppImage");
        let appimage_runvil = appimage_dir.join(RUNVIL_BINARY_NAME);
        let path_runvil = path_dir.join(RUNVIL_BINARY_NAME);

        create_fake_executable(&app_exe);
        create_fake_executable(&bundle_sibling_runvil);
        create_fake_executable(&appimage_file);
        create_fake_executable(&appimage_runvil);
        create_fake_executable(&path_runvil);

        let path_env = env::join_paths([path_dir.as_path()]).expect("join PATH");

        // macOS .app/Contents/MacOS/<bin> -> <App>.app/../bin/<runvil> wins over APPIMAGE and PATH.
        let resolved = resolve_runvil_binary_with(
            None,
            Some(&app_exe),
            Some(appimage_file.as_os_str()),
            Some(path_env.as_os_str()),
        )
        .expect("macos app sibling bin");
        assert_eq!(resolved, bundle_sibling_runvil);

        // When no .app sibling exists, APPIMAGE parent dir wins over PATH.
        fs::remove_file(&bundle_sibling_runvil).expect("remove bundle sibling");
        let resolved = resolve_runvil_binary_with(
            None,
            Some(&app_exe),
            Some(appimage_file.as_os_str()),
            Some(path_env.as_os_str()),
        )
        .expect("appimage parent dir");
        assert_eq!(resolved, appimage_runvil);

        // Non-existent APPIMAGE file path is ignored and falls through to PATH.
        let missing_appimage = appimage_dir.join("missing.AppImage");
        let resolved = resolve_runvil_binary_with(
            None,
            Some(&app_exe),
            Some(missing_appimage.as_os_str()),
            Some(path_env.as_os_str()),
        )
        .expect("fallback to PATH when APPIMAGE file is absent");
        assert_eq!(resolved, path_runvil);
    }
}
