//! Product-boundary check: the dependency matrix between product
//! families, their public crates, and the flat top-level family directories.
//!
//! Location determines family. Public entry points and import exceptions
//! require the exact family, package and path.
//!
//! - Engine crates (`crates-engine/*`) may depend only on `crates-engine/*`,
//!   `runvil-types`, `runvil-vfs` and Contracts. Contracts may use only Types.
//!   Outside crates may depend on `crates-engine/*` only through `runvil-engine`.
//! - Harness runtime crates may depend on each other,
//!   `host-plugins`, `runvil-engine`, Contracts, shared facilities and (in `[dev-dependencies]` only)
//!   `runvil-host`. Only `harness-runner` may use `runvil-scheduler` within
//!   the Harness. Outside callers use `runvil-harness` or its separate
//!   `runvil-harness-journal` adapter. The adapter consumes the public Harness
//!   facade, shared types, context and `runvil-journal`, plus the Host facade
//!   for tests. Runtime crates cannot import either journal, even in tests.
//! - `runvil-journal` and `runvil-scheduler` are independent workspace leaves.
//!   The scheduler uses only the standard library and `futures-util`.
//! - Host services work without the Engine or Harness. Outside callers use `runvil-host`.
//! - Host and Harness share Plugin installation. Host services may also
//!   supply resources without linking installation or loading code.
//! - Speech crates use their own family and outside libraries. They have
//!   one entry point, `runvil-speech`, for independent applications.
//! - Shared crates are workspace leaves by default, including in builds and
//!   tests. Help Pages may use Types. The Rust Pack contract may use Types,
//!   VFS and Prelude.

use crate::inventory::{CrateInfo, CrateWalk, Family};

/// Checks every workspace manifest against the product-boundary matrix.
#[must_use]
pub(crate) fn product_boundary_violations(walk: &CrateWalk) -> Vec<String> {
    let mut violations = Vec::new();
    for package in walk.crates() {
        for (deps, is_dev) in [(&package.deps, false), (&package.dev_deps, true)] {
            let verb = if is_dev { "dev-depends" } else { "depends" };
            for name in deps {
                if let Some(reason) = boundary_breach(package, name, walk, is_dev) {
                    violations.push(format!("{} {verb} on {name}: {reason}", package.package));
                }
            }
        }
    }
    violations
}

/// The Harness family's public facade.
const HARNESS_FACADE: &str = "runvil-harness";
pub(crate) const JOURNAL_ADAPTER: &str = "runvil-harness-journal";
pub(crate) const JOURNAL: &str = "runvil-journal";
pub(crate) const SCHEDULER: &str = "runvil-scheduler";
const HOST_FACADE: &str = "runvil-host";

/// Direct access to a private family member requires a caller in that family.
fn entry_breach(caller: &CrateInfo, dep: &CrateInfo, is_dev: bool) -> Option<&'static str> {
    if caller.family == dep.family {
        return None;
    }
    match dep.family {
        Family::PluginRuntime => {
            let allowed = matches!(caller.family, Family::Harness | Family::Host)
                && dep.is(Family::PluginRuntime, "host-plugins")
                || caller.family == Family::Host && dep.is(Family::PluginRuntime, "host-resources");
            (!allowed).then_some("only Harness and Host may import host-plugins; only Host may also import host-resources")
        }
        Family::Host if caller.family == Family::Harness => (!(is_dev
            && dep.is(Family::Host, HOST_FACADE)))
        .then_some("Harness crates may use only runvil-host in [dev-dependencies]"),
        Family::Host if !dep.is(Family::Host, HOST_FACADE) => {
            Some("outside crates may depend on crates-host/* only through runvil-host")
        }
        Family::Engine if !dep.is(Family::Engine, "runvil-engine") => {
            Some("outside crates may depend on crates-engine/* only through runvil-engine")
        }
        Family::Harness
            if !dep.is(Family::Harness, HARNESS_FACADE)
                && !dep.is(Family::Harness, JOURNAL_ADAPTER) =>
        {
            Some("outside crates may depend on Harness runtime crates only through runvil-harness")
        }
        Family::Speech if !dep.is(Family::Speech, "runvil-speech") => {
            Some("outside crates may use only the runvil-speech facade")
        }
        _ => None,
    }
}

/// The reason a dependency from `package` to `name` breaches the matrix,
/// or `None` when the edge is legal.
fn boundary_breach(
    package: &CrateInfo,
    name: &str,
    walk: &CrateWalk,
    is_dev: bool,
) -> Option<String> {
    // These rules also cover packages outside the workspace.
    if !is_dev && package.is(Family::Harness, "harness-test-plugin") {
        return Some("the ABI fixture may declare only dev-dependencies".to_owned());
    }
    if name == "journal-storage" {
        return Some("storage belongs to runvil-journal".to_owned());
    }
    if package.package == SCHEDULER && name != "futures-util" {
        return Some("runvil-scheduler may depend only on futures-util".to_owned());
    }
    let dep = walk.package(name)?;
    let from = package.family;
    let to = dep.family;
    if package.package == dep.package {
        return None;
    }

    if matches!(package.package.as_str(), JOURNAL | SCHEDULER) {
        return Some(format!("{} must remain a workspace leaf", package.package));
    }
    if package.is(Family::Harness, JOURNAL_ADAPTER) {
        let allowed = dep.is(Family::Harness, HARNESS_FACADE)
            || dep.is(Family::Shared, JOURNAL)
            || dep.is(Family::Shared, "runvil-types")
            || dep.is(Family::Contracts, "runvil-context")
            || (is_dev && dep.is(Family::Host, HOST_FACADE));
        return (!allowed).then(|| {
            "the journal adapter uses only runvil-harness, runvil-types, runvil-context, runvil-journal and dev-only runvil-host".to_owned()
        });
    }
    if from == Family::Harness && name == SCHEDULER {
        return (!package.is(Family::Harness, "harness-runner")
            || !dep.is(Family::Shared, SCHEDULER))
        .then(|| "only harness-runner may use runvil-scheduler within the Harness".to_owned());
    }
    if dep.is(Family::Harness, JOURNAL_ADAPTER) {
        return Some("the journal adapter belongs in the application".to_owned());
    }

    if from == Family::Speech && to != Family::Speech {
        return Some("speech crates must be independently consumable".to_owned());
    }
    if to == Family::Speech && matches!(from, Family::Engine | Family::Harness | Family::Host) {
        return Some("speech belongs in the application".to_owned());
    }
    if from == Family::Contracts && !dep.is(Family::Shared, "runvil-types") {
        return Some("Contracts may import only runvil-types from the workspace".to_owned());
    }

    let types_or_vfs =
        dep.is(Family::Shared, "runvil-types") || dep.is(Family::Shared, "runvil-vfs");
    if from == Family::Shared {
        if package.is(Family::Shared, "runvil-help-pages") {
            return (!dep.is(Family::Shared, "runvil-types"))
                .then(|| "Help Pages may import only runvil-types from the workspace".to_owned());
        }
        if package.is(Family::Shared, "runvil-plugin") {
            return (!(types_or_vfs || dep.is(Family::Contracts, "runvil-prelude"))).then(|| {
                "the Rust Pack contract may import only runvil-types, runvil-vfs and runvil-prelude from the workspace".to_owned()
            });
        }
        return Some("Shared crates must remain workspace leaves by default".to_owned());
    }

    let other_shared = to == Family::Shared
        && !types_or_vfs
        && !dep.is(Family::Shared, "runvil-plugin")
        && !dep.is(Family::Shared, "runvil-help-pages");
    match (from, to) {
        (Family::PluginRuntime, _)
            if !(matches!(to, Family::PluginRuntime | Family::Contracts)
                || types_or_vfs
                || dep.is(Family::Shared, "runvil-plugin")) =>
        {
            return Some("Plugin Runtime may use only its own family, Contracts, runvil-plugin, runvil-types and runvil-vfs".to_owned());
        }
        (Family::Engine, Family::Harness) => {
            return Some("Engine crates must not depend on Harness crates".to_owned());
        }
        (Family::Engine, Family::Host) => {
            return Some("Engine crates must not depend on Host crates".to_owned());
        }
        (Family::Engine, Family::Shared) if !types_or_vfs => {
            return Some(
                "Engine crates may depend only on Engine, Contracts, runvil-types and runvil-vfs"
                    .to_owned(),
            );
        }
        (Family::Host, Family::Engine | Family::Harness) => {
            return Some("Host crates must not depend on Engine or Harness".to_owned());
        }
        (Family::Host | Family::Harness, _) if other_shared => {
            return Some(
                "general Shared imports for Host and Harness are limited to runvil-types, runvil-vfs, runvil-plugin and runvil-help-pages at their canonical paths"
                    .to_owned(),
            );
        }
        _ => {}
    }

    entry_breach(package, dep, is_dev).map(str::to_owned)
}

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod tests;
