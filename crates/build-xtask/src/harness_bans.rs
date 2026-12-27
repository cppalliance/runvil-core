//! Harness tokio ban: no Harness crate declares `tokio` or `tokio-util` as
//! a normal dependency.
//!
//! The Harness polls every effect inside the run's own future and starts
//! no task, so any executor can drive a run. The `crates-harness/runvil-harness/` facade
//! and every crate under `crates-harness/` therefore may not name
//! `tokio` or `tokio-util` in `[dependencies]` or its target-specific
//! forms. `[dev-dependencies]` are outside the ban: the suites and doc
//! examples drive runs on tokio, as a real Host does.
//!
//! The check reads declared dependencies, not the resolved graph. It binds
//! the facade and every crate in the container, the set its workspace test
//! pins.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The crates a Harness manifest may not declare outside
/// `[dev-dependencies]`.
const BANNED: [&str; 2] = ["tokio", "tokio-util"];

/// Forbidden packages in the resolved `normal,build` dependency graph of any
/// `crates-harness/*` crate across all features and targets.
const FORBIDDEN_HARNESS_GRAPH: &[&str] = &[
    "runvil-host",
    "host-client",
    "host-providers",
    "host-keys",
    "host-mcp-registry",
    "reqwest",
    "tokio",
    "tokio-util",
    "keyring-core",
    "windows-native-keyring-store",
    "apple-native-keyring-store",
    "zbus-secret-service-keyring-store",
];

/// Forbidden packages in the resolved `normal,build` dependency graph of any
/// `crates-host/*` crate across all features and targets.
const FORBIDDEN_HOST_GRAPH: &[&str] = &[
    "runvil-engine",
    "runvil-runtime",
    "runvil-lua",
    "runvil-prompt",
    "runvil-markdown",
    "runvil-engine-types",
    "runvil-harness",
    "harness-runner",
    "harness-test-plugin",
    "mlua",
    "mlua-sys",
    "lua-src",
];

/// The dependency tables the ban scans, directly and under `[target]`.
const CHECKED_KINDS: [&str; 1] = ["dependencies"];

/// Checks every Harness crate's manifest under `harness_dir` for a banned
/// normal dependency.
#[must_use]
pub(crate) fn harness_tokio_bans(harness_dir: &Path) -> Vec<String> {
    harness_crates(harness_dir)
        .iter()
        .flat_map(|dir| check_manifest(&dir.join("Cargo.toml")))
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
    // lint-allow(swallowed-error): absent container directory yields no crates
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
fn check_manifest(manifest: &Path) -> Vec<String> {
    let text = match fs::read_to_string(manifest) {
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
    let mut violations = Vec::new();
    for (table, entries) in crate::manifest::dependency_tables(&value, &CHECKED_KINDS) {
        for (key, entry) in entries {
            let package = entry
                .get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or(key);
            if BANNED.contains(&package) {
                violations.push(format!(
                    "{}: [{table}] declares {package}; harness crates declare {} only under [dev-dependencies]",
                    manifest.display(),
                    BANNED.join(" and ")
                ));
            }
        }
    }
    violations
}

/// Checks resolved `normal,build` graphs across `--all-features --target all`
/// for every crate under `crates-harness/` and `crates-host/`.
#[must_use]
pub(crate) fn resolved_family_graph_bans(root: &Path) -> Vec<String> {
    let workspace = root.join("Cargo.toml");
    if !workspace.is_file() {
        return Vec::new();
    }
    let mut violations = Vec::new();
    for (dir_name, forbidden, label) in [
        (
            crate::doc_hidden::HARNESS_DIR,
            FORBIDDEN_HARNESS_GRAPH,
            "Harness",
        ),
        (crate::doc_hidden::HOST_DIR, FORBIDDEN_HOST_GRAPH, "Host"),
    ] {
        let mut crates = harness_crates(&root.join(dir_name));
        crates.sort();
        for crate_dir in crates {
            violations.extend(check_resolved_graph(
                root, &workspace, &crate_dir, forbidden, label,
            ));
        }
    }
    violations
}

fn check_resolved_graph(
    root: &Path,
    workspace: &Path,
    crate_dir: &Path,
    forbidden: &[&str],
    family_label: &str,
) -> Vec<String> {
    let manifest_path = crate_dir.join("Cargo.toml");
    let Ok(text) = fs::read_to_string(&manifest_path) else {
        return Vec::new();
    };
    let Ok(value) = toml::from_str::<toml::Value>(&text) else {
        return Vec::new();
    };
    let Some(package) = value
        .get("package")
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
    else {
        return Vec::new();
    };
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
    let reached: BTreeSet<&str> = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|dep| *dep != package && forbidden.contains(dep))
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
