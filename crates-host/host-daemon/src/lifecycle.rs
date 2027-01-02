//! Cross-process lockfile coordination, live daemon verification, forward-only
//! version upgrades, detached auto-start, and graceful shutdown.

use std::cmp::Ordering;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};

use crate::discovery::{
    DaemonConfig, DaemonInfo, RUN_DIR_ENV, build_daemon_spawn_args, ensure_private_dir,
    read_daemon_file, remove_daemon_file, target_build_id,
};
use crate::error::DaemonError;
use crate::probe::{HealthSnapshot, Shutdown, probe_health, request_reload, shutdown};

const LOCK_FILE_NAME: &str = "daemon.lock";
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);
const LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(15);

// Windows can take over two seconds to report a refused loopback connection.
const HEALTH_PROBE_TIMEOUT: Duration = if cfg!(windows) {
    Duration::from_secs(3)
} else {
    Duration::from_millis(750)
};
const SHUTDOWN_REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(3);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(50);

const STARTUP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Returns `true` if a non-zombie OS process with `id` currently exists.
#[must_use]
pub fn process_running(id: u32) -> bool {
    running_process_start(id).is_some()
}

pub(crate) fn process_start_time(id: u32) -> Option<u64> {
    running_process_start(id).filter(|time| *time > 0)
}

fn running_process_start(id: u32) -> Option<u64> {
    if id == 0 {
        return None;
    }
    let pid = Pid::from_u32(id);
    let Ok(mut system) = System::new() else {
        return None;
    };
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    system
        .process(pid)
        .filter(|p| p.status() != ProcessStatus::Zombie)
        .map(sysinfo::Process::start_time)
}

/// Reads `daemon.json` from `dir`, probes `/health`, and verifies that the
/// responding daemon's PID matches `daemon.json`.
///
/// Returns `Ok(None)` for missing discovery data. Removes stale data on a
/// corrupt file, a refused connection, or a different responding PID.
///
/// # Errors
///
/// Returns filesystem errors and propagates inconclusive health failures
/// without removing the record.
pub async fn read_live_daemon(
    dir: &Path,
) -> Result<Option<(DaemonInfo, HealthSnapshot)>, DaemonError> {
    let info = match read_daemon_file(dir) {
        Ok(Some(info)) => info,
        Ok(None) => return Ok(None),
        Err(DaemonError::Json(_)) => {
            remove_daemon_file(dir, None)?;
            return Ok(None);
        }
        Err(err) => return Err(err),
    };

    match probe_health(info.port, HEALTH_PROBE_TIMEOUT).await {
        Ok(health) if health.status != "ok" => {
            return Err(DaemonError::Protocol("daemon is not healthy".into()));
        }
        Ok(health) if health.pid == info.pid => {
            if !info.is_current() {
                return Err(DaemonError::Protocol(
                    "cannot verify daemon process start time".into(),
                ));
            }
            return Ok(Some((info, health)));
        }
        Ok(_) => {}
        Err(DaemonError::Io(err)) if err.kind() == ErrorKind::ConnectionRefused => {}
        Err(err) => return Err(err),
    }
    remove_daemon_file(dir, Some(&info))?;
    Ok(None)
}

/// Ensures a healthy local Runvil daemon is running and returns its
/// [`DaemonInfo`].
///
/// Fast path: probes any live daemon in `config`'s runtime directory and reuses
/// it immediately when its `build_id` matches the target `runvil` binary, it
/// has active jobs, or its semantic version is newer than this package.
///
/// Slow path: waits up to 15 seconds for the exclusive lock on `daemon.lock`.
///
/// With the lock held, re-checks the live daemon, gracefully stops an idle
/// older build if present, spawns a detached `runvil serve` process, and polls
/// until healthy.
///
/// # Errors
///
/// Returns [`DaemonError::InvalidConfig`] for invalid launch settings,
/// [`DaemonError::Timeout`] if acquiring the lock, stopping a stale
/// daemon, or waiting for startup exceeds its deadline;
/// [`DaemonError::LaunchFailed`] if resolving or spawning the daemon fails or
/// it exits early; or [`DaemonError::Io`] / [`DaemonError::Protocol`] on
/// filesystem or probe errors.
pub async fn ensure_running(config: &DaemonConfig) -> Result<DaemonInfo, DaemonError> {
    config.validate()?;
    let dir = config.effective_run_dir();
    let current_version = env!("CARGO_PKG_VERSION");
    let build_id = target_build_id(config);

    if let Some((info, health)) = read_live_daemon(&dir).await?
        && !should_replace_daemon(&health, current_version, build_id.as_deref())
    {
        notify_busy_upgrade(&health, build_id.as_deref());
        return Ok(info);
    }

    let _lock = DaemonLock::acquire(&dir).await?;

    if let Some((info, health)) = read_live_daemon(&dir).await? {
        if !should_replace_daemon(&health, current_version, build_id.as_deref()) {
            notify_busy_upgrade(&health, build_id.as_deref());
            return Ok(info);
        }
        stop_verified_daemon(&dir, &info, Shutdown::IfIdle).await?;
    }

    let mut child = spawn_detached_daemon(config, &dir)?;
    let (info, _) = wait_for_daemon_ready(&dir, config.port, Some(&mut child)).await?;
    Ok(info)
}

/// Acquires the startup lock and stops any idle compatible daemon before an OS
/// service registration replaces it.
///
/// Keeps the lock through registration and readiness so a concurrent caller
/// waiting to auto-start cannot fill the gap left by the previous daemon.
///
/// # Errors
///
/// Returns [`DaemonError::ReplacementRefused`] if the running daemon has active
/// jobs or a newer semantic version, or propagates lock, discovery, and
/// shutdown errors.
pub async fn prepare_service_install(dir: &Path) -> Result<DaemonLock, DaemonError> {
    if let Some((_, health)) = read_live_daemon(dir).await? {
        check_install_target(&health)?;
    }
    let lock = DaemonLock::acquire(dir).await?;
    if let Some((info, health)) = read_live_daemon(dir).await? {
        check_install_target(&health)?;
        stop_verified_daemon(dir, &info, Shutdown::IfIdle).await?;
        if read_daemon_file(dir)?.is_some() {
            return Err(DaemonError::Protocol(
                "another daemon started during installation; check service status and retry".into(),
            ));
        }
    }
    Ok(lock)
}

fn check_install_target(health: &HealthSnapshot) -> Result<(), DaemonError> {
    if health.active_jobs > 0 {
        return Err(DaemonError::ReplacementRefused(format!(
            "daemon has {} active job(s); wait for them to finish and retry installation",
            health.active_jobs
        )));
    }
    if !can_replace_version(&health.version, env!("CARGO_PKG_VERSION")) {
        return Err(DaemonError::ReplacementRefused(format!(
            "cannot replace daemon version {}; retry with a compatible or newer executable",
            health.version
        )));
    }
    Ok(())
}

/// Gracefully stops the daemon recorded in `dir/daemon.json`, waiting up to 3
/// seconds for `/health` to stop answering before cleaning up `daemon.json`.
///
/// Returns `Ok(true)` if a live daemon accepted the shutdown and stopped, or
/// `Ok(false)` if no live daemon was running.
///
/// # Errors
///
/// Returns [`DaemonError::Timeout`] if the daemon acknowledged shutdown but
/// kept answering `/health` after 3 seconds, or [`DaemonError::Io`] /
/// [`DaemonError::Protocol`] on filesystem or HTTP errors.
pub async fn stop_daemon(dir: &Path) -> Result<bool, DaemonError> {
    let Some((info, _)) = read_live_daemon(dir).await? else {
        return Ok(false);
    };
    stop_verified_daemon(dir, &info, Shutdown::Explicit).await
}

/// Signals a live daemon recorded in `dir` to reload credentials and discard
/// cached catalogs. Returns `Ok(false)` when no live daemon is recorded.
///
/// # Errors
///
/// Returns [`DaemonError`] if daemon discovery or the loopback reload request
/// fails.
pub async fn reload_daemon(dir: &Path) -> Result<bool, DaemonError> {
    let Some((info, _)) = read_live_daemon(dir).await? else {
        return Ok(false);
    };
    request_reload(info.port, &info.token, Duration::from_secs(5)).await
}

async fn stop_verified_daemon(
    dir: &Path,
    info: &DaemonInfo,
    mode: Shutdown,
) -> Result<bool, DaemonError> {
    if !info.is_current() || read_daemon_file(dir)?.as_ref() != Some(info) {
        return Err(DaemonError::Protocol(
            "daemon changed during shutdown; check service status and retry".into(),
        ));
    }
    let accepted = shutdown(info.port, &info.token, SHUTDOWN_REQUEST_TIMEOUT, mode).await?;
    if accepted {
        wait_for_daemon_exit(info.port, info, SHUTDOWN_WAIT_TIMEOUT).await?;
    }
    remove_daemon_file(dir, Some(info))?;
    Ok(accepted)
}

fn notify_busy_upgrade(health: &HealthSnapshot, target_build_id: Option<&str>) {
    if let Some(target_build_id) = target_build_id
        && health.build_id != target_build_id
        && health.active_jobs > 0
    {
        eprintln!(
            "runvil: daemon upgrade waiting for {} active job(s) to finish",
            health.active_jobs
        );
    }
}

pub(crate) fn should_replace_daemon(
    health: &HealthSnapshot,
    current_version: &str,
    target_build_id: Option<&str>,
) -> bool {
    let Some(target_build_id) = target_build_id else {
        return false;
    };
    if health.build_id == target_build_id {
        return false;
    }
    if health.active_jobs > 0 {
        return false;
    }
    can_replace_version(&health.version, current_version)
}

fn can_replace_version(running: &str, current_version: &str) -> bool {
    match compare_semver(running, current_version) {
        Some(Ordering::Greater) => false,
        Some(Ordering::Less | Ordering::Equal) => true,
        None => running == current_version,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SemVer<'a> {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<&'a str>,
}

fn parse_semver(raw: &str) -> Option<SemVer<'_>> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or_else(|| raw.trim());
    let without_build = trimmed.split('+').next()?;
    let (core, pre) = match without_build.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => (core, Some(pre)),
        Some(_) => return None,
        None => (without_build, None),
    };
    let mut nums = core.split('.');
    let major = nums.next()?.parse::<u64>().ok()?;
    let minor = nums.next()?.parse::<u64>().ok()?;
    let patch = nums.next()?.parse::<u64>().ok()?;
    if nums.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

fn compare_semver(left: &str, right: &str) -> Option<Ordering> {
    let lhs = parse_semver(left)?;
    let rhs = parse_semver(right)?;
    let core_ord = (lhs.major, lhs.minor, lhs.patch).cmp(&(rhs.major, rhs.minor, rhs.patch));
    if core_ord != Ordering::Equal {
        return Some(core_ord);
    }
    Some(compare_prerelease(lhs.pre, rhs.pre))
}

fn compare_prerelease(left: Option<&str>, right: Option<&str>) -> Ordering {
    match (left, right) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(lhs), Some(rhs)) => {
            let mut l_parts = lhs.split('.');
            let mut r_parts = rhs.split('.');
            loop {
                match (l_parts.next(), r_parts.next()) {
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                    (Some(a), Some(b)) => {
                        let ord = compare_pre_ident(a, b);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                }
            }
        }
    }
}

fn compare_pre_ident(left: &str, right: &str) -> Ordering {
    match (left.parse::<u64>(), right.parse::<u64>()) {
        (Ok(a), Ok(b)) => a.cmp(&b),
        (Ok(_), Err(_)) => Ordering::Less,
        (Err(_), Ok(_)) => Ordering::Greater,
        (Err(_), Err(_)) => left.cmp(right),
    }
}

async fn wait_for_daemon_exit(
    port: u16,
    info: &DaemonInfo,
    timeout: Duration,
) -> Result<(), DaemonError> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match probe_health(port, HEALTH_PROBE_TIMEOUT.min(remaining)).await {
            // A replacement can reuse both the port and the PID.
            Ok(_) if !info.is_current() => {
                return Ok(());
            }
            Err(DaemonError::Io(err))
                if err.kind() == ErrorKind::ConnectionRefused && !info.is_current() =>
            {
                return Ok(());
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err(DaemonError::Timeout(format!(
                "daemon (pid {}) on 127.0.0.1:{port} did not stop within {}s",
                info.pid,
                timeout.as_secs()
            )));
        }
        tokio::time::sleep(SHUTDOWN_POLL_INTERVAL).await;
    }
}

const DAEMON_STARTUP_LOG: &str = "daemon-startup.log";
const MAX_STARTUP_STDERR_BYTES: usize = 2048;

fn open_startup_log(dir: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;
        opts.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    }
    opts.open(dir.join(DAEMON_STARTUP_LOG))
}

fn read_startup_stderr(dir: &Path) -> Option<String> {
    use std::io::Read as _;

    let path = dir.join(DAEMON_STARTUP_LOG);
    let mut file = std::fs::File::open(&path).ok()?;
    let mut buf = vec![0_u8; MAX_STARTUP_STDERR_BYTES];
    let n = file.read(&mut buf).ok()?;
    drop(file);
    let _ = std::fs::remove_file(&path);
    buf.truncate(n);
    let text = String::from_utf8_lossy(&buf).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn clear_startup_stderr(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(DAEMON_STARTUP_LOG));
}

/// Spawns a detached `runvil serve` background process with stdio disconnected
/// and startup stderr captured to `dir/daemon-startup.log`.
///
/// # Errors
///
/// Returns [`DaemonError::LaunchFailed`] if the `runvil` binary cannot be
/// resolved or spawned.
pub fn spawn_detached_daemon(config: &DaemonConfig, dir: &Path) -> Result<Child, DaemonError> {
    let exe = config.resolve_exe_path()?;
    let args = build_daemon_spawn_args(config);
    let stderr = open_startup_log(dir).map_or_else(|_| Stdio::null(), Stdio::from);

    let mut cmd = Command::new(&exe);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);

    if let Some(dir) = &config.run_dir {
        cmd.env(RUN_DIR_ENV, dir);
    }

    #[cfg(windows)]
    let _stdio_guard = {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        windows_stdio::NonInheritableStdioGuard::acquire()
    };

    cmd.spawn().map_err(|err| {
        DaemonError::LaunchFailed(format!("failed to spawn `{}`: {err}", exe.display()))
    })
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "Windows CreateProcessW inherits all inheritable handles including parent stdout/stderr pipes unless cleared during detached daemon spawn (https://github.com/rust-lang/rust/issues/54760)"
)]
mod windows_stdio {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

    unsafe extern "system" {
        fn GetStdHandle(std_handle: u32) -> *mut c_void;
        fn GetHandleInformation(object: *mut c_void, flags: *mut u32) -> i32;
        fn SetHandleInformation(object: *mut c_void, mask: u32, flags: u32) -> i32;
    }

    static SPAWN_LOCK: Mutex<()> = Mutex::new(());

    pub(super) struct NonInheritableStdioGuard {
        _lock: MutexGuard<'static, ()>,
        saved: Vec<(*mut c_void, u32)>,
    }

    impl NonInheritableStdioGuard {
        pub(super) fn acquire() -> Self {
            let lock = SPAWN_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
            let invalid = ptr::without_provenance_mut::<c_void>(usize::MAX);
            let mut saved = Vec::with_capacity(3);
            for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                // SAFETY: `GetStdHandle` accepts the three standard handle IDs.
                let handle = unsafe { GetStdHandle(id) };
                if handle.is_null() || handle == invalid {
                    continue;
                }
                let mut flags: u32 = 0;
                // SAFETY: `handle` is a valid non-null standard handle and
                // `flags` points to an initialized stack `u32`.
                let ok = unsafe { GetHandleInformation(handle, &raw mut flags) };
                if ok != 0 && (flags & HANDLE_FLAG_INHERIT) != 0 {
                    // SAFETY: Clearing `HANDLE_FLAG_INHERIT` keeps the detached
                    // daemon from holding parent stdout/stderr pipes open after
                    // the caller exits; `Drop` restores the saved bit.
                    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } != 0 {
                        saved.push((handle, HANDLE_FLAG_INHERIT));
                    }
                }
            }
            Self { _lock: lock, saved }
        }
    }

    impl Drop for NonInheritableStdioGuard {
        fn drop(&mut self) {
            for &(handle, flags) in &self.saved {
                // SAFETY: Restores the exact `HANDLE_FLAG_INHERIT` bit cleared
                // on this same standard handle during `acquire`.
                let _ = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flags) };
            }
        }
    }
}

/// Polls `dir` until a healthy daemon is discovered on `port` (or any port when
/// `port == 0`), optionally monitoring `child` for early exit.
///
/// # Errors
///
/// Returns [`DaemonError::LaunchFailed`] if `child` exits before becoming
/// healthy or if the discovered daemon reports a different port than a non-zero
/// `port`, [`DaemonError::Timeout`] if readiness exceeds 5 seconds, or
/// propagates discovery and health probe errors.
pub async fn wait_for_daemon_ready(
    dir: &Path,
    port: u16,
    mut child: Option<&mut Child>,
) -> Result<(DaemonInfo, HealthSnapshot), DaemonError> {
    let ready = async {
        loop {
            let exited = match child.as_mut() {
                Some(process) => process.try_wait().map_err(|err| {
                    DaemonError::LaunchFailed(format!(
                        "failed to inspect spawned daemon status: {err}"
                    ))
                })?,
                None => None,
            };
            if let Some((info, health)) = read_live_daemon(dir).await? {
                if port != 0 && info.port != port {
                    return Err(DaemonError::LaunchFailed(format!(
                        "expected daemon port {port}, found {}",
                        info.port
                    )));
                }
                if child.is_some() {
                    clear_startup_stderr(dir);
                }
                return Ok((info, health));
            }
            if let Some(status) = exited {
                let detail =
                    read_startup_stderr(dir).map_or_else(String::new, |msg| format!(": {msg}"));
                return Err(DaemonError::LaunchFailed(format!(
                    "daemon process exited before becoming healthy ({status}){detail}"
                )));
            }
            tokio::time::sleep(STARTUP_POLL_INTERVAL).await;
        }
    };
    tokio::time::timeout(STARTUP_WAIT_TIMEOUT, ready)
        .await
        .map_err(|_| startup_timeout(port))?
}

fn startup_timeout(port: u16) -> DaemonError {
    let address = if port == 0 {
        "an ephemeral loopback port".to_owned()
    } else {
        format!("127.0.0.1:{port}")
    };
    DaemonError::Timeout(format!(
        "daemon on {address} did not become healthy within {}s",
        STARTUP_WAIT_TIMEOUT.as_secs()
    ))
}

/// Exclusive startup lock. Keep the file in place so waiters and new callers
/// always lock the same file, even after the previous owner exits.
#[derive(Debug)]
#[must_use = "dropping the guard releases daemon.lock"]
pub struct DaemonLock {
    file: fs::File,
}

impl Drop for DaemonLock {
    fn drop(&mut self) {
        // Closing the handle also releases the lock if explicit unlock fails.
        let _ = self.file.unlock();
    }
}

impl DaemonLock {
    /// Retries every 50 ms for up to 15 seconds.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::Timeout`] if the lock cannot be acquired within
    /// 15 seconds, or [`DaemonError::Io`] on filesystem failures.
    pub async fn acquire(dir: &Path) -> Result<Self, DaemonError> {
        Self::acquire_with(
            dir,
            Duration::ZERO,
            LOCK_RETRY_INTERVAL,
            LOCK_ACQUIRE_TIMEOUT,
        )
        .await
    }

    /// Acquires `dir/daemon.lock` with an explicit retry interval and timeout.
    /// `stale_age` remains for compatibility and is ignored. Only closing the
    /// owning handle or process exit releases the lock.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError::Timeout`] if the lock cannot be acquired before
    /// `timeout`, or [`DaemonError::Io`] on filesystem failures.
    pub async fn acquire_with(
        dir: &Path,
        stale_age: Duration,
        retry_interval: Duration,
        timeout: Duration,
    ) -> Result<Self, DaemonError> {
        let _ = stale_age;
        ensure_private_dir(dir)?;
        let lock_path = dir.join(LOCK_FILE_NAME);
        let deadline = Instant::now() + timeout;
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let io_error = |operation: &str, err: std::io::Error| {
            DaemonError::Io(std::io::Error::new(
                err.kind(),
                format!("{operation} {}: {err}", lock_path.display()),
            ))
        };
        let file = opts.open(&lock_path).map_err(|err| io_error("open", err))?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(DaemonError::Timeout(format!(
                            "timed out acquiring lockfile {}",
                            lock_path.display()
                        )));
                    }
                    tokio::time::sleep(
                        retry_interval.min(deadline.saturating_duration_since(Instant::now())),
                    )
                    .await;
                }
                Err(fs::TryLockError::Error(err)) => return Err(io_error("lock", err)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
    use std::time::Duration;

    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    use super::*;
    use crate::discovery::{current_build_id, write_daemon_file};

    #[test]
    fn fixture_wait_for_input() {
        if std::env::var_os("RUNVIL_TEST_CHILD").is_some() {
            std::io::stdin().read_line(&mut String::new()).unwrap();
        }
    }

    fn fixture_process() -> std::process::Child {
        std::process::Command::new(std::env::current_exe().unwrap())
            .arg("fixture_wait_for_input")
            .env("RUNVIL_TEST_CHILD", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    fn make_health(version: &str, build_id: &str, active_jobs: u64, pid: u32) -> HealthSnapshot {
        HealthSnapshot {
            status: String::from("ok"),
            version: version.to_owned(),
            build_id: build_id.to_owned(),
            pid,
            active_jobs,
            uptime_secs: 10,
        }
    }

    #[test]
    fn should_replace_daemon_enforces_forward_only_and_job_safety() {
        // Unresolvable target binary -> never replace a healthy live daemon.
        let older = make_health("0.1.9", "build-old", 0, 100);
        assert!(!should_replace_daemon(&older, "0.2.0", None));

        // Same build_id -> reuse.
        let same = make_health("0.2.0", "build-a", 0, 100);
        assert!(!should_replace_daemon(&same, "0.2.0", Some("build-a")));

        // Different build_id + active_jobs > 0 -> reuse.
        let busy = make_health("0.1.0", "build-old", 2, 100);
        assert!(!should_replace_daemon(&busy, "0.2.0", Some("build-new")));

        // Older daemon + active_jobs == 0 -> replace.
        assert!(should_replace_daemon(&older, "0.2.0", Some("build-new")));

        // Same version dev rebuild (different build_id) + active_jobs == 0 -> replace.
        let rebuild = make_health("0.2.0", "build-old", 0, 100);
        assert!(should_replace_daemon(&rebuild, "0.2.0", Some("build-new")));

        // Newer semver daemon -> reuse (never downgrade).
        let newer = make_health("0.3.0", "build-future", 0, 100);
        assert!(!should_replace_daemon(&newer, "0.2.0", Some("build-cur")));

        // Multi-digit numeric semver (0.10.0 > 0.2.0) -> reuse.
        let newer_double_digit = make_health("0.10.0", "build-future", 0, 100);
        assert!(!should_replace_daemon(
            &newer_double_digit,
            "0.2.0",
            Some("build-cur")
        ));

        // Release > pre-release -> reuse (never downgrade 1.0.0 to 1.0.0-rc.1).
        let release = make_health("1.0.0", "build-rel", 0, 100);
        assert!(!should_replace_daemon(
            &release,
            "1.0.0-rc.1",
            Some("build-rc")
        ));

        // Pre-release < release -> replace (upgrade 1.0.0-rc.1 to 1.0.0).
        let prerelease = make_health("1.0.0-rc.1", "build-rc", 0, 100);
        assert!(should_replace_daemon(
            &prerelease,
            "1.0.0",
            Some("build-rel")
        ));
    }

    #[tokio::test]
    async fn daemon_lock_reports_open_errors() {
        let dir = TempDir::new().expect("tempdir");
        fs::create_dir(dir.path().join(LOCK_FILE_NAME)).expect("invalid lock path");
        assert!(matches!(
            DaemonLock::acquire(dir.path()).await,
            Err(DaemonError::Io(_))
        ));
    }

    async fn assert_busy(dir: &Path) {
        let result = DaemonLock::acquire_with(
            dir,
            Duration::ZERO,
            Duration::from_millis(5),
            Duration::from_millis(30),
        )
        .await;
        assert!(matches!(result, Err(DaemonError::Timeout(_))));
    }

    #[tokio::test]
    async fn daemon_lock_survives_contention_and_recovers_after_kill() {
        const CHILD: &str = "RUNVIL_TEST_LOCK_DIR";
        if let Some(path) = std::env::var_os(CHILD) {
            let dir = PathBuf::from(path);
            let _guard = DaemonLock::acquire(&dir).await.expect("child lock");
            fs::write(dir.join("ready"), b"").expect("signal parent");
            tokio::time::sleep(Duration::from_secs(30)).await;
            return;
        }
        let dir = TempDir::new().expect("tempdir");
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("daemon_lock_survives_contention_and_recovers_after_kill")
            .env(CHILD, dir.path())
            .spawn()
            .expect("spawn child");
        let deadline = Instant::now() + Duration::from_secs(15);
        while !dir.path().join("ready").exists() {
            assert!(Instant::now() < deadline && child.try_wait().expect("status").is_none());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_busy(dir.path()).await;
        child.kill().expect("kill lock owner");
        child.wait().expect("reap child");
        let _guard =
            DaemonLock::acquire_with(dir.path(), Duration::ZERO, Duration::ZERO, Duration::ZERO)
                .await
                .expect("immediate recovery");
    }

    #[tokio::test]
    async fn daemon_lock_serializes_concurrent_startup() {
        let dir = TempDir::new().expect("tempdir");
        let lock_path = dir.path().join(LOCK_FILE_NAME);
        fs::write(&lock_path, "pid=999999").expect("legacy file");

        // Concurrent mutual exclusion test.
        let dir_path = dir.path().to_path_buf();
        let active = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let p = dir_path.clone();
            let active = Arc::clone(&active);
            let max_concurrent = Arc::clone(&max_concurrent);
            let entered = Arc::clone(&entered);
            handles.push(tokio::spawn(async move {
                let _guard = DaemonLock::acquire_with(
                    &p,
                    Duration::ZERO,
                    Duration::from_millis(10),
                    Duration::from_secs(3),
                )
                .await
                .expect("acquire lock");
                let now = active.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                max_concurrent.fetch_max(now, AtomicOrdering::SeqCst);
                entered.fetch_add(1, AtomicOrdering::SeqCst);
                tokio::time::sleep(Duration::from_millis(35)).await;
                active.fetch_sub(1, AtomicOrdering::SeqCst);
            }));
        }

        for handle in handles {
            handle.await.expect("task join");
        }
        assert_eq!(entered.load(AtomicOrdering::SeqCst), 4);
        assert_eq!(max_concurrent.load(AtomicOrdering::SeqCst), 1);
        assert!(lock_path.exists());
    }

    #[tokio::test]
    async fn read_live_daemon_and_stop_daemon_lifecycle() {
        let dir = TempDir::new().expect("tempdir");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let mut child = fixture_process();
        let expected_pid = child.id();
        let token = String::from("stop-token-123");

        let info = DaemonInfo {
            port,
            pid: expected_pid,
            process_start_time: super::process_start_time(expected_pid),
            token: token.clone(),
            version: String::from("0.2.0"),
            build_id: String::from("build-live"),
            started_at: String::from("2026-12-22T00:00:00Z"),
        };
        write_daemon_file(dir.path(), &info).expect("write daemon.json");

        let stop_signal = Arc::new(Notify::new());
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_signal_srv = Arc::clone(&stop_signal);
        let stopped_srv = Arc::clone(&stopped);
        let health_json =
            serde_json::to_string(&make_health("0.2.0", "build-live", 0, expected_pid))
                .expect("serialize health");

        let server = tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    res = listener.accept() => res,
                    () = stop_signal_srv.notified() => break,
                };
                let Ok((mut sock, _)) = accept else { break };
                let mut req = [0_u8; 1024];
                let Ok(n) = sock.read(&mut req).await else {
                    continue;
                };
                let text = String::from_utf8_lossy(&req[..n]);
                if text.starts_with("GET /health ") {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{health_json}",
                        health_json.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if text.starts_with("POST /runvil/v1/shutdown ")
                    && text.contains(&format!("Authorization: Bearer {token}\r\n"))
                {
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    stopped_srv.store(true, AtomicOrdering::SeqCst);
                    break;
                } else {
                    let _ = sock
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                        .await;
                }
            }
            child.kill().unwrap();
            child.wait().unwrap();
        });

        let live = read_live_daemon(dir.path())
            .await
            .expect("read live")
            .expect("must be live");
        assert_eq!(live.0, info);
        assert_eq!(live.1.pid, expected_pid);

        let did_stop = stop_daemon(dir.path()).await.expect("stop daemon");
        assert!(did_stop);
        assert!(stopped.load(AtomicOrdering::SeqCst));
        assert!(!dir.path().join("daemon.json").exists());
        stop_signal.notify_one();
        server.await.expect("server join");

        // Stale daemon.json pointing to dead port gets cleaned up.
        write_daemon_file(dir.path(), &info).expect("write stale");
        assert_eq!(
            read_live_daemon(dir.path()).await.expect("read stale"),
            None
        );
        assert!(!dir.path().join("daemon.json").exists());
    }

    #[tokio::test]
    async fn stop_cleans_stale_file_without_sending_token_on_pid_mismatch() {
        let dir = TempDir::new().expect("tempdir");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();

        let stale_info = DaemonInfo {
            port,
            pid: 1001,
            process_start_time: super::process_start_time(1001),
            token: String::from("old-token"),
            version: String::from("0.2.0"),
            build_id: String::from("build-old"),
            started_at: String::from("2026-12-22T00:00:00Z"),
        };
        write_daemon_file(dir.path(), &stale_info).expect("write stale");

        // Server answers with PID 2002 instead of 1001.
        let health_json =
            serde_json::to_string(&make_health("0.2.0", "build-new", 0, 2002)).expect("json");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req = [0_u8; 512];
            let n = sock.read(&mut req).await.expect("read");
            let request = String::from_utf8_lossy(&req[..n]);
            assert!(request.starts_with("GET /health "));
            assert!(!request.contains("old-token"));
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{health_json}",
                health_json.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        assert!(!stop_daemon(dir.path()).await.expect("stale record"));
        assert!(!dir.path().join("daemon.json").exists());
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn stop_and_upgrade_keep_discovery_on_inconclusive_health_or_rejection() {
        for (upgrade, statuses) in [
            (false, vec![503]),
            (false, vec![200, 401]),
            (true, vec![200, 200, 500]),
        ] {
            let dir = TempDir::new().expect("tempdir");
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let info = DaemonInfo {
                process_start_time: DaemonInfo::current_start_time(),
                port: listener.local_addr().expect("addr").port(),
                pid: std::process::id(),
                token: "fixture".into(),
                version: "0.0.0".into(),
                build_id: "old".into(),
                started_at: "0".into(),
            };
            write_daemon_file(dir.path(), &info).expect("write");
            let health = serde_json::to_string(&make_health("0.0.0", "old", 0, std::process::id()))
                .expect("json");
            let expected = statuses.last().expect("status").to_string();
            let server = tokio::spawn(async move {
                for status in statuses {
                    let (mut sock, _) = listener.accept().await.expect("accept");
                    let mut req = [0; 1024];
                    let n = sock.read(&mut req).await.expect("read");
                    let shutdown = matches!(status, 401 | 500);
                    assert_eq!(req[..n].starts_with(b"POST /runvil/v1/shutdown "), shutdown);
                    let body = if status == 200 { health.as_str() } else { "" };
                    let resp = format!(
                        "HTTP/1.1 {status} test\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    sock.write_all(resp.as_bytes()).await.expect("write");
                }
            });
            let err = if upgrade {
                let fake_exe = dir.path().join("never-spawn");
                fs::write(&fake_exe, b"placeholder").expect("write placeholder exe");
                ensure_running(&DaemonConfig {
                    run_dir: Some(dir.path().to_owned()),
                    exe_path: Some(fake_exe),
                    ..DaemonConfig::default()
                })
                .await
                .expect_err("upgrade")
            } else {
                stop_daemon(dir.path()).await.expect_err("stop")
            };
            assert!(matches!(err, DaemonError::Protocol(msg) if msg.contains(&expected)));
            assert_eq!(read_daemon_file(dir.path()).expect("read"), Some(info));
            server.await.expect("join");
        }
    }

    #[tokio::test]
    async fn install_rechecks_jobs_and_stops_only_an_idle_compatible_daemon() {
        for (version, jobs, shutdown_status) in [
            ("99.0.0", vec![0], None),
            ("0.0.0", vec![1], None),
            ("0.0.0", vec![0, 1], None),
            ("0.0.0", vec![0, 0], Some(409)),
            (env!("CARGO_PKG_VERSION"), vec![0, 0], Some(200)),
        ] {
            let dir = TempDir::new().expect("tempdir");
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let mut child = fixture_process();
            let pid = child.id();
            let info = DaemonInfo {
                process_start_time: super::process_start_time(pid),
                port: listener.local_addr().expect("addr").port(),
                pid,
                token: "fixture".into(),
                version: version.into(),
                build_id: current_build_id(),
                started_at: "0".into(),
            };
            write_daemon_file(dir.path(), &info).expect("write");
            let server = tokio::spawn(async move {
                for active in jobs {
                    let health = make_health(version, &current_build_id(), active, pid);
                    answer_health(&listener, &health).await;
                }
                if let Some(status) = shutdown_status {
                    let (mut sock, _) = listener.accept().await.expect("accept");
                    let mut req = [0; 1024];
                    let n = sock.read(&mut req).await.expect("read");
                    let text = String::from_utf8_lossy(&req[..n]);
                    assert!(text.starts_with("POST /runvil/v1/shutdown "));
                    assert!(text.contains("X-Runvil-If-Idle: 1\r\n"));
                    let reply = format!("HTTP/1.1 {status} fixture\r\nContent-Length: 0\r\n\r\n");
                    sock.write_all(reply.as_bytes()).await.expect("write");
                }
                child.kill().unwrap();
                child.wait().unwrap();
            });
            let result = prepare_service_install(dir.path()).await;
            if shutdown_status == Some(200) {
                let _lock = result.expect("idle daemon stopped");
                assert_busy(dir.path()).await;
                assert!(read_daemon_file(dir.path()).expect("read").is_none());
            } else {
                assert!(matches!(
                    result,
                    Err(DaemonError::ReplacementRefused(_) | DaemonError::Protocol(_))
                ));
                assert_eq!(read_daemon_file(dir.path()).expect("read"), Some(info));
                let _released = DaemonLock::acquire(dir.path())
                    .await
                    .expect("lock released");
            }
            tokio::time::timeout(STARTUP_WAIT_TIMEOUT, server)
                .await
                .expect("requests")
                .expect("join");
        }
    }

    async fn answer_health(listener: &TcpListener, health: &HealthSnapshot) {
        let (mut sock, _) = tokio::time::timeout(STARTUP_WAIT_TIMEOUT, listener.accept())
            .await
            .expect("health probe")
            .expect("accept");
        let mut req = [0; 1024];
        let n = sock.read(&mut req).await.expect("read");
        assert!(req[..n].starts_with(b"GET /health "));
        let body = serde_json::to_string(health).expect("json");
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(reply.as_bytes()).await.expect("write");
    }

    #[tokio::test]
    async fn shutdown_wait_accepts_reused_pid_on_the_same_port() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let info = DaemonInfo {
            port: listener.local_addr().expect("addr").port(),
            pid: std::process::id(),
            process_start_time: Some(0),
            token: "fixture".into(),
            version: "0.3.0".into(),
            build_id: "old".into(),
            started_at: "0".into(),
        };
        let health = make_health("0.3.0", "new", 0, info.pid);
        let (result, ()) = tokio::join!(
            super::wait_for_daemon_exit(info.port, &info, Duration::from_secs(2)),
            answer_health(&listener, &health)
        );
        result.expect("the original daemon exited");
    }

    #[tokio::test]
    async fn service_readiness_waits_for_discovery_and_checks_the_port() {
        let dir = TempDir::new().expect("tempdir");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let info = DaemonInfo {
            port,
            pid: std::process::id(),
            process_start_time: super::process_start_time(std::process::id()),
            token: "fixture".into(),
            version: "0.3.0".into(),
            build_id: "build".into(),
            started_at: "0".into(),
        };
        let health = make_health("0.3.0", "build", 0, std::process::id());
        let publish = async {
            tokio::time::sleep(STARTUP_POLL_INTERVAL).await;
            write_daemon_file(dir.path(), &info).expect("publish");
            answer_health(&listener, &health).await;
        };
        let (ready, ()) = tokio::join!(wait_for_daemon_ready(dir.path(), port, None), publish);
        assert_eq!(ready.expect("ready").0, info);
        let (wrong, ()) = tokio::join!(
            wait_for_daemon_ready(dir.path(), 1, None),
            answer_health(&listener, &health)
        );
        assert!(matches!(wrong, Err(DaemonError::LaunchFailed(_))));
    }

    #[tokio::test]
    async fn ensure_running_reuses_matching_busy_or_newer_live_daemon() {
        let cases = [
            (env!("CARGO_PKG_VERSION"), current_build_id(), 0_u64),
            ("0.0.0", String::from("stale-build"), 2_u64),
            ("99.0.0", String::from("future-build"), 0_u64),
        ];

        for (ver, build_id, active_jobs) in cases {
            let dir = TempDir::new().expect("tempdir");
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let pid = std::process::id();

            let info = DaemonInfo {
                port,
                pid,
                process_start_time: super::process_start_time(pid),
                token: String::from("live-tok"),
                version: ver.to_owned(),
                build_id: build_id.clone(),
                started_at: String::from("2026-12-22T00:00:00Z"),
            };
            write_daemon_file(dir.path(), &info).expect("write daemon.json");

            let health_json = serde_json::to_string(&make_health(ver, &build_id, active_jobs, pid))
                .expect("json");
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut req = [0_u8; 512];
                let _ = sock.read(&mut req).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{health_json}",
                    health_json.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });

            let cfg = DaemonConfig {
                port,
                run_dir: Some(dir.path().to_path_buf()),
                exe_path: Some(PathBuf::from("nonexistent-should-not-spawn")),
                ..DaemonConfig::default()
            };
            let reused = ensure_running(&cfg).await.expect("fast path reuse");
            assert_eq!(reused, info);
            server.await.expect("server join");
        }
    }

    #[tokio::test]
    async fn ensure_running_does_not_stop_live_daemon_when_target_binary_is_unresolvable() {
        let dir = TempDir::new().expect("tempdir");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let pid = std::process::id();

        let info = DaemonInfo {
            port,
            pid,
            process_start_time: super::process_start_time(pid),
            token: String::from("live-tok"),
            version: String::from("0.0.0"),
            build_id: String::from("older-build"),
            started_at: String::from("2026-12-22T00:00:00Z"),
        };
        write_daemon_file(dir.path(), &info).expect("write daemon.json");

        let shutdown_seen = Arc::new(AtomicBool::new(false));
        let shutdown_seen_srv = Arc::clone(&shutdown_seen);
        let health_json =
            serde_json::to_string(&make_health("0.0.0", "older-build", 0, pid)).expect("json");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req = [0_u8; 512];
            let n = sock.read(&mut req).await.expect("read");
            if req[..n].starts_with(b"POST /runvil/v1/shutdown ") {
                shutdown_seen_srv.store(true, AtomicOrdering::SeqCst);
            }
            assert!(req[..n].starts_with(b"GET /health "));
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{health_json}",
                health_json.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let missing_exe = dir.path().join("missing-runvil-binary");
        let cfg = DaemonConfig {
            port,
            run_dir: Some(dir.path().to_path_buf()),
            exe_path: Some(missing_exe.clone()),
            ..DaemonConfig::default()
        };
        let reused = ensure_running(&cfg)
            .await
            .expect("must reuse live healthy daemon instead of killing it");
        assert_eq!(reused, info);
        assert!(!shutdown_seen.load(AtomicOrdering::SeqCst));
        assert_eq!(read_daemon_file(dir.path()).expect("read"), Some(info));
        server.await.expect("server join");

        // With no live daemon, an unresolvable exe fails with LaunchFailed.
        let empty_dir = TempDir::new().expect("empty tempdir");
        let err = ensure_running(&DaemonConfig {
            port: 0,
            run_dir: Some(empty_dir.path().to_path_buf()),
            exe_path: Some(missing_exe),
            ..DaemonConfig::default()
        })
        .await
        .expect_err("must fail when no live daemon exists");
        assert!(matches!(err, DaemonError::LaunchFailed(_)), "{err:?}");
    }

    #[test]
    fn startup_timeout_describes_the_requested_port() {
        assert!(
            startup_timeout(0)
                .to_string()
                .contains("an ephemeral loopback port")
        );
        assert!(startup_timeout(8201).to_string().contains("127.0.0.1:8201"));
    }

    #[test]
    fn read_startup_stderr_truncates_and_removes_log() {
        let dir = TempDir::new().expect("tempdir");
        let log_path = dir.path().join(DAEMON_STARTUP_LOG);
        let body = format!(
            "error[mcp.config]: {}",
            "x".repeat(MAX_STARTUP_STDERR_BYTES)
        );
        std::fs::write(&log_path, &body).expect("write log");

        let text = read_startup_stderr(dir.path()).expect("startup stderr");
        assert!(text.starts_with("error[mcp.config]: "));
        assert_eq!(text.len(), MAX_STARTUP_STDERR_BYTES);
        assert!(!log_path.exists());
    }

    #[test]
    fn clear_startup_stderr_removes_log_while_open() {
        let dir = TempDir::new().expect("tempdir");
        let log_path = dir.path().join(DAEMON_STARTUP_LOG);
        let mut handle = open_startup_log(dir.path()).expect("open startup log");
        handle.write_all(b"started\n").expect("write startup log");
        clear_startup_stderr(dir.path());
        assert!(!log_path.exists());
        drop(handle);
    }
}
