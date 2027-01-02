//! Resolves one consumer at a time so sibling features cannot change its graph.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

#[derive(Clone, Copy)]
pub(crate) enum Edges {
    Production,
    IncludingDev,
}

impl Edges {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Production => "normal,build",
            Self::IncludingDev => "normal,build,dev",
        }
    }
}

/// Returns package names in stable order, excluding the consumer itself.
pub(crate) fn dependencies(
    root: &Path,
    package: &str,
    edges: Edges,
) -> Result<BTreeSet<String>, String> {
    let output = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .current_dir(root)
        .args(["tree", "--quiet", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .args(["--package", package, "--all-features"])
        .args(["--target", "all", "--edges", edges.as_str()])
        .args(["--prefix", "none"])
        .output()
        .map_err(|err| format!("cargo did not start: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo tree failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| *name != package && !name.starts_with('['))
        .map(str::to_owned)
        .collect())
}
