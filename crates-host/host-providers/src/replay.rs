//! Private provider data is valid only at a known position in its dialect.

use crate::Dialect;
use runvil_types::{BlockContent, Error, MessageBlock, MessageRole, ProviderReplayData};
use serde_json::{Value, json};

pub(crate) const MAX_REPLAY_BYTES: usize = 1024 * 1024;

pub(crate) fn signature(dialect: Dialect, value: &str) -> ProviderReplayData {
    ProviderReplayData {
        provider: dialect.as_str().into(),
        format: match dialect {
            Dialect::Anthropic => "thinking.v1",
            Dialect::Gemini => "thought_signature.v1",
            Dialect::OpenAi | Dialect::OpenAiResponses => {
                unreachable!("OpenAI dialects use separate replay formats")
            }
        }
        .into(),
        payload: json!({"signature":value}),
    }
}

pub(crate) fn opaque(dialect: Dialect, format: &str, payload: Value) -> MessageBlock {
    MessageBlock::new(BlockContent::Opaque(ProviderReplayData {
        provider: dialect.as_str().into(),
        format: format.into(),
        payload,
    }))
}

pub(crate) fn validate(
    dialect: Dialect,
    role: MessageRole,
    block: &MessageBlock,
) -> Result<(), Error> {
    let invalid =
        || Error::invalid_request(format!("incompatible {} replay block", dialect.as_str()));
    let data = match (&block.kind, &block.replay) {
        (BlockContent::Opaque(_), Some(_)) => return Err(invalid()),
        (BlockContent::Opaque(data), None) | (_, Some(data)) => data,
        (_, None) => return Ok(()),
    };
    if role != MessageRole::Assistant || data.provider != dialect.as_str() {
        return Err(invalid());
    }
    let payload = &data.payload;
    let fields = payload.as_object().ok_or_else(invalid)?;
    let nonblank = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    let valid = match (dialect, data.format.as_str(), &block.kind) {
        (Dialect::OpenAi, "mistral_thinking.v1", BlockContent::Reasoning { text: Some(_) }) => {
            !fields.is_empty()
                && fields.iter().all(|(key, value)| match key.as_str() {
                    "signature" => nonblank("signature"),
                    "closed" => value.is_boolean(),
                    _ => false,
                })
        }
        (
            Dialect::OpenAi,
            "thought_signature.v1" | "google_thought_signature.v1",
            BlockContent::ToolCall(call),
        ) => {
            call.executor == runvil_types::ToolExecutor::Client
                && fields.len() == 1
                && nonblank("signature")
        }
        (Dialect::Anthropic, "thinking.v1", BlockContent::Reasoning { text: Some(_) })
        | (
            Dialect::Gemini,
            "thought_signature.v1",
            BlockContent::Text { .. }
            | BlockContent::Reasoning { text: Some(_) }
            | BlockContent::ToolCall(_)
            | BlockContent::Image(_)
            | BlockContent::Document(_),
        ) => fields.len() == 1 && nonblank("signature"),
        (Dialect::Anthropic, "redacted_thinking.v1", BlockContent::Opaque(_)) => {
            fields.len() == 2 && payload["type"] == "redacted_thinking" && nonblank("data")
        }
        (Dialect::Gemini, "function_call.v1", BlockContent::ToolCall(call)) => {
            call.executor == runvil_types::ToolExecutor::Client
                && payload["id"] == call.id
                && (fields.len() == 1 || (fields.len() == 2 && nonblank("signature")))
        }
        (Dialect::Anthropic, "server_result.v1", BlockContent::Opaque(_)) => {
            is_server_result(payload["type"].as_str().unwrap_or_default())
                && nonblank("tool_use_id")
                && (payload["content"].is_object() || payload["content"].is_array())
                && fields
                    .keys()
                    .all(|k| matches!(k.as_str(), "type" | "tool_use_id" | "content" | "caller"))
        }
        (Dialect::Gemini, "code_result.v1", BlockContent::Opaque(_)) => {
            fields.len() == 1 && payload["codeExecutionResult"]["outcome"].is_string()
        }
        _ => false,
    };
    if !valid {
        return Err(invalid());
    }
    if crate::writer::json_len(payload) > MAX_REPLAY_BYTES {
        return Err(Error::invalid_request(format!(
            "replay payload exceeds {MAX_REPLAY_BYTES} bytes"
        )));
    }
    Ok(())
}

pub(crate) fn is_server_result(kind: &str) -> bool {
    matches!(
        kind,
        "web_search_tool_result"
            | "web_fetch_tool_result"
            | "code_execution_tool_result"
            | "bash_code_execution_tool_result"
            | "text_editor_code_execution_tool_result"
            | "tool_search_tool_result"
    )
}
