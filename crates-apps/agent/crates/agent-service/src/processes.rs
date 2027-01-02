//! Local process waiting and forced termination helpers.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use host_daemon::{DaemonInfo, process_running, read_daemon_file};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use tokio::time::Instant;

/// Wait until the discovered daemon loses ownership of its run directory.
pub async fn wait_for_replacement(dir: &Path, daemon: &DaemonInfo) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Ok(current) = read_daemon_file(dir)
            && current.as_ref() != Some(daemon)
        {
            return;
        }
        if !still_running(daemon) {
            return;
        }
    }
}

// PID alone can prolong a legacy wait, but must never authorize control.
fn still_running(daemon: &DaemonInfo) -> bool {
    if daemon.process_start_time.is_some() {
        daemon.is_current()
    } else {
        process_running(daemon.pid)
    }
}

/// Force-stop local server and bridge processes from this executable.
///
/// # Errors
/// Returns an I/O error if the current executable path cannot be resolved or
/// if matching processes are still running after the 5-second wait.
pub async fn kill_local_processes() -> std::io::Result<usize> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let mut system = System::new().map_err(std::io::Error::other)?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_exe(UpdateKind::Always)
            .with_cmd(UpdateKind::Always),
    );
    let mut targets = Vec::new();
    for (pid, process) in system.processes() {
        let args = process.cmd();
        if pid.as_u32() == std::process::id()
            || !is_local_target(args)
            || process
                .exe()
                .and_then(|path| path.canonicalize().ok())
                .as_ref()
                != Some(&exe)
        {
            continue;
        }
        process.kill();
        targets.push(pid.as_u32());
    }
    let count = targets.len();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        targets.retain(|id| process_running(*id));
        if targets.is_empty() {
            return Ok(count);
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::other(format!("still running: {targets:?}")));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn is_local_target(args: &[OsString]) -> bool {
    match args.get(1).and_then(|arg| arg.to_str()) {
        Some("serve") => true,
        Some("mcp") => !args
            .iter()
            .any(|arg| arg == "--url" || arg.to_string_lossy().starts_with("--url=")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::is_local_target;

    #[test]
    fn replacement_wait_distinguishes_legacy_from_reused_pid() {
        let mut info = super::DaemonInfo {
            pid: std::process::id(),
            port: 1,
            process_start_time: None,
            token: String::new(),
            version: String::new(),
            build_id: String::new(),
            started_at: String::new(),
        };
        assert!(super::still_running(&info));
        assert!(!info.is_current());
        info.process_start_time = Some(0);
        assert!(!super::still_running(&info));
    }

    #[test]
    fn local_kill_scope() {
        let matches = |line: &str| {
            is_local_target(&line.split_whitespace().map(Into::into).collect::<Vec<_>>())
        };
        assert!(matches("runvil serve --port 8190"));
        assert!(matches("runvil mcp"));
        assert!(!matches("runvil mcp --url=http://localhost"));
        assert!(!matches("runvil mcp --url http://localhost"));
        assert!(!matches("runvil service kill"));
        assert!(!matches("runvil run serve"));
    }
}
