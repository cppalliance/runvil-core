//! Chat Completions request encoding. Keep ordinary messages in string form.

use runvil_types::{
    BlockKind, Error, Executor, InferenceRequest, Message, ResultPart, Role, Thinking, ToolResult,
};
use serde_json::{Value, json};

pub(crate) fn request(req: &InferenceRequest) -> Result<Value, Error> {
    let mut body = json!({
        "model":req.model().name(),
        "stream":true,
        "stream_options":{"include_usage":true}
    });
    let mut messages = Vec::new();
    for group in req.messages().chunk_by(|a, b| a.role == b.role) {
        if group[0].role == Role::Tool {
            for block in group.iter().flat_map(|m| &m.blocks) {
                if let BlockKind::ToolResult(result) = &block.kind {
                    messages.push(tool_message(result)?);
                }
            }
        } else {
            messages.push(message(group)?);
        }
    }
    body["messages"] = Value::Array(messages);
    if !req.tools().is_empty() {
        body["tools"] = req.tools().iter().map(|tool| json!({
            "type":"function",
            "function":{"name":tool.name,"description":tool.description,"parameters":tool.input_schema}
        })).collect();
        body["tool_choice"] = json!("auto");
    }
    let options = req.options();
    if let Some(value) = options.temperature {
        body["temperature"] = json!(value);
    }
    if let Some(value) = options.max_tokens {
        body["max_tokens"] = json!(value);
    }
    if let Some(thinking) = options.thinking {
        if thinking == Thinking::Adaptive {
            return Err(Error::invalid_request(
                "Chat Completions cannot request adaptive thinking",
            ));
        }
        body["chat_template_kwargs"] = json!({"enable_thinking":thinking == Thinking::Enabled});
    }
    Ok(body)
}

fn tool_message(result: &ToolResult) -> Result<Value, Error> {
    let mut texts = Vec::new();
    for part in &result.content {
        let ResultPart::Text { text } = part else {
            return Err(Error::invalid_request(
                "Chat Completions requires text tool results",
            ));
        };
        texts.push(text.as_str());
    }
    let text = texts.join("\n");
    // The protocol has no error bit on a tool message. Keep the distinction
    // in the tool output, not in an unrecognized top-level field.
    let content = if result.is_error {
        json!({"error":text}).to_string()
    } else {
        text
    };
    Ok(json!({"role":"tool","tool_call_id":result.call_id,"content":content}))
}

fn message(group: &[Message]) -> Result<Value, Error> {
    let role = group[0].role;
    let mut value = json!({"role":role});
    let mut calls = Vec::new();
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut refusal = String::new();
    let multipart = group
        .iter()
        .flat_map(|m| &m.blocks)
        .any(|b| matches!(b.kind, BlockKind::Image(_) | BlockKind::Document(_)));
    for item in group {
        if role != Role::Assistant && !parts.is_empty() {
            parts.push(json!({"type":"text","text":"\n\n"}));
        }
        if role != Role::Assistant
            && !text.is_empty()
            && item
                .blocks
                .iter()
                .any(|b| matches!(&b.kind, BlockKind::Text {text,..} if !text.is_empty()))
        {
            text.push_str("\n\n");
        }
        for block in &item.blocks {
            match &block.kind {
                BlockKind::Text { text: piece, .. } if calls.is_empty() && refusal.is_empty() => {
                    if multipart {
                        parts.push(json!({"type":"text","text":piece}));
                    } else {
                        text.push_str(piece);
                    }
                }
                BlockKind::Image(image) if role == Role::User => {
                    parts.push(json!({"type":"image_url","image_url":{"url":image.url}}));
                }
                BlockKind::Document(doc) if role == Role::User && doc.url.starts_with("data:") => {
                    parts.push(
                        json!({"type":"file","file":{"filename":"document","file_data":doc.url}}),
                    );
                }
                BlockKind::Reasoning { text: Some(piece) }
                    if calls.is_empty() && text.is_empty() && refusal.is_empty() =>
                {
                    reasoning.push_str(piece);
                }
                BlockKind::Refusal { text: piece } if calls.is_empty() => refusal.push_str(piece),
                BlockKind::ToolCall(call) if call.executor == Executor::Client => {
                    let mut item = json!({"type":"function","id":call.id,"function":{
                        "name":call.name,"arguments":call.arguments().to_json_string()
                    }});
                    if let Some(data) = &block.replay {
                        let target = if data.format == "google_thought_signature.v1" {
                            &mut item["extra_content"]["google"]
                        } else {
                            &mut item
                        };
                        target["thought_signature"] = data.payload["signature"].clone();
                    }
                    calls.push(item);
                }
                _ => {
                    return Err(Error::invalid_request(
                        "Chat Completions cannot preserve this block or its position",
                    ));
                }
            }
        }
    }
    value["content"] = if multipart {
        Value::Array(parts)
    } else {
        Value::String(text)
    };
    if !reasoning.is_empty() {
        value["reasoning_content"] = Value::String(reasoning);
    }
    if !refusal.is_empty() {
        value["refusal"] = Value::String(refusal);
    }
    if !calls.is_empty() {
        value["tool_calls"] = Value::Array(calls);
    }
    Ok(value)
}

#[cfg(test)]
#[path = "openai-tests.rs"]
mod tests;
