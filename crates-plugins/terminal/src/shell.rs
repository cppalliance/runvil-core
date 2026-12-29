//! Resolves a system shell once and describes the executable used for launches.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Identity {
    pub(crate) name: String,
    pub(crate) version: String,
}

#[derive(Debug)]
pub(crate) struct Shell {
    pub(crate) path: PathBuf,
    pub(crate) identity: Identity,
}

impl Shell {
    pub(crate) fn detect() -> Result<Self, &'static str> {
        let path = select().ok_or("No supported system shell is installed.")?;
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or("Invalid shell name.")?;
        let version = probe(&path).unwrap_or_else(|| "unknown".into());
        Ok(Self {
            identity: Identity {
                name: name.into(),
                version,
            },
            path,
        })
    }

    pub(crate) fn matches(&self, requested: &str) -> bool {
        requested == self.identity.name || Path::new(requested) == self.path
    }

    pub(crate) fn args(&self, cmd: &str, login: bool) -> Vec<String> {
        let mut args = Vec::new();
        match self.identity.name.as_str() {
            "pwsh" | "powershell" => {
                args.push("-NoLogo".into());
                if !login {
                    args.push("-NoProfile".into());
                }
                args.push("-Command".into());
            }
            _ => args.push(if login { "-lc" } else { "-c" }.into()),
        }
        args.push(cmd.into());
        args
    }
}

#[cfg(windows)]
fn select() -> Option<PathBuf> {
    let modern =
        std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join(r"PowerShell\7\pwsh.exe"));
    let legacy = std::env::var_os("SystemRoot")
        .map(|p| PathBuf::from(p).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    let choices = match std::env::var("RUNVIL_TERMINAL_SHELL").as_deref() {
        Ok("powershell") => [legacy, None],
        Ok("pwsh") => [modern, None],
        Err(std::env::VarError::NotPresent) => [modern, legacy],
        _ => return None,
    };
    choices
        .into_iter()
        .flatten()
        .find(|p| p.is_absolute() && p.is_file())
}

#[cfg(unix)]
fn select() -> Option<PathBuf> {
    let allowed = ["/bin/bash", "/bin/zsh", "/usr/bin/bash", "/usr/bin/zsh"];
    let preferred = std::env::var("RUNVIL_TERMINAL_SHELL").ok();
    let login = std::env::var("SHELL").ok();
    let paths = allowed
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    if let Some(name) = preferred {
        return paths
            .into_iter()
            .find(|p| p.file_name().is_some_and(|s| s == name.as_str()));
    }
    paths.min_by_key(|p| Some(p.as_os_str()) != login.as_deref().map(std::ffi::OsStr::new))
}

fn probe(path: &Path) -> Option<String> {
    let mut command = Command::new(path);
    command
        .env_clear()
        .current_dir(path.parent()?)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command
            .creation_flags(0x0800_0000)
            .env("SystemRoot", std::env::var_os("SystemRoot")?)
            .env("POWERSHELL_TELEMETRY_OPTOUT", "1")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$PSVersionTable.PSVersion.ToString()",
            ]);
    }
    #[cfg(unix)]
    command.arg("--version");
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    version(&String::from_utf8(child.wait_with_output().ok()?.stdout).ok()?)
}

fn version(text: &str) -> Option<String> {
    let token = text
        .split_ascii_whitespace()
        .find(|s| s.starts_with(|c: char| c.is_ascii_digit()))?;
    let mut numbers = token.split('.');
    let major = numbers.next()?.parse::<u16>().ok()?;
    let minor = numbers.next()?.parse::<u16>().ok()?;
    Some(format!("{major}.{minor}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_shell_dialects() {
        for (raw, expected) in [
            ("5.1.26100.1\r\n", "5.1"),
            ("7.7.1", "7.7"),
            ("GNU bash, version 5.2.21(1)-release", "5.2"),
            ("zsh 5.9 (x86_64)", "5.9"),
        ] {
            assert_eq!(version(raw).as_deref(), Some(expected));
        }
        assert_eq!(version("unavailable"), None);
    }
}
