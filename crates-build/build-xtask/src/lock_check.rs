//! `cargo xtask lock-check` verifies that every workspace `Cargo.lock` in the
//! repository resolves the same version for each external crate within a
//! semver series (`0.<minor>` for 0.x crates, `<major>` for 1.x+).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::tidy::slash_path;

/// Known unavoidable upstream pins where two lockfiles must stay on different
/// versions within the same semver series. Format: `(crate_name, series, reason)`.
const ALLOWLIST: &[(&str, &str, &str)] = &[
    (
        "icu_collections",
        "2",
        "tk-encode 0.1.1 (via tokenizers 1.0.1 in plugin-rag) pins ~2.3",
    ),
    (
        "icu_normalizer",
        "2",
        "tk-encode 0.1.1 (via tokenizers 1.0.1 in plugin-rag) pins ~2.3",
    ),
    (
        "icu_normalizer_data",
        "2",
        "tk-encode 0.1.1 (via tokenizers 1.0.1 in plugin-rag) pins ~2.3",
    ),
    (
        "icu_properties",
        "2",
        "tk-encode 0.1.1 (via tokenizers 1.0.1 in plugin-rag) pins ~2.3",
    ),
    (
        "icu_properties_data",
        "2",
        "tk-encode 0.1.1 (via tokenizers 1.0.1 in plugin-rag) pins ~2.3",
    ),
];

pub(crate) fn run(root: &Path, args: &[String]) -> ExitCode {
    if !args.is_empty() {
        eprintln!("usage: cargo xtask lock-check");
        return ExitCode::from(2);
    }
    let lockfiles = find_lockfiles(root);
    let violations = check_lockfiles(root, &lockfiles);
    if violations.is_empty() {
        println!("lock-check: aligned ({} lockfiles)", lockfiles.len());
        ExitCode::SUCCESS
    } else {
        for violation in &violations {
            eprintln!("lock-check: {violation}");
        }
        ExitCode::FAILURE
    }
}

#[cfg(test)]
#[must_use]
pub(crate) fn lock_check_violations(root: &Path) -> Vec<String> {
    let lockfiles = find_lockfiles(root);
    check_lockfiles(root, &lockfiles)
}

fn check_lockfiles(root: &Path, lockfiles: &[PathBuf]) -> Vec<String> {
    if lockfiles.is_empty() {
        return vec![format!(
            "{}: no Cargo.lock files found",
            slash_path(root, root)
        )];
    }

    let mut violations = Vec::new();
    let mut by_series: BTreeMap<(String, String), BTreeMap<String, Vec<String>>> = BTreeMap::new();

    for lockfile in lockfiles {
        let rel = slash_path(root, lockfile);
        let text = match fs::read_to_string(lockfile) {
            Ok(text) => text,
            Err(err) => {
                violations.push(format!("{rel}: unreadable lockfile: {err}"));
                continue;
            }
        };
        let value: toml::Value = match toml::from_str(&text) {
            Ok(value) => value,
            Err(err) => {
                violations.push(format!("{rel}: unparseable lockfile: {err}"));
                continue;
            }
        };
        let Some(packages) = value.get("package").and_then(toml::Value::as_array) else {
            continue;
        };
        for pkg in packages {
            // Skip workspace and path packages; only external crates carry `source`.
            if pkg.get("source").and_then(toml::Value::as_str).is_none() {
                continue;
            }
            let Some(name) = pkg.get("name").and_then(toml::Value::as_str) else {
                continue;
            };
            let Some(version) = pkg.get("version").and_then(toml::Value::as_str) else {
                continue;
            };
            let series = semver_series(version);
            by_series
                .entry((name.to_owned(), series))
                .or_default()
                .entry(version.to_owned())
                .or_default()
                .push(rel.clone());
        }
    }

    for ((name, series), versions) in by_series {
        if versions.len() <= 1 {
            continue;
        }
        if ALLOWLIST.iter().any(|(allowed_name, allowed_series, _)| {
            *allowed_name == name && *allowed_series == series
        }) {
            continue;
        }
        let detail = versions
            .into_iter()
            .map(|(ver, files)| format!("{ver} ({})", files.join(", ")))
            .collect::<Vec<_>>()
            .join("; ");
        violations.push(format!("{name} [{series}]: {detail}"));
    }

    violations
}

/// Returns the semver compatibility series for `version`: `0.<minor>` for `0.x`
/// versions and `<major>` for `1.x` and above.
fn semver_series(version: &str) -> String {
    let core = version.split('+').next().unwrap_or(version);
    let core = core.split('-').next().unwrap_or(core);
    let mut parts = core.split('.');
    let major = parts.next().unwrap_or(core);
    if major == "0"
        && let Some(minor) = parts.next()
    {
        return format!("0.{minor}");
    }
    major.to_owned()
}

fn find_lockfiles(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_lockfiles(root, &mut files);
    files.sort();
    files
}

fn collect_lockfiles(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name();
            if name != "target" && name != ".git" && name != "node_modules" {
                collect_lockfiles(&path, files);
            }
        } else if path.file_name().is_some_and(|name| name == "Cargo.lock") {
            files.push(path);
        }
    }
}

#[cfg(test)]
#[path = "lock_check-tests.rs"]
mod tests;
