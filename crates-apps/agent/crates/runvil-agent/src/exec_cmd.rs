//! Resolves `rv-assistant` and delegates `runvil exec` arguments verbatim.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use agent_host::Redactor;
use runvil_types::ErrorCode;

use crate::diagnostics::{self, Diagnostic, ErrorFormat, ExitKind};

pub(crate) const ASSISTANT_BIN_ENV: &str = "RUNVIL_ASSISTANT_BIN";

#[cfg(windows)]
const ASSISTANT_BINARY_NAME: &str = "rv-assistant.exe";
#[cfg(not(windows))]
const ASSISTANT_BINARY_NAME: &str = "rv-assistant";

const MACOS_ASSISTANT_BUNDLE_NAME: &str = "Runvil Assistant.app";
const MACOS_ASSISTANT_BINARY_NAME: &str = "rv-assistant";
const LINUX_ASSISTANT_APPIMAGE_NAME: &str = "Runvil-Assistant.AppImage";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuiteLayout {
    MacOs,
    Linux,
    Other,
}

impl SuiteLayout {
    fn current() -> Self {
        match env::consts::OS {
            "macos" => Self::MacOs,
            "linux" => Self::Linux,
            _ => Self::Other,
        }
    }
}

pub(crate) fn execute(args: &[OsString]) -> ExitCode {
    let binary = match resolve_assistant_binary() {
        Ok(path) => path,
        Err(diag) => return render_error(&diag),
    };
    match invoke_assistant(&binary, args) {
        Ok(code) => code,
        Err(diag) => render_error(&diag),
    }
}

pub(crate) fn resolve_assistant_binary() -> Result<PathBuf, Diagnostic> {
    let env_bin = env::var_os(ASSISTANT_BIN_ENV);
    let current = env::current_exe().ok();
    let path_var = env::var_os("PATH");
    resolve_assistant_binary_with(
        env_bin,
        current.as_deref(),
        path_var.as_deref(),
        SuiteLayout::current(),
    )
}

fn resolve_assistant_binary_with(
    env_bin: Option<OsString>,
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
    layout: SuiteLayout,
) -> Result<PathBuf, Diagnostic> {
    if let Some(override_bin) = trimmed_env_path(env_bin) {
        return validate_explicit_binary(&override_bin);
    }

    if let Some(parent) = current_exe.and_then(Path::parent) {
        let sibling = parent.join(ASSISTANT_BINARY_NAME);
        if is_executable_file(&sibling) {
            return Ok(sibling);
        }
        if let Some(suite_candidate) = suite_assistant_candidate(parent, layout)
            && is_executable_file(&suite_candidate)
        {
            return Ok(suite_candidate);
        }
    }

    if let Some(paths) = path_var {
        for dir in env::split_paths(paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(ASSISTANT_BINARY_NAME);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }

    Err(missing_binary_diagnostic(
        format!(
            "could not locate `{ASSISTANT_BINARY_NAME}` via {ASSISTANT_BIN_ENV}, beside `runvil`, or on PATH"
        ),
        format!(
            "Install Runvil Assistant so `{ASSISTANT_BINARY_NAME}` sits beside `runvil` or on PATH, or set {ASSISTANT_BIN_ENV} to its full path."
        ),
    ))
}

fn suite_assistant_candidate(bin_dir: &Path, layout: SuiteLayout) -> Option<PathBuf> {
    match layout {
        SuiteLayout::MacOs => macos_bundle_assistant_candidate(bin_dir),
        SuiteLayout::Linux => Some(linux_appimage_assistant_candidate(bin_dir)),
        SuiteLayout::Other => None,
    }
}

fn macos_bundle_assistant_candidate(bin_dir: &Path) -> Option<PathBuf> {
    if bin_dir.file_name() != Some(OsStr::new("bin")) {
        return None;
    }
    let install_root = bin_dir.parent()?;
    Some(
        install_root
            .join(MACOS_ASSISTANT_BUNDLE_NAME)
            .join("Contents")
            .join("MacOS")
            .join(MACOS_ASSISTANT_BINARY_NAME),
    )
}

fn linux_appimage_assistant_candidate(bin_dir: &Path) -> PathBuf {
    bin_dir.join(LINUX_ASSISTANT_APPIMAGE_NAME)
}

fn trimmed_env_path(raw: Option<OsString>) -> Option<PathBuf> {
    let value = raw?;
    if value.is_empty() {
        return None;
    }
    match value.to_str() {
        Some(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        }
        None => Some(PathBuf::from(value)),
    }
}

fn validate_explicit_binary(path: &Path) -> Result<PathBuf, Diagnostic> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            if has_exec_permission(&meta) {
                Ok(path.to_path_buf())
            } else {
                Err(missing_binary_diagnostic(
                    format!(
                        "{ASSISTANT_BIN_ENV} points to non-executable file `{}`",
                        path.display()
                    ),
                    format!(
                        "Grant execute permission on `{}` or set {ASSISTANT_BIN_ENV} to an executable `{ASSISTANT_BINARY_NAME}` binary.",
                        path.display()
                    ),
                ))
            }
        }
        Ok(_) => Err(missing_binary_diagnostic(
            format!(
                "{ASSISTANT_BIN_ENV} points to `{}` which is not a file",
                path.display()
            ),
            format!(
                "Set {ASSISTANT_BIN_ENV} to the full path of `{ASSISTANT_BINARY_NAME}`, or unset it to search beside `runvil` and on PATH."
            ),
        )),
        Err(_) => Err(missing_binary_diagnostic(
            format!(
                "{ASSISTANT_BIN_ENV} points to missing path `{}`",
                path.display()
            ),
            format!(
                "Set {ASSISTANT_BIN_ENV} to an existing `{ASSISTANT_BINARY_NAME}` binary, or unset it to search beside `runvil` and on PATH."
            ),
        )),
    }
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && has_exec_permission(&meta))
}

fn has_exec_permission(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

fn invoke_assistant(binary: &Path, args: &[OsString]) -> Result<ExitCode, Diagnostic> {
    let mut cmd = Command::new(binary);
    cmd.arg("exec")
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    #[cfg(unix)]
    {
        // Replace the `runvil` process image directly so Ctrl+C (`SIGINT`),
        // TTY job control, and exact exit or signal status belong natively to
        // `rv-assistant` without `unsafe` signal handlers or a wrapper race.
        use std::os::unix::process::CommandExt as _;
        let err = cmd.exec();
        Err(spawn_failed_diagnostic(binary, &err))
    }

    #[cfg(not(unix))]
    {
        // Inheriting stdin/stdout/stderr forwards both TTY and piped streams
        // and keeps Windows GUI-subsystem children attached to caller handles.
        let status = cmd
            .status()
            .map_err(|err| spawn_failed_diagnostic(binary, &err))?;
        Ok(exit_code_from_status(status))
    }
}

#[cfg(any(not(unix), test))]
fn exit_code_from_status(status: std::process::ExitStatus) -> ExitCode {
    let signal = {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            status.signal()
        }
        #[cfg(not(unix))]
        {
            None
        }
    };
    exit_code_from_parts(status.code(), signal)
}

#[cfg(any(not(unix), test))]
fn exit_code_from_parts(code: Option<i32>, unix_signal: Option<i32>) -> ExitCode {
    if let Some(raw) = code {
        return u8::try_from(raw).map_or(ExitCode::FAILURE, ExitCode::from);
    }
    if let Some(sig) = unix_signal {
        let mapped = sig
            .checked_add(128)
            .and_then(|value| u8::try_from(value).ok())
            .unwrap_or(u8::MAX);
        return ExitCode::from(mapped);
    }
    ExitCode::FAILURE
}

fn missing_binary_diagnostic(message: String, fix: String) -> Diagnostic {
    Diagnostic::new(
        ExitKind::Runtime,
        "exec.missing_binary",
        message,
        ErrorCode::Unavailable.prose(),
        fix,
    )
}

fn spawn_failed_diagnostic(binary: &Path, err: &std::io::Error) -> Diagnostic {
    Diagnostic::new(
        ExitKind::Runtime,
        "exec.spawn_failed",
        format!("failed to execute `{}`: {err}", binary.display()),
        ErrorCode::Io.prose(),
        format!(
            "Verify that `{}` is a valid executable for this platform, or update {ASSISTANT_BIN_ENV}.",
            binary.display()
        ),
    )
}

fn render_error(diag: &Diagnostic) -> ExitCode {
    let redactor = Redactor::from_env(None);
    eprintln!(
        "{}",
        diagnostics::render(diag, ErrorFormat::Text, &redactor)
    );
    diagnostics::exit_code(diag.exit_kind())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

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
    fn resolve_assistant_binary_follows_priority_order() {
        let dir = TempDir::new().expect("tempdir");
        let app_dir = dir.path().join("app");
        let path_dir_a = dir.path().join("path-a");
        let path_dir_b = dir.path().join("path-b");
        fs::create_dir_all(&app_dir).expect("app dir");
        fs::create_dir_all(&path_dir_a).expect("path-a dir");
        fs::create_dir_all(&path_dir_b).expect("path-b dir");

        let explicit_env = dir.path().join("custom-assistant");
        let runvil_exe = app_dir.join(if cfg!(windows) {
            "runvil.exe"
        } else {
            "runvil"
        });
        let sibling_assistant = app_dir.join(ASSISTANT_BINARY_NAME);
        let path_assistant = path_dir_b.join(ASSISTANT_BINARY_NAME);

        create_fake_executable(&explicit_env);
        create_fake_executable(&runvil_exe);
        create_fake_executable(&sibling_assistant);
        create_fake_executable(&path_assistant);

        let path_env =
            env::join_paths([path_dir_a.as_path(), path_dir_b.as_path()]).expect("join PATH");

        // 1. Explicit RUNVIL_ASSISTANT_BIN wins (including trimmed whitespace).
        let padded = OsString::from(format!("  {}  ", explicit_env.display()));
        let resolved = resolve_assistant_binary_with(
            Some(padded),
            Some(&runvil_exe),
            Some(path_env.as_os_str()),
            SuiteLayout::Other,
        )
        .expect("RUNVIL_ASSISTANT_BIN");
        assert_eq!(resolved, explicit_env);

        // Blank RUNVIL_ASSISTANT_BIN is ignored and falls through to sibling.
        let resolved = resolve_assistant_binary_with(
            Some(OsString::from("   ")),
            Some(&runvil_exe),
            Some(path_env.as_os_str()),
            SuiteLayout::Other,
        )
        .expect("sibling after blank RUNVIL_ASSISTANT_BIN");
        assert_eq!(resolved, sibling_assistant);

        // 2. Sibling beside current_exe() wins over PATH.
        let resolved = resolve_assistant_binary_with(
            None,
            Some(&runvil_exe),
            Some(path_env.as_os_str()),
            SuiteLayout::Other,
        )
        .expect("sibling");
        assert_eq!(resolved, sibling_assistant);

        // 3. PATH lookup finds rv-assistant when no sibling exists.
        fs::remove_file(&sibling_assistant).expect("remove sibling");
        let resolved = resolve_assistant_binary_with(
            None,
            Some(&runvil_exe),
            Some(path_env.as_os_str()),
            SuiteLayout::Other,
        )
        .expect("PATH lookup");
        assert_eq!(resolved, path_assistant);

        // 4. Missing everywhere returns actionable exec.missing_binary diagnostic.
        let empty_path = env::join_paths([path_dir_a.as_path()]).expect("join empty PATH");
        let err = resolve_assistant_binary_with(
            None,
            Some(&runvil_exe),
            Some(empty_path.as_os_str()),
            SuiteLayout::Other,
        )
        .expect_err("must fail when missing");
        assert_eq!(err.code(), "exec.missing_binary");
        assert_eq!(err.exit_kind(), ExitKind::Runtime);
        assert!(
            err.message().contains(ASSISTANT_BIN_ENV),
            "{}",
            err.message()
        );
        assert!(err.message().contains("PATH"), "{}", err.message());
        assert!(err.fix().contains(ASSISTANT_BIN_ENV), "{}", err.fix());
    }

    #[test]
    fn suite_layout_candidate_helpers_match_macos_and_linux_conventions() {
        let install_root = Path::new("Runvil");
        let bin_dir = install_root.join("bin");
        assert_eq!(
            macos_bundle_assistant_candidate(&bin_dir),
            Some(
                install_root
                    .join("Runvil Assistant.app")
                    .join("Contents")
                    .join("MacOS")
                    .join("rv-assistant")
            )
        );
        assert_eq!(
            macos_bundle_assistant_candidate(&install_root.join("app")),
            None
        );
        assert_eq!(
            linux_appimage_assistant_candidate(&bin_dir),
            bin_dir.join("Runvil-Assistant.AppImage")
        );
    }

    #[test]
    fn resolve_assistant_binary_checks_macos_and_linux_suite_layouts_before_path() {
        let dir = TempDir::new().expect("tempdir");
        let install_root = dir.path().join("Runvil");
        let bin_dir = install_root.join("bin");
        let non_bin_dir = install_root.join("other");
        let macos_bin_dir = install_root
            .join("Runvil Assistant.app")
            .join("Contents")
            .join("MacOS");
        let path_dir = dir.path().join("path");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        fs::create_dir_all(&non_bin_dir).expect("non-bin dir");
        fs::create_dir_all(&macos_bin_dir).expect("macos bundle dir");
        fs::create_dir_all(&path_dir).expect("path dir");

        let explicit_env = dir.path().join("override-assistant");
        let runvil_in_bin = bin_dir.join(if cfg!(windows) {
            "runvil.exe"
        } else {
            "runvil"
        });
        let runvil_not_in_bin = non_bin_dir.join(if cfg!(windows) {
            "runvil.exe"
        } else {
            "runvil"
        });
        let sibling_assistant = bin_dir.join(ASSISTANT_BINARY_NAME);
        let macos_bundle_assistant = macos_bin_dir.join(MACOS_ASSISTANT_BINARY_NAME);
        let linux_appimage_assistant = bin_dir.join(LINUX_ASSISTANT_APPIMAGE_NAME);
        let path_assistant = path_dir.join(ASSISTANT_BINARY_NAME);

        create_fake_executable(&explicit_env);
        create_fake_executable(&runvil_in_bin);
        create_fake_executable(&runvil_not_in_bin);
        create_fake_executable(&sibling_assistant);
        create_fake_executable(&macos_bundle_assistant);
        create_fake_executable(&linux_appimage_assistant);
        create_fake_executable(&path_assistant);

        let path_env = env::join_paths([path_dir.as_path()]).expect("join PATH");

        // Priority 1 (RUNVIL_ASSISTANT_BIN) and Priority 2 (direct sibling) win
        // before Suite layouts on both macOS and Linux.
        for layout in [SuiteLayout::MacOs, SuiteLayout::Linux] {
            let resolved = resolve_assistant_binary_with(
                Some(explicit_env.as_os_str().to_owned()),
                Some(&runvil_in_bin),
                Some(path_env.as_os_str()),
                layout,
            )
            .expect("explicit env");
            assert_eq!(resolved, explicit_env);

            let resolved = resolve_assistant_binary_with(
                None,
                Some(&runvil_in_bin),
                Some(path_env.as_os_str()),
                layout,
            )
            .expect("direct sibling");
            assert_eq!(resolved, sibling_assistant);
        }

        // Remove direct sibling: Suite layout (priority 3) wins over PATH (priority 4).
        fs::remove_file(&sibling_assistant).expect("remove sibling");

        let resolved = resolve_assistant_binary_with(
            None,
            Some(&runvil_in_bin),
            Some(path_env.as_os_str()),
            SuiteLayout::MacOs,
        )
        .expect("macos bundle");
        assert_eq!(resolved, macos_bundle_assistant);

        // macOS bundle check requires `current_exe` under `.../bin/`; otherwise PATH wins.
        let resolved = resolve_assistant_binary_with(
            None,
            Some(&runvil_not_in_bin),
            Some(path_env.as_os_str()),
            SuiteLayout::MacOs,
        )
        .expect("macos non-bin falls through to PATH");
        assert_eq!(resolved, path_assistant);

        let resolved = resolve_assistant_binary_with(
            None,
            Some(&runvil_in_bin),
            Some(path_env.as_os_str()),
            SuiteLayout::Linux,
        )
        .expect("linux appimage");
        assert_eq!(resolved, linux_appimage_assistant);

        // Other platforms (e.g. Windows) skip macOS/Linux Suite layouts and use PATH.
        let resolved = resolve_assistant_binary_with(
            None,
            Some(&runvil_in_bin),
            Some(path_env.as_os_str()),
            SuiteLayout::Other,
        )
        .expect("other layout falls through to PATH");
        assert_eq!(resolved, path_assistant);

        // Removing Suite candidates falls through to PATH on both macOS and Linux.
        fs::remove_file(&macos_bundle_assistant).expect("remove macos bundle");
        fs::remove_file(&linux_appimage_assistant).expect("remove linux appimage");
        for layout in [SuiteLayout::MacOs, SuiteLayout::Linux] {
            let resolved = resolve_assistant_binary_with(
                None,
                Some(&runvil_in_bin),
                Some(path_env.as_os_str()),
                layout,
            )
            .expect("PATH fallback");
            assert_eq!(resolved, path_assistant);
        }
    }

    #[test]
    fn explicit_env_override_fails_fast_without_falling_back() {
        let dir = TempDir::new().expect("tempdir");
        let app_dir = dir.path().join("app");
        fs::create_dir_all(&app_dir).expect("app dir");

        let runvil_exe = app_dir.join(if cfg!(windows) {
            "runvil.exe"
        } else {
            "runvil"
        });
        let sibling_assistant = app_dir.join(ASSISTANT_BINARY_NAME);
        create_fake_executable(&runvil_exe);
        create_fake_executable(&sibling_assistant);

        // Missing explicit path fails fast instead of falling back to sibling.
        let missing = dir.path().join("does-not-exist");
        let err = resolve_assistant_binary_with(
            Some(missing.as_os_str().to_owned()),
            Some(&runvil_exe),
            None,
            SuiteLayout::Other,
        )
        .expect_err("missing explicit path must fail fast");
        assert_eq!(err.code(), "exec.missing_binary");
        assert_eq!(err.exit_kind(), ExitKind::Runtime);
        assert!(
            err.message().contains(ASSISTANT_BIN_ENV),
            "{}",
            err.message()
        );

        // Directory path fails fast instead of falling back to sibling.
        let err = resolve_assistant_binary_with(
            Some(app_dir.as_os_str().to_owned()),
            Some(&runvil_exe),
            None,
            SuiteLayout::Other,
        )
        .expect_err("directory explicit path must fail fast");
        assert_eq!(err.code(), "exec.missing_binary");
        assert_eq!(err.exit_kind(), ExitKind::Runtime);
        assert!(
            err.message().contains(ASSISTANT_BIN_ENV),
            "{}",
            err.message()
        );
        assert!(err.message().contains("not a file"), "{}", err.message());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let non_exec = dir.path().join("not-executable");
            fs::write(&non_exec, b"fixture").expect("write non-exec");
            fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).expect("chmod 644");
            let err = resolve_assistant_binary_with(
                Some(non_exec.as_os_str().to_owned()),
                Some(&runvil_exe),
                None,
                SuiteLayout::Other,
            )
            .expect_err("non-executable explicit path must fail fast");
            assert_eq!(err.code(), "exec.missing_binary");
            assert!(
                err.message().contains(ASSISTANT_BIN_ENV),
                "{}",
                err.message()
            );
            assert!(
                err.message().contains("non-executable"),
                "{}",
                err.message()
            );
        }
    }

    #[test]
    fn exit_code_mapping_preserves_codes_and_unix_signals() {
        assert_eq!(exit_code_from_parts(Some(0), None), ExitCode::SUCCESS);
        assert_eq!(exit_code_from_parts(Some(42), None), ExitCode::from(42));
        assert_eq!(exit_code_from_parts(Some(255), None), ExitCode::from(255));
        assert_eq!(exit_code_from_parts(Some(256), None), ExitCode::FAILURE);
        assert_eq!(exit_code_from_parts(Some(-1), None), ExitCode::FAILURE);
        assert_eq!(exit_code_from_parts(None, Some(2)), ExitCode::from(130));
        assert_eq!(exit_code_from_parts(None, Some(15)), ExitCode::from(143));
        assert_eq!(
            exit_code_from_parts(None, Some(200)),
            ExitCode::from(u8::MAX)
        );
        assert_eq!(exit_code_from_parts(None, None), ExitCode::FAILURE);

        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            assert_eq!(
                exit_code_from_status(std::process::ExitStatus::from_raw(42 << 8)),
                ExitCode::from(42)
            );
            assert_eq!(
                exit_code_from_status(std::process::ExitStatus::from_raw(2)),
                ExitCode::from(130)
            );
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt as _;
            assert_eq!(
                exit_code_from_status(std::process::ExitStatus::from_raw(0)),
                ExitCode::SUCCESS
            );
            assert_eq!(
                exit_code_from_status(std::process::ExitStatus::from_raw(42)),
                ExitCode::from(42)
            );
            assert_eq!(
                exit_code_from_status(std::process::ExitStatus::from_raw(0xC000_013A)),
                ExitCode::FAILURE
            );
        }
    }
}
