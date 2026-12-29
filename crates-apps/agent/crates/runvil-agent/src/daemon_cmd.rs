//! Terminal presentation for daemon results. The daemon owns credentials,
//! admission and execution; a pending receipt is already a successful call.

use std::process::ExitCode;

use agent_host::Redactor;
use agent_mcp::{CallToolResult, McpError};
use serde_json::json;

use crate::cli::DaemonArgs;
use crate::diagnostics::{Diagnostic, ErrorFormat, ExitKind};
use crate::{emit_stdout, render_error};

pub(crate) async fn execute(args: DaemonArgs) -> ExitCode {
    let keyed_submission = args.verb != "get-job" && args.arguments.contains_key("retry_key");
    match agent_mcp::call_daemon(args.verb, args.arguments).await {
        Ok(reply) => emit(&reply, args.json, args.error_format),
        Err(error) => {
            let (kind, fix) = match error {
                McpError::Config(_) => (
                    ExitKind::UsageOrCheck,
                    "Check the arguments and that the CLI and daemon support the same operation.",
                ),
                McpError::ReplyUnavailable { .. } if keyed_submission => (
                    ExitKind::Runtime,
                    "Look up the saved key with `runvil daemon get-job --retry-key KEY`. A miss can be inconclusive.",
                ),
                _ => (
                    ExitKind::Runtime,
                    "Check `runvil service status` and any recordings or side effects before repeating work.",
                ),
            };
            let diag = Diagnostic::new(
                kind,
                "daemon.call",
                error.to_string(),
                "The CLI could not obtain a daemon result.",
                fix,
            );
            render_error(&diag, args.error_format, &Redactor::from_env(None))
        }
    }
}

fn emit(reply: &CallToolResult, json: bool, format: ErrorFormat) -> ExitCode {
    let code = exit_code(reply);
    if json {
        let Some(body) = &reply.structured_content else {
            let diag = Diagnostic::new(
                ExitKind::Runtime,
                "daemon.result",
                "The daemon did not return a structured result.",
                text(reply),
                "Check the job or recording before repeating work.",
            );
            return render_error(&diag, format, &Redactor::from_env(None));
        };
        let written = emit_stdout(&body.to_string(), format);
        if written != ExitCode::SUCCESS {
            return written;
        }
    }
    if code != 0 {
        eprintln!("{}", failure(reply, format));
        ExitCode::from(code)
    } else if json {
        ExitCode::SUCCESS
    } else {
        emit_stdout(&text(reply), format)
    }
}

fn exit_code(reply: &CallToolResult) -> u8 {
    reply
        .structured_content
        .as_ref()
        .and_then(|body| body["exit_code"].as_u64())
        .and_then(|n| u8::try_from(n).ok())
        .filter(|&n| n != 0)
        .unwrap_or_else(|| u8::from(reply.is_error.unwrap_or(false)))
}

fn failure(reply: &CallToolResult, format: ErrorFormat) -> String {
    if format == ErrorFormat::Json {
        if let Some(body) = &reply.structured_content {
            return body.get("diagnostic").unwrap_or(body).to_string();
        }
        return json!({"code":"daemon.call", "message":text(reply)}).to_string();
    }
    text(reply)
}

fn text(reply: &CallToolResult) -> String {
    let mut message = reply
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|t| t.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(body) = &reply.structured_content {
        if message.is_empty() {
            message = body["error_text"]
                .as_str()
                .or_else(|| body["diagnostic"]["message"].as_str())
                .or_else(|| body["output"].as_str())
                .map_or_else(|| body.to_string(), str::to_owned);
        }
        if matches!(body["status"].as_str(), Some("running" | "queued"))
            && let Some(id) = body["job_id"].as_str()
        {
            return format!("{message}\nCheck: runvil daemon get-job {id} --wait-seconds 25");
        }
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_is_not_a_completed_run() {
        let reply = CallToolResult::structured(json!({"status":"running","job_id":"job-7"}));
        assert_eq!(exit_code(&reply), 0);
        assert!(text(&reply).contains("runvil daemon get-job job-7 --wait-seconds 25"));
    }

    #[test]
    fn errors_use_the_structured_category_and_daemon_diagnostic() {
        let reply: CallToolResult = serde_json::from_value(json!({
            "isError":true,
            "structuredContent":{"exit_code":4,"diagnostic":{"code":"run.canceled"}},
            "content":[{"type":"text","text":"Canceled."},{"type":"text","text":"Check the journal."}]
        })).unwrap();
        assert_eq!(exit_code(&reply), 4);
        assert_eq!(
            failure(&reply, ErrorFormat::Json),
            r#"{"code":"run.canceled"}"#
        );
        assert_eq!(
            failure(&reply, ErrorFormat::Text),
            "Canceled.\nCheck the journal."
        );
        assert_eq!(exit_code(&CallToolResult::error(Vec::new())), 1);
    }
}
