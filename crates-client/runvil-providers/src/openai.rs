//! Chat Completions request encoding. Keep ordinary messages in string form.

use crate::{Dialect, apply_profile};
use runvil_types::{
    BlockContent, Error, InferenceOptions, Message, MessageRole, ModelDescriptor, ModelId,
    ThinkingActivation, ThinkingRequest, ThinkingSupport, ToolExecutor, ToolOffer, ToolReply,
    ToolReplyPart,
};
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Switch {
    Kimi,
    Effort,
    Other,
}

fn switch(provider: &str, model: &str) -> Switch {
    match (provider, model) {
        // K2 exposes a switch. K3 always reasons and rejects the switch.
        ("moonshot", "kimi-k2.6" | "kimi-k2.7-code" | "kimi-k2.7-code-highspeed") => Switch::Kimi,
        ("openai" | "moonshot" | "xai" | "cohere" | "stepfun" | "groq" | "mistral", _) => {
            Switch::Effort
        }
        _ => Switch::Other,
    }
}

pub(crate) fn apply_defaults(provider: &str, info: &mut ModelDescriptor) {
    if info.thinking() == Some(ThinkingSupport::Switchable)
        && info.controls.default_thinking != Some(true)
        && switch(provider, info.id().name()) == Switch::Effort
    {
        info.controls.thinking_on = ThinkingActivation::DefaultEffort;
        if info.default_effort.is_none()
            && let [only] = info.effort_levels.as_slice()
        {
            info.default_effort = Some(only.clone());
        }
    }
}

pub(crate) fn request(
    provider: &str,
    model_id: &ModelId,
    messages_in: &[Message],
    tools: &[ToolOffer],
    options: &InferenceOptions,
    deployment: Option<&ModelDescriptor>,
) -> Result<Value, Error> {
    let mut body = json!({
        "model":model_id.name(),
        "stream":true,
        "stream_options":{"include_usage":true}
    });
    let mut messages = Vec::new();
    for group in messages_in.chunk_by(|a, b| a.role == b.role) {
        if group[0].role == MessageRole::Tool {
            for block in group.iter().flat_map(|m| &m.blocks) {
                if let BlockContent::ToolReply(result) = &block.kind {
                    messages.push(tool_message(result)?);
                }
            }
        } else {
            messages.push(message(provider, group)?);
        }
    }
    body["messages"] = Value::Array(messages);
    if !tools.is_empty() {
        body["tools"] = tools.iter().map(|tool| json!({
            "type":"function",
            "function":{"name":tool.name,"description":tool.description,"parameters":tool.input_schema}
        })).collect();
        body["tool_choice"] = json!("auto");
    }
    if let Some(value) = options.temperature {
        body["temperature"] = json!(value);
    }
    if let Some(value) = options.max_tokens {
        let field = if provider == "openai" {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body[field] = json!(value);
    }
    if let Some(mode) = options.thinking {
        if deployment.is_some_and(|info| info.controls.verified_template_switch) {
            body["chat_template_kwargs"] =
                json!({"enable_thinking": mode == ThinkingRequest::Enabled});
        } else {
            reasoning(provider, model_id, options, deployment, mode, &mut body)?;
        }
    }
    Ok(body)
}

fn reasoning(
    provider: &str,
    model_id: &ModelId,
    options: &InferenceOptions,
    deployment: Option<&ModelDescriptor>,
    mode: ThinkingRequest,
    body: &mut Value,
) -> Result<(), Error> {
    use ThinkingRequest::{Adaptive, Disabled, Enabled};

    let enabled = mode != Disabled;
    let toggle = if enabled { "enabled" } else { "disabled" };
    let model = model_id.name();
    let effort = options.effort.as_ref();
    let wire = switch(provider, model);
    let facts = || {
        let mut pinned;
        let info = if let Some(info) = deployment {
            info
        } else {
            pinned = ModelDescriptor::new(model_id.clone(), "", None, None);
            apply_profile(provider, Dialect::OpenAi, &mut pinned);
            &pinned
        };
        (info.thinking(), info.controls.default_thinking)
    };
    if !enabled && effort.is_some() {
        return Err(Error::setup(
            "conflicting_settings",
            "Chat Completions reasoning effort requires thinking on",
        ));
    }
    match (provider, mode, effort, options.thinking_budget) {
        ("openrouter", Enabled, Some(level), None) => {
            body["reasoning"] = json!({"effort":level});
        }
        ("openrouter", Enabled, None, Some(tokens)) => {
            body["reasoning"] = json!({"max_tokens":tokens});
        }
        ("openrouter", Enabled | Disabled, None, None) => {
            body["reasoning"] = json!({"enabled":enabled});
        }
        ("deepseek", Enabled | Disabled, level, None) => {
            body["thinking"] = json!({"type":toggle});
            if let Some(level) = level {
                body["reasoning_effort"] = json!(level);
            }
        }
        ("qwen", Enabled | Disabled, None, budget) => {
            body["enable_thinking"] = json!(enabled);
            if let Some(tokens) = budget {
                body["thinking_budget"] = json!(tokens);
            }
        }
        ("qwen", Enabled, Some(level), None) => {
            body["enable_thinking"] = json!(true);
            body["reasoning_effort"] = json!(level);
        }
        (_, Enabled | Disabled, None, None) if wire == Switch::Kimi => {
            body["thinking"] = json!({"type":toggle});
        }
        ("minimax", Adaptive | Enabled | Disabled, level, None) => {
            let kind = if enabled { "adaptive" } else { "disabled" };
            body["thinking"] = json!({"type":kind});
            if let Some(level) = level {
                body["reasoning_effort"] = json!(level);
            }
        }
        ("openai" | "xai" | "cohere" | "groq" | "stepfun", Disabled, None, None) => {
            // A non-reasoning model already satisfies off and can reject
            // reasoning_effort itself.
            match facts().0 {
                Some(ThinkingSupport::Never) => {}
                Some(ThinkingSupport::Always) => {
                    return Err(Error::setup(
                        "unsupported_setting",
                        format!("{provider}/{model}: thinking cannot be disabled"),
                    ));
                }
                Some(ThinkingSupport::Switchable) | None => {
                    body["reasoning_effort"] = json!("none");
                }
            }
        }
        (_, Enabled, level, None) if matches!(wire, Switch::Effort | Switch::Kimi) => {
            if let Some(level) = level {
                body["reasoning_effort"] = json!(level);
            } else {
                // Omission only enables thinking on a known default-on route.
                let (thinking, default_on) = facts();
                if thinking != Some(ThinkingSupport::Always) && default_on != Some(true) {
                    return Err(Error::setup(
                        "unknown_capability",
                        format!("{provider}/{model}: thinking on requires a known active effort"),
                    ));
                }
            }
        }
        _ => {
            let route = if provider.is_empty() {
                "compatible"
            } else {
                provider
            };
            return Err(Error::setup(
                "unsupported_setting",
                format!("{route}/{model}: cannot encode these Chat Completions reasoning controls"),
            ));
        }
    }
    Ok(())
}

fn tool_message(result: &ToolReply) -> Result<Value, Error> {
    let mut texts = Vec::new();
    for part in &result.content {
        let ToolReplyPart::Text { text } = part else {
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

fn message(provider: &str, group: &[Message]) -> Result<Value, Error> {
    let role = group[0].role;
    let mistral = provider == "mistral" && role == MessageRole::Assistant;
    let mut value = json!({"role":role});
    let mut calls = Vec::new();
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut refusal = String::new();
    let multipart = group.iter().flat_map(|m| &m.blocks).any(|b| {
        matches!(b.kind, BlockContent::Image(_) | BlockContent::Document(_))
            || (mistral && matches!(b.kind, BlockContent::Reasoning { .. }))
    });
    for item in group {
        if role != MessageRole::Assistant && !parts.is_empty() {
            parts.push(json!({"type":"text","text":"\n\n"}));
        }
        if role != MessageRole::Assistant
            && !text.is_empty()
            && item
                .blocks
                .iter()
                .any(|b| matches!(&b.kind, BlockContent::Text {text,..} if !text.is_empty()))
        {
            text.push_str("\n\n");
        }
        for block in &item.blocks {
            match &block.kind {
                BlockContent::Text { text: piece, .. }
                    if calls.is_empty() && refusal.is_empty() =>
                {
                    if multipart {
                        parts.push(json!({"type":"text","text":piece}));
                    } else {
                        text.push_str(piece);
                    }
                }
                BlockContent::Image(image) if role == MessageRole::User => {
                    parts.push(json!({"type":"image_url","image_url":{"url":image.url}}));
                }
                BlockContent::Document(doc)
                    if role == MessageRole::User && doc.url.starts_with("data:") =>
                {
                    parts.push(
                        json!({"type":"file","file":{"filename":"document","file_data":doc.url}}),
                    );
                }
                // Mistral replays the complete ordered chunk list, including
                // a thinking-only prefix to a tool call.
                BlockContent::Reasoning { text: Some(piece) }
                    if mistral && calls.is_empty() && refusal.is_empty() =>
                {
                    let mut chunk = json!({
                        "type":"thinking","thinking":[{"type":"text","text":piece}]
                    });
                    if let Some(data) = &block.replay {
                        for key in ["signature", "closed"] {
                            if let Some(value) = data.payload.get(key) {
                                chunk[key] = value.clone();
                            }
                        }
                    }
                    parts.push(chunk);
                }
                BlockContent::Reasoning { text: Some(piece) }
                    if block.replay.is_none()
                        && calls.is_empty()
                        && text.is_empty()
                        && refusal.is_empty() =>
                {
                    reasoning.push_str(piece);
                }
                BlockContent::Refusal { text: piece } if calls.is_empty() => {
                    refusal.push_str(piece);
                }
                BlockContent::ToolCall(call) if call.executor == ToolExecutor::Client => {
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
