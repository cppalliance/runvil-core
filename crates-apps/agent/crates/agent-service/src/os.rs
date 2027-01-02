//! Cross-platform OS user-service registration, status reporting, manifest
//! rendering, and Cursor MCP configuration snippets.

use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::path::Path;

use host_daemon::{
    DaemonInfo, HealthSnapshot, RUN_DIR_ENV, build_serve_args, prepare_service_install,
    read_live_daemon, run_dir_override, wait_for_daemon_ready,
};
use serde::Serialize;

use crate::daemon::ServiceConfig;
use crate::error::ServiceError;

const WINDOWS_TASK_NAME: &str = "RunvilAgentServe";
#[cfg(target_os = "windows")]
const WINDOWS_TASK_FILE: &str = "RunvilAgentServe.xml";
const MACOS_SERVICE_LABEL: &str = "org.cppalliance.runvil.agent";
const LINUX_UNIT_NAME: &str = "runvil-agent.service";

/// Combined OS service registration and live daemon status snapshot.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ServiceStatus {
    /// Whether the user-level OS service definition is currently installed.
    pub installed: bool,
    /// Platform identifier (`"windows"`, `"macos"`, `"linux"`, or target OS).
    pub platform: String,
    /// OS service or scheduled-task name.
    pub service_name: String,
    /// Path to the service definition file when present on disk.
    pub definition_path: Option<String>,
    /// Live daemon connection metadata from `daemon.json`, when reachable.
    pub daemon: Option<DaemonInfo>,
    /// Live `/health` payload from the running daemon, when reachable.
    pub health: Option<HealthSnapshot>,
    /// Loopback MCP endpoint URL (`http://127.0.0.1:<port>/mcp`).
    pub mcp_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServicePlatform {
    Windows,
    MacOs,
    Linux,
}

impl ServicePlatform {
    fn from_os(os: &str) -> Option<Self> {
        match os {
            "windows" => Some(Self::Windows),
            "macos" => Some(Self::MacOs),
            "linux" => Some(Self::Linux),
            _ => None,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::MacOs => "macos",
            Self::Linux => "linux",
        }
    }

    const fn service_name(self) -> &'static str {
        match self {
            Self::Windows => WINDOWS_TASK_NAME,
            Self::MacOs => MACOS_SERVICE_LABEL,
            Self::Linux => LINUX_UNIT_NAME,
        }
    }
}

/// Installs and starts the user-level Runvil daemon service for the current OS.
///
/// Refuses to replace a busy or newer daemon. Stops an idle compatible daemon
/// before registration and waits for a healthy daemon on the configured port.
/// If startup fails after registration, the definition can remain installed.
///
/// - **Windows**: writes Task Scheduler XML (`RunvilAgentServe.xml`) under the
///   runtime directory, registers `RunvilAgentServe` via `schtasks /Create`,
///   and launches the daemon directly. Custom runtime directories, including
///   `RUNVIL_RUN_DIR`, are unsupported for scheduled tasks.
/// - **macOS**: writes `~/Library/LaunchAgents/org.cppalliance.runvil.agent.plist`
///   and loads it via `launchctl bootout` + `launchctl bootstrap`.
/// - **Linux**: writes `~/.config/systemd/user/runvil-agent.service` and runs
///   `systemctl --user daemon-reload`, `enable` and `restart`.
///
/// # Errors
///
/// Returns [`ServiceError::InvalidConfig`] for invalid launch settings,
/// [`ServiceError::UnsupportedPlatform`] on unsupported operating
/// systems, or [`ServiceError::ServiceCommandFailed`] on an unsafe replacement
/// or failed service command. Propagates discovery, shutdown and startup errors,
/// including [`ServiceError::Timeout`] if readiness exceeds five seconds.
pub async fn install_service(config: &ServiceConfig) -> Result<ServiceStatus, ServiceError> {
    config.validate()?;
    let platform = ServicePlatform::from_os(std::env::consts::OS)
        .ok_or_else(|| ServiceError::UnsupportedPlatform(std::env::consts::OS.to_owned()))?;

    let service_cfg = persistent_config(config);
    if platform == ServicePlatform::Windows && service_cfg.run_dir.is_some() {
        return Err(ServiceError::InvalidConfig(
            "Windows scheduled tasks require the default runtime directory; omit run_dir and unset RUNVIL_RUN_DIR".into(),
        ));
    }
    let exe = service_cfg.resolve_exe_path()?;
    let args = build_serve_args(&service_cfg);
    let manifest = render_manifest(platform, &exe, &args, service_cfg.run_dir.as_deref());

    let dir = service_cfg.effective_run_dir();
    let _lock = prepare_service_install(&dir).await?;
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    install_platform_service(&service_cfg, &manifest).await?;
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = manifest;
        return Err(ServiceError::UnsupportedPlatform(
            std::env::consts::OS.to_owned(),
        ));
    }

    #[cfg(target_os = "windows")]
    let mut child = Some(host_daemon::spawn_detached_daemon(&service_cfg, &dir)?);
    #[cfg(not(target_os = "windows"))]
    let mut child = None;
    let live = wait_for_daemon_ready(&dir, service_cfg.port, child.as_mut()).await?;
    Ok(status_with_live(&service_cfg, &dir, Some(live)).await)
}

fn persistent_config(config: &ServiceConfig) -> ServiceConfig {
    ServiceConfig {
        port: config.effective_port(),
        idle_timeout_secs: None,
        run_dir: config.run_dir.clone().or_else(run_dir_override),
        ..config.clone()
    }
}

/// Stops the running daemon and removes the user-level OS service registration.
///
/// Returns `Ok(true)` if either a running daemon was stopped or an installed OS
/// service definition was removed, or `Ok(false)` if nothing was installed or
/// running.
///
/// # Errors
///
/// Returns [`ServiceError::UnsupportedPlatform`] on unsupported operating
/// systems, [`ServiceError::ServiceCommandFailed`] if the OS service removal
/// command fails unexpectedly, or [`ServiceError::Io`] /
/// [`ServiceError::Timeout`] if stopping or cleanup fails.
pub async fn uninstall_service(dir: &Path) -> Result<bool, ServiceError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        #[cfg(target_os = "windows")]
        let definition = dir.join(WINDOWS_TASK_FILE);
        #[cfg(target_os = "macos")]
        let definition = macos_plist_path()?;
        #[cfg(target_os = "linux")]
        let definition = linux_unit_path()?;

        let stopped = host_daemon::stop_daemon(dir).await?;
        // Windows stores the task independently of its XML file.
        #[cfg(not(target_os = "windows"))]
        if !definition.try_exists().map_err(|err| {
            ServiceError::Io(std::io::Error::new(
                err.kind(),
                format!(
                    "checking service definition {}: {err}",
                    definition.display()
                ),
            ))
        })? {
            return Ok(stopped);
        }
        let unregistered = uninstall_platform_service().await?;
        let removed = remove_file_if_present(&definition)?;
        #[cfg(target_os = "linux")]
        run_checked_command("systemctl", &["--user", "daemon-reload"]).await?;
        Ok(stopped || unregistered || removed)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = dir;
        Err(ServiceError::UnsupportedPlatform(
            std::env::consts::OS.to_owned(),
        ))
    }
}

fn remove_file_if_present(path: &Path) -> Result<bool, ServiceError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ServiceError::Io(err)),
    }
}

/// Inspects OS service registration and probes any live daemon in `config`'s
/// runtime directory. Registration and definition path checks are best effort.
///
/// # Errors
///
/// Propagates discovery file errors and inconclusive health probes from
/// [`read_live_daemon`].
pub async fn service_status(config: &ServiceConfig) -> Result<ServiceStatus, ServiceError> {
    let dir = config.effective_run_dir();
    let live = read_live_daemon(&dir).await?;
    Ok(status_with_live(config, &dir, live).await)
}

async fn status_with_live(
    config: &ServiceConfig,
    dir: &Path,
    live: Option<(DaemonInfo, HealthSnapshot)>,
) -> ServiceStatus {
    let (daemon, health) = match live {
        Some((info, snap)) => (Some(info), Some(snap)),
        None => (None, None),
    };

    let mcp_url = daemon.as_ref().map_or_else(
        || mcp_url_for_port(config.effective_port()),
        DaemonInfo::mcp_url,
    );

    let Some(platform) = ServicePlatform::from_os(std::env::consts::OS) else {
        return ServiceStatus {
            installed: false,
            platform: std::env::consts::OS.to_owned(),
            service_name: String::from("runvil-agent"),
            definition_path: None,
            daemon,
            health,
            mcp_url,
        };
    };

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    let (installed, definition_path) = query_platform_installation(dir).await;
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let (installed, definition_path) = (false, None);

    ServiceStatus {
        installed,
        platform: platform.name().to_owned(),
        service_name: platform.service_name().to_owned(),
        definition_path,
        daemon,
        health,
        mcp_url,
    }
}

/// Returns a compact JSON snippet for Cursor's `.cursor/mcp.json` configuring
/// only the loopback HTTP MCP URL (`http://127.0.0.1:<port>/mcp`).
#[must_use]
pub fn cursor_http_mcp_snippet(port: u16) -> String {
    let url = mcp_url_for_port(port);
    format!(
        "{{\n  \"mcpServers\": {{\n    \"runvil\": {{\n      \"url\": \"{url}\"\n    }}\n  }}\n}}"
    )
}

fn mcp_url_for_port(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp")
}

fn current_windows_user() -> Option<String> {
    let user = std::env::var("USERNAME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())?;
    let domain = std::env::var("USERDOMAIN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Some(match domain {
        Some(d) => format!("{d}\\{user}"),
        None => user,
    })
}

fn render_manifest(
    platform: ServicePlatform,
    exe: &Path,
    args: &[String],
    run_dir: Option<&Path>,
) -> String {
    match platform {
        ServicePlatform::Windows => {
            render_windows_task_xml(exe, args, current_windows_user().as_deref())
        }
        ServicePlatform::MacOs => render_macos_plist(exe, args, run_dir),
        ServicePlatform::Linux => render_linux_systemd_unit(exe, args, run_dir),
    }
}

/// Renders the Windows Task Scheduler XML manifest launching `conhost.exe` with
/// `--headless "<exe>" <args...>`.
pub(crate) fn render_windows_task_xml(
    exe: &Path,
    args: &[String],
    user_id: Option<&str>,
) -> String {
    let mut cmd_args = String::from("--headless ");
    cmd_args.push_str(&quote_windows_arg(&exe.to_string_lossy(), true));
    for arg in args {
        cmd_args.push(' ');
        cmd_args.push_str(&quote_windows_arg(arg, false));
    }
    let escaped_args = xml_escape(&cmd_args);
    let user_line = user_id.map_or_else(String::new, |uid| {
        format!("      <UserId>{}</UserId>\n", xml_escape(uid))
    });

    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n",
            "<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n",
            "  <RegistrationInfo>\n",
            "    <Description>Runvil local agent daemon</Description>\n",
            "  </RegistrationInfo>\n",
            "  <Triggers>\n",
            "    <LogonTrigger>\n",
            "      <Enabled>true</Enabled>\n",
            "{user_line}",
            "    </LogonTrigger>\n",
            "  </Triggers>\n",
            "  <Principals>\n",
            "    <Principal id=\"Author\">\n",
            "{user_line}",
            "      <LogonType>InteractiveToken</LogonType>\n",
            "      <RunLevel>LeastPrivilege</RunLevel>\n",
            "    </Principal>\n",
            "  </Principals>\n",
            "  <Settings>\n",
            "    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n",
            "    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n",
            "    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n",
            "    <StartWhenAvailable>true</StartWhenAvailable>\n",
            "    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\n",
            "    <RestartOnFailure>\n",
            "      <Interval>PT1M</Interval>\n",
            "      <Count>3</Count>\n",
            "    </RestartOnFailure>\n",
            "    <Enabled>true</Enabled>\n",
            "    <Hidden>true</Hidden>\n",
            "  </Settings>\n",
            "  <Actions Context=\"Author\">\n",
            "    <Exec>\n",
            "      <Command>conhost.exe</Command>\n",
            "      <Arguments>{escaped_args}</Arguments>\n",
            "    </Exec>\n",
            "  </Actions>\n",
            "</Task>\n",
        ),
        user_line = user_line,
        escaped_args = escaped_args
    )
}

/// Renders the macOS `launchd` user LaunchAgent property list.
pub(crate) fn render_macos_plist(exe: &Path, args: &[String], run_dir: Option<&Path>) -> String {
    let mut program_args = String::new();
    let _ = writeln!(
        program_args,
        "    <string>{}</string>",
        xml_escape(&exe.to_string_lossy())
    );
    for arg in args {
        let _ = writeln!(program_args, "    <string>{}</string>", xml_escape(arg));
    }

    let env_section = run_dir.map_or_else(String::new, |dir| {
        format!(
            "  <key>EnvironmentVariables</key>\n  <dict>\n    <key>{RUN_DIR_ENV}</key>\n    <string>{}</string>\n  </dict>\n",
            xml_escape(&dir.to_string_lossy())
        )
    });

    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
            "<plist version=\"1.0\">\n",
            "<dict>\n",
            "  <key>Label</key>\n",
            "  <string>{label}</string>\n",
            "  <key>ProgramArguments</key>\n",
            "  <array>\n",
            "{program_args}",
            "  </array>\n",
            "{env_section}",
            "  <key>RunAtLoad</key>\n",
            "  <true/>\n",
            "  <key>KeepAlive</key>\n",
            "  <dict>\n",
            "    <key>SuccessfulExit</key>\n",
            "    <false/>\n",
            "  </dict>\n",
            "  <key>ProcessType</key>\n",
            "  <string>Interactive</string>\n",
            "</dict>\n",
            "</plist>\n",
        ),
        label = MACOS_SERVICE_LABEL,
        program_args = program_args,
        env_section = env_section,
    )
}

/// Renders the Linux `systemd --user` service unit file.
pub(crate) fn render_linux_systemd_unit(
    exe: &Path,
    args: &[String],
    run_dir: Option<&Path>,
) -> String {
    let mut exec_parts = Vec::with_capacity(args.len() + 1);
    exec_parts.push(quote_systemd_arg(&exe.to_string_lossy()));
    for arg in args {
        exec_parts.push(quote_systemd_arg(arg));
    }
    let exec_start = exec_parts.join(" ");

    let env_line = run_dir.map_or_else(String::new, |dir| {
        let escaped = escape_systemd_quoted(&format!("{RUN_DIR_ENV}={}", dir.to_string_lossy()));
        format!("Environment=\"{escaped}\"\n")
    });

    format!(
        "[Unit]\n\
         Description=Runvil local agent daemon\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n\
         {env_line}\
         Restart=on-failure\n\
         RestartSec=1\n\
         TimeoutStopSec=10\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn quote_windows_arg(arg: &str, force_quote: bool) -> String {
    let needs_quote =
        force_quote || arg.is_empty() || arg.bytes().any(|b| b == b' ' || b == b'\t' || b == b'"');
    if !needs_quote {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0_usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..=backslashes * 2 {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

fn quote_systemd_arg(arg: &str) -> String {
    let escaped_specifiers = arg.replace('%', "%%");
    let needs_quote = escaped_specifiers.is_empty()
        || escaped_specifiers
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b == b'"' || b == b'\'' || b == b'\\');
    if !needs_quote {
        return escaped_specifiers;
    }
    format!("\"{}\"", escape_systemd_quoted(arg))
}

fn escape_systemd_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(any(target_os = "windows", test))]
fn encode_utf16le_bom(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

#[cfg(target_os = "windows")]
async fn install_platform_service(
    config: &ServiceConfig,
    manifest: &str,
) -> Result<(), ServiceError> {
    let dir = config.effective_run_dir();
    host_daemon::ensure_private_dir(&dir)?;
    let xml_path = dir.join(WINDOWS_TASK_FILE);
    std::fs::write(&xml_path, encode_utf16le_bom(manifest))?;

    let xml_str = xml_path.to_string_lossy().into_owned();
    run_checked_command(
        "schtasks",
        &["/Create", "/TN", WINDOWS_TASK_NAME, "/XML", &xml_str, "/F"],
    )
    .await?;

    Ok(())
}

#[cfg(target_os = "windows")]
async fn uninstall_platform_service() -> Result<bool, ServiceError> {
    // A named query returns an error both for an absent task and a failed query.
    let query = run_checked_command("schtasks", &["/Query", "/FO", "CSV", "/NH"]).await?;
    if !has_windows_task(&query.stdout) {
        return Ok(false);
    }
    run_checked_command("schtasks", &["/Delete", "/TN", WINDOWS_TASK_NAME, "/F"]).await?;
    Ok(true)
}

#[cfg(any(target_os = "windows", test))]
fn has_windows_task(output: &[u8]) -> bool {
    let name = format!("\"\\{WINDOWS_TASK_NAME}\"");
    String::from_utf8_lossy(output).lines().any(|line| {
        line.split_once(',')
            .is_some_and(|(task, _)| task.eq_ignore_ascii_case(&name))
    })
}

#[cfg(target_os = "windows")]
async fn query_platform_installation(dir: &Path) -> (bool, Option<String>) {
    let xml_path = dir.join(WINDOWS_TASK_FILE);
    let installed = run_raw_command("schtasks", &["/Query", "/TN", WINDOWS_TASK_NAME])
        .await
        .is_ok_and(|out| out.status.success());
    let def_path = xml_path.exists().then(|| xml_path.display().to_string());
    (installed, def_path)
}

#[cfg(target_os = "macos")]
async fn install_platform_service(
    _config: &ServiceConfig,
    manifest: &str,
) -> Result<(), ServiceError> {
    let plist_path = macos_plist_path()?;
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&plist_path, manifest)?;

    let uid = current_unix_uid().await?;
    let domain = format!("gui/{uid}");
    let target = format!("{domain}/{MACOS_SERVICE_LABEL}");
    let plist_str = plist_path.to_string_lossy().into_owned();

    let _ = run_raw_command("launchctl", &["bootout", &target]).await;
    run_checked_command("launchctl", &["bootstrap", &domain, &plist_str]).await?;
    Ok(())
}

#[cfg(target_os = "macos")]
async fn uninstall_platform_service() -> Result<bool, ServiceError> {
    let uid = current_unix_uid().await?;
    let target = format!("gui/{uid}/{MACOS_SERVICE_LABEL}");
    if let Err(error) = run_checked_command("launchctl", &["bootout", &target]).await {
        // A previous bootout can leave the plist behind. Only a confirmed
        // missing service allows cleanup after a failed removal command.
        const SERVICE_NOT_FOUND: i32 = 113;
        let probe = run_raw_command("launchctl", &["print", &target]).await;
        if probe.is_ok_and(|out| out.status.code() == Some(SERVICE_NOT_FOUND)) {
            return Ok(false);
        }
        return Err(error);
    }
    Ok(true)
}

#[cfg(target_os = "macos")]
async fn query_platform_installation(_dir: &Path) -> (bool, Option<String>) {
    let Ok(plist_path) = macos_plist_path() else {
        return (false, None);
    };
    let exists = tokio::fs::try_exists(&plist_path).await.unwrap_or(false);
    let def_path = exists.then(|| plist_path.display().to_string());
    (exists, def_path)
}

#[cfg(target_os = "macos")]
fn macos_plist_path() -> Result<std::path::PathBuf, ServiceError> {
    let home = host_daemon::home_dir().ok_or_else(|| {
        ServiceError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "HOME environment variable is not set",
        ))
    })?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{MACOS_SERVICE_LABEL}.plist")))
}

#[cfg(target_os = "macos")]
async fn current_unix_uid() -> Result<String, ServiceError> {
    let output = run_checked_command("id", &["-u"]).await?;
    let uid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if uid.is_empty() {
        return Err(ServiceError::ServiceCommandFailed(String::from(
            "`id -u` returned empty output",
        )));
    }
    Ok(uid)
}

#[cfg(target_os = "linux")]
async fn install_platform_service(
    _config: &ServiceConfig,
    manifest: &str,
) -> Result<(), ServiceError> {
    let unit_path = linux_unit_path()?;
    if let Some(parent) = unit_path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            ServiceError::Io(std::io::Error::new(
                err.kind(),
                format!(
                    "creating systemd unit directory {}: {err}",
                    parent.display()
                ),
            ))
        })?;
    }
    std::fs::write(&unit_path, manifest).map_err(|err| {
        ServiceError::Io(std::io::Error::new(
            err.kind(),
            format!("writing systemd unit {}: {err}", unit_path.display()),
        ))
    })?;

    run_checked_command("systemctl", &["--user", "daemon-reload"]).await?;
    run_checked_command("systemctl", &["--user", "enable", LINUX_UNIT_NAME]).await?;
    run_checked_command("systemctl", &["--user", "restart", LINUX_UNIT_NAME]).await?;
    Ok(())
}

#[cfg(target_os = "linux")]
async fn uninstall_platform_service() -> Result<bool, ServiceError> {
    run_checked_command(
        "systemctl",
        &["--user", "disable", "--now", LINUX_UNIT_NAME],
    )
    .await?;
    Ok(true)
}

#[cfg(target_os = "linux")]
async fn query_platform_installation(_dir: &Path) -> (bool, Option<String>) {
    let Ok(unit_path) = linux_unit_path() else {
        return (false, None);
    };
    if !unit_path.exists() {
        return (false, None);
    }
    let def_path = Some(unit_path.display().to_string());
    let installed =
        match run_raw_command("systemctl", &["--user", "is-enabled", LINUX_UNIT_NAME]).await {
            Ok(out) if !out.status.success() => {
                let state = String::from_utf8_lossy(&out.stdout);
                !matches!(state.trim(), "disabled" | "masked")
            }
            Ok(_) | Err(_) => true,
        };
    (installed, def_path)
}

#[cfg(target_os = "linux")]
fn linux_unit_path() -> Result<std::path::PathBuf, ServiceError> {
    let home = host_daemon::home_dir().ok_or_else(|| {
        ServiceError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "HOME environment variable is not set",
        ))
    })?;
    Ok(home
        .join(".config")
        .join("systemd")
        .join("user")
        .join(LINUX_UNIT_NAME))
}

/// Launch options recovered from an installed OS service manifest.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct InstalledServiceOptions {
    pub(crate) port: Option<u16>,
    pub(crate) search_rps: Option<f64>,
    pub(crate) max_concurrency: Option<NonZeroUsize>,
    pub(crate) no_keyring: bool,
}

/// Best-effort recovery of `runvil serve` launch flags from an installed OS
/// service definition file (or Windows Task Scheduler XML when no custom
/// runtime directory is in use).
pub(crate) async fn read_installed_service_options(
    definition_path: Option<&str>,
    allow_os_query: bool,
) -> InstalledServiceOptions {
    let Some(platform) = ServicePlatform::from_os(std::env::consts::OS) else {
        return InstalledServiceOptions::default();
    };
    if let Some(path) = definition_path
        && let Ok(bytes) = tokio::fs::read(path).await
        && let Some(opts) = parse_manifest_options(platform, &bytes)
    {
        return opts;
    }
    #[cfg(target_os = "windows")]
    if allow_os_query
        && let Ok(out) =
            run_raw_command("schtasks", &["/Query", "/TN", WINDOWS_TASK_NAME, "/XML"]).await
        && out.status.success()
        && let Some(opts) = parse_manifest_options(ServicePlatform::Windows, &out.stdout)
    {
        return opts;
    }
    #[cfg(not(target_os = "windows"))]
    let _ = allow_os_query;
    InstalledServiceOptions::default()
}

fn parse_manifest_options(
    platform: ServicePlatform,
    bytes: &[u8],
) -> Option<InstalledServiceOptions> {
    let args = match platform {
        ServicePlatform::Windows => parse_windows_task_xml_args(bytes)?,
        ServicePlatform::MacOs => parse_macos_plist_args(&String::from_utf8_lossy(bytes))?,
        ServicePlatform::Linux => parse_linux_systemd_unit_args(&String::from_utf8_lossy(bytes))?,
    };
    Some(parse_installed_serve_args(&args))
}

fn decode_xml_bytes(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let (pairs, _) = rest.as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let (pairs, _) = rest.as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|&pair| u16::from_be_bytes(pair)).collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn xml_unescape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        rest = &rest[amp_idx..];
        if let Some(after) = rest.strip_prefix("&amp;") {
            out.push('&');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&lt;") {
            out.push('<');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&gt;") {
            out.push('>');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&quot;") {
            out.push('"');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&apos;") {
            out.push('\'');
            rest = after;
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

fn parse_windows_task_xml_args(bytes: &[u8]) -> Option<Vec<String>> {
    let text = decode_xml_bytes(bytes);
    let start = text.find("<Arguments>")? + "<Arguments>".len();
    let rest = text.get(start..)?;
    let end = rest.find("</Arguments>")?;
    let raw_args = xml_unescape(rest.get(..end)?);
    Some(split_windows_args(&raw_args))
}

fn split_windows_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut chars = input.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut token = String::new();
        let mut in_quotes = false;
        while let Some(&ch) = chars.peek() {
            if !in_quotes && (ch == ' ' || ch == '\t') {
                break;
            }
            if ch == '\\' {
                let mut count = 0_usize;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    count += 1;
                }
                if chars.peek() == Some(&'"') {
                    for _ in 0..count / 2 {
                        token.push('\\');
                    }
                    chars.next();
                    if count % 2 == 1 {
                        token.push('"');
                    } else {
                        in_quotes = !in_quotes;
                    }
                } else {
                    for _ in 0..count {
                        token.push('\\');
                    }
                }
            } else if ch == '"' {
                chars.next();
                in_quotes = !in_quotes;
            } else {
                chars.next();
                token.push(ch);
            }
        }
        args.push(token);
    }
    args
}

fn parse_macos_plist_args(text: &str) -> Option<Vec<String>> {
    let key_pos = text.find("<key>ProgramArguments</key>")?;
    let after_key = text.get(key_pos..)?;
    let arr_start = after_key.find("<array>")? + "<array>".len();
    let arr_rest = after_key.get(arr_start..)?;
    let arr_end = arr_rest.find("</array>")?;
    let mut slice = arr_rest.get(..arr_end)?;

    let mut args = Vec::new();
    while let Some(open) = slice.find("<string>") {
        let after_open = slice.get(open + "<string>".len()..)?;
        let close = after_open.find("</string>")?;
        args.push(xml_unescape(after_open.get(..close)?));
        slice = after_open.get(close + "</string>".len()..)?;
    }
    Some(args)
}

fn parse_linux_systemd_unit_args(text: &str) -> Option<Vec<String>> {
    let line = text
        .lines()
        .map(str::trim_start)
        .find_map(|l| l.strip_prefix("ExecStart="))?;
    Some(split_systemd_args(line))
}

fn split_systemd_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut chars = input.chars().peekable();
    loop {
        while chars.peek().is_some_and(char::is_ascii_whitespace) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut token = String::new();
        let mut quote: Option<char> = None;
        while let Some(ch) = chars.next() {
            match quote {
                None if ch.is_ascii_whitespace() => break,
                None if ch == '"' || ch == '\'' => quote = Some(ch),
                Some(q) if ch == q => quote = None,
                Some('"') if ch == '\\' => {
                    if let Some(escaped) = chars.next() {
                        token.push(escaped);
                    }
                }
                _ if ch == '%' => {
                    if chars.peek() == Some(&'%') {
                        chars.next();
                    }
                    token.push('%');
                }
                _ => token.push(ch),
            }
        }
        args.push(token);
    }
    args
}

fn parse_installed_serve_args(args: &[String]) -> InstalledServiceOptions {
    let Some(serve_idx) = args.iter().position(|arg| arg == "serve") else {
        return InstalledServiceOptions::default();
    };
    let mut opts = InstalledServiceOptions::default();
    let mut iter = args[serve_idx + 1..].iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--port" => {
                if let Some(port) = iter.next().and_then(|s| parse_nonzero_port(s)) {
                    opts.port = Some(port);
                }
            }
            "--search-rps" => {
                if let Some(rate) = iter.next().and_then(|s| parse_valid_search_rps(s)) {
                    opts.search_rps = Some(rate);
                }
            }
            "--max-concurrency" => {
                if let Some(max) = iter.next().and_then(|s| s.parse().ok()) {
                    opts.max_concurrency = Some(max);
                }
            }
            "--no-keyring" => opts.no_keyring = true,
            other => {
                if let Some(val) = other.strip_prefix("--port=")
                    && let Some(port) = parse_nonzero_port(val)
                {
                    opts.port = Some(port);
                } else if let Some(val) = other.strip_prefix("--search-rps=")
                    && let Some(rate) = parse_valid_search_rps(val)
                {
                    opts.search_rps = Some(rate);
                } else if let Some(val) = other.strip_prefix("--max-concurrency=")
                    && let Some(max) = val.parse().ok()
                {
                    opts.max_concurrency = Some(max);
                }
            }
        }
    }
    opts
}

fn parse_nonzero_port(raw: &str) -> Option<u16> {
    raw.parse::<u16>().ok().filter(|&port| port != 0)
}

fn parse_valid_search_rps(raw: &str) -> Option<f64> {
    raw.parse::<f64>()
        .ok()
        .filter(|rate| rate.is_finite() && *rate > 0.0)
}

/// Best-effort pause of OS auto-restart so the service manager does not
/// respawn `runvil serve` while binaries are being replaced during an upgrade.
pub(crate) async fn pause_os_auto_restart() {
    #[cfg(target_os = "windows")]
    {
        let exists = run_raw_command("schtasks", &["/Query", "/TN", WINDOWS_TASK_NAME])
            .await
            .is_ok_and(|out| out.status.success());
        if exists {
            let _ = run_raw_command("schtasks", &["/End", "/TN", WINDOWS_TASK_NAME]).await;
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(uid) = current_unix_uid().await {
            let target = format!("gui/{uid}/{MACOS_SERVICE_LABEL}");
            let _ = run_raw_command("launchctl", &["bootout", &target]).await;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let _ = run_raw_command("systemctl", &["--user", "stop", LINUX_UNIT_NAME]).await;
    }
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn run_raw_command(
    program: &str,
    args: &[&str],
) -> Result<std::process::Output, std::io::Error> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.output().await
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn run_checked_command(
    program: &str,
    args: &[&str],
) -> Result<std::process::Output, ServiceError> {
    let output = run_raw_command(program, args).await.map_err(|err| {
        ServiceError::ServiceCommandFailed(format!("failed to invoke `{program}`: {err}"))
    })?;
    if output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    Err(ServiceError::ServiceCommandFailed(format!(
        "`{program} {}` exited with {}: {detail}",
        args.join(" "),
        output.status
    )))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn persistent_launch_and_manifest_share_a_fixed_port() {
        use host_daemon::{build_daemon_spawn_args, default_port};

        let transient = ServiceConfig {
            port: 0,
            ..ServiceConfig::default()
        };
        assert_eq!(build_daemon_spawn_args(&transient)[2], "0");
        let service = persistent_config(&transient);
        assert_eq!(service.port, default_port());
        assert_ne!(service.port, 0);
        let args = build_serve_args(&service);
        assert_eq!(args, build_daemon_spawn_args(&service));
        assert_eq!(args, ["serve", "--port", &service.port.to_string()]);
        let xml = render_windows_task_xml(Path::new("runvil.exe"), &args, None);
        assert!(xml.contains(&format!("serve --port {}</Arguments>", service.port)));
        let custom = persistent_config(&ServiceConfig {
            max_concurrency: std::num::NonZeroUsize::new(16),
            ..transient
        });
        assert_eq!(
            build_serve_args(&custom),
            [
                "serve",
                "--port",
                &custom.port.to_string(),
                "--max-concurrency",
                "16",
            ]
        );
    }

    #[tokio::test]
    async fn rejects_invalid_settings_before_registration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("daemon.json");
        std::fs::write(&path, "would be removed by discovery").expect("seed");
        let cfg = ServiceConfig {
            idle_timeout_secs: Some(0),
            run_dir: Some(dir.path().to_owned()),
            ..ServiceConfig::default()
        };
        assert!(matches!(
            install_service(&cfg).await,
            Err(ServiceError::InvalidConfig(_))
        ));
        assert!(path.exists());
        assert_eq!(std::fs::read_dir(dir.path()).expect("contents").count(), 1);
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn scheduled_task_rejects_custom_directory_before_discovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("unsupported");
        std::fs::write(&path, "guard against registration").expect("fixture");
        let cfg = ServiceConfig {
            run_dir: Some(path),
            ..ServiceConfig::default()
        };
        assert!(matches!(
            install_service(&cfg).await,
            Err(ServiceError::InvalidConfig(msg)) if msg.contains("run_dir")
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_install_enables_then_restarts_the_unit() {
        use std::os::unix::fs::PermissionsExt as _;
        const CHILD: &str = "RUNVIL_INSTALL_FIXTURE";
        if let Some(home) = std::env::var_os(CHILD) {
            assert_eq!(std::env::var_os("PATH").as_ref(), Some(&home));
            assert_eq!(std::env::var_os("HOME").as_ref(), Some(&home));
            install_platform_service(&ServiceConfig::default(), "fixture")
                .await
                .expect("install");
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let tool = dir.path().join("systemctl");
        std::fs::write(&tool, "#!/bin/sh\necho \"$*\" >> \"$HOME/commands\"\n").expect("tool");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).expect("mode");
        let status = std::process::Command::new(std::env::current_exe().expect("exe"))
            .arg("linux_install_enables_then_restarts_the_unit")
            .env(CHILD, dir.path())
            .env("HOME", dir.path())
            .env("PATH", dir.path())
            .status()
            .expect("fixture");
        assert!(status.success());
        let commands = std::fs::read_to_string(dir.path().join("commands")).expect("commands");
        assert_eq!(
            commands,
            "--user daemon-reload\n--user enable runvil-agent.service\n--user restart runvil-agent.service\n"
        );
    }

    #[test]
    fn renders_windows_task_scheduler_xml() {
        let exe = Path::new(r"C:\Program Files\Runvil & Co\runvil.exe");
        let args = vec![
            String::from("serve"),
            String::from("--port"),
            String::from("8190"),
            String::from("--no-keyring"),
        ];
        let xml = render_windows_task_xml(exe, &args, Some(r"DOMAIN\alice & bob"));

        assert!(
            xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-16\"?>"),
            "{xml}"
        );
        assert!(xml.contains("<LogonTrigger>"), "{xml}");
        assert_eq!(
            xml.matches("<UserId>DOMAIN\\alice &amp; bob</UserId>")
                .count(),
            2,
            "{xml}"
        );
        assert!(
            xml.contains("<LogonType>InteractiveToken</LogonType>"),
            "{xml}"
        );
        assert!(
            xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"),
            "{xml}"
        );
        assert!(xml.contains("<RestartOnFailure>"), "{xml}");
        assert!(xml.contains("<Interval>PT1M</Interval>"), "{xml}");
        assert!(xml.contains("<Count>3</Count>"), "{xml}");
        assert!(
            xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"),
            "{xml}"
        );
        assert!(
            xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"),
            "{xml}"
        );
        assert!(xml.contains("<Command>conhost.exe</Command>"), "{xml}");
        assert!(
            xml.contains(
                "<Arguments>--headless &quot;C:\\Program Files\\Runvil &amp; Co\\runvil.exe&quot; serve --port 8190 --no-keyring</Arguments>"
            ),
            "{xml}"
        );

        let bytes = encode_utf16le_bom(&xml);
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        let (pairs, remainder) = bytes[2..].as_chunks::<2>();
        assert!(remainder.is_empty());
        let units: Vec<u16> = pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
        assert_eq!(String::from_utf16(&units).expect("valid UTF-16"), xml);
    }

    #[test]
    fn renders_macos_launch_agent_plist() {
        let exe = Path::new("/usr/local/bin/runvil");
        let args = vec![
            String::from("serve"),
            String::from("--port"),
            String::from("8200"),
            String::from("--search-rps"),
            String::from("2"),
        ];
        let plist = render_macos_plist(exe, &args, Some(Path::new("/tmp/run&dir")));

        assert!(
            plist.contains("<string>org.cppalliance.runvil.agent</string>"),
            "{plist}"
        );
        assert!(plist.contains("<key>RunAtLoad</key>\n  <true/>"), "{plist}");
        assert!(
            plist.contains("<key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>"),
            "{plist}"
        );
        assert!(
            plist.contains("<key>ProcessType</key>\n  <string>Interactive</string>"),
            "{plist}"
        );
        assert!(
            plist.contains("<string>/usr/local/bin/runvil</string>"),
            "{plist}"
        );
        assert!(plist.contains("<string>--port</string>"), "{plist}");
        assert!(plist.contains("<string>8200</string>"), "{plist}");
        assert!(plist.contains("<key>RUNVIL_RUN_DIR</key>"), "{plist}");
        assert!(
            plist.contains("<string>/tmp/run&amp;dir</string>"),
            "{plist}"
        );
    }

    #[test]
    fn renders_linux_systemd_user_unit() {
        let exe = Path::new("/opt/runvil bin/runvil");
        let args = vec![
            String::from("serve"),
            String::from("--port"),
            String::from("8190"),
        ];
        let unit = render_linux_systemd_unit(exe, &args, Some(Path::new("/var/tmp/100%/run")));

        assert!(
            unit.contains("ExecStart=\"/opt/runvil bin/runvil\" serve --port 8190"),
            "{unit}"
        );
        assert!(unit.contains("Restart=on-failure"), "{unit}");
        assert!(unit.contains("RestartSec=1"), "{unit}");
        assert!(unit.contains("TimeoutStopSec=10"), "{unit}");
        assert!(
            unit.contains("Environment=\"RUNVIL_RUN_DIR=/var/tmp/100%%/run\""),
            "{unit}"
        );
        assert!(unit.contains("WantedBy=default.target"), "{unit}");
    }

    #[test]
    fn parses_installed_service_options_from_all_platform_manifests() {
        let args = vec![
            String::from("serve"),
            String::from("--port"),
            String::from("8300"),
            String::from("--search-rps"),
            String::from("2.5"),
            String::from("--max-concurrency"),
            String::from("16"),
            String::from("--no-keyring"),
        ];
        let expected = InstalledServiceOptions {
            port: Some(8300),
            search_rps: Some(2.5),
            max_concurrency: NonZeroUsize::new(16),
            no_keyring: true,
        };

        let win_xml = render_windows_task_xml(
            Path::new(r"C:\Program Files\Runvil & Co\runvil.exe"),
            &args,
            Some(r"DOMAIN\alice"),
        );
        let win_utf16 = encode_utf16le_bom(&win_xml);
        assert_eq!(
            parse_manifest_options(ServicePlatform::Windows, &win_utf16),
            Some(expected.clone())
        );
        assert_eq!(
            parse_manifest_options(ServicePlatform::Windows, win_xml.as_bytes()),
            Some(expected.clone())
        );

        let plist = render_macos_plist(
            Path::new("/Applications/Runvil & Co/bin/runvil"),
            &args,
            None,
        );
        assert_eq!(
            parse_manifest_options(ServicePlatform::MacOs, plist.as_bytes()),
            Some(expected.clone())
        );

        let unit = render_linux_systemd_unit(Path::new("/opt/runvil 100%/bin/runvil"), &args, None);
        assert_eq!(
            parse_manifest_options(ServicePlatform::Linux, unit.as_bytes()),
            Some(expected)
        );
    }

    #[test]
    fn cursor_http_mcp_snippet_contains_only_http_entry() {
        let snippet = cursor_http_mcp_snippet(8201);
        let parsed: serde_json::Value =
            serde_json::from_str(&snippet).expect("snippet must be valid JSON");
        let servers = parsed["mcpServers"].as_object().expect("mcpServers object");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers["runvil"]["url"], "http://127.0.0.1:8201/mcp");
    }

    #[test]
    fn definition_cleanup_distinguishes_removal_absence_and_io_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("definition");
        std::fs::write(&path, "fixture").expect("write");
        assert!(remove_file_if_present(&path).expect("removed"));
        assert!(!remove_file_if_present(&path).expect("absent"));
        assert!(matches!(
            remove_file_if_present(dir.path()),
            Err(ServiceError::Io(_))
        ));
    }

    #[test]
    fn windows_task_query_matches_only_the_root_task() {
        assert!(has_windows_task(
            b"\"\\RunvilAgentServe\",\"N/A\",\"Ready\"\r\n"
        ));
        assert!(!has_windows_task(
            b"\"\\Other\\RunvilAgentServe\",\"N/A\",\"Ready\"\r\n"
        ));
        assert!(!has_windows_task(b""));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn unix_uninstall_checks_home_and_preserves_failed_definitions() {
        const CHILD: &str = "RUNVIL_UNINSTALL_FIXTURE";
        let dir = tempfile::tempdir().expect("tempdir");
        if std::env::var_os(CHILD).is_none() {
            for with_home in [false, true] {
                let mut cmd = std::process::Command::new(std::env::current_exe().expect("exe"));
                cmd.arg("unix_uninstall_checks_home_and_preserves_failed_definitions")
                    .env(CHILD, dir.path())
                    .env("PATH", dir.path())
                    .env_remove("HOME");
                if with_home {
                    cmd.env("HOME", dir.path());
                }
                assert!(cmd.status().expect("spawn test").success());
            }
            return;
        }
        assert_eq!(std::env::var_os("PATH"), std::env::var_os(CHILD));
        if std::env::var_os("HOME").is_none() {
            assert!(matches!(
                uninstall_service(dir.path()).await,
                Err(ServiceError::Io(_))
            ));
            return;
        }
        assert_eq!(std::env::var_os("HOME"), std::env::var_os(CHILD));
        assert!(!uninstall_service(dir.path()).await.expect("absent"));
        #[cfg(target_os = "linux")]
        let path = linux_unit_path().expect("unit");
        #[cfg(target_os = "macos")]
        let path = macos_plist_path().expect("plist");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create");
        std::fs::write(&path, "fixture").expect("write");
        assert!(matches!(
            uninstall_service(dir.path()).await,
            Err(ServiceError::ServiceCommandFailed(_))
        ));
        assert!(path.exists());
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let home = std::path::PathBuf::from(std::env::var_os(CHILD).unwrap());
            let tool = |name: &str, script: &str| {
                let file = home.join(name);
                std::fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
            };
            tool("id", "echo 501");
            for code in [0, 1, 113] {
                tool(
                    "launchctl",
                    &format!("if [ \"$1\" = print ]; then exit {code}; fi\nexit 5"),
                );
                let result = uninstall_service(dir.path()).await;
                if code == 113 {
                    assert!(result.expect("removed leftover plist"));
                    assert!(!path.exists());
                } else {
                    assert!(matches!(result, Err(ServiceError::ServiceCommandFailed(_))));
                    assert!(path.exists());
                }
            }
        }
    }
}
