//! Workspace crate enumeration and one-way dependency rules.

use std::fs;
use std::path::{Path, PathBuf};

/// Parsed manifest summary for one workspace member crate.
#[derive(Debug, Clone)]
pub(crate) struct CrateInfo {
    pub(crate) package: String,
    pub(crate) dir: PathBuf,
    pub(crate) deps: Vec<String>,
    pub(crate) dev_deps: Vec<String>,
}

/// Result of walking `<root>/crates/*`.
#[derive(Debug, Default)]
pub(crate) struct CrateWalk {
    pub(crate) crates: Vec<CrateInfo>,
    pub(crate) violations: Vec<String>,
}

/// Checks the workspace dependency matrix and binary/library target rules.
#[must_use]
pub fn product_boundary_violations(root: &Path) -> Vec<String> {
    let walk = workspace_crates(root);
    let mut violations = walk.violations;
    if walk.crates.is_empty() {
        violations.push(format!(
            "{}: found zero workspace crates under crates/",
            root.display()
        ));
        return violations;
    }

    for krate in &walk.crates {
        check_crate_rules(root, krate, &walk.crates, &mut violations);
    }
    violations
}

fn check_crate_rules(
    root: &Path,
    krate: &CrateInfo,
    all_crates: &[CrateInfo],
    violations: &mut Vec<String>,
) {
    let all_deps: Vec<&str> = krate
        .deps
        .iter()
        .chain(&krate.dev_deps)
        .map(String::as_str)
        .collect();
    match krate.package.as_str() {
        "agent-auth" => check_zero_workspace_crate(krate, all_crates, &all_deps, true, violations),
        "agent-host" => check_zero_workspace_crate(krate, all_crates, &all_deps, false, violations),
        "agent-service" => {
            check_zero_workspace_crate(krate, all_crates, &all_deps, true, violations);
            for dep in &all_deps {
                if matches!(*dep, "reqwest" | "hyper") {
                    violations.push(format!(
                        "{}: `agent-service` must stay lightweight without `{dep}`",
                        krate.dir.display()
                    ));
                }
            }
        }
        "agent-mcp" => check_mcp_crate(krate, &all_deps, violations),
        "runvil-agent" => check_leaf_binary(root, krate, &all_deps, violations),
        "agent-build-checks" => {}
        other => violations.push(format!(
            "{}: unrecognized workspace package `{other}`",
            krate.dir.display()
        )),
    }
}

fn check_zero_workspace_crate(
    krate: &CrateInfo,
    all_crates: &[CrateInfo],
    all_deps: &[&str],
    forbid_plugins: bool,
    violations: &mut Vec<String>,
) {
    for dep in all_deps {
        if *dep == "clap" {
            violations.push(format!(
                "{}: {} must not depend on `clap`",
                krate.dir.display(),
                krate.package
            ));
        }
        if all_crates.iter().any(|other| other.package == *dep) {
            violations.push(format!(
                "{}: {} must depend on zero workspace crates, found `{dep}`",
                krate.dir.display(),
                krate.package
            ));
        }
        if forbid_plugins && (dep.ends_with("-plugin") || *dep == "runvil-plugin-sdk") {
            violations.push(format!(
                "{}: `{}` must not depend on plugin crate `{dep}`",
                krate.dir.display(),
                krate.package
            ));
        }
    }
}

fn check_mcp_crate(krate: &CrateInfo, all_deps: &[&str], violations: &mut Vec<String>) {
    for dep in all_deps {
        if matches!(*dep, "clap" | "agent-build-checks" | "runvil-agent") {
            violations.push(format!(
                "{}: agent-mcp must not depend on `{dep}`",
                krate.dir.display()
            ));
        }
        if dep.ends_with("-plugin") || *dep == "runvil-plugin-sdk" {
            violations.push(format!(
                "{}: `agent-mcp` must not depend directly on plugin crate `{dep}` (plugins belong in `agent-host`)",
                krate.dir.display()
            ));
        }
    }
}

fn check_leaf_binary(
    root: &Path,
    krate: &CrateInfo,
    all_deps: &[&str],
    violations: &mut Vec<String>,
) {
    let lib_rs = root.join(&krate.dir).join("src").join("lib.rs");
    if lib_rs.exists() {
        violations.push(format!(
            "{}: leaf binary crate `runvil-agent` must not expose `src/lib.rs`",
            lib_rs.display()
        ));
    }
    for dep in all_deps {
        if *dep == "agent-build-checks" {
            violations.push(format!(
                "{}: product crate must not depend on `agent-build-checks`",
                krate.dir.display()
            ));
        }
        if dep.ends_with("-plugin") || *dep == "runvil-plugin-sdk" {
            violations.push(format!(
                "{}: `runvil-agent` must not depend directly on plugin crate `{dep}` (plugins belong in `agent-host`)",
                krate.dir.display()
            ));
        }
    }
}

pub(crate) fn workspace_crates(root: &Path) -> CrateWalk {
    let crates_dir = root.join("crates");
    let Ok(entries) = fs::read_dir(&crates_dir) else {
        return CrateWalk {
            crates: Vec::new(),
            violations: vec![format!("{}: unreadable directory", crates_dir.display())],
        };
    };

    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();

    let mut walk = CrateWalk::default();
    for abs_dir in dirs {
        let rel_dir = abs_dir.strip_prefix(root).unwrap_or(&abs_dir).to_path_buf();
        match read_crate_manifest(&abs_dir, &rel_dir) {
            Ok(info) => walk.crates.push(info),
            Err(violation) => walk.violations.push(violation),
        }
    }
    walk
}

fn read_crate_manifest(abs_dir: &Path, rel_dir: &Path) -> Result<CrateInfo, String> {
    let manifest_path = abs_dir.join("Cargo.toml");
    let text = fs::read_to_string(&manifest_path)
        .map_err(|err| format!("{}: unreadable manifest: {err}", manifest_path.display()))?;
    let parsed: toml::Value = toml::from_str(&text)
        .map_err(|err| format!("{}: invalid TOML: {err}", manifest_path.display()))?;
    let Some(package) = parsed
        .get("package")
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
    else {
        return Err(format!(
            "{}: missing [package].name",
            manifest_path.display()
        ));
    };

    Ok(CrateInfo {
        package: package.to_owned(),
        dir: rel_dir.to_path_buf(),
        deps: collect_dep_names(&parsed, &["dependencies", "build-dependencies"]),
        dev_deps: collect_dep_names(&parsed, &["dev-dependencies"]),
    })
}

fn collect_dep_names(manifest: &toml::Value, sections: &[&str]) -> Vec<String> {
    let mut names = Vec::new();
    for section in sections {
        if let Some(table) = manifest.get(*section).and_then(toml::Value::as_table) {
            names.extend(table.keys().cloned());
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for target_cfg in targets.values() {
            for section in sections {
                if let Some(table) = target_cfg.get(*section).and_then(toml::Value::as_table) {
                    names.extend(table.keys().cloned());
                }
            }
        }
    }
    names.sort();
    names.dedup();
    names
}
