//! Launches one terminal in a native Windows process security environment.

use std::env;
use std::path::{Component, Path, PathBuf, Prefix};

use mxc_sdk::mxc_common::cmdline::{self, CommandLineContext};
use mxc_sdk::v1::configs::{ProcessContainerConfig, ProcessContainerUiIsolation};
use mxc_sdk::v1::{self, ContainerRequest, FilesystemPolicy, NetworkAction};

const PROTECTED: [&str; 4] = [".git", ".agents", ".codex", ".aws"];

/// Runs the shell on the launcher's console or pipes and returns its exit code.
///
/// # Errors
/// Returns an error if Windows cannot enforce the policy, launch, or wait.
pub(crate) fn run(
    shell: &Path,
    args: &[String],
    root: &Path,
    scratch: &Path,
    writable: bool,
) -> Result<i32, String> {
    let cwd = env::current_dir().map_err(|e| format!("terminal working directory: {e}"))?;
    launch(request(shell, args, root, scratch, writable, &cwd)?)
}

fn launch(request: ContainerRequest) -> Result<i32, String> {
    let probe = v1::probe(Some(&request)).map_err(|e| format!("MXC policy probe: {}", e.code))?;
    if probe.error.is_some()
        || probe.tier != Some("base-container")
        || !probe.probes.base_container_api_present
        || !probe.probes.base_container_supports_deny_paths
    {
        return Err("terminal requires native Windows PSEC with denied-path support".into());
    }

    // MXC assigns the suspended child to a kill-on-close job before resuming.
    // Keep the job and its security environment alive until the shell exits.
    let mut options = v1::SpawnExtendedOptions::default();
    options.stdio = v1::SpawnStdio::Inherit;
    let mut child = v1::spawn_with_extended_options(request, options).map_err(|e| {
        // SDK diagnostic text can include the command and environment.
        e.native_code.map_or_else(
            || format!("MXC launch: {}", e.code),
            |status| format!("MXC launch: {} ({status})", e.code),
        )
    })?;
    match child
        .wait()
        .map_err(|e| format!("MXC wait: {}", e.kind()))?
    {
        v1::WaitResult::Exited(code) => Ok(code),
        v1::WaitResult::TimedOut => Err("MXC terminal timed out".into()),
    }
}

fn request(
    shell: &Path,
    args: &[String],
    root: &Path,
    scratch: &Path,
    writable: bool,
    cwd: &Path,
) -> Result<ContainerRequest, String> {
    let root = resolve(root)?;
    let scratch = resolve(scratch)?;
    let cwd = resolve(cwd)?;
    let shell = resolve(shell)?;
    if root.starts_with(&scratch) || scratch.starts_with(&root) {
        return Err("MXC requires separate root and scratch directories".into());
    }
    let relative = cwd
        .strip_prefix(&root)
        .map_err(|_| "working directory outside terminal root")?;
    if let Some(first) = relative.components().next()
        && PROTECTED
            .iter()
            .any(|name| first.as_os_str().eq_ignore_ascii_case(name))
    {
        return Err("protected terminal working directory".into());
    }
    let mut fs = FilesystemPolicy {
        readwrite_paths: vec![unicode(&scratch)?],
        denied_paths: PROTECTED
            .into_iter()
            .map(|name| unicode(&root.join(name)))
            .collect::<Result<_, _>>()?,
        clear_policy_on_exit: Some(true),
        ..Default::default()
    };
    if writable {
        fs.readwrite_paths.push(unicode(&root)?);
    } else {
        fs.readonly_paths.push(unicode(&root)?);
    }
    let environment = runtime(&shell, &root, &scratch, &mut fs)?;
    let mut command_parts = vec![unicode(&shell)?];
    command_parts.extend_from_slice(args);
    let command = cmdline::cmdline_from_argv_for_context(
        &command_parts,
        CommandLineContext::WindowsCreateProcess,
    )
    .map_err(|e| e.to_string())?;

    // PowerShell needs Win32k and desktop handles during startup. Preserve
    // restrictions on clipboard, input injection and desktop control.
    let mut config = ProcessContainerConfig::default();
    config.ui.get_or_insert_default().isolation = ProcessContainerUiIsolation::Desktop;
    Ok(ContainerRequest {
        containment: v1::Containment::ProcessContainer(config),
        working_directory: Some(unicode(&cwd)?),
        environment: Some(environment),
        inherit_default_environment: Some(false),
        filesystem: Some(fs),
        network: Some(v1::NetworkPolicy {
            egress: Some(v1::NetworkEgressPolicy {
                default: Some(NetworkAction::Deny),
                ..Default::default()
            }),
            ingress: Some(v1::NetworkIngressPolicy {
                default: Some(NetworkAction::Deny),
                host_loopback: Some(NetworkAction::Deny),
            }),
            ..Default::default()
        }),
        ui: Some(v1::UiPolicy {
            disable: false,
            ..Default::default()
        }),
        ..ContainerRequest::new(command)
    })
}

fn runtime(
    shell: &Path,
    root: &Path,
    scratch: &Path,
    fs: &mut FilesystemPolicy,
) -> Result<Vec<(String, String)>, String> {
    let windows = env::var_os("SystemRoot").ok_or("MXC requires SystemRoot")?;
    let windows = resolve(Path::new(&windows))?;
    let system = windows.join("System32");
    let drive = windows.ancestors().last().ok_or("missing system drive")?;
    let programs: Vec<_> = ["ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(env::var_os)
        .filter_map(|dir| resolve(Path::new(&dir)).ok())
        .collect();
    let installed = |path: &Path| programs.iter().any(|p| path != p && path.starts_with(p));

    // A PATH entry is not by itself authority to read its contents. Only
    // expose installed tool directories, never arbitrary user PATH entries.
    let mut paths = vec![system.clone()];
    let shell_dir = shell.parent().ok_or("missing shell directory")?;
    if installed(shell_dir) || shell_dir.starts_with(&system) {
        paths.push(shell_dir.to_owned());
    } else if !shell.starts_with(root) && !shell.starts_with(scratch) {
        fs.readonly_paths.push(unicode(shell)?);
    }
    for entry in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        if installed(&entry)
            && let Ok(path) = resolve(&entry)
            && installed(&path)
            && !paths.contains(&path)
        {
            paths.push(path);
        }
    }
    let path = env::join_paths(&paths)
        .map_err(|_| "invalid terminal search path")?
        .into_string()
        .map_err(|_| "MXC requires a Unicode search path")?;
    // Windows PowerShell loads framework assemblies outside System32.
    for name in ["Microsoft.NET", "assembly", "WinSxS"] {
        let dir = windows.join(name);
        if dir.is_dir() {
            paths.push(dir);
        }
    }
    for dir in paths {
        if dir.starts_with(root) || dir.starts_with(scratch) {
            continue;
        }
        let dir = unicode(&dir)?;
        if !fs.readonly_paths.contains(&dir) {
            fs.readonly_paths.push(dir);
        }
    }

    // MXC requires SystemRoot and LOCALAPPDATA even for an explicit block.
    // Its default environment and tool discovery would include profile state.
    let mut vars = vec![
        ("SystemRoot".into(), unicode(&windows)?),
        ("windir".into(), unicode(&windows)?),
        (
            "SystemDrive".into(),
            unicode(drive)?.trim_end_matches('\\').into(),
        ),
        ("ComSpec".into(), unicode(&system.join("cmd.exe"))?),
        ("PATH".into(), path),
        ("POWERSHELL_TELEMETRY_OPTOUT".into(), "1".into()),
    ];
    for key in [
        "LOCALAPPDATA",
        "APPDATA",
        "HOME",
        "USERPROFILE",
        "TEMP",
        "TMP",
    ] {
        vars.push((key.into(), unicode(scratch)?));
    }
    for key in [
        "ProgramFiles",
        "ProgramFiles(x86)",
        "PATHEXT",
        "TERM",
        "NO_COLOR",
        "LANG",
    ] {
        if let Ok(value) = env::var(key) {
            vars.push((key.into(), value));
        }
    }
    Ok(vars)
}

fn unicode(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| "MXC requires Unicode paths".into())
}

// Use the same resolved DOS spelling for the policy, command and environment.
fn resolve(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("MXC requires absolute paths".into());
    }
    let path = path.canonicalize().map_err(|e| format!("MXC path: {e}"))?;
    if !matches!(path.components().next(), Some(Component::Prefix(p))
        if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        || path.parent().is_none()
        || path.components().any(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|s| s.ends_with(['.', ' ']))
        })
    {
        return Err("MXC requires unambiguous local paths below a drive root".into());
    }
    let text = unicode(&path)?;
    Ok(PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd() -> PathBuf {
        PathBuf::from(env::var_os("SystemRoot").unwrap()).join(r"System32\cmd.exe")
    }

    #[test]
    fn isolates_both_access_modes() {
        let workspace = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = resolve(workspace.path()).unwrap();
        let scratch = resolve(temp.path()).unwrap();
        for writable in [false, true] {
            let req = request(&cmd(), &[], &root, &scratch, writable, &root).unwrap();
            assert!(matches!(
                req.containment,
                v1::Containment::ProcessContainer(_)
            ));
            let fs = req.filesystem.unwrap();
            assert_eq!(
                fs.readonly_paths.contains(&unicode(&root).unwrap()),
                !writable
            );
            assert_eq!(
                fs.readwrite_paths.contains(&unicode(&root).unwrap()),
                writable
            );
            assert!(fs.readwrite_paths.contains(&unicode(&scratch).unwrap()));
            assert_eq!(fs.readwrite_paths.len(), 1 + usize::from(writable));
            for name in [".git", ".agents", ".codex", ".aws"] {
                assert!(
                    fs.denied_paths
                        .contains(&unicode(&root.join(name)).unwrap())
                );
            }
            let network = req.network.unwrap();
            let ingress = network.ingress.unwrap();
            assert_eq!(network.egress.unwrap().default, Some(NetworkAction::Deny));
            assert_eq!(ingress.default, Some(NetworkAction::Deny));
            assert_eq!(ingress.host_loopback, Some(NetworkAction::Deny));
            assert_eq!(req.inherit_default_environment, Some(false));
            let vars = req.environment.unwrap();
            for name in ["LOCALAPPDATA", "USERPROFILE", "TEMP", "HOME"] {
                assert!(vars.contains(&(name.into(), unicode(&scratch).unwrap())));
            }
        }
    }

    #[test]
    fn rejects_ambiguous_grants_and_outside_cwd() {
        let root = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let root = root.path();
        let scratch = scratch.path();
        assert!(request(&cmd(), &[], root, root, false, root).is_err());
        assert!(request(&cmd(), &[], root, scratch, true, scratch).is_err());
        let protected = root.join(".Git");
        std::fs::create_dir(&protected).unwrap();
        assert!(request(&cmd(), &[], root, scratch, true, &protected).is_err());
        assert!(request(&cmd(), &["a\0b".into()], root, scratch, false, root).is_err());
    }

    #[test]
    #[ignore = "requires Windows with native PSEC and denied paths"]
    fn power_shell_enforces_access_and_returns_exit_code() {
        exercise(&cmd().with_file_name(r"WindowsPowerShell\v1.0\powershell.exe"));
        let modern =
            PathBuf::from(env::var_os("ProgramFiles").unwrap()).join(r"PowerShell\7\pwsh.exe");
        if modern.is_file() {
            exercise(&modern);
        }
    }

    fn exercise(shell: &Path) {
        let workspace = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = workspace.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "protected").unwrap();
        std::fs::write(root.join("input"), "visible").unwrap();
        let args = [
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            r"$ErrorActionPreference = 'Stop'
               if ([IO.File]::ReadAllText('input') -ne 'visible') { exit 1 }
               [IO.File]::WriteAllText([IO.Path]::Combine($env:HOME, 'ok'), 'ok')
               if ((Get-Content -LiteralPath input) -ne 'visible') { exit 3 }
               try { [IO.File]::ReadAllText('.git/config'); exit 2 } catch {}
               try { [IO.Directory]::CreateDirectory('.aws'); exit 4 } catch {}
               try { [IO.File]::WriteAllText('output', 'ok') } catch {}
               exit 42"
                .into(),
        ];
        for writable in [false, true] {
            let req = request(shell, &args, root, temp.path(), writable, root).unwrap();
            assert_eq!(launch(req), Ok(42));
            assert!(temp.path().join("ok").exists());
            assert!(!root.join(".aws").exists());
            assert_eq!(root.join("output").exists(), writable);
        }
    }
}
