//! Prepares the filesystem grant and private scratch space for one terminal.

use std::fs;
use std::path::{Component, Path, PathBuf};

use runvil_plugin_sdk::sys;
use serde::Deserialize;
use tempfile::TempDir;
use tokio::runtime::Handle;

/// Keeps the terminal's temporary files alive until the session ends.
#[derive(Debug)]
#[must_use]
pub(crate) struct Workspace {
    /// Directory exposed to the sandbox under the root grant.
    pub(crate) root: PathBuf,
    /// Private writable directory outside the root grant.
    pub(crate) scratch: PathBuf,
    /// Existing launch directory within the root.
    pub(crate) cwd: PathBuf,
    /// Whether the sandbox may grant writes to the root.
    pub(crate) writable: bool,
    _storage: TempDir,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Grant {
    pub(crate) root: PathBuf,
    pub(crate) writable: bool,
}

/// The CLI can explicitly grant a read-only directory for its process.
/// A call-specific Host grant takes precedence, including when invalid.
pub(crate) fn scope(resources: &str) -> Result<Grant, String> {
    resolve(
        resources,
        std::env::var_os("RUNVIL_TERMINAL_ROOT").map(PathBuf::from),
    )
}

fn resolve(resources: &str, configured: Option<PathBuf>) -> Result<Grant, String> {
    const INVALID: &str = "invalid runvil/terminal resource";
    #[derive(Deserialize)]
    struct Resources {
        #[serde(default, rename = "runvil/terminal")]
        terminal: Setting,
    }
    #[derive(Default, Deserialize)]
    #[serde(untagged, deny_unknown_fields)]
    enum Setting {
        #[default]
        #[serde(skip)]
        Missing,
        Explicit {
            root: PathBuf,
            #[serde(default)]
            writable: bool,
        },
    }
    if !resources.trim_start().starts_with('{') {
        return Err(INVALID.into());
    }
    let resources: Resources = serde_json::from_str(resources).map_err(|_| INVALID)?;
    let grant = match resources.terminal {
        Setting::Explicit { root, writable } => Grant { root, writable },
        Setting::Missing => Grant {
            root: configured
                .ok_or("Set RUNVIL_TERMINAL_ROOT or supply a runvil/terminal workspace.")?,
            writable: false,
        },
    };
    let root = &grant.root;
    if !root.is_absolute()
        || root.file_name().is_none()
        || root.to_string_lossy().chars().any(char::is_control)
        || root.components().any(|c| c == Component::ParentDir)
    {
        return Err("terminal root must be an absolute directory below a filesystem root".into());
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;

        let Some(Component::Prefix(prefix)) = root.components().next() else {
            return Err(INVALID.into());
        };
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
            return Err("terminal root must be on a local drive".into());
        }
        for component in root.components() {
            if let Component::Normal(name) = component {
                check_name(name.to_str().ok_or(INVALID)?)?;
            }
        }
    }
    Ok(grant)
}

/// Open the exact directory shown for review, off the Host's polling thread.
pub(crate) async fn prepare(
    runtime: &Handle,
    grant: &Grant,
    workdir: Option<&str>,
) -> Result<Workspace, String> {
    let relative = workdir_path(workdir)?;
    let grant = grant.clone();
    runtime
        .spawn_blocking(move || open(&grant, &relative))
        .await
        .map_err(|_| "terminal workspace worker stopped")?
}

// Windows reserves device names even with spaces before an extension.
fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 255
        || name.ends_with([' ', '.'])
        || name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(char::is_control)
    {
        return Err("unsafe terminal workspace path segment".into());
    }
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || port.is_some_and(|n| {
        matches!(
            n,
            "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    }) {
        return Err("reserved terminal workspace device name".into());
    }
    Ok(())
}

fn workdir_path(workdir: Option<&str>) -> Result<PathBuf, String> {
    let mut relative = PathBuf::new();
    let Some(path) = workdir.filter(|path| *path != "/") else {
        return Ok(relative);
    };
    if path.len() > sys::RV_MAX_PATH {
        return Err("terminal workdir exceeds the path limit".into());
    }
    for segment in path.split('/') {
        check_name(segment)?;
        relative.push(segment);
    }
    Ok(relative)
}

fn open(grant: &Grant, relative: &Path) -> Result<Workspace, String> {
    let root = native_root(&grant.root)?;
    let cwd = working_directory(&root, relative)?;
    let storage = private_storage(&root)?;
    Ok(Workspace {
        root,
        scratch: storage.path().to_owned(),
        cwd,
        writable: grant.writable,
        _storage: storage,
    })
}

fn private_storage(root: &Path) -> Result<TempDir, String> {
    let temp = fs::canonicalize(std::env::temp_dir())
        .map_err(|e| format!("terminal temporary directory: {e}"))?;
    // Refuse before creating anything inside a read-only grant.
    if temp.starts_with(root) {
        return Err("terminal scratch must be outside the workspace".into());
    }
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder
        .prefix("runvil-terminal-")
        .tempdir_in(temp)
        .map_err(|e| format!("terminal private storage: {}", e.kind()))
}

fn native_root(root: &Path) -> Result<PathBuf, String> {
    let mut path = PathBuf::new();
    for component in root.components() {
        path.push(component);
        if matches!(component, Component::Normal(_)) {
            check_directory(&path)?;
        }
    }
    let root = fs::canonicalize(path).map_err(|e| format!("resolving terminal root: {e}"))?;
    if root.parent().is_none() {
        return Err("a filesystem root cannot be a terminal workspace".into());
    }
    Ok(root)
}

fn working_directory(root: &Path, relative: &Path) -> Result<PathBuf, String> {
    let mut cwd = root.to_path_buf();
    for segment in relative {
        cwd.push(segment);
        check_directory(&cwd)?;
    }
    let cwd = fs::canonicalize(cwd).map_err(|e| format!("resolving terminal workdir: {e}"))?;
    if !cwd.starts_with(root) {
        return Err("terminal workdir must stay inside the workspace".into());
    }
    Ok(cwd)
}

fn check_directory(path: &Path) -> Result<(), String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|e| format!("checking terminal directory: {e}"))?;
    if !metadata.is_dir() || metadata.is_symlink() {
        return Err("terminal path must be a directory without symlinks".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err("terminal path must not contain reparse points".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_an_explicit_grant_selects_a_native_root() {
        assert!(resolve("{}", None).is_err());
        assert!(resolve(r#"{"other/pack":{"writable":true}}"#, None).is_err());
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("not-created");
        let read = json!({"runvil/terminal": {"root": root}});
        let write = json!({"runvil/terminal": {"root": root, "writable": true}});
        let cli = resolve("{}", Some(root.clone())).unwrap();
        assert_eq!(cli.root, root);
        assert!(!cli.writable);
        assert_eq!(scope(&read.to_string()), Ok(cli));
        assert_eq!(
            scope(&write.to_string()),
            Ok(Grant {
                root,
                writable: true
            })
        );
    }

    #[test]
    fn invalid_grants_fail_without_disclosing_resources() {
        let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
        let root = temp.ancestors().last().unwrap();
        for grant in [
            json!(null),
            json!({}),
            json!([temp, true]),
            json!({"root": root}),
            json!({"root": "relative"}),
            // Joining a verbatim Windows path normalizes away the test input.
            json!({"root": format!("{}{}..{}child", temp.display(), std::path::MAIN_SEPARATOR, std::path::MAIN_SEPARATOR)}),
            json!({"root": temp, "writable": "true"}),
            json!({"root": temp, "token": "private"}),
        ] {
            let resources = json!({"runvil/terminal": grant, "other/pack": "private"});
            let message = scope(&resources.to_string()).unwrap_err();
            assert!(!message.contains("private"));
        }
        assert!(scope("[]").is_err());
        assert!(scope("{").is_err());
    }

    #[test]
    fn workdir_requires_portable_names() {
        assert_eq!(workdir_path(None), Ok(PathBuf::new()));
        assert_eq!(workdir_path(Some("/")), Ok(PathBuf::new()));
        assert_eq!(
            workdir_path(Some("pkg/.config")),
            Ok(PathBuf::from("pkg").join(".config"))
        );
        for path in [
            "", ".", "..", "/pkg", "pkg/", "a//b", "a/./b", "a/../b", "a\\b", "d:/pkg", "a:stream",
            "a\0b", "a\nb", "a.", "a ", "nUl.txt", "CoN .log", "AUX", "lpt²", "COM1.log",
            "CONOUT$", "a*", "a?",
        ] {
            assert!(workdir_path(Some(path)).is_err(), "{path:?}");
            assert!(check_name(path).is_err(), "{path:?}");
        }
        assert!(check_name("/").is_err());
        assert!(check_name(&"a".repeat(256)).is_err());
    }

    #[test]
    fn native_workspace_owns_only_its_separate_scratch() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let pkg = root.join("pkg");
        fs::create_dir(&pkg).unwrap();
        let grant = Grant {
            root: root.clone(),
            writable: true,
        };
        let workspace = open(&grant, Path::new("pkg")).unwrap();
        assert_eq!(workspace.root, root);
        assert_eq!(workspace.cwd, pkg);
        assert!(workspace.writable);
        let scratch = workspace.scratch.clone();
        assert!(!scratch.starts_with(&root));
        fs::write(scratch.join("output"), b"data").unwrap();
        drop(workspace);
        assert!(!scratch.exists());
        assert!(pkg.is_dir());
        let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
        assert!(private_storage(&temp).is_err());
    }

    #[test]
    fn rejects_missing_directories_and_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::write(root.join("file"), b"text").unwrap();
        assert!(working_directory(&root, Path::new("file")).is_err());
        assert!(working_directory(&root, Path::new("missing")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_even_intermediate_links_back_into_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("pkg")).unwrap();
        std::os::unix::fs::symlink(&root, root.join("alias")).unwrap();
        assert!(working_directory(&root, Path::new("alias/pkg")).is_err());
        assert!(native_root(&root.join("alias/pkg")).is_err());
    }
}
