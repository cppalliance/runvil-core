//! Runs the shell with a deny-by-default macOS Seatbelt profile.

use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

/// Runs the shell with the launcher's environment and terminal descriptors.
///
/// # Errors
/// Returns an error for unsupported paths or if sandbox-exec cannot start.
pub(crate) fn run(
    shell: &Path,
    args: &[String],
    root: &Path,
    scratch: &Path,
    writable: bool,
) -> Result<i32, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let prepare = || sandbox(root, scratch, writable, &cwd).map_err(|e| format!("Seatbelt: {e}"));
    if !shell.is_absolute() || !shell.is_file() {
        return Err("Seatbelt requires an absolute shell path".into());
    }
    // sandbox-exec can start yet reject the policy. Check the exact profile
    // before running user code so that rejection is a launch error.
    let check = prepare()?
        .arg("/usr/bin/true")
        .status()
        .map_err(|e| format!("Seatbelt preflight: {e}"))?;
    if !check.success() {
        return Err("Seatbelt could not start a protected process.".into());
    }
    let mut cmd = prepare()?;
    // Keep the supervising parent's cancellation handle pointed at the shell.
    let error = cmd.arg(shell).args(args).exec();
    Err(format!("starting /usr/bin/sandbox-exec: {error}"))
}

fn sandbox(root: &Path, scratch: &Path, writable: bool, cwd: &Path) -> io::Result<Command> {
    // Seatbelt checks physical paths, including /private/var for /var.
    let root = root.canonicalize()?;
    let scratch = scratch.canonicalize()?;
    if root.starts_with(&scratch) || scratch.starts_with(&root) || !cwd.starts_with(&root) {
        return Err(io::Error::other("invalid sandbox paths"));
    }
    for name in [".git", ".agents", ".codex", ".aws"] {
        let path = root.join(name);
        if cwd.starts_with(&path) {
            return Err(io::Error::other("protected working directory"));
        }
        match path.symlink_metadata() {
            Ok(m) if m.is_symlink() => {
                return Err(io::Error::other(format!("unsupported {name} symlink")));
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    // Keep every user-supplied byte outside the Scheme source.
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-p").arg(profile(writable));
    for (name, path) in [("PROJECT", root), ("SCRATCH", scratch)] {
        let value = path
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF-8 sandbox path"))?;
        cmd.arg(format!("-D{name}={value}"));
    }
    cmd.arg("--");
    Ok(cmd)
}

fn profile(writable: bool) -> String {
    let write_project = if writable {
        "(allow file-write* (subpath project))"
    } else {
        ""
    };
    let inject_input = libc::TIOCSTI;
    format!(
        r#"(version 1)
(deny default)
(define project (param "PROJECT"))
(define scratch (param "SCRATCH"))
(allow process-exec process-fork sysctl-read)
(allow signal process-info* (target same-sandbox))
(allow file-read-metadata file-test-existence)
(allow file-read* (literal "/"))
(allow mach-lookup (global-name "com.apple.system.opendirectoryd.libinfo"))
(allow file-read* file-map-executable
    (subpath "/bin") (subpath "/sbin") (subpath "/System/Library")
    (subpath "/usr/bin") (subpath "/usr/sbin") (subpath "/usr/lib")
    (subpath "/usr/libexec") (subpath "/usr/share")
    (subpath project) (subpath scratch))
(allow file-read* (literal "/dev/random") (literal "/dev/urandom")
    (literal "/private/etc/localtime") (subpath "/private/var/db/timezone"))
(allow file-read* file-write* (literal "/dev/null") (literal "/dev/tty"))
(allow file-ioctl (regex #"^/dev/tty[^/]*$"))
(allow file-write* (subpath scratch))
{write_project}
(deny file-write-unlink (literal project) (literal scratch))
; Match creation and descendants, including case variants on APFS.
(deny file-read* file-write* file-map-executable
    (require-all (subpath project)
        (regex #"/[.]([gG][iI][tT]|[aA][gG][eE][nN][tT][sS]|[cC][oO][dD][eE][xX]|[aA][wW][sS])(/|$)")))
(deny network*)
(deny file-ioctl (ioctl-command {inject_input}))
(deny system-fcntl (fcntl-command 80 110))
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seatbelt_keeps_paths_out_of_the_profile_and_separates_writes() -> io::Result<()> {
        let outer = tempfile::tempdir()?;
        let base = outer.path().canonicalize()?;
        let root = base.join("repo \"quoted\"");
        let scratch = base.join("scratch");
        std::fs::create_dir(&root)?;
        std::fs::create_dir(&scratch)?;
        std::fs::write(base.join("outside"), "private")?;
        std::fs::write(root.join(".git"), "private")?;
        std::fs::write(root.join("source"), "visible")?;
        assert!(sandbox(&root, &root, true, &root).is_err());
        for writable in [false, true] {
            let output = sandbox(&root, &scratch, writable, &root)?
                .env_clear()
                .current_dir(&root)
                .args(["/bin/sh", "-c"])
                .arg(
                    r#"
                    /bin/cat source >/dev/null || exit 1
                    /bin/cat ../outside >/dev/null 2>&1 && exit 2
                    /bin/cat .git >/dev/null 2>&1 && exit 3
                    /bin/mkdir .aws 2>/dev/null && exit 4
                    /usr/bin/touch "$1/test" || exit 5
                    if /usr/bin/touch project 2>/dev/null; then exit 10; else exit 11; fi
                    "#,
                )
                .arg("test")
                .arg(&scratch)
                .output()?;
            assert_eq!(
                output.status.code(),
                Some(if writable { 10 } else { 11 }),
                "writable={writable} status={:?} stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }
}
