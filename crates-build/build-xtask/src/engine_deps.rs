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

use crate::harness_bans::{CREDENTIALS, HTTP_CLIENTS, LUA};
use crate::inventory::{CrateWalk, Family};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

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

/// The `cargo tree` edge kinds the resolved-graph check follows.
const GRAPH_EDGES: &str = "normal,build,dev";

/// One finding from checking an Engine crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Violation {
    /// A forbidden crate declared in an Engine manifest.
    Forbidden {
        /// The manifest scanned.
        manifest: PathBuf,
        /// The table the entry sits in, as it would head the section in the
        /// manifest (`dependencies`, `target.'cfg(windows)'.build-dependencies`).
        table: String,
        /// The forbidden package name, after resolving `package = ...` renames.
        package: String,
    },
    /// A forbidden crate in an Engine crate's resolved graph.
    Reached {
        /// The Engine crate's package name.
        engine_crate: String,
        /// The forbidden package reached.
        package: String,
    },
    /// Cargo could not resolve this package's graph.
    Unresolved {
        engine_crate: String,
        /// What went wrong.
        error: String,
    },
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rule = "forbidden direct or transitive dependency for this crate";
        match self {
            Self::Forbidden {
                manifest,
                table,
                package,
            } => write!(
                f,
                "{}: [{table}] declares {package}; {rule}",
                manifest.display()
            ),
            Self::Reached {
                engine_crate,
                package,
            } => write!(
                f,
                "{engine_crate}: the resolved graph (all features; all targets; {GRAPH_EDGES} edges) reaches {package}; {rule}"
            ),
            Self::Unresolved {
                engine_crate,
                error,
            } => write!(
                f,
                "{engine_crate}: the resolved graph is unchecked; required: a graph that resolves; actual: {error}"
            ),
        }
    }
}

pub(crate) fn declared(
    manifest: &Path,
    value: &toml::Value,
    aliases: &std::collections::BTreeMap<String, String>,
    banned: &BTreeSet<&str>,
) -> Vec<Violation> {
    let mut violations = Vec::new();
    for (table, entries) in crate::manifest::dependency_tables(value, &CHECKED_KINDS) {
        for (key, entry) in entries {
            let package = crate::manifest::dependency_name(key, entry, aliases);
            if banned.contains(package) {
                violations.push(Violation::Forbidden {
                    manifest: manifest.to_path_buf(),
                    table: table.clone(),
                    package: package.to_owned(),
                });
            }
        }
    }
    violations
}

pub(crate) fn forbidden_engine_graph(
    root: &Path,
    engine_crate: &str,
    banned: &BTreeSet<&str>,
) -> Vec<Violation> {
    let workspace = root.join("Cargo.toml");
    if !workspace.is_file() {
        return Vec::new();
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let output = Command::new(cargo)
        .current_dir(root)
        .args(["tree", "--quiet", "--manifest-path"])
        .arg(&workspace)
        .args(["--package", engine_crate, "--all-features"])
        .args(["--target", "all", "--edges", GRAPH_EDGES])
        .args(["--prefix", "none"])
        .output();
    let stdout = match output {
        Ok(output) if output.status.success() => output.stdout,
        Ok(output) => {
            return vec![Violation::Unresolved {
                engine_crate: engine_crate.to_owned(),
                error: format!(
                    "cargo tree failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            }];
        }
        Err(error) => {
            return vec![Violation::Unresolved {
                engine_crate: engine_crate.to_owned(),
                error: format!("cargo did not start: {error}"),
            }];
        }
    };
    let stdout = String::from_utf8_lossy(&stdout);
    let reached: BTreeSet<&str> = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|package| *package != engine_crate && banned.contains(*package))
        .collect();
    reached
        .into_iter()
        .map(|package| Violation::Reached {
            engine_crate: engine_crate.to_owned(),
            package: package.to_owned(),
        })
        .collect()
}

#[cfg(test)]
#[path = "engine_deps-tests.rs"]
mod tests;
