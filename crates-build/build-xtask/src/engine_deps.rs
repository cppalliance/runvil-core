//! Neither Engine nor Contracts may depend on an async runtime,
//! an HTTP client, or an OS entropy source, directly or transitively.
//!
//! The Engine delegates waits to the Harness and uses seeded randomness.
//! Contracts must also work independently of a VM, services and storage.
//!
//! Two checks enforce it:
//!
//! - The manifest scan reads every dependency table a checked manifest
//!   declares, `[dependencies]`, `[build-dependencies]`, and
//!   `[dev-dependencies]`, directly and under `[target.<cfg>]`, and
//!   resolves `package = ...` renames.
//! - The resolved-graph check runs `cargo tree` for each checked crate with
//!   all features and all targets over its normal, build, and dev edges, so
//!   a forbidden crate is reported when it arrives through another crate,
//!   behind an optional dependency, or only on another platform. Each crate
//!   is resolved on its own, because `cargo metadata` resolves features for
//!   the whole workspace at once, and a feature another workspace crate
//!   turns on must not flag a different consumer.
//!
//! The calls that would break determinism without a dependency, a sleep, a
//! clock read, a timed wait, or an OS-seeded hasher, are clippy bans that
//! `engine_clippy` keeps in force.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::cargo_graph::{self, Edges};
use crate::harness_bans::{CREDENTIALS, HTTP_CLIENTS, LUA};
use crate::inventory::{CrateWalk, Family};

const FORBIDDEN: &[&str] = &[
    "tokio",
    "tokio-util",
    "async-trait",
    "async-std",
    "async-executor",
    "smol",
    "getrandom",
    "fastrand",
];

/// Direct workspace permissions belong to product. Check the same boundary
/// across bridges here, including workspace packages with unfamiliar names.
pub(super) fn forbidden(family: Family, inventory: &CrateWalk) -> BTreeSet<&str> {
    let mut banned: BTreeSet<_> = FORBIDDEN.iter().chain(HTTP_CLIENTS).copied().collect();
    if family == Family::Contracts {
        banned.extend(LUA.iter().chain(CREDENTIALS).copied());
        banned.extend([
            "journal-storage",
            "rusqlite",
            "libsqlite3-sys",
            "sqlx",
            "sled",
            "redb",
        ]);
        banned.extend(
            inventory
                .crates()
                .filter(|info| !info.is(Family::Shared, "runvil-types"))
                .map(|info| info.package.as_str()),
        );
    }
    banned
}

/// The dependency tables the manifest scan reads, directly and under
/// `[target]`.
const CHECKED_KINDS: [&str; 3] = ["dependencies", "build-dependencies", "dev-dependencies"];

const RULE: &str = "forbidden direct or transitive dependency for this crate";

pub(crate) fn declared(
    manifest: &Path,
    value: &toml::Value,
    aliases: &BTreeMap<String, String>,
    banned: &BTreeSet<&str>,
) -> Vec<String> {
    let mut violations = Vec::new();
    for (table, entries) in crate::manifest::dependency_tables(value, &CHECKED_KINDS) {
        for (key, entry) in entries {
            let package = crate::manifest::dependency_name(key, entry, aliases);
            if banned.contains(package) {
                violations.push(format!(
                    "{}: [{table}] declares {package}; {RULE}",
                    manifest.display()
                ));
            }
        }
    }
    violations
}

pub(crate) fn forbidden_engine_graph(
    root: &Path,
    engine_crate: &str,
    banned: &BTreeSet<&str>,
) -> Vec<String> {
    let edges = Edges::IncludingDev;
    let reached = match cargo_graph::dependencies(root, engine_crate, edges) {
        Ok(packages) => packages,
        Err(error) => {
            return vec![format!(
                "{engine_crate}: the resolved graph is unchecked; required: a graph that resolves; actual: {error}"
            )];
        }
    };
    reached
        .into_iter()
        .filter(|package| banned.contains(package.as_str()))
        .map(|package| {
            format!(
                "{engine_crate}: the resolved graph (all features; all targets; {} edges) reaches {package}; {RULE}",
                edges.as_str()
            )
        })
        .collect()
}

#[cfg(test)]
#[path = "engine_deps-tests.rs"]
mod tests;
