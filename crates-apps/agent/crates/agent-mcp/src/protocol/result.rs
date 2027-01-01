//! The same content and recovery information for immediate and deferred calls.

use std::fmt::Write as _;
use std::sync::Arc;

use agent_host::{Operation, Redactor};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use serde_json::{Value, json};

pub(super) fn definition(op: &Operation) -> Tool {
    let hints = ToolAnnotations::new()
        .read_only(op.read_only)
        .destructive(op.destructive)
        .idempotent(op.idempotent)
        .open_world(op.open_world);
    let Value::Object(input) = op.input_schema() else {
        unreachable!("the catalog builds object schemas")
    };
    Tool::new(op.tool_name(), op.description, input)
        .with_title(op.title)
        .with_annotations(hints)
        .with_raw_output_schema(Arc::new(output_schema(op.name)))
}

fn output_schema(name: &str) -> JsonObject {
    let fields = match name {
        "check" => json!({"ok":{"type":"boolean"},"included_prompts":{"type":"integer"}}),
        "describe" => json!({
            "prompt":{"type":"string"},"name":{"type":"string"},"title":{"type":"string"},
            "description":{"type":"string"},"max_tool_iterations":{"type":"integer"},
            "annotations":{"type":"object"},"args":{"type":"object"},"models":{"type":"object"},
            "packs":{"type":"array","items":{"type":"string"}},
            "linked_prompts":{"type":"array","items":{"type":"string"}},
            "warnings":{"type":"array","items":{"type":"string"}}
        }),
        "doc" => json!({"markdown":{"type":"string"}}),
        "open" | "get-workspace" => json!({
            "workspace_id":{"type":"string"},"prompts":{"type":"array","items":{"type":"string"}}
        }),
        "close" => json!({"closed":{"type":"boolean"}}),
        "models" => json!({"roles":{"type":"object"},"providers":{"type":"array"}}),
        "runs" => {
            json!({"journal":{"type":"string"},"runs":{"type":"array","items":{"type":"object"}}})
        }
        "inspect" => json!({"journal":{"type":"string"},"run":{"type":"object"}}),
        "export" => json!({"directory":{"type":"string"},"file_count":{"type":"integer"}}),
        "run" | "replay" | "get-job" | "cancel" => json!({
            "job_id":{"type":"string"},"status":{"type":"string"},"output":{"type":"string"},
            "output_path":{"type":"string"},"output_truncated":{"type":"boolean"},
            "journal":{"type":"string"},"run_id":{"type":["integer","null"]},
            "pause_seq":{"type":"integer"},"cancel_requested":{"type":"boolean"},
            "warnings":{"type":"array","items":{"type":"string"}}
        }),
        _ => unreachable!("missing MCP output schema for {name}"),
    };
    let mut fields = fields;
    fields["diagnostic"] = json!({"type":"object"});
    fields["error_text"] = json!({"type":"string"});
    fields["next_step"] = json!({"type":"string"});
    fields["exit_code"] = json!({"type":"integer"});
    JsonObject::from_iter([
        ("type".into(), json!("object")),
        ("properties".into(), fields),
    ])
}

fn text(payload: &Value, is_error: bool) -> String {
    if let Some(markdown) = payload["markdown"].as_str() {
        return markdown.to_owned();
    }
    if payload["job_id"].is_null() && !is_error {
        return payload.to_string();
    }
    let mut message = if let Some(error) = payload["error_text"].as_str() {
        error.to_owned()
    } else if let Some(output) = payload["output"].as_str() {
        output.to_owned()
    } else if let Some(path) = payload["output_path"].as_str() {
        format!("Saved output to {path}.")
    } else {
        payload["status"].as_str().unwrap_or("Failed").to_owned()
    };
    if payload["output_truncated"] == true {
        message.push_str("\nOutput preview truncated.");
    }
    if let Some(id) = payload["job_id"].as_str() {
        let _ = write!(message, "\njob_id: {id}");
    }
    if let (Some(path), Some(id)) = (payload["journal"].as_str(), payload["run_id"].as_i64()) {
        let _ = write!(message, "\njournal: {path}, run_id: {id}");
    }
    if let Some(seq) = payload["pause_seq"].as_u64() {
        let _ = write!(message, ", pause_seq: {seq}");
    }
    if let Some(warnings) = payload["warnings"].as_array() {
        for warning in warnings.iter().filter_map(Value::as_str) {
            let _ = write!(message, "\nWarning: {warning}");
        }
    }
    if !is_error && let Some(next) = payload["next_step"].as_str() {
        let _ = write!(message, "\n{next}");
    }
    message
}

pub(crate) fn format_result(payload: Value, is_error: bool) -> CallToolResult {
    // The resource and tool share the same already-redacted Markdown.
    let payload = if payload.get("markdown").is_some() {
        payload
    } else {
        Redactor::from_env(None).redact_json(&payload)
    };
    let message = text(&payload, is_error);
    assemble(payload, is_error, vec![ContentBlock::text(message)])
}

fn assemble(payload: Value, is_error: bool, blocks: Vec<ContentBlock>) -> CallToolResult {
    let mut result = if is_error {
        CallToolResult::error(blocks)
    } else {
        CallToolResult::success(blocks)
    };
    result.structured_content = Some(payload);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_catalog_operation_declares_its_result_and_diagnostic_fields() {
        let diag = agent_host::Diagnostic::new(
            agent_host::ExitKind::Runtime,
            "test",
            "failed",
            "",
            "retry",
        );
        let payload = crate::error::diagnostic_payload(&diag, &Redactor::default());
        for op in agent_host::operations() {
            let schema = definition(op).output_schema.unwrap();
            let fields = schema["properties"].as_object().unwrap();
            for name in payload.as_object().unwrap().keys() {
                assert!(fields.contains_key(name), "{}: {name}", op.name);
            }
            let job = op.option("job_id").is_some() || matches!(op.name, "run" | "replay");
            assert_eq!(fields.contains_key("job_id"), job, "{}", op.name);
        }
    }

    #[test]
    fn rich_content_stays_ordered_and_separate_from_recovery_fields() {
        let result = assemble(
            json!({"job_id":"j"}),
            false,
            vec![
                ContentBlock::text("Preview"),
                ContentBlock::image("AQID", "image/png"),
            ],
        );
        let reply = json!(result);
        assert_eq!(reply["content"][0]["text"], "Preview");
        assert_eq!(
            reply["content"][1],
            json!({"type":"image","data":"AQID","mimeType":"image/png"})
        );
        assert_eq!(reply["structuredContent"]["job_id"], "j");
    }

    #[test]
    fn error_responses_preserve_diagnostics() {
        let payload = json!({"error_text":"failed","diagnostic":{"code":"lua.runtime"}});
        let result = format_result(payload.clone(), true);
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.content[0].as_text().unwrap().text, "failed");
        assert_eq!(result.structured_content, Some(payload));
    }
}
