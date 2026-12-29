//! CLI JSON compatibility for the shared inspection report.
//!
//! ## Invariants
//!
//! - Scripts can keep indexing `events` and `effects` as arrays. Window
//!   metadata lives next to each array instead of wrapping its records.

use agent_host::{InspectReport, Redactor};
use serde_json::Value;

use crate::diagnostics::Diagnostic;

pub(super) fn render_inspect_json(
    report: InspectReport,
    redactor: &Redactor,
) -> Result<String, Diagnostic> {
    let mut root = report.into_json(redactor);
    if let Some(fields) = root.as_object_mut() {
        for key in ["events", "effects"] {
            if let Some(mut window) = fields.remove(key)
                && let Some(records) = window
                    .as_object_mut()
                    .and_then(|page| page.remove("records"))
            {
                fields.insert(key.into(), records);
                fields.insert(format!("{key}_window"), window);
            }
        }
        for (contents, index) in [("stores", "store_index"), ("vfs", "vfs_index")] {
            if fields.contains_key(contents) {
                fields.remove(index);
            }
        }
    }
    pretty(&root)
}

pub(super) fn pretty(value: &Value) -> Result<String, Diagnostic> {
    serde_json::to_string_pretty(value).map_err(|err| super::json_error(&err))
}
