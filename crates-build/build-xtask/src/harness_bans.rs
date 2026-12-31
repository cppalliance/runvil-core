//! Every Harness crate, the standalone journal and the scheduler work
//! without Tokio. Check both declarations and resolved normal/build edges.
//!
//! Only the prompt journal adapter may reach the standalone journal in the
//! Harness. Both standalone crates must stay independent of the workspace,
//! even through external dependencies. SQLite is optional in the journal.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::product::{JOURNAL, JOURNAL_ADAPTER, SCHEDULER, is_journal_adapter, workspace_crates};

/// Executor dependencies permitted only in tests.
const BANNED: [&str; 2] = ["tokio", "tokio-util"];

/// Forbidden packages in the resolved `normal,build` dependency graph of any
/// `crates-harness/*` crate across all features and targets.
const FORBIDDEN_HARNESS_GRAPH: &[&str] = &[
    JOURNAL_ADAPTER,
    JOURNAL,
    "runvil-host",
    "host-client",
    "host-daemon",
    "host-providers",
    "host-keys",
    "host-mcp-registry",
    "reqwest",
    "keyring-core",
    "windows-native-keyring-store",
    "apple-native-keyring-store",
    "zbus-secret-service-keyring-store",
];

/// Forbidden packages in the resolved `normal,build` dependency graph of any
/// Host or standalone crate across all features and targets.
const FORBIDDEN_PROMPT_DEPS: &[&str] = &[
    "runvil-engine",
    "runvil-runtime",
    "runvil-lua",
    "runvil-prompt",
    "runvil-markdown",
    "runvil-engine-types",
    "runvil-harness",
    JOURNAL_ADAPTER,
    "harness-runner",
    "harness-test-plugin",
    "mlua",
    "mlua-sys",
    "lua-src",
];

/// The dependency tables the ban scans, directly and under `[target]`.
pub(crate) const CHECKED_KINDS: [&str; 2] = ["dependencies", "build-dependencies"];

/// Check normal and build declarations, including optional and target edges.
#[must_use]
pub(crate) fn manifest_bans(root: &Path) -> Vec<String> {
    let aliases = crate::manifest::workspace_aliases(root);
    let standalone = [JOURNAL, SCHEDULER]
        .map(|name| root.join("crates").join(name))
        .into_iter()
        .filter(|dir| dir.is_dir());
    harness_crates(&root.join(crate::doc_hidden::HARNESS_DIR))
        .into_iter()
        .chain(standalone)
        .flat_map(|dir| check_manifest(&dir, &aliases))
        .collect()
}

/// The Harness family's crate directories: every crate under `harness_dir`.
#[must_use]
pub(crate) fn harness_crates(harness_dir: &Path) -> Vec<PathBuf> {
    let mut crates = Vec::new();
    collect_crates(harness_dir, &mut crates);
    crates
}

/// Every crate directory under `dir`: a directory holding a `Cargo.toml`
/// is a crate and is not descended into; any other directory is a
/// container and the walk descends.
fn collect_crates(dir: &Path, crates: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let sub = entry.path();
        if !sub.is_dir() {
            continue;
        }
        if sub.join("Cargo.toml").exists() {
            crates.push(sub);
        } else {
            collect_crates(&sub, crates);
        }
    }
}

/// The violations in one manifest: one per banned entry, or one when the
/// manifest cannot be read or parsed.
fn check_manifest(dir: &Path, aliases: &BTreeMap<String, String>) -> Vec<String> {
    let manifest = dir.join("Cargo.toml");
    let text = match fs::read_to_string(&manifest) {
        Ok(text) => text,
        Err(error) => {
            return vec![format!(
                "{}: unreadable manifest: {error}",
                manifest.display()
            )];
        }
    };
    let value: toml::Value = match toml::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            return vec![format!(
                "{}: unparseable manifest: {error}",
                manifest.display()
            )];
        }
    };
    let journal = value
        .get("package")
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        == Some(JOURNAL);
    let mut violations = Vec::new();
    for (table, entries) in crate::manifest::dependency_tables(&value, &CHECKED_KINDS) {
        for (key, entry) in entries {
            let package = crate::manifest::dependency_name(key, entry, aliases);
            if BANNED.contains(&package) {
                violations.push(format!(
                    "{}: [{table}] declares {package}; this crate may use it only under [dev-dependencies]",
                    manifest.display()
                ));
            } else if journal
                && package == "rusqlite"
                && entry.get("optional").and_then(toml::Value::as_bool) != Some(true)
            {
                violations.push(format!(
                    "{}: [{table}] declares required rusqlite; runvil-journal must make SQLite optional",
                    manifest.display()
                ));
            }
        }
    }
    violations
}

/// Resolve each package separately so features enabled by another consumer
/// cannot affect its graph. Check every target and feature of that package.
#[must_use]
pub(crate) fn resolved_family_graph_bans(root: &Path) -> Vec<String> {
    let workspace = root.join("Cargo.toml");
    if !workspace.is_file() {
        return Vec::new();
    }
    let crates = workspace_crates(root).crates;
    let harness = [FORBIDDEN_HARNESS_GRAPH, &BANNED].concat();
    let shared = [FORBIDDEN_PROMPT_DEPS, &harness].concat();
    let mut standalone = [FORBIDDEN_PROMPT_DEPS, &BANNED].concat();
    standalone.extend(crates.iter().map(|krate| krate.package.as_str()));

    let mut violations = Vec::new();
    for krate in &crates {
        let package = krate.package.as_str();
        let (forbidden, label) = match package {
            JOURNAL => (standalone.as_slice(), "Journal"),
            SCHEDULER => (standalone.as_slice(), "Scheduler"),
            "runvil-context" => (shared.as_slice(), "Context"),
            "runvil-tools" => (shared.as_slice(), "Tools"),
            _ if krate.dir.starts_with(crate::doc_hidden::HARNESS_DIR) => {
                (harness.as_slice(), "Harness")
            }
            _ if krate.dir.starts_with(crate::doc_hidden::HOST_DIR) => {
                (FORBIDDEN_PROMPT_DEPS, "Host")
            }
            _ => continue,
        };
        violations.extend(check_resolved_graph(
            root, &workspace, krate, forbidden, label,
        ));
    }
    violations
}

fn check_resolved_graph(
    root: &Path,
    workspace: &Path,
    krate: &crate::product::CrateInfo,
    forbidden: &[&str],
    family_label: &str,
) -> Vec<String> {
    let package = krate.package.as_str();
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let output = Command::new(cargo)
        .current_dir(root)
        .args(["tree", "--quiet", "--manifest-path"])
        .arg(workspace)
        .args(["--package", package, "--all-features"])
        .args(["--target", "all", "--edges", "normal,build"])
        .args(["--prefix", "none"])
        .output();
    let stdout = match output {
        Ok(out) if out.status.success() => out.stdout,
        Ok(out) => {
            return vec![format!(
                "{package}: cargo tree failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )];
        }
        Err(error) => {
            return vec![format!("{package}: cargo did not start: {error}")];
        }
    };
    let stdout = String::from_utf8_lossy(&stdout);
    let adapter = is_journal_adapter(&krate.dir, package);
    let reached: BTreeSet<&str> = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|dep| *dep != package && (*dep == "journal-storage" || forbidden.contains(dep)))
        .filter(|dep| !(adapter && *dep == JOURNAL))
        .collect();
    reached
        .into_iter()
        .map(|dep| {
            format!(
                "{package}: resolved normal/build graph (all features; all targets) reaches forbidden {family_label} dependency `{dep}`"
            )
        })
        .collect()
}

#[cfg(test)]
#[path = "harness_bans-tests.rs"]
mod tests;
