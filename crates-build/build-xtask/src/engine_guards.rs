//! Engine guards, live: the dependency guard's manifest scan and
//! resolved-graph check and the clippy guard run over the Engine crates
//! under `crates-engine/`, and the `test-support` leak guard runs over the
//! whole workspace, as part of `cargo test -p build-xtask` and
//! `cargo xtask tidy`.

use crate::inventory::Family;

/// Runs the dependency guard over every Engine crate: its manifest scan,
/// then its resolved-graph check.
#[must_use]
fn engine_dependency_violations(inventory: &crate::inventory::CrateWalk) -> Vec<String> {
    let root = inventory.root.as_path();
    inventory
        .members(Family::Engine)
        .flat_map(|info| {
            let mut violations = crate::engine_deps::declared(
                &root.join(&info.dir).join("Cargo.toml"),
                &info.manifest,
                &inventory.aliases,
            );
            // Cargo cannot resolve a workspace with a broken member.
            if inventory.workspace.is_ok() && inventory.violations.is_empty() {
                violations.extend(crate::engine_deps::forbidden_engine_graph(
                    root,
                    &info.package,
                ));
            }
            violations
        })
        .map(|violation| violation.to_string())
        .collect()
}

/// Every Engine guard, in one list: the dependency guard, the clippy
/// guard, and the workspace-wide `test-support` leak guard.
#[must_use]
pub(crate) fn engine_guard_violations(inventory: &crate::inventory::CrateWalk) -> Vec<String> {
    let mut violations = engine_dependency_violations(inventory);
    violations.extend(crate::engine_clippy::engine_clippy_violations(inventory));
    violations.extend(crate::test_support_leak::test_support_leak_violations(
        inventory,
    ));
    violations
}

#[cfg(test)]
#[path = "engine_guards-tests.rs"]
mod tests;
