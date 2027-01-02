//! Root workspace discovery. Policy checks borrow the same manifest snapshot.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
    Shared,
    Contracts,
    Engine,
    Harness,
    Host,
    PluginRuntime,
    Speech,
}

impl Family {
    const ALL: [Self; 7] = [
        Self::Shared,
        Self::Contracts,
        Self::Engine,
        Self::Harness,
        Self::Host,
        Self::PluginRuntime,
        Self::Speech,
    ];

    pub(crate) const fn dir(self) -> &'static str {
        match self {
            Self::Shared => "crates",
            Self::Contracts => "crates-contracts",
            Self::Engine => "crates-engine",
            Self::Harness => "crates-harness",
            Self::Host => "crates-host",
            Self::PluginRuntime => "crates-plugin-runtime",
            Self::Speech => "crates-speech",
        }
    }
}

/// Normal and build dependency tables.
const NON_DEV_DEP_KINDS: [&str; 2] = ["dependencies", "build-dependencies"];
/// Dev dependency table.
const DEV_DEP_KINDS: [&str; 1] = ["dev-dependencies"];
/// A workspace crate: its package name, its manifest directory relative to
/// the workspace root, its normal/build dependencies, and its dev dependencies.
pub(crate) struct CrateInfo {
    pub(crate) package: String,
    pub(crate) dir: PathBuf,
    pub(crate) family: Family,
    pub(crate) manifest: toml::Value,
    pub(crate) deps: Vec<String>,
    pub(crate) dev_deps: Vec<String>,
}

impl CrateInfo {
    pub(crate) fn is(&self, family: Family, name: &str) -> bool {
        self.family == family
            && self.package == name
            && self.dir == Path::new(family.dir()).join(name)
    }
}

// Keep discovery order even when a package cannot be named.
enum Entry {
    Named(CrateInfo),
    Unread(Family, PathBuf, Option<toml::Value>),
}

pub(crate) struct CrateWalk {
    pub(crate) root: PathBuf,
    pub(crate) workspace: Result<toml::Value, String>,
    pub(crate) aliases: BTreeMap<String, String>,
    entries: Vec<Entry>,
    pub(crate) violations: Vec<String>,
}

impl CrateWalk {
    pub(crate) fn crates(&self) -> impl Iterator<Item = &CrateInfo> {
        self.entries.iter().filter_map(|entry| match entry {
            Entry::Named(info) => Some(info),
            Entry::Unread(..) => None,
        })
    }

    pub(crate) fn members(&self, family: Family) -> impl Iterator<Item = &CrateInfo> {
        self.crates().filter(move |info| info.family == family)
    }

    pub(crate) fn package(&self, name: &str) -> Option<&CrateInfo> {
        self.crates().find(|info| info.package == name)
    }

    pub(crate) fn directories(
        &self,
    ) -> impl Iterator<Item = (Family, &Path, Option<&toml::Value>)> {
        self.entries.iter().map(|entry| match entry {
            Entry::Named(info) => (info.family, info.dir.as_path(), Some(&info.manifest)),
            Entry::Unread(family, dir, value) => (*family, dir.as_path(), value.as_ref()),
        })
    }

    pub(crate) fn root_violations(&self) -> Vec<String> {
        // Merged app, build, tool, and plugin crates share the root workspace
        // outside the core architecture families checked by tidy.
        const EXTRA_MEMBERS: &[&str] = &[
            "crates-apps/agent/crates/*",
            "crates-build/build-xtask",
            "crates-tools/help",
            "crates-tools/help/plugin",
            "crates-plugins/bashkit/crates/*",
            "crates-plugins/lexical/crates/*",
            "crates-plugins/mcp/crates/plugin-mcp-client",
            "crates-plugins/rag/crates/plugin-rag",
            "crates-plugins/std/crates/*",
            "crates-plugins/terminal",
            "crates-plugins/urls/crates/*",
            "crates-plugins/web/crates/*",
        ];
        let Ok(value) = &self.workspace else {
            return Vec::new();
        };
        let Some(members) = value
            .get("workspace")
            .and_then(|w| w.get("members"))
            .and_then(toml::Value::as_array)
        else {
            return vec!["Cargo.toml: expected workspace member globs".to_owned()];
        };
        let mut globs: BTreeSet<_> = members.iter().filter_map(toml::Value::as_str).collect();
        let mut issues = Vec::new();
        for family in Family::ALL {
            let dir = family.dir();
            if !globs.remove(format!("{dir}/*").as_str()) {
                issues.push(format!("Cargo.toml: missing workspace member glob {dir}/*"));
            }
            if !self.root.join(dir).is_dir() {
                issues.push(format!("missing workspace directory: {dir}"));
            }
        }
        for extra in EXTRA_MEMBERS {
            globs.remove(*extra);
        }
        issues.extend(
            globs
                .into_iter()
                .map(|glob| format!("Cargo.toml: unclassified workspace member {glob}")),
        );
        issues
    }
}

pub(crate) fn workspace_crates(root: &Path) -> CrateWalk {
    let workspace = read_manifest(&root.join("Cargo.toml"));
    let aliases = crate::manifest::workspace_aliases(workspace.as_ref().ok());
    let mut walk = CrateWalk {
        root: root.to_owned(),
        workspace,
        aliases,
        entries: Vec::new(),
        violations: Vec::new(),
    };
    for family in Family::ALL {
        let container = root.join(family.dir());
        if !container.is_dir() {
            continue;
        }
        let mut dirs = Vec::new();
        walk.violations
            .extend(collect_crates(&container, &mut dirs));
        for dir in dirs {
            let path = dir.join("Cargo.toml");
            let rel = dir.strip_prefix(root).unwrap_or(&dir).to_owned();
            let value = match read_manifest(&path) {
                Ok(value) => value,
                Err(error) => {
                    walk.violations.push(error);
                    walk.entries.push(Entry::Unread(family, rel, None));
                    continue;
                }
            };
            let Some(package) = value
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(toml::Value::as_str)
            else {
                walk.violations
                    .push(format!("{}: manifest has no package name", path.display()));
                walk.entries.push(Entry::Unread(family, rel, Some(value)));
                continue;
            };
            walk.entries.push(Entry::Named(CrateInfo {
                family,
                dir: rel,
                package: package.to_owned(),
                deps: extract_dep_names(&value, &NON_DEV_DEP_KINDS, &walk.aliases),
                dev_deps: extract_dep_names(&value, &DEV_DEP_KINDS, &walk.aliases),
                manifest: value,
            }));
        }
    }
    walk
}

/// API fixtures also use synthetic containers outside the root registry.
pub(crate) fn collect_crates(dir: &Path, dirs: &mut Vec<PathBuf>) -> Vec<String> {
    let mut errors = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => return vec![format!("{}: {err}", dir.display())],
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(err) => errors.push(format!("{}: {err}", dir.display())),
        }
    }
    paths.sort();
    for path in paths {
        if !path.is_dir() {
            continue;
        }
        if path.join("Cargo.toml").exists() {
            dirs.push(path);
        } else {
            errors.extend(collect_crates(&path, dirs));
        }
    }
    errors
}

fn read_manifest(manifest_path: &Path) -> Result<toml::Value, String> {
    let text = fs::read_to_string(manifest_path)
        .map_err(|err| format!("{}: unreadable manifest: {err}", manifest_path.display()))?;
    toml::from_str(&text)
        .map_err(|err| format!("{}: unparseable manifest: {err}", manifest_path.display()))
}

fn extract_dep_names(
    value: &toml::Value,
    kinds: &[&str],
    aliases: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut names = Vec::new();
    for (_, table) in crate::manifest::dependency_tables(value, kinds) {
        for (key, entry) in table {
            let name = crate::manifest::dependency_name(key, entry, aliases);
            names.push(name.to_owned());
        }
    }
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
#[path = "inventory-tests.rs"]
mod tests;
