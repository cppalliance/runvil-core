//! Tiered C-ABI shared-library plugin discovery and duplicate deduplication.

use std::collections::BTreeMap;
use std::env;
use std::env::consts::DLL_EXTENSION;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use runvil_types::{Error, ErrorCode, ErrorFact, make_failure_error, with_fact};

use crate::discovery::{CanonicalDirs, list_files_with_ext};

/// Plugin discovery flags supplied by the caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginOptions {
    /// Explicit application plugin directories (`--plugins-dir`), searched in order.
    pub dirs: Vec<PathBuf>,
    /// Explicit plugin library files (`--plugin`); when non-empty, disables
    /// implicit directory and built-in discovery.
    pub files: Vec<PathBuf>,
    /// Skip `~/.runvil/plugins`.
    pub no_user: bool,
    /// Skip the platform system plugins directory.
    pub no_system: bool,
    /// Skip user, system, and built-in linked plugins.
    pub no_default: bool,
}

/// Search tiers ordered strictly from highest precedence (`ExplicitFile`) to
/// lowest precedence (`SystemDir`), so `winner_tier < later_tier` holds for
/// every shadow check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PluginTier {
    ExplicitFile,
    PromptDir,
    CliDir,
    UserDir,
    SystemDir,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DiscoveredPluginFile {
    pub(crate) path: PathBuf,
    pub(crate) tier: PluginTier,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredPlugins {
    pub(crate) files: Vec<DiscoveredPluginFile>,
    pub(crate) searched_dirs: Vec<PathBuf>,
    pub(crate) warnings: Vec<String>,
    pub(crate) load_builtins: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct PluginSearchConfig {
    pub(crate) prompt_dir: Option<PathBuf>,
    pub(crate) cli_dirs: Vec<PathBuf>,
    pub(crate) cli_files: Vec<PathBuf>,
    pub(crate) user_dir: Option<PathBuf>,
    pub(crate) system_dir: PathBuf,
    pub(crate) allow_user_dir: bool,
    pub(crate) allow_system_dir: bool,
    pub(crate) allow_builtins: bool,
}

pub(crate) fn discover_plugins(config: &PluginSearchConfig) -> Result<DiscoveredPlugins, Error> {
    if !config.cli_files.is_empty() {
        return discover_explicit_allowlist(config);
    }

    let mut candidates = Vec::new();
    if let Some(dir) = &config.prompt_dir {
        candidates.push((dir.clone(), PluginTier::PromptDir, false));
    }
    for dir in &config.cli_dirs {
        candidates.push((dir.clone(), PluginTier::CliDir, true));
    }
    if config.allow_user_dir
        && let Some(dir) = &config.user_dir
    {
        candidates.push((dir.clone(), PluginTier::UserDir, false));
    }
    if config.allow_system_dir {
        candidates.push((config.system_dir.clone(), PluginTier::SystemDir, false));
    }

    let mut seen_dirs = CanonicalDirs::default();
    let mut seen_file_names = BTreeMap::<OsString, PathBuf>::new();
    let mut searched_dirs = Vec::new();
    let mut files = Vec::new();
    let mut warnings = Vec::new();

    for (dir, tier, required) in candidates {
        if !seen_dirs.insert(&dir) {
            continue;
        }
        searched_dirs.push(dir.clone());

        let listed = match list_files_with_ext(&dir, OsStr::new(DLL_EXTENSION), true) {
            Ok(listed) => listed,
            Err(error) if !required && error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(plugin_dir_error(&dir, tier, &error)),
        };

        collect_dir_plugins(
            &dir,
            tier,
            listed,
            &mut seen_file_names,
            &mut files,
            &mut warnings,
        );
    }

    Ok(DiscoveredPlugins {
        files,
        searched_dirs,
        warnings,
        load_builtins: config.allow_builtins,
    })
}

fn discover_explicit_allowlist(config: &PluginSearchConfig) -> Result<DiscoveredPlugins, Error> {
    let mut files = Vec::new();
    let mut searched_dirs = Vec::new();
    let mut seen_dirs = CanonicalDirs::default();
    let mut seen_file_names = BTreeMap::<OsString, PathBuf>::new();
    let mut warnings = Vec::new();

    for path in &config.cli_files {
        if let Some(file_name) = path.file_name().map(OsStr::to_os_string) {
            seen_file_names
                .entry(file_name)
                .or_insert_with(|| path.clone());
        }
        files.push(DiscoveredPluginFile {
            path: path.clone(),
            tier: PluginTier::ExplicitFile,
        });
    }

    for dir in &config.cli_dirs {
        if !seen_dirs.insert(dir) {
            continue;
        }
        searched_dirs.push(dir.clone());
        let listed = list_files_with_ext(dir, OsStr::new(DLL_EXTENSION), true)
            .map_err(|error| plugin_dir_error(dir, PluginTier::CliDir, &error))?;
        collect_dir_plugins(
            dir,
            PluginTier::CliDir,
            listed,
            &mut seen_file_names,
            &mut files,
            &mut warnings,
        );
    }

    Ok(DiscoveredPlugins {
        files,
        searched_dirs,
        warnings,
        load_builtins: false,
    })
}

fn collect_dir_plugins(
    dir: &Path,
    tier: PluginTier,
    listed: Vec<(OsString, PathBuf)>,
    seen_file_names: &mut BTreeMap<OsString, PathBuf>,
    files: &mut Vec<DiscoveredPluginFile>,
    warnings: &mut Vec<String>,
) {
    for (file_name, path) in listed {
        if let Some(winner) = seen_file_names.get(&file_name) {
            warnings.push(format!(
                "duplicate plugin {} found in {}; using {}",
                file_name.to_string_lossy(),
                dir.to_string_lossy(),
                winner.to_string_lossy(),
            ));
            continue;
        }
        seen_file_names.insert(file_name, path.clone());
        files.push(DiscoveredPluginFile { path, tier });
    }
}

pub(crate) fn default_user_plugin_dir() -> Option<PathBuf> {
    env::home_dir().map(|home| home.join(".runvil").join("plugins"))
}

fn plugin_dir_error(dir: &Path, tier: PluginTier, error: &io::Error) -> Error {
    let tier_tag = match tier {
        PluginTier::CliDir => "cli_dir",
        PluginTier::UserDir => "user_dir",
        PluginTier::SystemDir => "system_dir",
        PluginTier::PromptDir | PluginTier::ExplicitFile => "prompt_dir",
    };
    let err = make_failure_error(
        ErrorCode::PluginLoadFailed,
        format!("cannot read plugin directory {}: {error}", dir.display()),
    );
    let err = with_fact(err, ErrorFact::Reason, "directory");
    let err = with_fact(err, ErrorFact::Name, tier_tag);
    with_fact(err, ErrorFact::Path, dir.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn searches_prompt_cli_user_system_in_priority_order_and_deduplicates_names() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let prompt_dir = root.join("prompt");
        let cli_dir = root.join("cli");
        let user_dir = root.join("user");
        let system_dir = root.join("system");
        for dir in [&prompt_dir, &cli_dir, &user_dir, &system_dir] {
            fs::create_dir_all(dir).unwrap();
        }

        let ext = DLL_EXTENSION;
        let p_shared = prompt_dir.join(format!("shared.{ext}"));
        let c_shared = cli_dir.join(format!("shared.{ext}"));
        let c_only = cli_dir.join(format!("cli_only.{ext}"));
        let u_only = user_dir.join(format!("user_only.{ext}"));
        let s_shared = system_dir.join(format!("user_only.{ext}"));
        let s_only = system_dir.join(format!("system_only.{ext}"));

        for file in [&p_shared, &c_shared, &c_only, &u_only, &s_shared, &s_only] {
            fs::write(file, b"stub").unwrap();
        }
        fs::write(prompt_dir.join("notes.txt"), b"ignore").unwrap();

        let discovered = discover_plugins(&PluginSearchConfig {
            prompt_dir: Some(prompt_dir.clone()),
            cli_dirs: vec![cli_dir.clone()],
            cli_files: Vec::new(),
            user_dir: Some(user_dir.clone()),
            system_dir: system_dir.clone(),
            allow_user_dir: true,
            allow_system_dir: true,
            allow_builtins: true,
        })
        .unwrap();

        assert_eq!(
            discovered.files,
            vec![
                DiscoveredPluginFile {
                    path: p_shared,
                    tier: PluginTier::PromptDir,
                },
                DiscoveredPluginFile {
                    path: c_only,
                    tier: PluginTier::CliDir,
                },
                DiscoveredPluginFile {
                    path: u_only,
                    tier: PluginTier::UserDir,
                },
                DiscoveredPluginFile {
                    path: s_only,
                    tier: PluginTier::SystemDir,
                },
            ]
        );
        assert_eq!(
            discovered.searched_dirs,
            vec![prompt_dir, cli_dir, user_dir, system_dir]
        );
        assert_eq!(discovered.warnings.len(), 2);
        assert!(discovered.load_builtins);
    }

    #[test]
    fn explicit_file_tier_has_higher_precedence_than_cli_dir_and_disables_builtins() {
        assert!(PluginTier::ExplicitFile < PluginTier::PromptDir);
        assert!(PluginTier::PromptDir < PluginTier::CliDir);

        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let cli_dir = root.join("cli");
        fs::create_dir_all(&cli_dir).unwrap();
        let ext = DLL_EXTENSION;
        let explicit = root.join(format!("custom.{ext}"));
        let duplicate_in_dir = cli_dir.join(format!("custom.{ext}"));
        let extra_in_dir = cli_dir.join(format!("extra.{ext}"));
        for file in [&explicit, &duplicate_in_dir, &extra_in_dir] {
            fs::write(file, b"stub").unwrap();
        }

        let discovered = discover_plugins(&PluginSearchConfig {
            prompt_dir: Some(root.to_path_buf()),
            cli_dirs: vec![cli_dir],
            cli_files: vec![explicit.clone()],
            user_dir: None,
            system_dir: root.join("absent-system"),
            allow_user_dir: true,
            allow_system_dir: true,
            allow_builtins: true,
        })
        .unwrap();

        assert!(!discovered.load_builtins);
        assert_eq!(
            discovered.files,
            vec![
                DiscoveredPluginFile {
                    path: explicit,
                    tier: PluginTier::ExplicitFile,
                },
                DiscoveredPluginFile {
                    path: extra_in_dir,
                    tier: PluginTier::CliDir,
                },
            ]
        );
        assert_eq!(discovered.warnings.len(), 1);
    }

    #[test]
    fn honors_disable_flags_and_reports_missing_required_cli_dir() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let prompt_dir = root.join("prompt");
        fs::create_dir_all(&prompt_dir).unwrap();

        let err = discover_plugins(&PluginSearchConfig {
            prompt_dir: Some(prompt_dir),
            cli_dirs: vec![root.join("missing")],
            cli_files: Vec::new(),
            user_dir: Some(root.join("absent-user")),
            system_dir: root.join("absent-system"),
            allow_user_dir: true,
            allow_system_dir: true,
            allow_builtins: true,
        })
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::PluginLoadFailed);
    }
}
