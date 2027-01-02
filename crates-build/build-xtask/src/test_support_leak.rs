//! `test-support` leak guard: no non-dev dependency table anywhere in the
//! workspace enables an Engine or Harness crate's `test-support`
//! feature. The Rust Pack contract is a separate forwarding group.
//!
//! An Engine crate may keep test drivers behind its `test-support` feature
//! (`runvil-runtime`'s serial driver and scripted model, for its
//! bench), and a Harness crate may keep test fixtures behind its own. Both
//! are safe only while `test-support` is enabled from `[dev-dependencies]`
//! alone: a production `[dependencies]` entry such as
//! `runvil-runtime = { workspace = true, features = ["test-support"] }`
//! would pull the test drivers into a shipping binary. This guard closes
//! that path. It scans every crate under `crates/` (containers included),
//! the `[dependencies]` and `[build-dependencies]` tables and their
//! `[target.<cfg>]` forms, and the root manifest's
//! `[workspace.dependencies]` table, which every `workspace = true` entry
//! inherits. `[dev-dependencies]` tables are outside the guard.
//!
//! It also scans each crate's `[features]` table: a value of the form
//! `<dep>/test-support` or `<dep>?/test-support` enables the feature on
//! a non-dev dependency (cargo forbids `[features]` from naming
//! dev-dependencies), so `default = ["runvil-runtime/test-support"]`
//! is the same leak spelled through a feature. `<dep>` is resolved through
//! the crate's own dependency entries and their `package` renames. One
//! shape is exempt, within each family: a crate's own `test-support`
//! feature forwarding to another `test-support` in its family (one
//! container crate forwarding a sibling's; the guard counts both facades
//! as members of their families), because that forwarding
//! is gated by a feature this guard already confines to dev tables.
//! Forwarding into the other family is reported.
//!
//! The check reads declared dependencies, not the resolved graph.
//! Discovery owns manifest diagnostics.
use crate::harness_bans::CHECKED_KINDS;
use crate::inventory::{CrateWalk, Family};
use std::path::Path;

/// The feature that gates test drivers and fixtures, which no non-dev
/// table may enable on a guarded crate.
const EXEMPTING_FEATURE: &str = "test-support";

/// Scans the workspace for non-dev dependency tables, and `[features]`
/// values, that enable an Engine or Harness crate's `test-support`
/// feature.
#[must_use]
pub(crate) fn test_support_leak_violations(inventory: &CrateWalk) -> Vec<String> {
    let mut violations = Vec::new();
    let root = inventory.root.as_path();
    let root_manifest = root.join("Cargo.toml");
    if let Ok(manifest) = &inventory.workspace
        && let Some(table) = manifest
            .get("workspace")
            .and_then(|w| w.get("dependencies"))
            .and_then(toml::Value::as_table)
    {
        scan_table(
            &root_manifest,
            "workspace.dependencies",
            table,
            inventory,
            &mut violations,
        );
    }
    for (_, dir, manifest) in inventory.directories() {
        let Some(manifest) = manifest else { continue };
        let manifest_path = root.join(dir).join("Cargo.toml");
        let tables = crate::manifest::dependency_tables(manifest, &CHECKED_KINDS);
        for (table, entries) in &tables {
            scan_table(&manifest_path, table, entries, inventory, &mut violations);
        }
        scan_features(
            &manifest_path,
            manifest,
            &tables,
            inventory,
            &mut violations,
        );
    }
    violations
}

/// Reports every `[features]` value that enables the guarded feature on a
/// guarded crate through a dependency-feature reference.
fn scan_features(
    manifest_path: &Path,
    manifest: &toml::Value,
    tables: &[(String, &toml::map::Map<String, toml::Value>)],
    inventory: &CrateWalk,
    violations: &mut Vec<String>,
) {
    let Some(features) = manifest.get("features").and_then(toml::Value::as_table) else {
        return;
    };
    let self_family = manifest
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .and_then(|name| family_of(name, inventory));
    for (feature, values) in features {
        let Some(values) = values.as_array() else {
            continue;
        };
        for dep in values
            .iter()
            .filter_map(toml::Value::as_str)
            .filter_map(guarded_dependency_reference)
        {
            let package = resolve_package(dep, tables, inventory);
            let Some(family) = family_of(package, inventory) else {
                continue;
            };
            // A crate's own `test-support` forwarding to a family sibling's
            // is gated by a feature the dependency-table scan already
            // confines to dev tables, so any other feature leaks.
            // Cross-family forwarding is reported because the exemption
            // applies within each family only.
            if feature == EXEMPTING_FEATURE && self_family == Some(family) {
                continue;
            }
            violations.push(format!(
                "{}: [features] {feature} enables {package}/{EXEMPTING_FEATURE}; only [dev-dependencies] may enable an Engine or harness crate's {EXEMPTING_FEATURE} feature",
                manifest_path.display()
            ));
        }
    }
}

/// The dependency key a `[features]` value names when it enables the
/// guarded feature: `<dep>/test-support` or `<dep>?/test-support`.
fn guarded_dependency_reference(value: &str) -> Option<&str> {
    let (dep, feature) = value.split_once('/')?;
    (feature == EXEMPTING_FEATURE).then(|| dep.strip_suffix('?').unwrap_or(dep))
}

/// The package a dependency key names: its `package` rename when the
/// key appears in one of the crate's dependency tables, else the key.
fn resolve_package<'a>(
    key: &'a str,
    tables: &[(String, &'a toml::map::Map<String, toml::Value>)],
    inventory: &'a CrateWalk,
) -> &'a str {
    tables
        .iter()
        .find_map(|(_, entries)| entries.get(key))
        .map_or(key, |entry| {
            crate::manifest::dependency_name(key, entry, &inventory.aliases)
        })
}

/// Reports every entry in `table` that names a guarded crate and lists the
/// guarded feature.
fn scan_table(
    manifest: &Path,
    table: &str,
    entries: &toml::map::Map<String, toml::Value>,
    inventory: &CrateWalk,
    violations: &mut Vec<String>,
) {
    for (key, entry) in entries {
        let package = crate::manifest::dependency_name(key, entry, &inventory.aliases);
        if family_of(package, inventory).is_none() {
            continue;
        }
        let enables = entry
            .get("features")
            .and_then(toml::Value::as_array)
            .is_some_and(|features| {
                features
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .any(|feature| feature == EXEMPTING_FEATURE)
            });
        if enables {
            violations.push(format!(
                "{}: [{table}] enables {package}/{EXEMPTING_FEATURE}; only [dev-dependencies] may enable an Engine or harness crate's {EXEMPTING_FEATURE} feature",
                manifest.display()
            ));
        }
    }
}

fn family_of(package: &str, inventory: &CrateWalk) -> Option<Family> {
    let info = inventory.package(package)?;
    (matches!(info.family, Family::Engine | Family::Harness)
        || info.is(Family::Shared, "runvil-plugin"))
    .then_some(info.family)
}
#[cfg(test)]
#[path = "test_support_leak-tests.rs"]
mod tests;
