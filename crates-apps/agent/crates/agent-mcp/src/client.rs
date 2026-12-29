//! One ordinary tool call per shell invocation. A dropped reply is not a
//! reason to run a prompt, export files, or request cancellation again.

use std::sync::Arc;
use std::time::Duration;

use agent_host::Operation;
use agent_service::{DaemonInfo, ServiceConfig};
use rmcp::ServiceExt;
pub use rmcp::model::CallToolResult;
use rmcp::model::{CallToolRequestParams, JsonObject, Tool};
use rmcp::service::{Peer, RoleClient};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::common::client_side_sse::NeverRetry;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

use crate::McpError;

/// Call one catalog verb on the local daemon, starting it for fresh work only.
/// Resolve caller paths and stdin before calling. The result includes tool
/// failures; inspect `is_error` and `structured_content` for the outcome.
///
/// # Errors
/// Returns an error on invalid arguments, missing daemon state, incompatible
/// discovery or protocol failure. Only [`McpError::ReplyUnavailable`] can
/// indicate a submitted job. Look up a keyed submission with `get-job`
/// before considering another run.
pub async fn call_daemon(verb: &str, arguments: JsonObject) -> Result<CallToolResult, McpError> {
    let op = agent_host::operation(verb)
        .ok_or_else(|| McpError::Config(format!("Unknown daemon command: {verb}")))?;
    op.validate(&arguments).map_err(McpError::Config)?;
    let (info, verify) = discover(uses_handle(op, &arguments)).await?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5))
        .build()?;
    let mut config = StreamableHttpClientTransportConfig::with_uri(info.mcp_url())
        .reinit_on_expired_session(false);
    config.retry_config = Arc::new(NeverRetry::default());
    let transport = StreamableHttpClientTransport::with_client(http, config);
    let mut client = ().serve(transport).await.map_err(|e| McpError::Unavailable(e.to_string()))?;
    let result = submit(client.peer(), op, arguments, verify).await;
    // Session cleanup cannot change a job's outcome or invalidate its receipt.
    let _ = client.close_with_timeout(Duration::from_secs(2)).await;
    result
}

fn uses_handle(op: &Operation, arguments: &JsonObject) -> bool {
    // get-job still targets an existing job when selected by retry_key.
    op.option("job_id").is_some() || arguments.contains_key("workspace_id")
}

async fn discover(existing: bool) -> Result<(DaemonInfo, bool), McpError> {
    let build = agent_service::current_build_id();
    if let Some((info, health)) = agent_service::read_live_daemon(&agent_service::run_dir()).await?
    {
        let verify = info.build_id != build || health.build_id != build;
        return Ok((info, verify));
    }
    if existing {
        return Err(McpError::Unavailable(
            "The daemon holding this handle is unavailable. A lost job's outcome may be unknown."
                .into(),
        ));
    }
    let info = agent_service::ensure_running(&ServiceConfig::default()).await?;
    let verify = info.build_id != build;
    Ok((info, verify))
}

async fn submit(
    peer: &Peer<RoleClient>,
    op: &Operation,
    arguments: JsonObject,
    verify: bool,
) -> Result<CallToolResult, McpError> {
    if verify {
        let tools = peer
            .list_all_tools()
            .await
            .map_err(|e| McpError::Unavailable(e.to_string()))?;
        if !matches_catalog(op, &tools) {
            return Err(McpError::Unavailable(format!(
                "The running daemon advertises a different interface for {}. \
                 Nothing was submitted. Use a matching CLI or finish existing jobs before upgrading.",
                op.tool_name()
            )));
        }
    }
    // Peer::call_tool sends exactly once. RunningService::call_tool can
    // automatically submit further rounds on input_required.
    let params = CallToolRequestParams::new(op.tool_name()).with_arguments(arguments);
    peer.call_tool(params)
        .await
        .map_err(|error| McpError::ReplyUnavailable {
            tool: op.tool_name(),
            detail: error.to_string(),
        })
}

fn matches_catalog(op: &Operation, tools: &[Tool]) -> bool {
    let name = op.tool_name();
    let mut matches = tools.iter().filter(|tool| tool.name == name);
    let Some(tool) = matches.next() else {
        return false;
    };
    matches.next().is_none() && op.input_schema().as_object() == Some(tool.input_schema.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cross_build_dispatch_requires_one_exact_schema() {
        let op = agent_host::operation("replay").unwrap();
        let mut tool = Tool::new(
            op.tool_name(),
            op.description,
            op.input_schema().as_object().unwrap().clone(),
        );
        assert!(matches_catalog(op, std::slice::from_ref(&tool)));
        assert!(!matches_catalog(op, &[]));
        assert!(!matches_catalog(op, &[tool.clone(), tool.clone()]));
        let mut schema = op.input_schema();
        schema["properties"]["step"]["enum"] = json!(["section"]);
        tool.input_schema = Arc::new(schema.as_object().unwrap().clone());
        assert!(!matches_catalog(op, std::slice::from_ref(&tool)));
        schema["properties"].as_object_mut().unwrap().remove("step");
        tool.input_schema = Arc::new(schema.as_object().unwrap().clone());
        assert!(!matches_catalog(op, &[tool]));
    }

    #[test]
    fn stateful_calls_cannot_start_a_replacement_daemon() {
        for (verb, args, existing) in [
            ("get-job", json!({"retry_key":"key"}), true),
            ("cancel", json!({"job_id":"job"}), true),
            ("close", json!({"workspace_id":"id"}), true),
            ("get-workspace", json!({"workspace_id":"id"}), true),
            ("run", json!({"workspace_id":"id"}), true),
            ("check", json!({"workspace_id":"id"}), true),
            ("replay", json!({"workspace_id":"id"}), true),
            ("run", json!({"workspace":"dir","retry_key":"key"}), false),
            ("runs", json!({"journal":"runs.db"}), false),
        ] {
            let op = agent_host::operation(verb).unwrap();
            assert_eq!(
                uses_handle(op, args.as_object().unwrap()),
                existing,
                "{verb}"
            );
        }
    }
}
