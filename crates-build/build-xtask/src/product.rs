//! Product-boundary check: the dependency matrix between product
//! families, their public crates, and the flat top-level family directories.
//!
//! Every workspace crate is classified by its top-level directory (and package
//! prefix under `crates/`) into a product family, and its dependencies are
//! checked against the matrix:
//!
//! - Engine crates (`crates-engine/*`) may depend only on `crates-engine/*`,
//!   `runvil-types`, `runvil-vfs`, `runvil-prelude`, `runvil-context` and `runvil-tools`.
//!   Outside crates may depend on `crates-engine/*` only through `runvil-engine`.
//! - Harness runtime crates may depend on each other,
//!   `host-plugins`, `runvil-engine`, `runvil-plugin`, `runvil-prelude`,
//!   `runvil-context`, `runvil-tools`, `runvil-types`, `runvil-vfs`, and (in `[dev-dependencies]` only)
//!   `runvil-host`. Only `harness-runner` may use `runvil-scheduler` within
//!   the Harness. Outside callers use `runvil-harness` or its separate
//!   `runvil-harness-journal` adapter. The adapter consumes the public Harness
//!   facade, shared types, context and `runvil-journal`, plus the Host facade
//!   for tests. Runtime crates cannot import either journal, even in tests.
//! - `runvil-journal` and `runvil-scheduler` are independent workspace leaves.
//!   The scheduler uses only the standard library and `futures-util`.
//! - Host crates (`crates-host/*`) may depend on `crates-host/*`,
//!   `runvil-plugin`, `runvil-prelude`, `runvil-context`, `runvil-tools`, `runvil-vfs`, and `runvil-types`, and
//!   must never depend on Engine or Harness crates; outside crates other than
//!   Harness (`host-plugins`) may depend on `crates-host/*` only through `runvil-host`.
//! - Speech crates use their own family and outside libraries. They have
//!   one entry point, `runvil-speech`, for independent applications.
//! - `crates/runvil-types` and `crates/runvil-vfs` are shared leaf crates and
//!   may depend on no workspace crate; `crates/runvil-prelude`,
//!   `crates/runvil-context`, `crates/runvil-tools`, and `crates/runvil-plugin` are shared contract and
//!   facility crates that never depend on Engine, Harness, or Host crates.
//! - `plugin-*` crates may depend only on `runvil-plugin`, `runvil-prelude`,
//!   `runvil-types`, `runvil-harness` (in `[dev-dependencies]` only), and
//!   outside libraries; Engine and Harness crates must not depend on `plugin-*` crates.
//! - `build-*` crates are meta tooling bound by the public entry points.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The top-level directories holding workspace crates.
pub(crate) const WORKSPACE_CRATE_DIRS: [&str; 5] = [
    "crates",
    "crates-engine",
    "crates-harness",
    "crates-host",
    "crates-speech",
];

/// Normal and build dependency tables.
const NON_DEV_DEP_KINDS: [&str; 2] = ["dependencies", "build-dependencies"];
/// Dev dependency table.
const DEV_DEP_KINDS: [&str; 1] = ["dev-dependencies"];

/// The product family a workspace crate belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Engine,
    Harness,
    JournalAdapter,
    Host,
    Speech,
    Shared,
    Contract,
    Plugin,
    Build,
    /// Under `crates/` with no recognized family; has no matrix rules of its own.
    Unaffiliated,
}

/// Classifies a crate by its root-relative directory and package name.
fn family(dir: &Path, package: &str) -> Family {
    let top = dir
        .components()
        .next()
        .and_then(|component| component.as_os_str().to_str());
    match top {
        Some("crates-engine") => Family::Engine,
        Some("crates-harness") if is_journal_adapter(dir, package) => Family::JournalAdapter,
        Some("crates-harness") => Family::Harness,
        Some("crates-host") => Family::Host,
        Some("crates-speech") => Family::Speech,
        _ if matches!(package, "runvil-types" | "runvil-vfs") => Family::Shared,
        _ if matches!(package, "runvil-plugin" | "runvil-help-pages")
            || ENGINE_CONTRACTS.contains(&package) =>
        {
            Family::Contract
        }
        _ if package.starts_with("plugin-") => Family::Plugin,
        _ if package.starts_with("build-") => Family::Build,
        _ => Family::Unaffiliated,
    }
}

/// A workspace crate: its package name, its manifest directory relative to
/// the workspace root, its normal/build dependencies, and its dev dependencies.
pub(crate) struct CrateInfo {
    pub(crate) package: String,
    pub(crate) dir: PathBuf,
    deps: Vec<String>,
    dev_deps: Vec<String>,
}

/// Every crate under the workspace crate directories, as the one enumeration
/// the architecture checks share.
pub(crate) struct CrateWalk {
    /// The crates whose manifests named a package.
    pub(crate) crates: Vec<CrateInfo>,
    /// Crate directories, relative to the workspace root, whose manifest
    /// could not be read, parsed, or named.
    pub(crate) unread: Vec<PathBuf>,
    /// Every read failure, in walk order.
    pub(crate) violations: Vec<String>,
}

/// Checks every workspace manifest against the product-boundary matrix.
#[must_use]
pub(crate) fn product_boundary_violations(root: &Path) -> Vec<String> {
    let CrateWalk { crates, .. } = workspace_crates(root);
    let mut violations = Vec::new();
    for package in &crates {
        if family(&package.dir, &package.package) == Family::Speech {
            for dep in package.deps.iter().chain(&package.dev_deps) {
                if dep.starts_with("gateway-") || dep == "runvil-gateway" {
                    violations.push(format!("{} depends on Gateway via {dep}", package.package));
                }
            }
        }
        for (deps, is_dev) in [(&package.deps, false), (&package.dev_deps, true)] {
            let verb = if is_dev { "dev-depends" } else { "depends" };
            for name in deps {
                if let Some(reason) = boundary_breach(package, name, &crates, is_dev) {
                    violations.push(format!("{} {verb} on {name}: {reason}", package.package));
                }
            }
        }
    }
    violations
}

/// The Engine-family crates outside crates may depend on directly.
const PUBLIC_ENGINE: [&str; 1] = ["runvil-engine"];
/// The Harness family's public facade.
const HARNESS_FACADE: &str = "runvil-harness";
pub(crate) const JOURNAL_ADAPTER: &str = "runvil-harness-journal";
pub(crate) const JOURNAL: &str = "runvil-journal";
pub(crate) const SCHEDULER: &str = "runvil-scheduler";
/// The Host family's public facade, plus the internal Plugin bridge the Harness consumes.
const HOST_FACADE: &str = "runvil-host";
const HOST_HARNESS_BRIDGE: &str = "host-plugins";
/// These contracts depend only on runvil-types and are available to the Engine.
const ENGINE_CONTRACTS: [&str; 3] = ["runvil-prelude", "runvil-context", "runvil-tools"];
/// The Plugin contract crates Plugin implementations may name.
const PLUGIN_CONTRACTS: [&str; 2] = ["runvil-plugin", "runvil-prelude"];

/// Both the workspace location and the package identity must match.
pub(crate) fn is_journal_adapter(dir: &Path, package: &str) -> bool {
    package == JOURNAL_ADAPTER && dir == Path::new("crates-harness/runvil-harness-journal")
}

/// The reason a dependency from `package` to `name` breaches the matrix,
/// or `None` when the edge is legal.
fn boundary_breach(
    package: &CrateInfo,
    name: &str,
    crates: &[CrateInfo],
    is_dev: bool,
) -> Option<String> {
    // These rules also cover packages outside the workspace.
    if name == "journal-storage" {
        return Some("storage belongs to runvil-journal".to_owned());
    }
    if package.package == SCHEDULER && name != "futures-util" {
        return Some("runvil-scheduler may depend only on futures-util".to_owned());
    }
    let dep = crates.iter().find(|krate| krate.package == name)?;
    if package.package == dep.package {
        return None;
    }
    let from = family(&package.dir, &package.package);
    let to = family(&dep.dir, &dep.package);

    if matches!(package.package.as_str(), JOURNAL | SCHEDULER) {
        return Some(format!("{} must remain a workspace leaf", package.package));
    }
    if from == Family::JournalAdapter {
        let allowed = matches!(
            dep.package.as_str(),
            HARNESS_FACADE | JOURNAL | "runvil-types" | "runvil-context"
        ) || (is_dev && dep.package == HOST_FACADE);
        return (!allowed).then(|| {
            "the journal adapter uses only runvil-harness, runvil-types, runvil-context, runvil-journal and dev-only runvil-host".to_owned()
        });
    }
    if from == Family::Harness && name == SCHEDULER {
        return (package.package != "harness-runner"
            || package.dir != Path::new("crates-harness/harness-runner"))
        .then(|| "only harness-runner may use runvil-scheduler within the Harness".to_owned());
    }
    if to == Family::JournalAdapter && !matches!(from, Family::Unaffiliated | Family::Build) {
        return Some("the journal adapter belongs in the application".to_owned());
    }

    if from == Family::Speech && to != Family::Speech {
        return Some("speech crates must be independently consumable".to_owned());
    }
    if to == Family::Speech && from != Family::Speech {
        if matches!(from, Family::Engine | Family::Harness | Family::Host) {
            return Some("speech belongs in the application".to_owned());
        }
        if dep.package != "runvil-speech" {
            return Some("outside crates may use only the runvil-speech facade".to_owned());
        }
    }

    if from == Family::Shared {
        return Some(format!(
            "shared leaf crate {} must not depend on workspace crates",
            package.package
        ));
    }

    if from == Family::Contract {
        let allowed = match package.package.as_str() {
            name if ENGINE_CONTRACTS.contains(&name) || name == "runvil-help-pages" => {
                dep.package == "runvil-types"
            }
            "runvil-plugin" => matches!(
                dep.package.as_str(),
                "runvil-types" | "runvil-vfs" | "runvil-prelude"
            ),
            _ => false,
        };
        if !allowed {
            return Some(format!(
                "contract crate {} must not depend on {}",
                package.package, dep.package
            ));
        }
    }

    if let Some(reason) = plugin_breach(from, to, dep, is_dev) {
        return Some(reason.to_owned());
    }

    match (from, to) {
        (Family::Engine, Family::Harness) => {
            return Some("Engine crates must not depend on Harness crates".to_owned());
        }
        (Family::Engine, Family::Host) => {
            return Some("Engine crates must not depend on Host crates".to_owned());
        }
        (Family::Engine, Family::Contract) if !ENGINE_CONTRACTS.contains(&dep.package.as_str()) => {
            return Some(
                "Engine crates may depend on runvil-prelude, runvil-context and runvil-tools, never runvil-plugin"
                    .to_owned(),
            );
        }
        (Family::Engine, Family::Build | Family::Unaffiliated) => {
            return Some(
                "Engine crates may depend only on crates-engine/*, runvil-types, runvil-vfs, runvil-prelude, runvil-context, and runvil-tools"
                    .to_owned(),
            );
        }
        (Family::Host, Family::Engine | Family::Harness | Family::Build | Family::Unaffiliated) => {
            return Some(
                "Host crates must not depend on Engine, Harness, build-*, or unaffiliated crates"
                    .to_owned(),
            );
        }
        (Family::Harness, Family::Host)
            if dep.package != HOST_HARNESS_BRIDGE && !(is_dev && dep.package == HOST_FACADE) =>
        {
            return Some(
                "Harness crates may depend only on host-plugins (or runvil-host in [dev-dependencies]) in crates-host/*"
                    .to_owned(),
            );
        }
        (Family::Harness, Family::Build | Family::Unaffiliated) => {
            return Some(
                "Harness runtime crates may name only other runtime crates, host-plugins, runvil-engine, runvil-plugin, runvil-prelude, runvil-context, runvil-tools, runvil-help-pages, runvil-vfs, runvil-types, dev-only runvil-host and (harness-runner only) runvil-scheduler"
                    .to_owned(),
            );
        }
        _ => {}
    }

    if from != Family::Host
        && from != Family::Harness
        && from != Family::Build
        && to == Family::Host
        && dep.package != HOST_FACADE
    {
        return Some(
            "outside crates may depend on crates-host/* only through runvil-host".to_owned(),
        );
    }

    if from != Family::Engine
        && from != Family::Build
        && to == Family::Engine
        && !PUBLIC_ENGINE.contains(&dep.package.as_str())
    {
        return Some(
            "outside crates may depend on crates-engine/* only through runvil-engine".to_owned(),
        );
    }

    if from != Family::Harness
        && from != Family::Build
        && to == Family::Harness
        && dep.package != HARNESS_FACADE
    {
        return Some(
            "outside crates may depend on Harness runtime crates only through runvil-harness"
                .to_owned(),
        );
    }

    None
}

fn plugin_breach(from: Family, to: Family, dep: &CrateInfo, is_dev: bool) -> Option<&'static str> {
    let allowed = PLUGIN_CONTRACTS.contains(&dep.package.as_str())
        || dep.package == "runvil-types"
        || (is_dev && matches!(dep.package.as_str(), HARNESS_FACADE | "runvil-context"));
    match (from, to) {
        (Family::Plugin, _) if !allowed => Some(
            "plugin crates may depend only on runvil-plugin, runvil-prelude, runvil-types, runvil-context and runvil-harness (dev-only), and outside libraries",
        ),
        (Family::Engine | Family::Harness | Family::Host, Family::Plugin) => {
            Some("Engine, Harness, and Host crates must not depend on plugin crates")
        }
        _ => None,
    }
}

/// Walks the top-level workspace crate directories and collects every
/// crate manifest.
pub(crate) fn workspace_crates(root: &Path) -> CrateWalk {
    let aliases = crate::manifest::workspace_aliases(root);
    let mut walk = CrateWalk {
        crates: Vec::new(),
        unread: Vec::new(),
        violations: Vec::new(),
    };
    for dir_name in WORKSPACE_CRATE_DIRS {
        let dir = root.join(dir_name);
        if dir.is_dir() {
            walk_crates(root, &dir, &aliases, &mut walk);
        }
    }
    walk
}

/// Walks one directory level: crates are read, manifestless containers are
/// descended into.
fn walk_crates(root: &Path, dir: &Path, aliases: &BTreeMap<String, String>, walk: &mut CrateWalk) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subs: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    subs.sort();
    for sub in subs {
        if !sub.is_dir() {
            continue;
        }
        let manifest_path = sub.join("Cargo.toml");
        if manifest_path.is_file() {
            let rel = sub.strip_prefix(root).unwrap_or(&sub).to_path_buf();
            match read_crate(&manifest_path, rel.clone(), aliases) {
                Ok(info) => walk.crates.push(info),
                Err(reason) => {
                    walk.unread.push(rel);
                    walk.violations.push(reason);
                }
            }
        } else {
            walk_crates(root, &sub, aliases, walk);
        }
    }
}

fn read_crate(
    manifest_path: &Path,
    rel: PathBuf,
    aliases: &BTreeMap<String, String>,
) -> Result<CrateInfo, String> {
    let text = fs::read_to_string(manifest_path)
        .map_err(|err| format!("{}: unreadable manifest: {err}", manifest_path.display()))?;
    let value: toml::Value = toml::from_str(&text)
        .map_err(|err| format!("{}: unparseable manifest: {err}", manifest_path.display()))?;
    let package = value
        .get("package")
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{}: manifest has no package name", manifest_path.display()))?;
    let deps = extract_dep_names(&value, &NON_DEV_DEP_KINDS, aliases);
    let dev_deps = extract_dep_names(&value, &DEV_DEP_KINDS, aliases);
    Ok(CrateInfo {
        package,
        dir: rel,
        deps,
        dev_deps,
    })
}

fn extract_dep_names(
    value: &toml::Value,
    kinds: &[&str],
    aliases: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut names = Vec::new();
    for (_, table) in crate::manifest::dependency_tables(value, kinds) {
        for (key, entry) in table {
            let name = crate::manifest::dependency_name(key, entry, aliases);
            names.push(name.to_owned());
        }
    }
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod tests;
