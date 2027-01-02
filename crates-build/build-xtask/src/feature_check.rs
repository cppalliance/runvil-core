//! `cargo xtask feature-check` verifies forbidden features and crates do not
//! leak through Cargo feature unification in the root workspace, and compares
//! resolved external dependency features against a committed baseline:
//! - `serde_json` must never enable `preserve_order`.
//! - `ring` must never enter the normal dependency graph.
//! - External dependency feature sets must match `crates-build/feature-baseline.json`.
//!
//! Run `cargo xtask feature-check --update` to regenerate the baseline file.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::Path;
use std::process::{Command, ExitCode};

const BASELINE_REL_PATH: &str = "crates-build/feature-baseline.json";

type FeatureMap = BTreeMap<String, BTreeSet<String>>;

pub(crate) fn run(root: &Path, args: &[String]) -> ExitCode {
    let update = match args {
        [] => false,
        [flag] if flag == "--update" => true,
        _ => {
            eprintln!("usage: cargo xtask feature-check [--update]");
            return ExitCode::from(2);
        }
    };

    let metadata_json = match run_cargo_metadata(root) {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!("feature-check: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut violations = Vec::new();
    match serde_json_preserve_order_violations(&metadata_json) {
        Ok(mut found) => violations.append(&mut found),
        Err(err) => violations.push(err),
    }
    match check_ring_absent(root) {
        Ok(mut found) => violations.append(&mut found),
        Err(err) => violations.push(err),
    }

    if !violations.is_empty() {
        for violation in &violations {
            eprintln!("feature-check: {violation}");
        }
        return ExitCode::FAILURE;
    }

    let snapshot = match extract_feature_snapshot(&metadata_json) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            eprintln!("feature-check: {err}");
            return ExitCode::FAILURE;
        }
    };

    let baseline_path = root.join(BASELINE_REL_PATH);
    if update {
        let serialized = match serialize_baseline(&snapshot.features) {
            Ok(json) => json,
            Err(err) => {
                eprintln!("feature-check: {err}");
                return ExitCode::FAILURE;
            }
        };
        if let Err(err) = fs::write(&baseline_path, serialized) {
            eprintln!("feature-check: failed to write {BASELINE_REL_PATH}: {err}");
            return ExitCode::FAILURE;
        }
        println!(
            "feature-check: updated {BASELINE_REL_PATH} ({} external crates with enabled features)",
            snapshot.features.len()
        );
        return ExitCode::SUCCESS;
    }

    let baseline_bytes = match fs::read(&baseline_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!(
                "feature-check: failed to read {BASELINE_REL_PATH}: {err} (run `cargo xtask feature-check --update`)"
            );
            return ExitCode::FAILURE;
        }
    };
    let baseline = match parse_baseline(&baseline_bytes) {
        Ok(map) => map,
        Err(err) => {
            eprintln!("feature-check: invalid {BASELINE_REL_PATH}: {err}");
            return ExitCode::FAILURE;
        }
    };

    let diffs = diff_features(&baseline, &snapshot.features, &snapshot.blast_radius);
    if diffs.is_empty() {
        println!(
            "feature-check: ok (no preserve_order on serde_json, no ring in normal deps, {} external crates match {BASELINE_REL_PATH})",
            snapshot.features.len()
        );
        ExitCode::SUCCESS
    } else {
        eprintln!(
            "feature-check: resolved features drifted from {BASELINE_REL_PATH} ({} crate(s)):",
            diffs.len()
        );
        for diff in &diffs {
            eprintln!("  {diff}");
        }
        eprintln!(
            "feature-check: inspect with `cargo tree -e features -i <crate>` or update intentionally with `cargo xtask feature-check --update`"
        );
        ExitCode::FAILURE
    }
}

struct FeatureSnapshot {
    features: FeatureMap,
    blast_radius: BTreeMap<String, BTreeSet<String>>,
}

struct FeatureDiff {
    crate_name: String,
    added: Vec<String>,
    removed: Vec<String>,
    dependents: Vec<String>,
}

impl std::fmt::Display for FeatureDiff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:", self.crate_name)?;
        if !self.added.is_empty() {
            write!(f, " +[{}]", self.added.join(", "))?;
        }
        if !self.removed.is_empty() {
            write!(f, " -[{}]", self.removed.join(", "))?;
        }
        if self.dependents.is_empty() {
            write!(f, " (workspace dependents: none)")
        } else {
            write!(f, " (workspace dependents: {})", self.dependents.join(", "))
        }
    }
}

fn cargo_cmd() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

fn run_cargo_metadata(root: &Path) -> Result<Vec<u8>, String> {
    let output = cargo_cmd()
        .current_dir(root)
        .args(["metadata", "--format-version", "1", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .output()
        .map_err(|err| format!("failed to run cargo metadata: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

fn check_ring_absent(root: &Path) -> Result<Vec<String>, String> {
    let output = cargo_cmd()
        .current_dir(root)
        .args([
            "tree",
            "--workspace",
            "--edges",
            "normal",
            "--prefix",
            "none",
            "--manifest-path",
        ])
        .arg(root.join("Cargo.toml"))
        .output()
        .map_err(|err| format!("failed to run cargo tree: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo tree failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(ring_tree_violations(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

fn serde_json_preserve_order_violations(metadata_json: &[u8]) -> Result<Vec<String>, String> {
    let value: serde_json::Value = serde_json::from_slice(metadata_json)
        .map_err(|err| format!("failed to parse cargo metadata JSON: {err}"))?;
    let Some(nodes) = value
        .get("resolve")
        .and_then(|r| r.get("nodes"))
        .and_then(serde_json::Value::as_array)
    else {
        return Err("cargo metadata output missing resolve.nodes".to_owned());
    };

    let mut violations = Vec::new();
    for node in nodes {
        let Some(id) = node.get("id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if !is_serde_json_id(id) {
            continue;
        }
        let has_preserve_order = node
            .get("features")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|feats| feats.iter().any(|f| f.as_str() == Some("preserve_order")));
        if has_preserve_order {
            violations.push(format!(
                "serde_json enables forbidden feature `preserve_order` ({id}); inspect with `cargo tree -e features -i serde_json`"
            ));
        }
    }
    Ok(violations)
}

fn is_serde_json_id(id: &str) -> bool {
    id.contains("#serde_json@") || id.starts_with("serde_json ")
}

fn ring_tree_violations(tree_output: &str) -> Vec<String> {
    let mut violations = Vec::new();
    for line in tree_output.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        if name == "ring" {
            let version = parts.next().unwrap_or("unknown");
            violations.push(format!(
                "forbidden crate `ring` ({version}) entered the normal dependency graph; inspect with `cargo tree -e normal -i ring`"
            ));
            break;
        }
    }
    violations
}

fn extract_feature_snapshot(metadata_json: &[u8]) -> Result<FeatureSnapshot, String> {
    let value: serde_json::Value = serde_json::from_slice(metadata_json)
        .map_err(|err| format!("failed to parse cargo metadata JSON: {err}"))?;

    let Some(packages) = value.get("packages").and_then(serde_json::Value::as_array) else {
        return Err("cargo metadata output missing packages".to_owned());
    };
    let Some(workspace_members) = value
        .get("workspace_members")
        .and_then(serde_json::Value::as_array)
    else {
        return Err("cargo metadata output missing workspace_members".to_owned());
    };
    let Some(nodes) = value
        .get("resolve")
        .and_then(|r| r.get("nodes"))
        .and_then(serde_json::Value::as_array)
    else {
        return Err("cargo metadata output missing resolve.nodes".to_owned());
    };

    let member_ids: BTreeSet<&str> = workspace_members
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();

    let mut id_to_name: BTreeMap<&str, &str> = BTreeMap::new();
    for pkg in packages {
        let Some(id) = pkg.get("id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(name) = pkg.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        id_to_name.insert(id, name);
    }

    let mut features: FeatureMap = BTreeMap::new();
    let mut rev_deps: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut external_ids_by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();

    for node in nodes {
        let Some(id) = node.get("id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if let Some(deps) = node
            .get("dependencies")
            .and_then(serde_json::Value::as_array)
        {
            for dep in deps.iter().filter_map(serde_json::Value::as_str) {
                rev_deps.entry(dep).or_default().push(id);
            }
        }
        if member_ids.contains(id) {
            continue;
        }
        let Some(&name) = id_to_name.get(id) else {
            continue;
        };
        external_ids_by_name.entry(name).or_default().push(id);
        let Some(node_features) = node.get("features").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let enabled: BTreeSet<String> = node_features
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect();
        if !enabled.is_empty() {
            features.entry(name.to_owned()).or_default().extend(enabled);
        }
    }

    let mut blast_radius: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (name, start_ids) in external_ids_by_name {
        let mut visited: BTreeSet<&str> = BTreeSet::new();
        let mut queue: VecDeque<&str> = VecDeque::new();
        for id in start_ids {
            if visited.insert(id) {
                queue.push_back(id);
            }
        }
        let mut dependents: BTreeSet<String> = BTreeSet::new();
        while let Some(current) = queue.pop_front() {
            if let Some(parents) = rev_deps.get(current) {
                for &parent in parents {
                    if member_ids.contains(parent) {
                        if let Some(&member_name) = id_to_name.get(parent) {
                            dependents.insert(member_name.to_owned());
                        }
                    } else if visited.insert(parent) {
                        queue.push_back(parent);
                    }
                }
            }
        }
        if !dependents.is_empty() {
            blast_radius.insert(name.to_owned(), dependents);
        }
    }

    Ok(FeatureSnapshot {
        features,
        blast_radius,
    })
}

fn serialize_baseline(features: &FeatureMap) -> Result<String, String> {
    let mut map = serde_json::Map::new();
    for (crate_name, feats) in features {
        let arr = feats
            .iter()
            .map(|f| serde_json::Value::String(f.clone()))
            .collect();
        map.insert(crate_name.clone(), serde_json::Value::Array(arr));
    }
    let mut json = serde_json::to_string_pretty(&serde_json::Value::Object(map))
        .map_err(|err| format!("failed to serialize baseline JSON: {err}"))?;
    json.push('\n');
    Ok(json)
}

fn parse_baseline(bytes: &[u8]) -> Result<FeatureMap, String> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|err| format!("failed to parse JSON: {err}"))?;
    let Some(obj) = value.as_object() else {
        return Err("expected top-level JSON object".to_owned());
    };
    let mut out = BTreeMap::new();
    for (crate_name, feats_val) in obj {
        let Some(arr) = feats_val.as_array() else {
            return Err(format!("expected feature array for crate `{crate_name}`"));
        };
        let mut feats = BTreeSet::new();
        for item in arr {
            let Some(feat) = item.as_str() else {
                return Err(format!(
                    "expected string feature name for crate `{crate_name}`"
                ));
            };
            feats.insert(feat.to_owned());
        }
        if !feats.is_empty() {
            out.insert(crate_name.clone(), feats);
        }
    }
    Ok(out)
}

fn diff_features(
    baseline: &FeatureMap,
    live: &FeatureMap,
    blast_radius: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<FeatureDiff> {
    let empty = BTreeSet::new();
    let all_crates: BTreeSet<&str> = baseline
        .keys()
        .chain(live.keys())
        .map(String::as_str)
        .collect();
    let mut diffs = Vec::new();
    for crate_name in all_crates {
        let expected = baseline.get(crate_name).unwrap_or(&empty);
        let actual = live.get(crate_name).unwrap_or(&empty);
        let added: Vec<String> = actual.difference(expected).cloned().collect();
        let removed: Vec<String> = expected.difference(actual).cloned().collect();
        if added.is_empty() && removed.is_empty() {
            continue;
        }
        let dependents = blast_radius
            .get(crate_name)
            .map_or_default(|set| set.iter().cloned().collect());
        diffs.push(FeatureDiff {
            crate_name: crate_name.to_owned(),
            added,
            removed,
            dependents,
        });
    }
    diffs
}

#[cfg(test)]
#[path = "feature_check-tests.rs"]
mod tests;
