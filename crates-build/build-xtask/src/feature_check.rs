//! `cargo xtask feature-check` verifies forbidden features and crates do not
//! leak through Cargo feature unification in the root workspace:
//! - `serde_json` must never enable `preserve_order`.
//! - `ring` must never enter the normal dependency graph.

use std::path::Path;
use std::process::{Command, ExitCode};

pub(crate) fn run(root: &Path, args: &[String]) -> ExitCode {
    if !args.is_empty() {
        eprintln!("usage: cargo xtask feature-check");
        return ExitCode::from(2);
    }

    let mut violations = Vec::new();
    match check_serde_json_preserve_order(root) {
        Ok(mut found) => violations.append(&mut found),
        Err(err) => violations.push(err),
    }
    match check_ring_absent(root) {
        Ok(mut found) => violations.append(&mut found),
        Err(err) => violations.push(err),
    }

    if violations.is_empty() {
        println!("feature-check: ok (no preserve_order on serde_json, no ring in normal deps)");
        ExitCode::SUCCESS
    } else {
        for violation in &violations {
            eprintln!("feature-check: {violation}");
        }
        ExitCode::FAILURE
    }
}

fn cargo_cmd() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

fn check_serde_json_preserve_order(root: &Path) -> Result<Vec<String>, String> {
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
    serde_json_preserve_order_violations(&output.stdout)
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

#[cfg(test)]
#[path = "feature_check-tests.rs"]
mod tests;
