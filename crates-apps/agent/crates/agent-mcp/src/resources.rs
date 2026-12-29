//! Read-only MCP resources (`resources/list`, `resources/templates/list`,
//! `resources/read`) backed by `PluginSet::help`, `docs/model-card.md`, and
//! masked `agent-auth` role/provider status.

use agent_host::{Diagnostic, ExitKind, PluginOptions, Redactor, SharedRuntime};
use rmcp::model::{Resource, ResourceTemplate};
use serde_json::json;

/// Static resource entries returned by `resources/list` (kept compact for IDE
/// `@`-mention pickers).
#[must_use]
pub(crate) fn list_resources() -> Vec<Resource> {
    vec![
        Resource::new("runvil://docs/index", "Runvil Help Index")
            .with_description("Commands, tool names, workflow keywords, Engine and Pack topics.")
            .with_mime_type("text/markdown"),
        Resource::new("runvil://docs/model-card", "Runvil Authoring & Debug Card")
            .with_description("Write, check, run and debug a first prompt.")
            .with_mime_type("text/markdown"),
        Resource::new("runvil://models/roles", "Runvil Model Role Bindings")
            .with_description("Active role bindings in this daemon.")
            .with_mime_type("application/json"),
    ]
}

/// Parameterized URI templates returned by `resources/templates/list`.
#[must_use]
pub(crate) fn list_resource_templates() -> Vec<ResourceTemplate> {
    vec![
        ResourceTemplate::new("runvil://docs/{topic}", "Runvil help topic")
            .with_description(
                "Try replay, jobs, mcp-server, workspaces, engine/models or std/read.",
            )
            .with_mime_type("text/markdown"),
    ]
}

/// Reads one `runvil://` resource URI. Returns `(mime_type, text)` or a
/// descriptive error string.
pub(crate) async fn read_resource(
    uri: &str,
    no_keyring: bool,
    runtime: &SharedRuntime,
) -> Result<(&'static str, String), String> {
    if let Some(topic) = uri.strip_prefix("runvil://docs/") {
        let trimmed = topic.trim().trim_matches('/');
        let topics = if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![trimmed.to_owned()]
        };
        let md = help(runtime, topics)
            .await
            .map_err(|(diag, redactor)| diag.render_text(&redactor))?;
        return Ok(("text/markdown", md));
    }
    if uri == "runvil://models/roles" {
        let payload = json!({"storage":if no_keyring {"disabled (--no-keyring)"}else{"startup snapshot"},"roles":runtime.role_defaults()});
        let text = runtime.redactor().redact_json(&payload).to_string();
        return Ok(("application/json", text));
    }
    let uri = runtime.redactor().redact_str(uri);
    Err(format!(
        "unknown resource URI `{uri}` (expected `runvil://docs/index`, `runvil://docs/model-card`, `runvil://docs/{{topic}}`, or `runvil://models/roles`)"
    ))
}

pub(crate) async fn help(
    runtime: &SharedRuntime,
    topics: Vec<String>,
) -> Result<String, (Diagnostic, Redactor)> {
    let redactor = runtime.redactor();
    let runtime = runtime.clone();
    tokio::task::spawn_blocking(move || runtime.render_help(&PluginOptions::default(), &topics))
        .await
        .map_err(|_| {
            (
                Diagnostic::new(
                    ExitKind::UsageOrCheck,
                    "mcp.internal",
                    "Help worker failed.",
                    "",
                    "Check daemon health.",
                ),
                redactor.clone(),
            )
        })?
        .map_err(|failure| {
            (
                Diagnostic::from_host_failure(&failure),
                failure.redactor().clone(),
            )
        })
        .map(|text| redactor.redact_str(&text).into_owned())
}
