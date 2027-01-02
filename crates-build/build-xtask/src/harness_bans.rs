//! Every Harness crate, the standalone journal and the scheduler work
//! without Tokio. Check both declarations and resolved normal/build edges.
//!
//! Only the prompt journal adapter may reach the standalone journal in the
//! Harness. Both standalone crates must stay independent of the workspace,
//! even through external dependencies. SQLite is optional in the journal.

use crate::inventory::{CrateInfo, Family};
use crate::product::{JOURNAL, JOURNAL_ADAPTER, SCHEDULER};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

/// Executor dependencies permitted only in tests.
const BANNED: [&str; 2] = ["tokio", "tokio-util"];

/// Forbidden packages in the resolved `normal,build` dependency graph of any
/// `crates-harness/*` crate across all features and targets.
const FORBIDDEN_HARNESS_GRAPH: &[&str] = &[
    JOURNAL_ADAPTER,
    JOURNAL,
    "reqwest",
    "keyring-core",
    "windows-native-keyring-store",
    "apple-native-keyring-store",
    "zbus-secret-service-keyring-store",
];

/// Forbidden packages in the resolved `normal,build` dependency graph of any
/// Host or standalone crate across all features and targets.
const FORBIDDEN_PROMPT_DEPS: &[&str] = &["mlua", "mlua-sys", "lua-src"];

/// The dependency tables the ban scans, directly and under `[target]`.
pub(crate) const CHECKED_KINDS: [&str; 2] = ["dependencies", "build-dependencies"];

/// Check normal and build declarations, including optional and target edges.
#[must_use]
pub(crate) fn manifest_bans(inventory: &crate::inventory::CrateWalk) -> Vec<String> {
    let root = inventory.root.as_path();
    inventory
        .crates()
        .filter(|info| {
            info.family == Family::Harness
                || info.is(Family::Shared, JOURNAL)
                || info.is(Family::Shared, SCHEDULER)
        })
        .flat_map(|info| {
            check_manifest(
                &root.join(&info.dir).join("Cargo.toml"),
                info,
                &inventory.aliases,
            )
        })
        .collect()
}

fn check_manifest(
    manifest: &Path,
    info: &CrateInfo,
    aliases: &std::collections::BTreeMap<String, String>,
) -> Vec<String> {
    let journal = info.package == JOURNAL;
    let mut violations = Vec::new();
    for (table, entries) in crate::manifest::dependency_tables(&info.manifest, &CHECKED_KINDS) {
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
pub(crate) fn resolved_family_graph_bans(inventory: &crate::inventory::CrateWalk) -> Vec<String> {
    let root = inventory.root.as_path();
    let workspace = root.join("Cargo.toml");
    if inventory.workspace.is_err() || !inventory.violations.is_empty() {
        return Vec::new();
    }
    let mut prompt = FORBIDDEN_PROMPT_DEPS.to_vec();
    prompt.extend(
        inventory
            .crates()
            .filter(|info| matches!(info.family, Family::Engine | Family::Harness))
            .map(|info| info.package.as_str()),
    );
    let mut harness = [FORBIDDEN_HARNESS_GRAPH, &BANNED].concat();
    // Installation reaches the loader and resources without Host services.
    harness.extend(
        inventory
            .members(Family::Host)
            .filter(|info| {
                !["host-plugins", "host-plugin-loader", "host-resources"]
                    .iter()
                    .any(|name| info.is(Family::Host, name))
            })
            .map(|info| info.package.as_str()),
    );
    let shared = [prompt.as_slice(), &harness].concat();
    let mut standalone = [prompt.as_slice(), &BANNED].concat();
    standalone.extend(inventory.crates().map(|krate| krate.package.as_str()));

    let mut violations = Vec::new();
    for krate in inventory.crates() {
        let package = krate.package.as_str();
        let (forbidden, label) = match package {
            JOURNAL => (standalone.as_slice(), "Journal"),
            SCHEDULER => (standalone.as_slice(), "Scheduler"),
            "runvil-context" => (shared.as_slice(), "Context"),
            "runvil-tools" => (shared.as_slice(), "Tools"),
            _ if krate.family == Family::Harness => (harness.as_slice(), "Harness"),
            _ if krate.family == Family::Host => (prompt.as_slice(), "Host"),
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
    krate: &CrateInfo,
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
    let adapter = krate.is(Family::Harness, JOURNAL_ADAPTER);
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
