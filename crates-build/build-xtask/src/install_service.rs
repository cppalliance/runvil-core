//! Builds `runvil` and `terminal-sandbox`, stages them into the platform
//! install directory, updates `PATH`, and installs or upgrades the user-level
//! background service.

use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

const INSTALL_DIR_ENV: &str = "RUNVIL_INSTALL_DIR";
const CARGO_TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";

const HELP: &str = "\
usage: cargo xtask install-service [OPTIONS]
       cargo service [OPTIONS]

Build `runvil` and `terminal-sandbox` from this checkout, stage them into the
standard platform install directory, update PATH, and install or upgrade the
user-level Runvil background service.

Options:
  --release              Build with the release profile instead of debug
  --force                Pass --force to `runvil service prepare-upgrade`
  --install-dir <DIR>    Override install root (binaries go into <DIR>/bin;
                         a trailing `bin` segment is normalized automatically)
  --no-path              Skip Windows user PATH update or Unix PATH hint
  --no-service           Install binaries only; skip prepare-upgrade and OS
                         service registration
  -h, --help             Show this help message

Environment:
  RUNVIL_INSTALL_DIR     Default install directory when --install-dir is omitted
  CARGO_TARGET_DIR       Cargo target directory used to locate built binaries";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildProfile {
    Debug,
    Release,
}

impl BuildProfile {
    const fn dir_name(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Release => "release",
        }
    }

    const fn is_release(self) -> bool {
        matches!(self, Self::Release)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathAction {
    Update,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceAction {
    Manage,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Options {
    profile: BuildProfile,
    force: bool,
    install_dir: Option<PathBuf>,
    path_action: PathAction,
    service_action: ServiceAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParseOutcome {
    Run(Options),
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    Windows,
    MacOs,
    Linux,
    Other(&'static str),
}

impl Platform {
    fn current() -> Self {
        match env::consts::OS {
            "windows" => Self::Windows,
            "macos" => Self::MacOs,
            "linux" => Self::Linux,
            other => Self::Other(other),
        }
    }

    const fn is_windows(self) -> bool {
        matches!(self, Self::Windows)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallLayout {
    install_root: PathBuf,
    bin_dir: PathBuf,
}

#[derive(Debug)]
struct InstallError {
    exit_code: u8,
    message: String,
}

impl InstallError {
    fn fail(message: impl Into<String>) -> Self {
        Self {
            exit_code: 1,
            message: message.into(),
        }
    }

    fn with_code(exit_code: u8, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            message: message.into(),
        }
    }

    fn io(action: &str, path: &Path, err: &io::Error) -> Self {
        Self::fail(format!("{action} `{}`: {err}", path.display()))
    }
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

pub(super) fn run(root: &Path, args: &[String]) -> ExitCode {
    let options = match parse_args(args) {
        Ok(ParseOutcome::Help) => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Ok(ParseOutcome::Run(opts)) => opts,
        Err(msg) => {
            eprintln!("error: {msg}\n\n{HELP}");
            return ExitCode::from(2);
        }
    };

    match execute(root, &options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("install-service failed: {err}");
            ExitCode::from(err.exit_code)
        }
    }
}

fn parse_args(args: &[String]) -> Result<ParseOutcome, String> {
    let mut opts = Options {
        profile: BuildProfile::Debug,
        force: false,
        install_dir: None,
        path_action: PathAction::Update,
        service_action: ServiceAction::Manage,
    };

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--release" => opts.profile = BuildProfile::Release,
            "--force" => opts.force = true,
            "--no-path" => opts.path_action = PathAction::Skip,
            "--no-service" => opts.service_action = ServiceAction::Skip,
            "--install-dir" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    return Err(String::from("missing directory path after `--install-dir`"));
                };
                if raw.trim().is_empty() {
                    return Err(String::from("`--install-dir` requires a non-empty path"));
                }
                opts.install_dir = Some(PathBuf::from(raw));
            }
            other => {
                if let Some(raw) = other.strip_prefix("--install-dir=") {
                    if raw.trim().is_empty() {
                        return Err(String::from("`--install-dir` requires a non-empty path"));
                    }
                    opts.install_dir = Some(PathBuf::from(raw));
                } else {
                    return Err(format!("unknown argument `{other}`"));
                }
            }
        }
        i += 1;
    }

    Ok(ParseOutcome::Run(opts))
}

fn execute(root: &Path, options: &Options) -> Result<(), InstallError> {
    let platform = Platform::current();
    let layout = resolve_install_layout(options.install_dir.as_deref(), platform)?;

    let target_dir = resolve_target_dir(root, env::var_os(CARGO_TARGET_DIR_ENV).as_deref());
    let sandbox_target = sandbox_target_dir(&target_dir);

    // Build both binaries BEFORE stopping any running daemon or service so a
    // compile error leaves the active installation untouched.
    build_binaries(root, options.profile, &sandbox_target)?;

    let profile_dir = target_dir.join(options.profile.dir_name());
    let sandbox_profile_dir = sandbox_target.join(options.profile.dir_name());
    let runvil_name = bin_name("runvil", platform);
    let sandbox_name = bin_name("terminal-sandbox", platform);

    let runvil_src = profile_dir.join(&runvil_name);
    let sandbox_src = sandbox_profile_dir.join(&sandbox_name);
    ensure_built_binary(&runvil_src)?;
    ensure_built_binary(&sandbox_src)?;

    let staged_runvil = layout.bin_dir.join(&runvil_name);
    let staged_sandbox = layout.bin_dir.join(&sandbox_name);

    let mut upgrade_state =
        if options.service_action == ServiceAction::Manage && staged_runvil.is_file() {
            Some(run_prepare_upgrade(
                &staged_runvil,
                &layout.install_root,
                options.force,
            )?)
        } else {
            None
        };

    let stage_result = (|| -> Result<(), InstallError> {
        stage_replace_file(&runvil_src, &staged_runvil, platform)?;
        stage_replace_file(&sandbox_src, &staged_sandbox, platform)?;

        let runtime_src = profile_dir.join("runvil-runtime");
        if runtime_src.is_dir() {
            let runtime_dst = layout.bin_dir.join("runvil-runtime");
            let copied = copy_dir_atomic(&runtime_src, &runtime_dst, platform)?;
            eprintln!(
                "install-service: synced {copied} runtime file(s) into {}",
                runtime_dst.display()
            );
        }
        Ok(())
    })();

    if let Err(err) = stage_result {
        if let Some(ref mut state) = upgrade_state
            && !best_effort_restore_service(&staged_runvil, state.state_file())
            && state.state_file().is_file()
        {
            let preserved = state.preserve();
            return Err(InstallError::with_code(
                err.exit_code,
                format!(
                    "{err}\nupgrade state preserved at `{}`; restore the service with `{}` service finish-upgrade --state-file \"{}\"",
                    preserved.display(),
                    staged_runvil.display(),
                    preserved.display()
                ),
            ));
        }
        return Err(err);
    }

    if options.service_action == ServiceAction::Skip {
        if options.path_action == PathAction::Update {
            configure_path(&layout.bin_dir, platform)?;
        }
        println!(
            "installed binaries to {} (--no-service: skipped OS service registration)",
            layout.bin_dir.display()
        );
        return Ok(());
    }

    finish_or_install_service(&staged_runvil, upgrade_state.as_mut())?;
    if options.path_action == PathAction::Update {
        configure_path(&layout.bin_dir, platform)?;
    }
    let summary = query_service_summary(&staged_runvil)?;
    println!("{summary}");
    Ok(())
}

fn bin_name(base: &str, platform: Platform) -> String {
    if platform.is_windows() {
        format!("{base}.exe")
    } else {
        base.to_owned()
    }
}

fn resolve_install_layout(
    cli_dir: Option<&Path>,
    platform: Platform,
) -> Result<InstallLayout, InstallError> {
    let env_dir = env::var_os(INSTALL_DIR_ENV);
    let local_app_data = env::var_os("LOCALAPPDATA");
    let home = env::var_os("HOME");
    let layout = resolve_install_layout_with(
        cli_dir,
        env_dir.as_deref(),
        platform,
        local_app_data.as_deref(),
        home.as_deref(),
    )?;

    if layout.install_root.is_absolute() {
        return Ok(layout);
    }

    let cwd = env::current_dir()
        .map_err(|err| InstallError::fail(format!("read current working directory: {err}")))?;
    Ok(normalize_install_layout(
        cwd.join(&layout.bin_dir),
        platform,
    ))
}

fn resolve_install_layout_with(
    cli_dir: Option<&Path>,
    env_dir: Option<&OsStr>,
    platform: Platform,
    local_app_data: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<InstallLayout, InstallError> {
    let raw = if let Some(dir) = cli_dir {
        dir.to_path_buf()
    } else if let Some(dir) = non_empty_env_path(env_dir) {
        dir
    } else {
        default_install_root(platform, local_app_data, home)?
    };
    Ok(normalize_install_layout(raw, platform))
}

fn default_install_root(
    platform: Platform,
    local_app_data: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, InstallError> {
    match platform {
        Platform::Windows => {
            let base = non_empty_env_path(local_app_data).ok_or_else(|| {
                InstallError::fail("LOCALAPPDATA is not set; pass --install-dir <DIR>")
            })?;
            Ok(base.join("Programs").join("Runvil"))
        }
        Platform::MacOs => {
            let base = non_empty_env_path(home)
                .ok_or_else(|| InstallError::fail("HOME is not set; pass --install-dir <DIR>"))?;
            Ok(base.join("Applications").join("Runvil"))
        }
        Platform::Linux => {
            let base = non_empty_env_path(home)
                .ok_or_else(|| InstallError::fail("HOME is not set; pass --install-dir <DIR>"))?;
            Ok(base.join(".local").join("share").join("runvil"))
        }
        Platform::Other(os) => Err(InstallError::fail(format!(
            "unsupported platform `{os}` for default install directory; pass --install-dir <DIR>"
        ))),
    }
}

fn normalize_install_layout(raw: PathBuf, platform: Platform) -> InstallLayout {
    let ends_with_bin = raw.file_name().and_then(OsStr::to_str).is_some_and(|name| {
        if platform.is_windows() {
            name.eq_ignore_ascii_case("bin")
        } else {
            name == "bin"
        }
    });
    if ends_with_bin
        && let Some(parent) = raw.parent()
        && !parent.as_os_str().is_empty()
    {
        let install_root = parent.to_path_buf();
        let bin_dir = install_root.join("bin");
        return InstallLayout {
            install_root,
            bin_dir,
        };
    }

    let bin_dir = raw.join("bin");
    InstallLayout {
        install_root: raw,
        bin_dir,
    }
}

fn non_empty_env_path(raw: Option<&OsStr>) -> Option<PathBuf> {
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

fn resolve_target_dir(root: &Path, cargo_target_dir: Option<&OsStr>) -> PathBuf {
    match non_empty_env_path(cargo_target_dir) {
        Some(path) if path.is_absolute() => path,
        Some(path) => root.join(path),
        None => root.join("target"),
    }
}

fn sandbox_target_dir(target_dir: &Path) -> PathBuf {
    target_dir.join("terminal-sandbox")
}

fn build_binaries(
    root: &Path,
    profile: BuildProfile,
    sandbox_target: &Path,
) -> Result<(), InstallError> {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let agent_manifest = root.join("crates-apps").join("agent").join("Cargo.toml");
    let terminal_manifest = root
        .join("crates-plugins")
        .join("terminal")
        .join("Cargo.toml");

    run_cargo_build(
        &cargo,
        root,
        &agent_manifest,
        "runvil-agent",
        "runvil",
        profile,
        None,
    )?;
    // Keep terminal-sandbox in its own subdirectory under target/ so its
    // standalone workspace build cannot overwrite the unhashed
    // libplugin_terminal.rlib linked by agent-host.
    run_cargo_build(
        &cargo,
        root,
        &terminal_manifest,
        "plugin-terminal",
        "terminal-sandbox",
        profile,
        Some(sandbox_target),
    )?;
    Ok(())
}

fn run_cargo_build(
    cargo: &OsStr,
    root: &Path,
    manifest: &Path,
    package: &str,
    bin: &str,
    profile: BuildProfile,
    target_dir_override: Option<&Path>,
) -> Result<(), InstallError> {
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root)
        .arg("build")
        .arg("--manifest-path")
        .arg(manifest)
        .arg("-p")
        .arg(package)
        .arg("--bin")
        .arg(bin);
    if let Some(target_dir) = target_dir_override {
        cmd.arg("--target-dir").arg(target_dir);
    }
    if profile.is_release() {
        cmd.arg("--release");
    }

    eprintln!("install-service: building `{bin}` ({})", profile.dir_name());
    let status = cmd
        .status()
        .map_err(|err| InstallError::fail(format!("spawn cargo build for `{bin}`: {err}")))?;
    if !status.success() {
        return Err(InstallError::fail(format!(
            "cargo build for `{bin}` exited with {status}"
        )));
    }
    Ok(())
}

fn ensure_built_binary(path: &Path) -> Result<(), InstallError> {
    if path.is_file() {
        return Ok(());
    }
    Err(InstallError::fail(format!(
        "expected built binary at `{}` was not found after cargo build",
        path.display()
    )))
}

/// Private per-invocation temporary directory holding the upgrade state JSON.
///
/// Created atomically with owner-only permissions (`0700`) on Unix so no
/// pre-existing symlink or recycled-PID file in the shared temp directory can
/// interfere. Removed automatically when dropped unless [`Self::preserve`] is
/// called so a failed `finish-upgrade` can be retried manually.
#[derive(Debug)]
struct UpgradeStateTemp {
    dir: PathBuf,
    state_file: PathBuf,
    preserve_on_drop: bool,
}

impl UpgradeStateTemp {
    fn create() -> Result<Self, InstallError> {
        Self::create_in(&env::temp_dir())
    }

    fn create_in(base: &Path) -> Result<Self, InstallError> {
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |dur| dur.as_nanos());

        for _ in 0..64 {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("runvil-install-service-{pid}-{nanos}-{seq}"));
            match create_private_dir(&dir) {
                Ok(()) => {
                    let state_file = dir.join("upgrade-state.json");
                    return Ok(Self {
                        dir,
                        state_file,
                        preserve_on_drop: false,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(InstallError::io(
                        "create temporary state directory",
                        &dir,
                        &err,
                    ));
                }
            }
        }

        Err(InstallError::fail(format!(
            "exhausted unique temporary directories under `{}`",
            base.display()
        )))
    }

    fn state_file(&self) -> &Path {
        &self.state_file
    }

    fn preserve(&mut self) -> &Path {
        self.preserve_on_drop = true;
        &self.state_file
    }
}

impl Drop for UpgradeStateTemp {
    fn drop(&mut self) {
        if !self.preserve_on_drop {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        builder.create(dir)
    }
    #[cfg(not(unix))]
    {
        DirBuilder::new().create(dir)
    }
}

/// Attempts to restore a previously installed service after a staging failure.
///
/// Returns `true` when no restoration was required (`was_installed == false`)
/// or when `finish-upgrade` succeeded; returns `false` when restoration failed
/// and the caller should preserve the state file for manual recovery.
fn best_effort_restore_service(runvil_bin: &Path, state_file: &Path) -> bool {
    if !state_file.is_file() {
        return true;
    }
    let Ok(was_installed) = read_was_installed(state_file) else {
        return false;
    };
    if !was_installed {
        return true;
    }
    if !runvil_bin.is_file() {
        return false;
    }
    eprintln!(
        "install-service: staging failed; attempting best-effort service restoration via `{}`",
        runvil_bin.display()
    );
    Command::new(runvil_bin)
        .args(["service", "finish-upgrade", "--state-file"])
        .arg(state_file)
        .output()
        .is_ok_and(|out| out.status.success())
}

fn run_prepare_upgrade(
    existing_runvil: &Path,
    install_root: &Path,
    force: bool,
) -> Result<UpgradeStateTemp, InstallError> {
    let state_temp = UpgradeStateTemp::create()?;
    let mut cmd = Command::new(existing_runvil);
    cmd.arg("service")
        .arg("prepare-upgrade")
        .arg("--install-dir")
        .arg(install_root)
        .arg("--state-file")
        .arg(state_temp.state_file());
    if force {
        cmd.arg("--force");
    }

    eprintln!(
        "install-service: running `{}` service prepare-upgrade",
        existing_runvil.display()
    );
    let output = cmd.output().map_err(|err| {
        InstallError::fail(format!(
            "spawn `{}` service prepare-upgrade: {err}",
            existing_runvil.display()
        ))
    })?;

    if output.status.success() {
        return Ok(state_temp);
    }

    let detail = combined_output(&output);
    match output.status.code() {
        Some(3) => Err(InstallError::with_code(
            3,
            format_actionable_error(
                "daemon has active jobs in flight; wait for them to finish or rerun with `--force`",
                &detail,
            ),
        )),
        Some(4) => Err(InstallError::with_code(
            4,
            format_actionable_error(
                &format!(
                    "Runvil GUI applications are running in `{}`; close them or rerun with `--force`",
                    install_root.display()
                ),
                &detail,
            ),
        )),
        _ => Err(InstallError::fail(format_actionable_error(
            &format!(
                "`{}` service prepare-upgrade exited with {}",
                existing_runvil.display(),
                output.status
            ),
            &detail,
        ))),
    }
}

fn stage_replace_file(src: &Path, dst: &Path, platform: Platform) -> Result<(), InstallError> {
    let parent = dst.parent().ok_or_else(|| {
        InstallError::fail(format!("target path `{}` has no parent", dst.display()))
    })?;
    fs::create_dir_all(parent)
        .map_err(|err| InstallError::io("create install directory", parent, &err))?;

    let file_name = dst
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("runvil-artifact");
    let tmp = write_staged_temp(src, parent, file_name)?;

    if let Err(err) = replace_staged_file(&tmp, dst, parent, file_name, platform) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn write_staged_temp(src: &Path, parent: &Path, file_name: &str) -> Result<PathBuf, InstallError> {
    let pid = std::process::id();
    let src_meta =
        fs::metadata(src).map_err(|err| InstallError::io("stat built artifact", src, &err))?;

    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(mut writer) => {
                let copy_result = (|| -> Result<(), InstallError> {
                    let mut reader = File::open(src)
                        .map_err(|err| InstallError::io("open built artifact", src, &err))?;
                    io::copy(&mut reader, &mut writer)
                        .map_err(|err| InstallError::io("stage artifact", &tmp, &err))?;
                    writer
                        .sync_all()
                        .map_err(|err| InstallError::io("sync staged artifact", &tmp, &err))?;
                    Ok(())
                })();
                drop(writer);
                if let Err(err) = copy_result {
                    let _ = fs::remove_file(&tmp);
                    return Err(err);
                }
                if let Err(err) = fs::set_permissions(&tmp, src_meta.permissions()) {
                    let _ = fs::remove_file(&tmp);
                    return Err(InstallError::io(
                        "set permissions on staged artifact",
                        &tmp,
                        &err,
                    ));
                }
                return Ok(tmp);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(InstallError::io("create staged file", &tmp, &err)),
        }
    }

    Err(InstallError::fail(format!(
        "exhausted unique temporary filenames while staging `{file_name}` in `{}`",
        parent.display()
    )))
}

fn replace_staged_file(
    tmp: &Path,
    dst: &Path,
    parent: &Path,
    file_name: &str,
    platform: Platform,
) -> Result<(), InstallError> {
    match fs::rename(tmp, dst) {
        Ok(()) => Ok(()),
        Err(err) if platform.is_windows() && is_windows_locked_error(&err) && dst.exists() => {
            replace_locked_target_via_old(tmp, dst, parent, file_name)
        }
        Err(err) => Err(InstallError::io("replace installed file", dst, &err)),
    }
}

fn is_windows_locked_error(err: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(
            err.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        )
}

fn replace_locked_target_via_old(
    tmp: &Path,
    dst: &Path,
    parent: &Path,
    file_name: &str,
) -> Result<(), InstallError> {
    let old_path = unique_old_path(parent, file_name);
    fs::rename(dst, &old_path)
        .map_err(|err| InstallError::io("move locked target aside", dst, &err))?;

    if let Err(err) = fs::rename(tmp, dst) {
        let _ = fs::rename(&old_path, dst);
        return Err(InstallError::io(
            "move staged artifact into place after moving old target aside",
            dst,
            &err,
        ));
    }

    // Best-effort cleanup: if the displaced executable is still running,
    // Windows keeps the `.old` file until the next `prepare-upgrade` sweep.
    let _ = fs::remove_file(&old_path);
    Ok(())
}

fn unique_old_path(parent: &Path, file_name: &str) -> PathBuf {
    let pid = std::process::id();
    let candidate = parent.join(format!("{file_name}.{pid}.old"));
    if !candidate.exists() {
        return candidate;
    }
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    parent.join(format!("{file_name}.{pid}.{seq}.old"))
}

fn copy_dir_atomic(
    src_dir: &Path,
    dst_dir: &Path,
    platform: Platform,
) -> Result<usize, InstallError> {
    fs::create_dir_all(dst_dir)
        .map_err(|err| InstallError::io("create runtime directory", dst_dir, &err))?;
    let entries = fs::read_dir(src_dir)
        .map_err(|err| InstallError::io("read runtime directory", src_dir, &err))?;

    let mut seen_names = BTreeSet::new();
    let mut copied = 0_usize;
    for entry in entries {
        let entry =
            entry.map_err(|err| InstallError::io("read runtime directory entry", src_dir, &err))?;
        let name = entry.file_name();
        let src_path = entry.path();
        let dst_path = dst_dir.join(&name);
        let file_type = entry
            .file_type()
            .map_err(|err| InstallError::io("inspect runtime entry", &src_path, &err))?;
        if file_type.is_dir() {
            seen_names.insert(name);
            copied += copy_dir_atomic(&src_path, &dst_path, platform)?;
        } else if file_type.is_file() {
            seen_names.insert(name);
            stage_replace_file(&src_path, &dst_path, platform)?;
            copied += 1;
        }
    }

    // Best-effort prune of stale files or subdirectories removed from the
    // source runtime tree; locked Windows files are ignored until the next
    // upgrade sweep.
    if let Ok(dst_entries) = fs::read_dir(dst_dir) {
        for entry in dst_entries.flatten() {
            if seen_names.contains(&entry.file_name()) {
                continue;
            }
            let stale = entry.path();
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                let _ = fs::remove_dir_all(&stale);
            } else {
                let _ = fs::remove_file(&stale);
            }
        }
    }
    Ok(copied)
}

fn configure_path(bin_dir: &Path, platform: Platform) -> Result<(), InstallError> {
    if platform.is_windows() {
        update_windows_user_path(bin_dir)
    } else {
        let path_var = env::var_os("PATH");
        if !path_contains_dir(path_var.as_deref(), bin_dir, platform) {
            println!(
                "hint: add to PATH: export PATH=\"{}:$PATH\"",
                bin_dir.display()
            );
        }
        Ok(())
    }
}

fn windows_path_update_script(bin_dir: &Path) -> String {
    let escaped = bin_dir.to_string_lossy().replace('\'', "''");
    format!(
        "$ErrorActionPreference = 'Stop'; \
         $d = '{escaped}'; \
         $k = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment'); \
         $v = $k.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames); \
         $kind = if ($v) {{ $k.GetValueKind('Path') }} else {{ [Microsoft.Win32.RegistryValueKind]::ExpandString }}; \
         $parts = @($v -split ';' | Where-Object {{ $_ -ne '' }}); \
         $norm = $d.TrimEnd('\\'); \
         if (-not ($parts | Where-Object {{ $_.TrimEnd('\\') -ieq $norm }})) {{ \
             $parts += $d; \
             $k.SetValue('Path', ($parts -join ';'), $kind); \
             $k.Close(); \
             $WM_SETTINGCHANGE = 0x001a; \
             $sig = '[DllImport(\"user32.dll\", SetLastError=true, CharSet=CharSet.Auto)] public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);'; \
             $u = Add-Type -MemberDefinition $sig -Name 'Win32PathBroadcast' -Namespace 'Runvil' -PassThru; \
             $r = [UIntPtr]::Zero; \
             [void]$u::SendMessageTimeout([IntPtr]0xffff, $WM_SETTINGCHANGE, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$r) \
         }} else {{ \
             $k.Close() \
         }}"
    )
}

fn update_windows_user_path(bin_dir: &Path) -> Result<(), InstallError> {
    let script = windows_path_update_script(bin_dir);
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .output()
        .map_err(|err| {
            InstallError::fail(format!(
                "spawn powershell.exe to update user PATH (pass `--no-path` to skip): {err}"
            ))
        })?;
    if !output.status.success() {
        let detail = combined_output(&output);
        return Err(InstallError::fail(format_actionable_error(
            &format!(
                "updating HKCU\\Environment\\Path exited with {} (pass `--no-path` to skip)",
                output.status
            ),
            &detail,
        )));
    }
    Ok(())
}

fn path_contains_dir(path_var: Option<&OsStr>, target: &Path, platform: Platform) -> bool {
    let Some(raw) = path_var else {
        return false;
    };
    let target_norm = normalize_path_for_compare(target, platform);
    env::split_paths(raw).any(|entry| {
        !entry.as_os_str().is_empty() && normalize_path_for_compare(&entry, platform) == target_norm
    })
}

fn normalize_path_for_compare(path: &Path, platform: Platform) -> String {
    let text = path.to_string_lossy();
    let trimmed = text.trim_end_matches(['/', '\\']);
    if platform.is_windows() {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_owned()
    }
}

fn finish_or_install_service(
    staged_runvil: &Path,
    upgrade_state: Option<&mut UpgradeStateTemp>,
) -> Result<(), InstallError> {
    if let Some(state_temp) = upgrade_state {
        let state_file = state_temp.state_file().to_path_buf();
        let was_installed = read_was_installed(&state_file)?;
        if was_installed {
            let output = Command::new(staged_runvil)
                .args(["service", "finish-upgrade", "--state-file"])
                .arg(&state_file)
                .output()
                .map_err(|err| {
                    let preserved = state_temp.preserve();
                    InstallError::fail(format!(
                        "spawn `{}` service finish-upgrade: {err}\nupgrade state preserved at `{}`; recover with `{}` service finish-upgrade --state-file \"{}\"",
                        staged_runvil.display(),
                        preserved.display(),
                        staged_runvil.display(),
                        preserved.display()
                    ))
                })?;
            if !output.status.success() {
                let preserved = state_temp.preserve();
                let detail = combined_output(&output);
                return Err(InstallError::fail(format_actionable_error(
                    &format!(
                        "`{}` service finish-upgrade exited with {}; upgrade state preserved at `{}` (recover with `{}` service finish-upgrade --state-file \"{}\", or rerun with `--no-service` to install binaries only)",
                        staged_runvil.display(),
                        output.status,
                        preserved.display(),
                        staged_runvil.display(),
                        preserved.display()
                    ),
                    &detail,
                )));
            }
            return Ok(());
        }

        if let Err(err) = fs::remove_file(&state_file)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(InstallError::io(
                "remove upgrade state file",
                &state_file,
                &err,
            ));
        }
    }

    let output = Command::new(staged_runvil)
        .args(["service", "install"])
        .output()
        .map_err(|err| {
            InstallError::fail(format!(
                "spawn `{}` service install: {err}",
                staged_runvil.display()
            ))
        })?;
    if !output.status.success() {
        let detail = combined_output(&output);
        return Err(InstallError::fail(format_actionable_error(
            &format!(
                "`{}` service install exited with {}; on headless hosts without a user service manager (such as systemd --user), rerun with `--no-service`",
                staged_runvil.display(),
                output.status
            ),
            &detail,
        )));
    }
    Ok(())
}

fn read_was_installed(state_file: &Path) -> Result<bool, InstallError> {
    let raw = fs::read_to_string(state_file)
        .map_err(|err| InstallError::io("read upgrade state file", state_file, &err))?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|err| {
        InstallError::fail(format!(
            "parse upgrade state file `{}`: {err}",
            state_file.display()
        ))
    })?;
    parsed
        .get("was_installed")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            InstallError::fail(format!(
                "upgrade state file `{}` is missing boolean field `was_installed`",
                state_file.display()
            ))
        })
}

fn query_service_summary(staged_runvil: &Path) -> Result<String, InstallError> {
    let output = Command::new(staged_runvil)
        .args(["service", "status", "--json"])
        .output()
        .map_err(|err| {
            InstallError::fail(format!(
                "spawn `{}` service status --json: {err}",
                staged_runvil.display()
            ))
        })?;
    if !output.status.success() {
        let detail = combined_output(&output);
        return Err(InstallError::fail(format_actionable_error(
            &format!(
                "`{}` service status --json exited with {}",
                staged_runvil.display(),
                output.status
            ),
            &detail,
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    format_status_summary(staged_runvil, &stdout)
}

fn format_status_summary(staged_runvil: &Path, status_json: &str) -> Result<String, InstallError> {
    let parsed: Value = serde_json::from_str(status_json)
        .map_err(|err| InstallError::fail(format!("parse `service status --json`: {err}")))?;
    let installed = parsed
        .get("installed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let daemon = parsed.get("daemon").and_then(Value::as_object);
    let port = daemon
        .and_then(|obj| obj.get("port"))
        .and_then(Value::as_u64);
    let pid = daemon
        .and_then(|obj| obj.get("pid"))
        .and_then(Value::as_u64);

    if let (Some(port), Some(pid)) = (port, pid) {
        return Ok(format!(
            "service ready: {} (port {port}, pid {pid})",
            staged_runvil.display()
        ));
    }
    if installed {
        if let Some(mcp_url) = parsed.get("mcp_url").and_then(Value::as_str) {
            return Ok(format!(
                "service installed (not running): {} ({mcp_url})",
                staged_runvil.display()
            ));
        }
        return Ok(format!(
            "service installed (not running): {}",
            staged_runvil.display()
        ));
    }
    Ok(format!(
        "service not installed: {}",
        staged_runvil.display()
    ))
}

fn combined_output(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    match (stderr.trim().is_empty(), stdout.trim().is_empty()) {
        (false, false) => format!("{}\n{}", stderr.trim(), stdout.trim()),
        (false, true) => stderr.trim().to_owned(),
        (true, false) => stdout.trim().to_owned(),
        (true, true) => String::new(),
    }
}

fn format_actionable_error(headline: &str, detail: &str) -> String {
    if detail.is_empty() {
        headline.to_owned()
    } else {
        format!("{headline}\n{detail}")
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parse_args_accepts_all_supported_flags_and_help() {
        assert_eq!(
            parse_args(&[]),
            Ok(ParseOutcome::Run(Options {
                profile: BuildProfile::Debug,
                force: false,
                install_dir: None,
                path_action: PathAction::Update,
                service_action: ServiceAction::Manage,
            }))
        );

        assert_eq!(
            parse_args(&strings(&[
                "--release",
                "--force",
                "--install-dir",
                "custom-root",
                "--no-path",
                "--no-service",
            ])),
            Ok(ParseOutcome::Run(Options {
                profile: BuildProfile::Release,
                force: true,
                install_dir: Some(PathBuf::from("custom-root")),
                path_action: PathAction::Skip,
                service_action: ServiceAction::Skip,
            }))
        );

        assert_eq!(
            parse_args(&strings(&["--install-dir=alt-root/bin"])),
            Ok(ParseOutcome::Run(Options {
                profile: BuildProfile::Debug,
                force: false,
                install_dir: Some(PathBuf::from("alt-root/bin")),
                path_action: PathAction::Update,
                service_action: ServiceAction::Manage,
            }))
        );

        assert_eq!(parse_args(&strings(&["-h"])), Ok(ParseOutcome::Help));
        assert_eq!(parse_args(&strings(&["--help"])), Ok(ParseOutcome::Help));
    }

    #[test]
    fn parse_args_rejects_unknown_flags_and_missing_values() {
        assert!(parse_args(&strings(&["--bogus"])).is_err());
        assert!(parse_args(&strings(&["positional"])).is_err());
        assert!(parse_args(&strings(&["--install-dir"])).is_err());
        assert!(parse_args(&strings(&["--install-dir", "   "])).is_err());
        assert!(parse_args(&strings(&["--install-dir="])).is_err());

        assert_eq!(
            run(Path::new("."), &strings(&["--unknown"])),
            ExitCode::from(2)
        );
    }

    #[test]
    fn resolves_platform_default_install_roots_and_normalizes_bin() {
        let win = resolve_install_layout_with(
            None,
            None,
            Platform::Windows,
            Some(OsStr::new(r"C:\Users\dev\AppData\Local")),
            None,
        )
        .expect("windows default");
        assert_eq!(
            win.install_root,
            PathBuf::from(r"C:\Users\dev\AppData\Local")
                .join("Programs")
                .join("Runvil")
        );
        assert_eq!(win.bin_dir, win.install_root.join("bin"));

        let mac = resolve_install_layout_with(
            None,
            None,
            Platform::MacOs,
            None,
            Some(OsStr::new("/Users/dev")),
        )
        .expect("macos default");
        assert_eq!(
            mac.install_root,
            PathBuf::from("/Users/dev")
                .join("Applications")
                .join("Runvil")
        );
        assert_eq!(mac.bin_dir, mac.install_root.join("bin"));

        let linux = resolve_install_layout_with(
            None,
            None,
            Platform::Linux,
            None,
            Some(OsStr::new("/home/dev")),
        )
        .expect("linux default");
        assert_eq!(
            linux.install_root,
            PathBuf::from("/home/dev")
                .join(".local")
                .join("share")
                .join("runvil")
        );
        assert_eq!(linux.bin_dir, linux.install_root.join("bin"));

        // Env override wins over platform default and normalizes a trailing `bin`.
        let env_bin = resolve_install_layout_with(
            None,
            Some(OsStr::new("/opt/runvil/bin")),
            Platform::Linux,
            None,
            Some(OsStr::new("/home/dev")),
        )
        .expect("env override");
        assert_eq!(env_bin.install_root, PathBuf::from("/opt/runvil"));
        assert_eq!(env_bin.bin_dir, PathBuf::from("/opt/runvil").join("bin"));

        // CLI flag wins over env override.
        let cli_wins = resolve_install_layout_with(
            Some(Path::new("/srv/custom/bin")),
            Some(OsStr::new("/opt/runvil")),
            Platform::Linux,
            None,
            Some(OsStr::new("/home/dev")),
        )
        .expect("cli override");
        assert_eq!(cli_wins.install_root, PathBuf::from("/srv/custom"));
        assert_eq!(cli_wins.bin_dir, PathBuf::from("/srv/custom").join("bin"));

        // Blank env falls through to platform default.
        let blank_env = resolve_install_layout_with(
            None,
            Some(OsStr::new("   ")),
            Platform::Linux,
            None,
            Some(OsStr::new("/home/dev")),
        )
        .expect("blank env falls through");
        assert_eq!(blank_env, linux);

        // Missing LOCALAPPDATA/HOME without override returns an error.
        assert!(resolve_install_layout_with(None, None, Platform::Windows, None, None).is_err());
        assert!(resolve_install_layout_with(None, None, Platform::Linux, None, None).is_err());
    }

    #[test]
    fn stages_and_replaces_binaries_and_runtime_atomically() {
        let dir = TempDir::new().expect("tempdir");
        let build_dir = dir.path().join("target").join("debug");
        let runtime_src = build_dir.join("runvil-runtime");
        fs::create_dir_all(&runtime_src).expect("runtime src");

        let bin_dir = dir.path().join("install").join("bin");
        let platform = Platform::current();

        let src_v1 = build_dir.join("runvil-v1");
        let src_v2 = build_dir.join("runvil-v2");
        fs::write(&src_v1, b"binary-v1").expect("write v1");
        fs::write(&src_v2, b"binary-v2-updated").expect("write v2");
        fs::write(runtime_src.join("onnxruntime.so"), b"ort-v1").expect("write ort");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&src_v1, fs::Permissions::from_mode(0o755)).expect("chmod v1");
            fs::set_permissions(&src_v2, fs::Permissions::from_mode(0o755)).expect("chmod v2");
        }

        let dst = bin_dir.join("runvil");
        stage_replace_file(&src_v1, &dst, platform).expect("initial stage");
        assert_eq!(fs::read(&dst).expect("read v1"), b"binary-v1");

        // Second replacement atomically overwrites the first without leaving temp files.
        stage_replace_file(&src_v2, &dst, platform).expect("second stage");
        assert_eq!(fs::read(&dst).expect("read v2"), b"binary-v2-updated");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&dst).expect("meta").permissions().mode();
            assert_ne!(mode & 0o111, 0, "executable bit should be preserved");
        }

        let remaining_temps: Vec<_> = fs::read_dir(&bin_dir)
            .expect("read bin_dir")
            .flatten()
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == OsStr::new("tmp"))
            })
            .collect();
        assert!(
            remaining_temps.is_empty(),
            "temp files leaked: {remaining_temps:?}"
        );

        // Locked-target fallback replaces dst via a sibling `.old` rename.
        let src_v3 = build_dir.join("runvil-v3");
        fs::write(&src_v3, b"binary-v3").expect("write v3");
        let tmp_v3 = write_staged_temp(&src_v3, &bin_dir, "runvil").expect("write tmp v3");
        replace_locked_target_via_old(&tmp_v3, &dst, &bin_dir, "runvil")
            .expect("locked target fallback");
        assert_eq!(fs::read(&dst).expect("read v3"), b"binary-v3");

        // Sibling `runvil-runtime/` directory copies recursively via atomic staging
        // and prunes obsolete files removed from the source tree.
        let runtime_dst = bin_dir.join("runvil-runtime");
        fs::create_dir_all(&runtime_dst).expect("runtime dst");
        let stale_lib = runtime_dst.join("obsolete-old.so");
        fs::write(&stale_lib, b"stale").expect("write stale lib");
        let copied = copy_dir_atomic(&runtime_src, &runtime_dst, platform).expect("copy runtime");
        assert_eq!(copied, 1);
        assert_eq!(
            fs::read(runtime_dst.join("onnxruntime.so")).expect("read ort"),
            b"ort-v1"
        );
        assert!(!stale_lib.exists(), "obsolete runtime file must be pruned");
    }

    #[test]
    fn upgrade_state_temp_creates_private_dir_and_cleans_up_on_drop() {
        let base = TempDir::new().expect("tempdir");
        let state_dir;
        {
            let temp = UpgradeStateTemp::create_in(base.path()).expect("create temp");
            state_dir = temp.dir.clone();
            assert!(state_dir.is_dir());
            assert_eq!(temp.state_file(), state_dir.join("upgrade-state.json"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = fs::metadata(&state_dir)
                    .expect("stat state dir")
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o077, 0, "temp dir must be owner-only");
            }
            fs::write(temp.state_file(), b"{}").expect("write state");
        }
        assert!(
            !state_dir.exists(),
            "temporary upgrade state directory must be removed on drop"
        );

        let preserved_path;
        {
            let mut temp = UpgradeStateTemp::create_in(base.path()).expect("create preserved temp");
            fs::write(temp.state_file(), b"{\"was_installed\":true}").expect("write preserved");
            preserved_path = temp.preserve().to_path_buf();
        }
        assert!(
            preserved_path.is_file(),
            "preserved upgrade state file must remain on disk after drop"
        );
    }

    #[test]
    fn windows_path_script_escapes_quotes_and_broadcasts_setting_change() {
        let script = windows_path_update_script(Path::new(r"C:\Users\O'Brien\Programs\Runvil\bin"));
        assert!(
            script.contains(r"C:\Users\O''Brien\Programs\Runvil\bin"),
            "{script}"
        );
        assert!(script.contains("WM_SETTINGCHANGE"), "{script}");
        assert!(script.contains("DoNotExpandEnvironmentNames"), "{script}");
    }

    #[test]
    fn path_contains_dir_matches_with_or_without_trailing_slash() {
        let joined = env::join_paths([Path::new("/usr/bin"), Path::new("/opt/runvil/bin/")])
            .expect("join paths");
        assert!(path_contains_dir(
            Some(joined.as_os_str()),
            Path::new("/opt/runvil/bin"),
            Platform::Linux
        ));
        assert!(!path_contains_dir(
            Some(joined.as_os_str()),
            Path::new("/opt/other/bin"),
            Platform::Linux
        ));
    }

    #[test]
    fn formats_status_summary_and_reads_upgrade_state() {
        let staged = Path::new("/opt/runvil/bin/runvil");
        let summary = format_status_summary(
            staged,
            r#"{"installed":true,"platform":"linux","service_name":"runvil-agent.service","daemon":{"port":8190,"pid":4242,"token":"x","version":"0.3.0","build_id":"b","started_at":"t"},"mcp_url":"http://127.0.0.1:8190/mcp"}"#,
        )
        .expect("format summary");
        assert_eq!(
            summary,
            "service ready: /opt/runvil/bin/runvil (port 8190, pid 4242)"
        );

        let stopped = format_status_summary(
            staged,
            r#"{"installed":true,"platform":"linux","service_name":"runvil-agent.service","daemon":null,"mcp_url":"http://127.0.0.1:8190/mcp"}"#,
        )
        .expect("format stopped summary");
        assert_eq!(
            stopped,
            "service installed (not running): /opt/runvil/bin/runvil (http://127.0.0.1:8190/mcp)"
        );

        let uninstalled = format_status_summary(
            staged,
            r#"{"installed":false,"platform":"linux","service_name":"runvil-agent.service","daemon":null,"mcp_url":"http://127.0.0.1:8190/mcp"}"#,
        )
        .expect("format uninstalled summary");
        assert_eq!(uninstalled, "service not installed: /opt/runvil/bin/runvil");

        let dir = TempDir::new().expect("tempdir");
        let state_path = dir.path().join("state.json");
        fs::write(
            &state_path,
            r#"{"was_installed":true,"was_running":true,"port":8190}"#,
        )
        .expect("write state");
        assert!(read_was_installed(&state_path).expect("read true"));

        fs::write(
            &state_path,
            r#"{"was_installed":false,"was_running":false,"port":8190}"#,
        )
        .expect("write false state");
        assert!(!read_was_installed(&state_path).expect("read false"));
    }
}
