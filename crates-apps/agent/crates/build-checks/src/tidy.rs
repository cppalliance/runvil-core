//! Workspace lint inheritance and `//! ## Invariants` marker checks.

use std::fs;
use std::path::Path;

const INVARIANT_MARKER: &str = "//! ## Invariants";

/// Verifies workspace lint inheritance and `//! ## Invariants` crate headers.
#[must_use]
pub fn tidy_violations(root: &Path) -> Vec<String> {
    let mut violations = check_root_manifest(root);
    let walk = crate::product::workspace_crates(root);
    violations.extend(walk.violations);

    for krate in &walk.crates {
        let crate_dir = root.join(&krate.dir);
        check_member_lints(&crate_dir.join("Cargo.toml"), &mut violations);
        let entry_file = if krate.package == "runvil-agent" {
            crate_dir.join("src").join("main.rs")
        } else {
            crate_dir.join("src").join("lib.rs")
        };
        check_invariant_marker(&entry_file, &mut violations);
    }
    violations
}

fn check_root_manifest(root: &Path) -> Vec<String> {
    let manifest_path = root.join("..").join("..").join("Cargo.toml");
    let text = match fs::read_to_string(&manifest_path) {
        Ok(text) => text,
        Err(err) => return vec![format!("{}: {err}", manifest_path.display())],
    };
    let parsed: toml::Value = match toml::from_str(&text) {
        Ok(val) => val,
        Err(err) => return vec![format!("{}: {err}", manifest_path.display())],
    };

    let mut violations = Vec::new();
    let rust_lints = parsed
        .get("workspace")
        .and_then(|w| w.get("lints"))
        .and_then(|l| l.get("rust"));
    if rust_lints.and_then(|r| r.get("unreachable_pub")).is_none() {
        violations.push(String::from(
            "root Cargo.toml missing `unreachable_pub` in [workspace.lints.rust]",
        ));
    }
    if rust_lints.and_then(|r| r.get("unsafe_code")).is_none() {
        violations.push(String::from(
            "root Cargo.toml missing `unsafe_code` in [workspace.lints.rust]",
        ));
    }
    violations
}

fn check_member_lints(manifest_path: &Path, violations: &mut Vec<String>) {
    let text = match fs::read_to_string(manifest_path) {
        Ok(text) => text,
        Err(err) => {
            violations.push(format!("{}: {err}", manifest_path.display()));
            return;
        }
    };
    let parsed: toml::Value = match toml::from_str(&text) {
        Ok(val) => val,
        Err(err) => {
            violations.push(format!("{}: {err}", manifest_path.display()));
            return;
        }
    };
    let inherits = parsed
        .get("lints")
        .and_then(|l| l.get("workspace"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false);
    if !inherits {
        violations.push(format!(
            "{}: missing `[lints] workspace = true`",
            manifest_path.display()
        ));
    }
}

fn check_invariant_marker(entry_file: &Path, violations: &mut Vec<String>) {
    let text = match fs::read_to_string(entry_file) {
        Ok(text) => text,
        Err(err) => {
            violations.push(format!("{}: {err}", entry_file.display()));
            return;
        }
    };
    if !text.lines().any(|line| line.trim() == INVARIANT_MARKER) {
        violations.push(format!(
            "{}: missing `{INVARIANT_MARKER}` in crate root docs",
            entry_file.display()
        ));
    }
}
