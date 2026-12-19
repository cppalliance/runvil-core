//! Sync check for the unified `ToolInfo` source shared across sibling
//! repositories (`gateway-client` and `runvil-plugin-api`).
//!
//! When both sibling repositories sit beside this workspace on disk,
//! `gateway-client/crates/gateway-types/src/tool.rs` and
//! `runvil-plugin-api/crates/runvil-plugin-sdk/src/tool_info.rs` must match
//! byte for byte. In single-repository checkouts such as CI, missing sibling
//! paths are skipped cleanly.

use std::fs;
use std::path::Path;

const GATEWAY_TOOL_REL: [&str; 4] = ["crates", "runvil-types", "src", "tool.rs"];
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
    let gateway = GATEWAY_TOOL_REL
        .iter()
        .fold(root.to_path_buf(), |acc, part| acc.join(part));
    let plugin = PLUGIN_TOOL_REL
        .iter()
        .fold(parent.to_path_buf(), |acc, part| acc.join(part));
    if !gateway.exists() || !plugin.exists() {
        return Vec::new();
    }
    let gateway_bytes = match fs::read(&gateway) {
        Ok(bytes) => bytes,
        Err(error) => {
            return vec![format!(
                "{}: unreadable sibling ToolInfo source: {error}",
                gateway.display()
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
    if gateway_bytes != plugin_bytes {
        return vec![format!(
            "ToolInfo sources drifted: `{}` ({} bytes) != `{}` ({} bytes)",
            gateway.display(),
            gateway_bytes.len(),
            plugin.display(),
            plugin_bytes.len()
        )];
    }
    Vec::new()
}

#[cfg(test)]
#[path = "tool_info_sync-tests.rs"]
mod tests;
