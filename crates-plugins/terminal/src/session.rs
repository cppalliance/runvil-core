//! Supervises the sandbox helper and drains output even between Host polls.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize};
use runvil_plugin_sdk::ToolCall;
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};

use crate::api::Exec;
use crate::shell::Shell;
use crate::workspace::Workspace;

const CAP: usize = 1024 * 1024;

#[derive(Default)]
struct Capture {
    tail: VecDeque<u8>,
    total: usize,
}

impl Capture {
    fn push(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len());
        self.tail.extend(bytes);
        self.tail.drain(..self.tail.len().saturating_sub(CAP));
    }

    fn take(&mut self, tokens: Option<usize>) -> Value {
        let limit = tokens.unwrap_or(CAP / 4).saturating_mul(4).min(CAP);
        let skipped = self.total.saturating_sub(limit);
        let cut = self.tail.len().saturating_sub(limit);
        let text = String::from_utf8_lossy(&self.tail.make_contiguous()[cut..]);
        let output = if skipped == 0 {
            text.into_owned()
        } else {
            format!("[{skipped} earlier bytes omitted]\n{text}")
        };
        let result = json!({"output":output,"original_token_count":self.total.div_ceil(4)});
        self.tail.clear();
        self.total = 0;
        result
    }
}

type Output = Arc<Mutex<Capture>>;

fn drain(mut reader: impl Read, output: &Output, updates: &tokio::sync::mpsc::Sender<String>) {
    let mut chunk = [0; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                let bytes = &chunk[..n];
                output
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(bytes);
                let _ = updates.try_send(String::from_utf8_lossy(bytes).into_owned());
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn helper() -> Result<PathBuf, String> {
    let env_helper = std::env::var_os("RUNVIL_TERMINAL_HELPER");
    let exe = std::env::current_exe().ok();
    let appimage = std::env::var_os("APPIMAGE");
    resolve_helper_with(env_helper.as_deref(), exe.as_deref(), appimage.as_deref())
}

fn resolve_helper_with(
    env_helper: Option<&OsStr>,
    current_exe: Option<&Path>,
    appimage: Option<&OsStr>,
) -> Result<PathBuf, String> {
    let err = || {
        String::from(
            "Set RUNVIL_TERMINAL_HELPER to the absolute path of the installed terminal-sandbox executable.",
        )
    };
    if let Some(raw) = env_helper.filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(raw);
        return if candidate.is_absolute() && candidate.is_file() {
            Ok(candidate)
        } else {
            Err(err())
        };
    }

    let target = format!("terminal-sandbox{}", std::env::consts::EXE_SUFFIX);
    if let Some(exe) = current_exe {
        let sibling = exe.with_file_name(&target);
        if sibling.is_absolute() && sibling.is_file() {
            return Ok(sibling);
        }
        if let Some(bin_dir) = macos_app_sibling_bin_dir(exe) {
            let candidate = bin_dir.join(&target);
            if candidate.is_absolute() && candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    if let Some(parent) = appimage_dir(appimage) {
        for candidate in [parent.join(&target), parent.join("bin").join(&target)] {
            if candidate.is_absolute() && candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    Err(err())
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

fn environment(workspace: &Workspace) -> Vec<(&'static str, OsString)> {
    let mut vars: Vec<_> = ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "PATHEXT"]
        .into_iter()
        .filter_map(|k| std::env::var_os(k).map(|v| (k, v)))
        .collect();
    #[cfg(windows)]
    vars.push(("PATH", std::env::var_os("PATH").unwrap_or_default()));
    #[cfg(unix)]
    vars.push(("PATH", "/usr/bin:/bin".into()));
    for key in [
        "HOME",
        "TMP",
        "TEMP",
        "TMPDIR",
        "LOCALAPPDATA",
        "USERPROFILE",
    ] {
        vars.push((key, workspace.scratch.clone().into_os_string()));
    }
    vars.extend([
        ("LANG", "C.UTF-8".into()),
        ("TERM", "dumb".into()),
        ("NO_COLOR", "1".into()),
    ]);
    vars
}

pub(crate) struct Session {
    output: Output,
    updates: mpsc::Receiver<String>,
    status: watch::Receiver<Option<Result<i32, String>>>,
    input: Option<mpsc::Sender<WriteRequest>>,
}

type WriteRequest = (String, oneshot::Sender<std::io::Result<()>>);

impl Session {
    pub(crate) fn start(
        runtime: &Handle,
        workspace: Workspace,
        shell: &Shell,
        args: &Exec,
    ) -> Self {
        let output = Output::default();
        let capture = Arc::clone(&output);
        let (sender, updates) = tokio::sync::mpsc::channel(8);
        let (done, status) = watch::channel(None);
        let (input, stdin) = mpsc::channel(1);
        let tty = args.tty;
        let mut command = vec![shell.path.clone().into_os_string()];
        command.extend(
            shell
                .args(&args.cmd, args.login)
                .into_iter()
                .map(OsString::from),
        );
        runtime.spawn_blocking(move || {
            let result = supervise(
                &workspace,
                command,
                tty.then_some(stdin),
                &capture,
                &sender,
                &done,
            );
            drop(workspace);
            done.send_replace(Some(result));
        });
        Self {
            output,
            updates,
            status,
            input: tty.then_some(input),
        }
    }

    pub(crate) fn interactive(&self) -> bool {
        self.input.is_some() && self.status.borrow().is_none()
    }

    pub(crate) async fn write(&self, chars: String) -> Result<(), String> {
        let sender = self
            .input
            .as_ref()
            .ok_or("Input requires tty=true at launch.")?;
        let (tx, rx) = oneshot::channel();
        sender
            .send((chars, tx))
            .await
            .map_err(|_| "Terminal input closed.")?;
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .map_err(|_| "Terminal input timed out. Input may be partial.")?
            .map_err(|_| "Terminal stopped during input.")?
            .map_err(|_| "Terminal write failed. Input may be partial.".into())
    }

    pub(crate) async fn wait(
        &mut self,
        call: ToolCall<'_>,
        tokens: Option<usize>,
        yield_ms: Option<u64>,
        id: u64,
    ) -> Result<Value, String> {
        let start = Instant::now();
        let deadline = async {
            match yield_ms {
                Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                biased;
                result = self.status.changed() => {
                    result.map_err(|_| "Terminal supervisor ended unexpectedly.")?;
                    break;
                }
                () = &mut deadline => break,
                Some(text) = self.updates.recv() => call.emit(&text),
            }
        }
        for _ in 0..8 {
            let Ok(text) = self.updates.try_recv() else {
                break;
            };
            call.emit(&text);
        }
        let code = self.status.borrow().clone().transpose()?;
        let mut result = self
            .output
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(tokens);
        if let Some(code) = code {
            result["exit_code"] = code.into();
        } else {
            result["session_id"] = id.into();
        }
        result["wall_time_seconds"] = start.elapsed().as_secs_f64().into();
        Ok(result)
    }
}

struct Process {
    child: Box<dyn Child + Send + Sync>,
    readers: Vec<Box<dyn Read + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    master: Option<Box<dyn MasterPty + Send>>,
}

// ConPTY expects an Enter keystroke, even when a Lua prompt sends LF.
#[cfg(windows)]
fn console_input(text: &str, after_return: &mut bool) -> String {
    let mut result = String::with_capacity(text.len());
    for c in text.chars() {
        if !(c == '\n' && *after_return) {
            result.push(match c {
                '\n' => '\r',
                '\u{8}' => '\u{7f}',
                other => other,
            });
        }
        *after_return = c == '\r';
    }
    result
}

fn spawn(
    workspace: &Workspace,
    command: Vec<OsString>,
    error: &Path,
    tty: bool,
) -> Result<Process, String> {
    let mut args = vec![
        error.as_os_str().to_owned(),
        workspace.root.clone().into_os_string(),
        workspace.scratch.clone().into_os_string(),
        if workspace.writable { "write" } else { "read" }.into(),
    ];
    args.extend(command);
    if tty {
        let pair = portable_pty::native_pty_system()
            .openpty(PtySize::default())
            .map_err(|_| "Cannot open pseudo-terminal.")?;
        let mut launch = CommandBuilder::new(helper()?);
        launch.env_clear();
        for (k, v) in environment(workspace) {
            launch.env(k, v);
        }
        launch.cwd(&workspace.cwd);
        launch.args(args);
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|_| "Cannot read PTY.")?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|_| "Cannot open PTY input.")?;
        let child = pair
            .slave
            .spawn_command(launch)
            .map_err(|_| "Cannot launch sandbox in PTY.")?;
        #[cfg(windows)]
        let (child, writer) = {
            // portable-pty requests an inherited cursor. ConPTY blocks
            // startup until the terminal reports a position, before it
            // reads any application input. This headless PTY starts at 1,1.
            let mut input = writer;
            if input.write_all(b"\x1b[1;1R").is_err() {
                let mut child = child;
                terminate(&mut *child);
                return Err("Cannot initialize ConPTY.".into());
            }
            (child, input)
        };
        return Ok(Process {
            child,
            readers: vec![reader],
            writer: Some(writer),
            master: Some(pair.master),
        });
    }
    let mut launch = Command::new(helper()?);
    launch
        .env_clear()
        .envs(environment(workspace))
        .current_dir(&workspace.cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        launch.creation_flags(0x0800_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        launch.process_group(0);
    }
    let mut child = launch
        .spawn()
        .map_err(|e| format!("Sandbox launcher: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .expect("stdout was configured as a pipe");
    let stderr = child
        .stderr
        .take()
        .expect("stderr was configured as a pipe");
    Ok(Process {
        child: Box::new(child),
        readers: vec![Box::new(stdout), Box::new(stderr)],
        writer: None,
        master: None,
    })
}

fn terminate(child: &mut dyn Child) {
    #[cfg(unix)]
    if let Some(pid) = child
        .process_id()
        .and_then(|v| i32::try_from(v).ok())
        .filter(|p| *p > 1)
    {
        // SAFETY: both pipe and PTY launchers own a new process group. The
        // unreaped child still reserves its PID until the wait below.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn supervise(
    workspace: &Workspace,
    command: Vec<OsString>,
    stdin: Option<mpsc::Receiver<WriteRequest>>,
    output: &Output,
    updates: &mpsc::Sender<String>,
    done: &watch::Sender<Option<Result<i32, String>>>,
) -> Result<i32, String> {
    let private = tempfile::tempdir().map_err(|_| "Cannot create launcher control directory.")?;
    let error = private.path().join("error");
    if done.is_closed() {
        return Err("Terminal cancelled before launch.".into());
    }
    let Process {
        mut child,
        readers,
        writer,
        master,
    } = spawn(workspace, command, &error, stdin.is_some())?;
    let status = std::thread::scope(|scope| {
        for reader in readers {
            scope.spawn(move || drain(reader, output, updates));
        }
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if let (Some(mut writer), Some(mut rx)) = (writer, stdin) {
            let stopped = Arc::clone(&stopped);
            scope.spawn(move || {
                #[cfg(windows)]
                let mut after_return = false;
                while !stopped.load(std::sync::atomic::Ordering::Acquire) {
                    match rx.try_recv() {
                        Ok((text, reply)) => {
                            #[cfg(windows)]
                            let text = console_input(&text, &mut after_return);
                            let _ = reply.send(
                                writer
                                    .write_all(text.as_bytes())
                                    .and_then(|()| writer.flush()),
                            );
                        }
                        Err(mpsc::error::TryRecvError::Empty) => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(mpsc::error::TryRecvError::Disconnected) => break,
                    }
                }
            });
        }
        let outcome = loop {
            if done.is_closed() {
                terminate(&mut *child);
                break Err("Terminal cancelled.");
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status.exit_code().cast_signed()),
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => {
                    terminate(&mut *child);
                    break Err("Could not confirm terminal exit.");
                }
            }
        };
        stopped.store(true, std::sync::atomic::Ordering::Release);
        drop(master);
        outcome
    })?;
    match std::fs::read_to_string(error) {
        Ok(reason) => Err(reason),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(status),
        Err(_) => Err("Cannot verify launch status.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn submit_one_line_per_enter_across_writes() {
        let mut state = false;
        assert_eq!(console_input("one\n二\r", &mut state), "one\r二\r");
        assert_eq!(console_input("\nthree\r\n", &mut state), "three\r");
    }

    #[test]
    fn output_is_bounded_and_drained_once() {
        let mut capture = Capture::default();
        capture.push(&vec![b'x'; CAP]);
        capture.push(b"done");
        assert_eq!(capture.tail.len(), CAP);
        assert_eq!(
            capture.take(Some(1))["output"],
            format!("[{CAP} earlier bytes omitted]\ndone")
        );
        assert_eq!(capture.take(None)["output"], "");
    }

    #[test]
    fn resolve_helper_checks_env_sibling_macos_app_and_appimage() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = format!("terminal-sandbox{}", std::env::consts::EXE_SUFFIX);

        let install_root = dir.path().join("Runvil");
        let macos_dir = install_root
            .join("Runvil Workshop.app")
            .join("Contents")
            .join("MacOS");
        let sibling_bin_dir = install_root.join("bin");
        let appimage_dir = dir.path().join("appimage");
        std::fs::create_dir_all(&macos_dir).expect("macos dir");
        std::fs::create_dir_all(&sibling_bin_dir).expect("bin dir");
        std::fs::create_dir_all(&appimage_dir).expect("appimage dir");

        let explicit = dir.path().join("explicit-helper");
        let app_exe = macos_dir.join("rv-workshop");
        let direct_sibling = macos_dir.join(&target);
        let bundle_sibling = sibling_bin_dir.join(&target);
        let appimage_file = appimage_dir.join("rv-workshop.AppImage");
        let appimage_helper = appimage_dir.join(&target);

        for file in [
            &explicit,
            &app_exe,
            &direct_sibling,
            &bundle_sibling,
            &appimage_file,
            &appimage_helper,
        ] {
            std::fs::write(file, b"fixture").expect("write fixture");
        }

        // 1. Explicit env override wins.
        assert_eq!(
            resolve_helper_with(
                Some(explicit.as_os_str()),
                Some(&app_exe),
                Some(appimage_file.as_os_str()),
            )
            .expect("explicit"),
            explicit
        );

        // 2. Direct sibling next to current_exe wins over .app/../bin/ and APPIMAGE.
        assert_eq!(
            resolve_helper_with(None, Some(&app_exe), Some(appimage_file.as_os_str()))
                .expect("direct sibling"),
            direct_sibling
        );

        // 3. macOS .app/Contents/MacOS/<bin> -> <App>.app/../bin/<target> wins over APPIMAGE.
        std::fs::remove_file(&direct_sibling).expect("remove direct sibling");
        assert_eq!(
            resolve_helper_with(None, Some(&app_exe), Some(appimage_file.as_os_str()))
                .expect("macos app sibling"),
            bundle_sibling
        );

        // 4. Existing APPIMAGE parent dir resolves when no sibling exists.
        std::fs::remove_file(&bundle_sibling).expect("remove bundle sibling");
        assert_eq!(
            resolve_helper_with(None, Some(&app_exe), Some(appimage_file.as_os_str()))
                .expect("appimage sibling"),
            appimage_helper
        );

        // 5. Missing APPIMAGE file path is ignored.
        let missing_appimage = appimage_dir.join("absent.AppImage");
        assert!(
            resolve_helper_with(None, Some(&app_exe), Some(missing_appimage.as_os_str())).is_err()
        );
    }
}
