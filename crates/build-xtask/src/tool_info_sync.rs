//! Sync check for the unified `ToolInfo` source shared across sibling
//! repositories (`runvil-core` and `runvil-plugin-api`).
//!
//! When both sibling repositories sit beside this workspace on disk,
//! `runvil-core/crates/runvil-types/src/tool.rs` and
//! `runvil-plugin-api/crates/runvil-plugin-sdk/src/tool_info.rs` must match
//! byte for byte. In single-repository checkouts such as CI, missing sibling
//! paths are skipped cleanly.

use std::fs;
use std::path::Path;

const CORE_TOOL_REL: [&str; 4] = ["crates", "runvil-types", "src", "tool.rs"];
const PLUGIN_TOOL_REL: [&str; 5] = [
    "runvil-plugin-api",
    "crates",
    "runvil-plugin-sdk",
    "src",
    "tool_info.rs",
];

/// Checks that `crates/runvil-types/src/tool.rs` matches the sibling
/// `runvil-plugin-api` `ToolInfo` source byte for byte when `runvil-plugin-api`
/// sits beside `root`.
#[must_use]
pub(crate) fn tool_info_sync_violations(root: &Path) -> Vec<String> {
    let Some(parent) = root.parent() else {
        return Vec::new();
    };
    let core_tool = CORE_TOOL_REL
        .iter()
        .fold(root.to_path_buf(), |acc, part| acc.join(part));
    let plugin = PLUGIN_TOOL_REL
        .iter()
        .fold(parent.to_path_buf(), |acc, part| acc.join(part));
    if !core_tool.exists() || !plugin.exists() {
        return Vec::new();
    }
    let core_bytes = match fs::read(&core_tool) {
        Ok(bytes) => bytes,
        Err(error) => {
            return vec![format!(
                "{}: unreadable sibling ToolInfo source: {error}",
                core_tool.display()
            )];
        }
    };
    let plugin_bytes = match fs::read(&plugin) {
        Ok(bytes) => bytes,
        Err(error) => {
            return vec![format!(
                "{}: unreadable sibling ToolInfo source: {error}",
                plugin.display()
            )];
        }
    };
    if core_bytes != plugin_bytes {
        return vec![format!(
            "ToolInfo sources drifted: `{}` ({} bytes) != `{}` ({} bytes)",
            core_tool.display(),
            core_bytes.len(),
            plugin.display(),
            plugin_bytes.len()
        )];
    }
    Vec::new()
}

#[cfg(test)]
#[path = "tool_info_sync-tests.rs"]
mod tests;
