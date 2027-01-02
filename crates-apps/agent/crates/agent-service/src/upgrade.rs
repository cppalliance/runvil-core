//! Installer-coordinated upgrade preparation and service restoration.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{ErrorKind, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use host_daemon::{default_port, process_running, stop_daemon};
use serde::{Deserialize, Serialize};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use tokio::time::Instant;

use crate::daemon::ServiceConfig;
use crate::error::ServiceError;
use crate::os::{
    InstalledServiceOptions, ServiceStatus, install_service, pause_os_auto_restart,
    read_installed_service_options, service_status,
};

const PROCESS_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(100);

static STATE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Pre-upgrade snapshot persisted to `--state-file` by [`prepare_upgrade`] and
/// consumed by [`finish_upgrade`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpgradeState {
    /// Whether the user-level OS service registration was installed before the upgrade.
    pub was_installed: bool,
    /// Whether a live daemon was running before the upgrade.
    pub was_running: bool,
    /// Loopback TCP port of the live daemon, installed service definition, or configured default.
    pub port: u16,
    /// Optional positive finite search rate limit preserved from the installed service (`--search-rps`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_rps: Option<f64>,
    /// Optional per-run task concurrency ceiling preserved from the installed service (`--max-concurrency`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<NonZeroUsize>,
    /// Whether the installed service was configured with `--no-keyring`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_keyring: bool,
}

/// An open GUI application process detected inside `--install-dir`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningApp {
    /// Executable filename (for example `rv-workshop` or `rv-workshop.exe`).
    pub name: String,
    /// OS process identifier.
    pub pid: u32,
}

/// Options for [`prepare_upgrade`].
#[derive(Debug, Clone, PartialEq)]
pub struct PrepareUpgradeOptions {
    /// Installation root directory whose binaries are about to be replaced.
    pub install_dir: PathBuf,
    /// Path where [`UpgradeState`] JSON will be written atomically.
    pub state_file: PathBuf,
    /// When `true`, proceed even if active daemon jobs or GUI applications are running.
    pub force: bool,
    /// Optional loopback TCP port override. When `None`, uses the live daemon
    /// port, the installed service definition's `--port`, or the default port.
    pub port: Option<u16>,
    /// Optional positive finite search rate limit override (`--search-rps`).
    /// When `None`, preserves the value from the installed service definition.
    pub search_rps: Option<f64>,
    /// Optional per-run task concurrency ceiling override (`--max-concurrency`).
    /// When `None`, preserves the value from the installed service definition.
    pub max_concurrency: Option<NonZeroUsize>,
    /// When `true`, configures `--no-keyring` on restore (in addition to
    /// preserving `--no-keyring` from the installed service definition).
    pub no_keyring: bool,
    /// Optional daemon runtime directory override (defaults to [`crate::run_dir`]).
    pub run_dir: Option<PathBuf>,
}

/// Summary returned when [`prepare_upgrade`] succeeds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PrepareUpgradeReport {
    /// Machine-readable status marker (`"ready"`).
    pub status: &'static str,
    /// Snapshot written to `--state-file`.
    pub state: UpgradeState,
    /// Count of lingering background service or helper processes stopped.
    pub stopped_processes: usize,
    /// Count of GUI applications terminated (only non-zero when `force` is set).
    pub stopped_apps: usize,
    /// Count of stale `*.old` files removed.
    pub swept_old_files: usize,
}

/// Summary returned when [`finish_upgrade`] succeeds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FinishUpgradeReport {
    /// Machine-readable status marker (`"ok"`).
    pub status: &'static str,
    /// Snapshot read from `--state-file`.
    pub state: UpgradeState,
    /// Whether `install_service` was called to re-register and start the service.
    pub reinstalled: bool,
    /// Resulting OS service status when `reinstalled` is `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<ServiceStatus>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallProcessKind {
    ServiceOrHelper,
    GuiApp,
}

/// Prepares an installation directory for an in-place binary upgrade.
///
/// Records current OS service registration and daemon port atomically to
/// `options.state_file`, refuses busy daemons unless `options.force` is set,
/// pauses OS auto-restart, gracefully stops the daemon, stops lingering
/// service/helper processes inside `options.install_dir`, refuses or closes
/// running GUI apps inside `options.install_dir`, and sweeps stale `*.old`
/// files.
///
/// # Errors
///
/// Returns [`ServiceError::DaemonBusy`] when active jobs exist and `force` is
/// `false`, [`ServiceError::AppsRunning`] when GUI apps inside `install_dir`
/// are still open and `force` is `false`, or I/O, JSON, protocol, and timeout
/// errors.
pub async fn prepare_upgrade(
    options: &PrepareUpgradeOptions,
) -> Result<PrepareUpgradeReport, ServiceError> {
    let cfg = ServiceConfig {
        port: options.port.unwrap_or_else(default_port),
        idle_timeout_secs: None,
        search_rps: options.search_rps,
        max_concurrency: options.max_concurrency,
        no_keyring: options.no_keyring,
        run_dir: options.run_dir.clone(),
        exe_path: None,
    };
    cfg.validate()?;

    let status = service_status(&cfg).await?;
    let installed_opts = if status.installed {
        read_installed_service_options(status.definition_path.as_deref(), options.run_dir.is_none())
            .await
    } else {
        InstalledServiceOptions::default()
    };
    let port = options
        .port
        .filter(|&p| p != 0)
        .or_else(|| status.daemon.as_ref().map(|info| info.port))
        .or(installed_opts.port)
        .unwrap_or_else(|| cfg.effective_port());
    let state = UpgradeState {
        was_installed: status.installed,
        was_running: status.daemon.is_some(),
        port,
        search_rps: options.search_rps.or(installed_opts.search_rps),
        max_concurrency: options.max_concurrency.or(installed_opts.max_concurrency),
        no_keyring: options.no_keyring || installed_opts.no_keyring,
    };
    write_upgrade_state(&options.state_file, &state)?;

    let dir = cfg.effective_run_dir();
    if let Some(health) = status.health
        && health.active_jobs > 0
        && !options.force
    {
        return Err(ServiceError::DaemonBusy {
            active_jobs: health.active_jobs,
        });
    }

    // Pause OS auto-restart before stopping the daemon so the service manager
    // cannot respawn `runvil serve` while binaries are replaced.
    if options.run_dir.is_none() {
        pause_os_auto_restart().await;
    }

    let _ = stop_daemon(&dir).await?;

    let (stopped_processes, stopped_apps) =
        stop_install_dir_processes(&options.install_dir, options.force).await?;
    let swept_old_files = sweep_old_files(&options.install_dir);

    Ok(PrepareUpgradeReport {
        status: "ready",
        state,
        stopped_processes,
        stopped_apps,
        swept_old_files,
    })
}

/// Completes an upgrade by reading `state_file`, reinstalling the OS user
/// service when `was_installed` was `true`, and deleting `state_file` once
/// restoration succeeds.
///
/// If reinstalling fails, `state_file` is preserved on disk so `finish-upgrade`
/// can be retried after resolving the failure.
///
/// # Errors
///
/// Returns [`ServiceError::Io`] or [`ServiceError::Json`] if `state_file` is
/// missing, unreadable, malformed, or cannot be removed, or propagates errors
/// from [`crate::install_service`].
pub async fn finish_upgrade(state_file: &Path) -> Result<FinishUpgradeReport, ServiceError> {
    finish_upgrade_with(state_file, |cfg| async move { install_service(&cfg).await }).await
}

async fn finish_upgrade_with<F, Fut>(
    state_file: &Path,
    installer: F,
) -> Result<FinishUpgradeReport, ServiceError>
where
    F: FnOnce(ServiceConfig) -> Fut,
    Fut: Future<Output = Result<ServiceStatus, ServiceError>>,
{
    let raw = fs::read_to_string(state_file).map_err(|err| {
        ServiceError::Io(std::io::Error::new(
            err.kind(),
            format!("reading upgrade state {}: {err}", state_file.display()),
        ))
    })?;
    let state: UpgradeState = serde_json::from_str(&raw)?;

    if !state.was_installed {
        remove_state_file(state_file)?;
        return Ok(FinishUpgradeReport {
            status: "ok",
            state,
            reinstalled: false,
            service: None,
        });
    }

    let exe = std::env::current_exe().map_err(|err| {
        ServiceError::Io(std::io::Error::new(
            err.kind(),
            format!("resolving current executable path: {err}"),
        ))
    })?;
    let cfg = ServiceConfig {
        port: state.port,
        idle_timeout_secs: None,
        search_rps: state.search_rps,
        max_concurrency: state.max_concurrency,
        no_keyring: state.no_keyring,
        exe_path: Some(exe),
        ..ServiceConfig::default()
    };
    let service = installer(cfg).await?;
    remove_state_file(state_file)?;
    Ok(FinishUpgradeReport {
        status: "ok",
        state,
        reinstalled: true,
        service: Some(service),
    })
}

fn remove_state_file(state_file: &Path) -> Result<(), ServiceError> {
    match fs::remove_file(state_file) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ServiceError::Io(err)),
    }
}

async fn stop_install_dir_processes(
    install_dir: &Path,
    force: bool,
) -> Result<(usize, usize), ServiceError> {
    let canonical_install = match install_dir.canonicalize() {
        Ok(path) => path,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok((0, 0)),
        Err(err) => return Err(ServiceError::Io(err)),
    };

    let mut system = System::new().map_err(|err| ServiceError::Io(std::io::Error::other(err)))?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_exe(UpdateKind::Always)
            .with_cmd(UpdateKind::Always),
    );

    let self_pid = std::process::id();
    let entries: Vec<(u32, PathBuf, &[OsString])> = system
        .processes()
        .iter()
        .filter_map(|(pid, proc_info)| {
            let exe = proc_info.exe()?.canonicalize().ok()?;
            Some((pid.as_u32(), exe, proc_info.cmd()))
        })
        .collect();

    let (helper_pids, gui_apps) =
        partition_install_processes(&entries, &canonical_install, self_pid);

    let stopped_helpers = kill_and_wait(&system, &helper_pids).await?;

    if gui_apps.is_empty() {
        return Ok((stopped_helpers, 0));
    }
    if !force {
        return Err(ServiceError::AppsRunning { apps: gui_apps });
    }

    let gui_pids: Vec<u32> = gui_apps.iter().map(|app| app.pid).collect();
    let stopped_apps = kill_and_wait(&system, &gui_pids).await?;
    Ok((stopped_helpers, stopped_apps))
}

async fn kill_and_wait(system: &System, pids: &[u32]) -> Result<usize, ServiceError> {
    let mut targets = Vec::with_capacity(pids.len());
    for &id in pids {
        if let Some(proc_info) = system.process(Pid::from_u32(id)) {
            proc_info.kill();
            targets.push(id);
        }
    }
    let count = targets.len();
    if targets.is_empty() {
        return Ok(0);
    }

    let deadline = Instant::now() + PROCESS_EXIT_TIMEOUT;
    loop {
        targets.retain(|id| process_running(*id));
        if targets.is_empty() {
            return Ok(count);
        }
        if Instant::now() >= deadline {
            return Err(ServiceError::Timeout(format!(
                "processes still running after {}s: {targets:?}",
                PROCESS_EXIT_TIMEOUT.as_secs()
            )));
        }
        tokio::time::sleep(PROCESS_POLL_INTERVAL).await;
    }
}

fn partition_install_processes(
    entries: &[(u32, PathBuf, &[OsString])],
    canonical_install_dir: &Path,
    self_pid: u32,
) -> (Vec<u32>, Vec<RunningApp>) {
    let mut helper_pids = Vec::new();
    let mut gui_apps = Vec::new();
    for (pid, exe, cmd) in entries {
        if *pid == self_pid || !exe.starts_with(canonical_install_dir) {
            continue;
        }
        match classify_install_process(exe, cmd) {
            Some(InstallProcessKind::ServiceOrHelper) => helper_pids.push(*pid),
            Some(InstallProcessKind::GuiApp) => {
                let name = exe.file_name().map_or_else(
                    || exe.to_string_lossy().into_owned(),
                    |n| n.to_string_lossy().into_owned(),
                );
                gui_apps.push(RunningApp { name, pid: *pid });
            }
            None => {}
        }
    }
    helper_pids.sort_unstable();
    gui_apps.sort_by(|a, b| a.name.cmp(&b.name).then(a.pid.cmp(&b.pid)));
    (helper_pids, gui_apps)
}

fn classify_install_process(exe: &Path, cmd: &[OsString]) -> Option<InstallProcessKind> {
    let name = exe_base_name(exe)?;
    match name.as_str() {
        "rv-workshop" | "rv-assistant" | "teachpad" => Some(InstallProcessKind::GuiApp),
        "terminal-sandbox" => Some(InstallProcessKind::ServiceOrHelper),
        "runvil" => {
            if matches!(
                cmd.get(1).and_then(|arg| arg.to_str()),
                Some("serve" | "mcp")
            ) {
                Some(InstallProcessKind::ServiceOrHelper)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn exe_base_name(exe: &Path) -> Option<String> {
    let name = exe.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    Some(lower.strip_suffix(".exe").unwrap_or(&lower).to_owned())
}

fn sweep_old_files(install_dir: &Path) -> usize {
    let mut removed = 0_usize;
    for dir in [install_dir.to_path_buf(), install_dir.join("bin")] {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let path = entry.path();
            let is_old = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("old"));
            if is_old && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

fn write_upgrade_state(path: &Path, state: &UpgradeState) -> Result<(), ServiceError> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| {
        ServiceError::Io(std::io::Error::new(
            err.kind(),
            format!(
                "creating upgrade state directory {}: {err}",
                parent.display()
            ),
        ))
    })?;

    let mut payload = serde_json::to_vec_pretty(state)?;
    payload.push(b'\n');

    let tmp = write_unique_temp_file(parent, &payload)?;
    if let Err(err) = rename_replacing(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(ServiceError::Io(err));
    }

    #[cfg(unix)]
    if let Ok(folder) = fs::File::open(parent) {
        let _ = folder.sync_all();
    }

    Ok(())
}

fn write_unique_temp_file(dir: &Path, contents: &[u8]) -> Result<PathBuf, ServiceError> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = STATE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".runvil-upgrade-{pid}-{seq}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(mut file) => {
                let write_res = file.write_all(contents).and_then(|()| file.sync_all());
                drop(file);
                if let Err(err) = write_res {
                    let _ = fs::remove_file(&tmp);
                    return Err(ServiceError::Io(err));
                }
                return Ok(tmp);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(ServiceError::Io(err)),
        }
    }
    Err(ServiceError::Io(std::io::Error::new(
        ErrorKind::AlreadyExists,
        "exhausted unique temporary filenames for upgrade state file",
    )))
}

fn rename_replacing(from: &Path, to: &Path) -> Result<(), std::io::Error> {
    #[cfg(windows)]
    {
        let mut retries = 3;
        loop {
            match fs::rename(from, to) {
                Err(err) if err.kind() == ErrorKind::PermissionDenied && retries > 0 => {
                    retries -= 1;
                    std::thread::sleep(Duration::from_millis(10));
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
    use std::fs;
    use std::path::Path;

    use host_daemon::{DaemonInfo, HealthSnapshot, write_daemon_file};
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    fn os_args(line: &str) -> Vec<OsString> {
        line.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn upgrade_state_json_round_trip() {
        let minimal = UpgradeState {
            was_installed: true,
            was_running: false,
            port: 8210,
            search_rps: None,
            max_concurrency: None,
            no_keyring: false,
        };
        let encoded = serde_json::to_string_pretty(&minimal).expect("serialize");
        let decoded: UpgradeState = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, minimal);

        let value: serde_json::Value = serde_json::from_str(&encoded).expect("json value");
        assert_eq!(value["was_installed"], true);
        assert_eq!(value["was_running"], false);
        assert_eq!(value["port"], 8210);
        assert!(value.get("search_rps").is_none());
        assert!(value.get("max_concurrency").is_none());
        assert!(value.get("no_keyring").is_none());

        let full = UpgradeState {
            was_installed: true,
            was_running: true,
            port: 8300,
            search_rps: Some(2.5),
            max_concurrency: NonZeroUsize::new(16),
            no_keyring: true,
        };
        let full_encoded = serde_json::to_string_pretty(&full).expect("serialize full");
        let full_decoded: UpgradeState =
            serde_json::from_str(&full_encoded).expect("deserialize full");
        assert_eq!(full_decoded, full);
    }

    #[test]
    fn classifies_gui_apps_and_helper_service_processes() {
        // GUI apps (both Unix and .exe names)
        for path in [
            "/opt/runvil/bin/rv-workshop",
            "/opt/runvil/Runvil Workshop.app/Contents/MacOS/rv-workshop",
            "/opt/runvil/bin/rv-workshop.exe",
            "/opt/runvil/bin/rv-assistant",
            "/opt/runvil/bin/rv-assistant.exe",
            "/opt/runvil/bin/teachpad",
            "/opt/runvil/bin/teachpad.exe",
        ] {
            assert_eq!(
                classify_install_process(Path::new(path), &[]),
                Some(InstallProcessKind::GuiApp),
                "expected GuiApp for {path}"
            );
        }

        // Background service / helper processes
        assert_eq!(
            classify_install_process(
                Path::new("/opt/runvil/bin/runvil"),
                &os_args("runvil serve --port 8190"),
            ),
            Some(InstallProcessKind::ServiceOrHelper)
        );
        assert_eq!(
            classify_install_process(
                Path::new("/opt/runvil/bin/runvil.exe"),
                &os_args("runvil.exe mcp"),
            ),
            Some(InstallProcessKind::ServiceOrHelper)
        );
        assert_eq!(
            classify_install_process(
                Path::new("/opt/runvil/bin/terminal-sandbox"),
                &os_args("terminal-sandbox /tmp/err"),
            ),
            Some(InstallProcessKind::ServiceOrHelper)
        );
        assert_eq!(
            classify_install_process(Path::new("/opt/runvil/bin/terminal-sandbox.exe"), &[]),
            Some(InstallProcessKind::ServiceOrHelper)
        );

        // Non-service runvil commands and unrelated binaries are ignored
        assert_eq!(
            classify_install_process(
                Path::new("/opt/runvil/bin/runvil"),
                &os_args("runvil service prepare-upgrade"),
            ),
            None
        );
        assert_eq!(
            classify_install_process(Path::new("/opt/runvil/bin/other-tool"), &[]),
            None
        );
    }

    #[test]
    fn partitions_processes_strictly_inside_install_dir_and_excludes_self() {
        let install_dir = Path::new("/opt/runvil");
        let serve_cmd = os_args("runvil serve --port 8190");
        let mcp_cmd = os_args("runvil mcp");
        let empty: Vec<OsString> = Vec::new();

        let entries: Vec<(u32, PathBuf, &[OsString])> = vec![
            // Self PID must be excluded even if under install_dir.
            (100, install_dir.join("bin/runvil"), &serve_cmd),
            // Outside install_dir must be excluded.
            (
                200,
                PathBuf::from("/other/location/bin/rv-workshop"),
                &empty,
            ),
            // Matching helpers inside install_dir.
            (101, install_dir.join("bin/runvil"), &mcp_cmd),
            (102, install_dir.join("bin/terminal-sandbox"), &empty),
            // Matching GUI apps inside install_dir (including macOS .app bundle).
            (
                103,
                install_dir.join("Runvil Workshop.app/Contents/MacOS/rv-workshop"),
                &empty,
            ),
            (104, install_dir.join("bin/teachpad.exe"), &empty),
            (105, install_dir.join("bin/rv-assistant"), &empty),
        ];

        let (helpers, apps) = partition_install_processes(&entries, install_dir, 100);
        assert_eq!(helpers, vec![101, 102]);
        assert_eq!(
            apps,
            vec![
                RunningApp {
                    name: String::from("rv-assistant"),
                    pid: 105,
                },
                RunningApp {
                    name: String::from("rv-workshop"),
                    pid: 103,
                },
                RunningApp {
                    name: String::from("teachpad.exe"),
                    pid: 104,
                },
            ]
        );
    }

    #[test]
    fn sweeps_stale_old_files_in_install_dir_and_bin() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        let bin = root.join("bin");
        let nested_old_dir = bin.join("keep-dir.old");
        fs::create_dir_all(&nested_old_dir).expect("create dirs");

        let root_old = root.join("launcher.old");
        let bin_old_exe = bin.join("runvil.exe.old");
        let bin_old_unix = bin.join("terminal-sandbox.old");
        let bin_keep = bin.join("runvil.exe");
        let bin_keep_bak = bin.join("runvil.old.bak");
        let nested_file = nested_old_dir.join("inside.old");

        for file in [
            &root_old,
            &bin_old_exe,
            &bin_old_unix,
            &bin_keep,
            &bin_keep_bak,
            &nested_file,
        ] {
            fs::write(file, b"fixture").expect("write");
        }

        let removed = sweep_old_files(root);
        assert_eq!(removed, 3);
        assert!(!root_old.exists());
        assert!(!bin_old_exe.exists());
        assert!(!bin_old_unix.exists());
        assert!(bin_keep.exists());
        assert!(bin_keep_bak.exists());
        assert!(nested_old_dir.exists());
        assert!(nested_file.exists());
    }

    #[tokio::test]
    async fn prepare_upgrade_refuses_busy_daemon_unless_forced() {
        let dir = TempDir::new().expect("tempdir");
        let install_dir = dir.path().join("install");
        let run_dir = dir.path().join("run");
        let state_file = dir.path().join("state").join("upgrade.json");
        fs::create_dir_all(&install_dir).expect("install dir");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();

        let health = HealthSnapshot {
            status: String::from("ok"),
            version: String::from("0.3.0"),
            build_id: String::from("test-build"),
            pid: std::process::id(),
            active_jobs: 2,
            uptime_secs: 15,
        };
        let health_body = serde_json::to_string(&health).expect("health json");

        let info = DaemonInfo {
            process_start_time: DaemonInfo::current_start_time(),
            port,
            pid: std::process::id(),
            token: String::from("test-token"),
            version: String::from("0.3.0"),
            build_id: String::from("test-build"),
            started_at: String::from("2026-12-31T00:00:00Z"),
        };
        write_daemon_file(&run_dir, &info).expect("write daemon.json");

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req = [0_u8; 1024];
            let _ = sock.read(&mut req).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{health_body}",
                health_body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let err = prepare_upgrade(&PrepareUpgradeOptions {
            install_dir,
            state_file: state_file.clone(),
            force: false,
            port: None,
            search_rps: None,
            max_concurrency: None,
            no_keyring: false,
            run_dir: Some(run_dir),
        })
        .await
        .expect_err("must refuse busy daemon");

        assert!(
            matches!(err, ServiceError::DaemonBusy { active_jobs: 2 }),
            "unexpected error: {err:?}"
        );
        server.await.expect("server join");

        // State file was written atomically before refusing.
        let saved: UpgradeState =
            serde_json::from_str(&fs::read_to_string(&state_file).expect("read state"))
                .expect("parse state");
        assert!(saved.was_running);
        assert_eq!(saved.port, port);
    }

    #[tokio::test]
    async fn prepare_upgrade_succeeds_and_sweeps_old_files_when_idle() {
        let dir = TempDir::new().expect("tempdir");
        let install_dir = dir.path().join("install");
        let bin_dir = install_dir.join("bin");
        let run_dir = dir.path().join("run");
        let state_file = dir.path().join("upgrade-state.json");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        fs::write(bin_dir.join("runvil.exe.old"), b"stale").expect("write stale");

        let report = prepare_upgrade(&PrepareUpgradeOptions {
            install_dir,
            state_file: state_file.clone(),
            force: false,
            port: Some(8310),
            search_rps: Some(3.5),
            max_concurrency: NonZeroUsize::new(12),
            no_keyring: true,
            run_dir: Some(run_dir),
        })
        .await
        .expect("prepare_upgrade");

        assert_eq!(report.status, "ready");
        assert!(!report.state.was_running);
        assert_eq!(report.state.port, 8310);
        assert_eq!(report.state.search_rps, Some(3.5));
        assert_eq!(report.state.max_concurrency, NonZeroUsize::new(12));
        assert!(report.state.no_keyring);
        assert_eq!(report.swept_old_files, 1);
        assert!(!bin_dir.join("runvil.exe.old").exists());
        assert!(state_file.exists());
    }

    #[tokio::test]
    async fn finish_upgrade_deletes_state_file_and_skips_install_when_not_installed() {
        let dir = TempDir::new().expect("tempdir");
        let state_file = dir.path().join("upgrade-state.json");
        let state = UpgradeState {
            was_installed: false,
            was_running: true,
            port: 8199,
            search_rps: None,
            max_concurrency: None,
            no_keyring: false,
        };
        fs::write(
            &state_file,
            serde_json::to_string_pretty(&state).expect("json"),
        )
        .expect("write state");

        let report = finish_upgrade(&state_file).await.expect("finish_upgrade");
        assert_eq!(report.status, "ok");
        assert_eq!(report.state, state);
        assert!(!report.reinstalled);
        assert!(report.service.is_none());
        assert!(!state_file.exists(), "state file must be deleted on read");

        // Missing state file returns an error.
        assert!(matches!(
            finish_upgrade(&state_file).await,
            Err(ServiceError::Io(_))
        ));
    }

    #[tokio::test]
    async fn finish_upgrade_preserves_state_on_install_failure_and_forwards_options_on_retry() {
        let dir = TempDir::new().expect("tempdir");
        let state_file = dir.path().join("upgrade-state.json");
        let state = UpgradeState {
            was_installed: true,
            was_running: true,
            port: 8300,
            search_rps: Some(2.5),
            max_concurrency: NonZeroUsize::new(16),
            no_keyring: true,
        };
        fs::write(
            &state_file,
            serde_json::to_string_pretty(&state).expect("json"),
        )
        .expect("write state");

        // First attempt fails: state file must stay on disk so retry works.
        let err = finish_upgrade_with(&state_file, |_| async {
            Err(ServiceError::ServiceCommandFailed(String::from(
                "transient service manager error",
            )))
        })
        .await
        .expect_err("expected install failure");
        assert!(matches!(err, ServiceError::ServiceCommandFailed(_)));
        assert!(
            state_file.exists(),
            "state file must be preserved when install_service fails"
        );

        // Retry succeeds: all saved options are forwarded and state file is removed.
        let mut seen_cfg: Option<ServiceConfig> = None;
        let report = finish_upgrade_with(&state_file, |cfg| {
            let captured = cfg.clone();
            seen_cfg = Some(captured);
            async move {
                Ok(ServiceStatus {
                    installed: true,
                    platform: String::from("test"),
                    service_name: String::from("runvil-test"),
                    definition_path: None,
                    daemon: None,
                    health: None,
                    mcp_url: format!("http://127.0.0.1:{}/mcp", cfg.port),
                })
            }
        })
        .await
        .expect("retry finish_upgrade");

        let cfg = seen_cfg.expect("installer invoked");
        assert_eq!(cfg.port, 8300);
        assert_eq!(cfg.idle_timeout_secs, None);
        assert_eq!(cfg.search_rps, Some(2.5));
        assert_eq!(cfg.max_concurrency, NonZeroUsize::new(16));
        assert!(cfg.no_keyring);
        assert!(cfg.exe_path.is_some());
        assert!(report.reinstalled);
        assert_eq!(report.state, state);
        assert!(
            !state_file.exists(),
            "state file must be deleted after successful install"
        );
    }
}
