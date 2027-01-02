//! Engine and Contracts share dependency guards. The Clippy guard applies
//! to the Engine only, and the `test-support` leak guard runs over the
//! whole workspace, as part of `cargo test -p build-xtask` and
//! `cargo xtask tidy`.

use crate::inventory::Family;

/// Resolve one consumer at a time to isolate optional features.
#[must_use]
fn engine_dependency_violations(inventory: &crate::inventory::CrateWalk) -> Vec<String> {
    let root = inventory.root.as_path();
    let mut violations = Vec::new();
    for family in [Family::Engine, Family::Contracts] {
        let banned = crate::engine_deps::forbidden(family, inventory);
        for info in inventory.members(family) {
            violations.extend(crate::engine_deps::declared(
                &root.join(&info.dir).join("Cargo.toml"),
                &info.manifest,
                &inventory.aliases,
                &banned,
            ));
            // Cargo cannot resolve a workspace with a broken member.
            if inventory.workspace.is_ok() && inventory.violations.is_empty() {
                violations.extend(crate::engine_deps::forbidden_engine_graph(
                    root,
                    &info.package,
                    &banned,
                ));
            }
        }
    }
    violations
        .into_iter()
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
