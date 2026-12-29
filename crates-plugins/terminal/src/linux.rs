//! Runs the shell in a private bubblewrap filesystem and PID namespace.

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const PROTECTED: [&str; 4] = [".git", ".agents", ".codex", ".aws"];

/// Runs the shell with the launcher's environment and terminal descriptors.
///
/// # Errors
/// Returns an error if the policy cannot be built or bubblewrap cannot start.
pub(crate) fn run(
    shell: &Path,
    args: &[String],
    root: &Path,
    scratch: &Path,
    writable: bool,
) -> Result<i32, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    launch(shell, args, root, scratch, writable, &cwd).map_err(|e| format!("Linux sandbox: {e}"))
}

fn launch(
    shell: &Path,
    args: &[String],
    root: &Path,
    scratch: &Path,
    writable: bool,
    cwd: &Path,
) -> io::Result<i32> {
    if !shell.is_absolute()
        || root.canonicalize()? != root
        || scratch.canonicalize()? != scratch
        || root.starts_with(scratch)
        || scratch.starts_with(root)
        || !cwd.starts_with(root)
        || PROTECTED
            .iter()
            .any(|name| cwd.starts_with(root.join(name)))
    {
        return Err(io::Error::other("invalid sandbox paths"));
    }

    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.args([
        "--die-with-parent",
        "--unshare-user",
        "--disable-userns",
        "--unshare-pid",
        "--unshare-net",
        "--unshare-ipc",
        "--unshare-uts",
        "--cap-drop",
        "ALL",
        "--proc",
        "/proc",
        "--remount-ro",
        "/proc",
        "--dev",
        "/dev",
    ]);
    // Build up from an empty mount namespace. In particular, do not expose
    // the host's home directories, temporary files, sockets or all of /etc.
    for path in [
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/usr/bin",
        "/usr/sbin",
        "/usr/lib",
        "/usr/lib64",
        "/usr/share",
        "/etc/alternatives",
        "/etc/ld.so.cache",
        "/etc/localtime",
        "/etc/terminfo",
    ] {
        cmd.args(["--ro-bind-try", path, path]);
    }
    cmd.arg(if writable { "--bind" } else { "--ro-bind" })
        .arg(root)
        .arg(root)
        .arg("--bind")
        .arg(scratch)
        .arg(scratch);
    let status = attach_filter(&mut cmd)?;
    let _mounts = mask_metadata(&mut cmd, root, writable)?;
    cmd.args(["--remount-ro", "/", "--chdir"])
        .arg(cwd)
        .arg("--")
        .arg(shell)
        .args(args)
        .status()?;
    // Release the parent's writer retained by pre_exec. Only a confirmed
    // workload exit is a command result, even if bwrap itself exited 1.
    drop(cmd);
    exit_code(status)
}

fn exit_code(status: impl Read) -> io::Result<i32> {
    let mut text = String::new();
    status.take(4096).read_to_string(&mut text)?;
    text.lines()
        .last()
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .and_then(|record| record["exit-code"].as_i64())
        .and_then(|code| i32::try_from(code).ok())
        .ok_or_else(|| io::Error::other("bubblewrap did not confirm a command exit"))
}

// An absent name in a writable root needs a mount point too, otherwise the
// child could create it. Only remove an empty directory we created ourselves.
struct MountPoint(PathBuf, fs::Metadata);

impl Drop for MountPoint {
    fn drop(&mut self) {
        if let Ok(current) = self.0.symlink_metadata()
            && (current.dev(), current.ino()) == (self.1.dev(), self.1.ino())
        {
            let _ = fs::remove_dir(&self.0);
        }
    }
}

fn mask_metadata(cmd: &mut Command, root: &Path, writable: bool) -> io::Result<Vec<MountPoint>> {
    let mut created = Vec::new();
    for name in PROTECTED {
        let path = root.join(name);
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => {
                cmd.args(["--ro-bind", "/dev/null"]).arg(path);
                continue;
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(io::Error::other(format!("unsupported {name} entry"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !writable {
                    continue;
                }
                fs::DirBuilder::new().mode(0o700).create(&path)?;
                created.push(MountPoint(path.clone(), path.symlink_metadata()?));
            }
            Err(e) => return Err(e),
        }
        cmd.arg("--tmpfs").arg(&path).arg("--remount-ro").arg(path);
    }
    Ok(created)
}

fn attach_filter(cmd: &mut Command) -> io::Result<io::PipeReader> {
    // One small write fits into an empty Linux pipe. Bubblewrap consumes the
    // reader before launching the shell, leaving the inherited PTY intact.
    let filter = seccomp_filter()?;
    let (reader, mut writer) = io::pipe()?;
    writer.write_all(&filter)?;
    cmd.arg("--seccomp").arg(reader.as_raw_fd().to_string());
    let (status, report) = io::pipe()?;
    cmd.arg("--json-status-fd")
        .arg(report.as_raw_fd().to_string());
    // SAFETY: only async-signal-safe fcntl and errno access run after fork.
    // The closure owns the reader, and only the child's fd loses CLOEXEC.
    unsafe {
        cmd.pre_exec(move || {
            for fd in [reader.as_raw_fd(), report.as_raw_fd()] {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(status)
}

// Bubblewrap expects native Linux sock_filter records, not a text policy.
// Encode the fields explicitly so this needs neither a C compiler nor a
// pointer cast. Offsets are from the kernel's struct seccomp_data.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn seccomp_filter() -> io::Result<Vec<u8>> {
    const LOAD_WORD: u16 = 0x20;
    const IF_EQ: u16 = 0x15;
    const IF_GE: u16 = 0x35;
    const RETURN: u16 = 0x06;
    const DENY: u32 = libc::SECCOMP_RET_ERRNO | 1; // EPERM
    let arch = if cfg!(target_endian = "big") || !cfg!(target_pointer_width = "64") {
        return Err(io::Error::other("unsupported seccomp ABI"));
    } else if cfg!(target_arch = "x86_64") {
        0xc000_003e // AUDIT_ARCH_X86_64
    } else {
        0xc000_00b7 // AUDIT_ARCH_AARCH64
    };

    let mut bytes = Vec::new();
    let mut emit = |code: u16, yes: u8, no: u8, value: u32| {
        bytes.extend(code.to_ne_bytes());
        bytes.extend([yes, no]);
        bytes.extend(value.to_ne_bytes());
    };
    emit(LOAD_WORD, 0, 0, 4); // arch
    emit(IF_EQ, 1, 0, arch);
    emit(RETURN, 0, 0, libc::SECCOMP_RET_KILL_PROCESS);
    emit(LOAD_WORD, 0, 0, 0); // nr
    emit(IF_GE, 0, 1, 0x4000_0000); // reject the x32 syscall table
    emit(RETURN, 0, 0, DENY);
    for syscall in [
        libc::SYS_socket,
        libc::SYS_connect,
        libc::SYS_bind,
        libc::SYS_listen,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_pidfd_getfd,
        libc::SYS_mount,
        libc::SYS_setns,
        libc::SYS_unshare,
        libc::SYS_open_by_handle_at,
        libc::SYS_keyctl,
        libc::SYS_request_key,
        libc::SYS_add_key,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
    ] {
        let nr = u32::try_from(syscall).map_err(io::Error::other)?;
        emit(IF_EQ, 0, 1, nr);
        emit(RETURN, 0, 0, DENY);
    }
    // Keep normal terminal controls, but prevent injecting keystrokes.
    let ioctl = u32::try_from(libc::SYS_ioctl).map_err(io::Error::other)?;
    emit(IF_EQ, 0, 4, ioctl);
    emit(LOAD_WORD, 0, 0, 24); // low word of args[1]
    emit(IF_EQ, 1, 0, 0x5412); // TIOCSTI
    emit(IF_EQ, 0, 1, 0x541c); // TIOCLINUX
    emit(RETURN, 0, 0, DENY);
    emit(RETURN, 0, 0, libc::SECCOMP_RET_ALLOW);
    Ok(bytes)
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn seccomp_filter() -> io::Result<Vec<u8>> {
    Err(io::Error::other("unsupported seccomp architecture"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_a_command_failure_from_a_bubblewrap_failure() {
        assert!(exit_code(&b""[..]).is_err());
        assert!(exit_code(&br#"{"child-pid":100}"#[..]).is_err());
        assert_eq!(exit_code(&br#"{"exit-code":1}"#[..]).unwrap(), 1);
    }

    #[test]
    #[ignore = "requires bubblewrap, user namespaces and Python 3"]
    fn kernel_enforces_the_policy_in_both_modes() -> io::Result<()> {
        let outer = tempfile::tempdir()?;
        let base = outer.path().canonicalize()?;
        let root = base.join("repo");
        let scratch = base.join("scratch");
        fs::create_dir(&root)?;
        fs::create_dir(&scratch)?;
        fs::write(base.join("outside"), "private")?;
        fs::create_dir(root.join(".git"))?;
        fs::write(root.join(".git/config"), "private")?;
        fs::write(root.join("source"), "visible")?;
        let script = r#"
            /bin/cat source >/dev/null || exit 1
            /bin/cat ../outside >/dev/null 2>&1 && exit 2
            /bin/cat .git/config >/dev/null 2>&1 && exit 3
            /usr/bin/touch .aws/test 2>/dev/null && exit 4
            /usr/bin/touch "$1/test" || exit 5
            /usr/bin/python3 -I -c '
import socket
try:
    socket.socket()
except PermissionError:
    exit(0)
exit(1)' || exit 6
            if /usr/bin/touch project 2>/dev/null; then exit 10; else exit 11; fi
        "#;
        let args = ["-c", script, "test", scratch.to_str().unwrap()].map(String::from);
        for writable in [false, true] {
            let code = launch(
                Path::new("/bin/sh"),
                &args,
                &root,
                &scratch,
                writable,
                &root,
            )?;
            assert_eq!(code, if writable { 10 } else { 11 });
        }
        Ok(())
    }

    #[test]
    fn writable_masks_clean_up_only_their_own_empty_mount_points() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let git = root.path().join(".git");
        fs::write(&git, "gitdir: ../other")?;
        let mut cmd = Command::new("/usr/bin/bwrap");
        let mounts = mask_metadata(&mut cmd, root.path(), true)?;
        assert_eq!(mounts.len(), 3);
        fs::write(root.path().join(".agents/keep"), "data")?;
        drop(mounts);
        assert_eq!(fs::read_to_string(git)?, "gitdir: ../other");
        assert!(root.path().join(".agents/keep").exists());
        assert!(!root.path().join(".codex").exists());
        assert!(!root.path().join(".aws").exists());
        Ok(())
    }

    #[test]
    fn read_only_masks_never_create_paths_or_follow_links() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let mut cmd = Command::new("/usr/bin/bwrap");
        mask_metadata(&mut cmd, root.path(), false)?;
        assert_eq!(root.path().read_dir()?.count(), 0);
        std::os::unix::fs::symlink("/usr", root.path().join(".aws"))?;
        assert!(mask_metadata(&mut cmd, root.path(), false).is_err());
        Ok(())
    }
}
