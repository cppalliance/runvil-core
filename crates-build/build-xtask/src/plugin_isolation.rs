//! Plugin isolation guardrail: every crate under `crates-plugins/<plugin>/`
//! may declare `path` dependencies only within its own `<plugin>/` directory
//! or inside `crates-plugin-api/`. Dependencies on core workspaces or other
//! Plugins are forbidden.

use std::fs;
use std::path::{Component, Path, PathBuf};

const PLUGINS_DIR: &str = "crates-plugins";
const PLUGIN_API_DIR: &str = "crates-plugin-api";
const DEP_TABLES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// Returns violations for every `path` dependency inside `crates-plugins/*/`
/// that escapes both its own Plugin directory and `crates-plugin-api/`.
#[must_use]
pub(crate) fn plugin_isolation_violations(root: &Path) -> Vec<String> {
    let plugins_root = root.join(PLUGINS_DIR);
    if !plugins_root.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&plugins_root) else {
        return vec![format!(
            "{}: unreadable plugins directory",
            crate::tidy::slash_path(root, &plugins_root)
        )];
    };
    let mut plugin_dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    plugin_dirs.sort();

    let api_root = normalize_path(&root.join(PLUGIN_API_DIR));
    let mut violations = Vec::new();
    for plugin_dir in plugin_dirs {
        let member_root = normalize_path(&plugin_dir);
        let agents_path = plugin_dir.join("AGENTS.md");
        let has_agents = fs::read_to_string(&agents_path).is_ok_and(|text| {
            text.lines().any(|line| {
                let trimmed = line.trim();
                !trimmed.is_empty() && !trimmed.starts_with('#')
            })
        });
        if !has_agents {
            violations.push(format!(
                "{}: missing or empty Plugin AGENTS.md; add a summary paragraph describing what the Plugin provides",
                crate::tidy::slash_path(root, &agents_path)
            ));
        }
        let mut manifests = Vec::new();
        collect_manifests(&plugin_dir, &mut manifests);
        manifests.sort();
        for manifest_path in manifests {
            let rel_manifest = crate::tidy::slash_path(root, &manifest_path);
            let Ok(text) = fs::read_to_string(&manifest_path) else {
                violations.push(format!("{rel_manifest}: unreadable manifest"));
                continue;
            };
            let Ok(value) = toml::from_str::<toml::Value>(&text) else {
                violations.push(format!("{rel_manifest}: unparseable manifest"));
                continue;
            };
            let manifest_dir = manifest_path.parent().unwrap_or(&plugin_dir);
            if let Some(ws_deps) = value
                .get("workspace")
                .and_then(|w| w.get("dependencies"))
                .and_then(toml::Value::as_table)
            {
                check_dep_table(
                    root,
                    &rel_manifest,
                    "workspace.dependencies",
                    ws_deps,
                    manifest_dir,
                    &member_root,
                    &api_root,
                    &mut violations,
                );
            }
            for (table_name, table) in crate::manifest::dependency_tables(&value, &DEP_TABLES) {
                check_dep_table(
                    root,
                    &rel_manifest,
                    &table_name,
                    table,
                    manifest_dir,
                    &member_root,
                    &api_root,
                    &mut violations,
                );
            }
        }
    }
    violations
}

fn check_dep_table(
    root: &Path,
    rel_manifest: &str,
    table_name: &str,
    entries: &toml::map::Map<String, toml::Value>,
    manifest_dir: &Path,
    plugin_root: &Path,
    api_root: &Path,
    violations: &mut Vec<String>,
) {
    for (dep_name, entry) in entries {
        let Some(path_str) = entry.get("path").and_then(toml::Value::as_str) else {
            continue;
        };
        let resolved = normalize_path(&manifest_dir.join(path_str));
        let in_self = resolved.starts_with(plugin_root);
        let in_api = resolved.starts_with(api_root);
        if !in_self && !in_api {
            let rel_target = crate::tidy::slash_path(root, &resolved);
            violations.push(format!(
                "{rel_manifest}: [{table_name}] {dep_name} points to `{rel_target}`; Plugins under `{PLUGINS_DIR}/<plugin>/` may only use `path` dependencies within their own directory or `{PLUGIN_API_DIR}/`"
            ));
        }
    }
}

fn collect_manifests(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name() != "target" {
                collect_manifests(&path, out);
            }
        } else if entry.file_name() == "Cargo.toml" {
            out.push(path);
        }
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, text).expect("write file");
    }

    #[test]
    fn live_plugins_are_isolated() {
        let root = crate::product::test_support::workspace_root();
        let violations = plugin_isolation_violations(&root);
        assert!(
            violations.is_empty(),
            "plugin isolation violations:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn allows_self_and_plugin_api_but_rejects_core_and_other_plugins() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let root = temp.path();
        write(
            &root.join("crates-plugins/alpha/Cargo.toml"),
            r#"
[workspace]
members = ["crates/*"]
[workspace.dependencies]
runvil-plugin-sdk = { path = "../../crates-plugin-api/crates/runvil-plugin-sdk" }
alpha-helper = { path = "crates/helper" }
bad-core = { path = "../../crates/runvil-types" }
bad-peer = { path = "../beta/crates/plugin-beta" }
"#,
        );
        write(
            &root.join("crates-plugins/alpha/crates/plugin-alpha/Cargo.toml"),
            r#"
[package]
name = "plugin-alpha"
version = "0.1.0"
[dev-dependencies]
bad-harness = { path = "../../../../crates-harness/runvil-harness" }
"#,
        );
        write(
            &root.join("crates-plugins/alpha/AGENTS.md"),
            "# alpha\n\nProvides alpha.\n",
        );
        write(&root.join("crates-plugins/beta/AGENTS.md"), "# beta\n\n");
        let violations = plugin_isolation_violations(root);
        assert_eq!(violations.len(), 4, "{violations:?}");
        assert!(
            violations.iter().any(|v| v.contains("bad-core")),
            "{violations:?}"
        );
        assert!(
            violations.iter().any(|v| v.contains("bad-peer")),
            "{violations:?}"
        );
        assert!(
            violations.iter().any(|v| v.contains("bad-harness")),
            "{violations:?}"
        );
        assert!(
            violations.iter().any(|v| v.contains("beta/AGENTS.md")),
            "{violations:?}"
        );
    }
}
