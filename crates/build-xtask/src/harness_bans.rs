//! The Harness runtime must work on any executor. Its manifests exclude
//! `tokio` and `tokio-util` except in tests. Its resolved normal and build
//! graphs exclude both packages and the journal adapter, even indirectly.
//!
//! The prompt journal is an integration consumer beside the runtime. Only
//! that package may use Tokio for storage. It still gets the other graph
//! checks, and the product matrix restricts its workspace dependencies.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::product::{JOURNAL_ADAPTER, is_journal_adapter};

/// The crates a Harness manifest may not declare outside
/// `[dev-dependencies]`.
const BANNED: [&str; 2] = ["tokio", "tokio-util"];

/// Forbidden packages in the resolved `normal,build` dependency graph of any
/// `crates-harness/*` crate across all features and targets.
const FORBIDDEN_HARNESS_GRAPH: &[&str] = &[
    JOURNAL_ADAPTER,
    "runvil-journal",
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
/// Host crate or independent journal across all features and targets.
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

/// Checks every Harness crate's manifest under `harness_dir` for a banned
/// normal or build dependency.
#[must_use]
pub(crate) fn harness_tokio_bans(harness_dir: &Path) -> Vec<String> {
    harness_crates(harness_dir)
        .iter()
        .flat_map(|dir| check_manifest(harness_dir, dir))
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
fn check_manifest(harness_dir: &Path, dir: &Path) -> Vec<String> {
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
    let package = value
        .get("package")
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        .unwrap_or_default();
    let adapter = harness_dir
        .parent()
        .and_then(|root| dir.strip_prefix(root).ok())
        .is_some_and(|rel| is_journal_adapter(rel, package));
    let mut violations = Vec::new();
    for (table, entries) in crate::manifest::dependency_tables(&value, &CHECKED_KINDS) {
        for (key, entry) in entries {
            let package = entry
                .get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or(key);
            if BANNED.contains(&package) && !(adapter && package == "tokio") {
                violations.push(format!(
                    "{}: [{table}] declares {package}; this crate may use it only under [dev-dependencies]",
                    manifest.display()
                ));
            }
        }
    }
    violations
}

/// Checks resolved `normal,build` graphs across `--all-features --target all`
/// for Harness, Host, the independent journal and shared context and tools.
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
        (crate::doc_hidden::HOST_DIR, FORBIDDEN_PROMPT_DEPS, "Host"),
    ] {
        let mut crates = harness_crates(&root.join(dir_name));
        crates.sort();
        for crate_dir in crates {
            violations.extend(check_resolved_graph(
                root, &workspace, &crate_dir, forbidden, label,
            ));
        }
    }
    for package in ["runvil-journal", "journal-storage"] {
        violations.extend(check_resolved_graph(
            root,
            &workspace,
            &root.join("crates").join(package),
            FORBIDDEN_PROMPT_DEPS,
            "Journal",
        ));
    }
    let forbidden = [FORBIDDEN_PROMPT_DEPS, FORBIDDEN_HARNESS_GRAPH].concat();
    for (package, label) in [("runvil-context", "Context"), ("runvil-tools", "Tools")] {
        violations.extend(check_resolved_graph(
            root,
            &workspace,
            &root.join("crates").join(package),
            &forbidden,
            label,
        ));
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
    let adapter = crate_dir
        .strip_prefix(root)
        .is_ok_and(|dir| is_journal_adapter(dir, package));
    let reached: BTreeSet<&str> = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|dep| *dep != package && forbidden.contains(dep))
        .filter(|dep| !(adapter && *dep == "tokio"))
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
