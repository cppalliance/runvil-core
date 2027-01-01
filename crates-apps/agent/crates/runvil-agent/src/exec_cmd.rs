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
    resolve_assistant_binary_with(env_bin, current.as_deref(), path_var.as_deref())
}

fn resolve_assistant_binary_with(
    env_bin: Option<OsString>,
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Result<PathBuf, Diagnostic> {
    if let Some(override_bin) = trimmed_env_path(env_bin) {
        return validate_explicit_binary(&override_bin);
    }

    if let Some(parent) = current_exe.and_then(Path::parent) {
        let sibling = parent.join(ASSISTANT_BINARY_NAME);
        if is_executable_file(&sibling) {
            return Ok(sibling);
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
        )
        .expect("RUNVIL_ASSISTANT_BIN");
        assert_eq!(resolved, explicit_env);

        // Blank RUNVIL_ASSISTANT_BIN is ignored and falls through to sibling.
        let resolved = resolve_assistant_binary_with(
            Some(OsString::from("   ")),
            Some(&runvil_exe),
            Some(path_env.as_os_str()),
        )
        .expect("sibling after blank RUNVIL_ASSISTANT_BIN");
        assert_eq!(resolved, sibling_assistant);

        // 2. Sibling beside current_exe() wins over PATH.
        let resolved =
            resolve_assistant_binary_with(None, Some(&runvil_exe), Some(path_env.as_os_str()))
                .expect("sibling");
        assert_eq!(resolved, sibling_assistant);

        // 3. PATH lookup finds rv-assistant when no sibling exists.
        fs::remove_file(&sibling_assistant).expect("remove sibling");
        let resolved =
            resolve_assistant_binary_with(None, Some(&runvil_exe), Some(path_env.as_os_str()))
                .expect("PATH lookup");
        assert_eq!(resolved, path_assistant);

        // 4. Missing everywhere returns actionable exec.missing_binary diagnostic.
        let empty_path = env::join_paths([path_dir_a.as_path()]).expect("join empty PATH");
        let err =
            resolve_assistant_binary_with(None, Some(&runvil_exe), Some(empty_path.as_os_str()))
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
