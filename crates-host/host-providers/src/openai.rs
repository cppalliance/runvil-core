//! Chat Completions request encoding. Keep ordinary messages in string form.

use crate::{Dialect, apply_profile, writer::Json};
use runvil_context::SharedItem;
use runvil_types::{
    BlockContent, Error, InferenceOptions, MessageRole, ModelDescriptor, ModelId,
    ThinkingActivation, ThinkingRequest, ThinkingSupport, ToolExecutor, ToolOffer, ToolReply,
    ToolReplyPart,
};
use serde::Serialize;
use std::fmt;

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
    messages_in: &[SharedItem],
    tools: &[ToolOffer],
    options: &InferenceOptions,
    deployment: Option<&ModelDescriptor>,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let mut body = Json::new(out);
    body.raw(r#"{"model":"#);
    body.string(model_id.name());
    body.raw(r#","stream":true,"stream_options":{"include_usage":true},"messages":["#);
    let mut first = true;
    for group in messages_in.chunk_by(|a, b| a.role == b.role) {
        if group[0].role == MessageRole::Tool {
            for block in group.iter().flat_map(|m| &m.blocks) {
                if let BlockContent::ToolReply(result) = &block.kind {
                    separate(&mut body, &mut first);
                    tool_message(&mut body, result)?;
                }
            }
        } else {
            separate(&mut body, &mut first);
            message(&mut body, provider, group)?;
        }
    }
    body.raw("]");
    if !tools.is_empty() {
        body.raw(r#","tools":["#);
        for (index, tool) in tools.iter().enumerate() {
            if index != 0 {
                body.raw(",");
            }
            body.raw(r#"{"type":"function","function":{"name":"#);
            body.string(&tool.name);
            body.raw(r#","description":"#);
            body.string(&tool.description);
            body.raw(r#","parameters":"#);
            body.value(&tool.input_schema);
            body.raw("}}");
        }
        body.raw(r#"],"tool_choice":"auto""#);
    }
    if let Some(value) = options.temperature {
        field(&mut body, "temperature", &value);
    }
    if let Some(value) = options.max_tokens {
        let name = if provider == "openai" {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        field(&mut body, name, &value);
    }
    if let Some(mode) = options.thinking {
        if deployment.is_some_and(|info| info.controls.verified_template_switch) {
            body.raw(r#","chat_template_kwargs":{"enable_thinking":"#);
            body.value(&(mode == ThinkingRequest::Enabled));
            body.raw("}");
        } else {
            reasoning(provider, model_id, options, deployment, mode, &mut body)?;
        }
    }
    body.raw("}");
    body.finish()
}

fn separate(out: &mut Json<'_>, first: &mut bool) {
    if !*first {
        out.raw(",");
    }
    *first = false;
}

fn field<T: Serialize + ?Sized>(out: &mut Json<'_>, name: &str, value: &T) {
    out.raw(",");
    out.string(name);
    out.raw(":");
    out.value(value);
}

fn reasoning(
    provider: &str,
    model_id: &ModelId,
    options: &InferenceOptions,
    deployment: Option<&ModelDescriptor>,
    mode: ThinkingRequest,
    body: &mut Json<'_>,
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
            body.raw(r#","reasoning":{"effort":"#);
            body.value(level);
            body.raw("}");
        }
        ("openrouter", Enabled, None, Some(tokens)) => {
            body.raw(r#","reasoning":{"max_tokens":"#);
            body.value(&tokens);
            body.raw("}");
        }
        ("openrouter", Enabled | Disabled, None, None) => {
            body.raw(r#","reasoning":{"enabled":"#);
            body.value(&enabled);
            body.raw("}");
        }
        ("deepseek", Enabled | Disabled, level, None) => {
            thinking(body, toggle);
            if let Some(level) = level {
                field(body, "reasoning_effort", level);
            }
        }
        ("qwen", Enabled | Disabled, None, budget) => {
            field(body, "enable_thinking", &enabled);
            if let Some(tokens) = budget {
                field(body, "thinking_budget", &tokens);
            }
        }
        ("qwen", Enabled, Some(level), None) => {
            field(body, "enable_thinking", &true);
            field(body, "reasoning_effort", level);
        }
        (_, Enabled | Disabled, None, None) if wire == Switch::Kimi => {
            thinking(body, toggle);
        }
        ("minimax", Adaptive | Enabled | Disabled, level, None) => {
            let kind = if enabled { "adaptive" } else { "disabled" };
            thinking(body, kind);
            if let Some(level) = level {
                field(body, "reasoning_effort", level);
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
                    field(body, "reasoning_effort", "none");
                }
            }
        }
        (_, Enabled, level, None) if matches!(wire, Switch::Effort | Switch::Kimi) => {
            if let Some(level) = level {
                field(body, "reasoning_effort", level);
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

fn thinking(out: &mut Json<'_>, kind: &str) {
    out.raw(r#","thinking":{"type":"#);
    out.string(kind);
    out.raw("}");
}

// Serde streams Display fragments through its string escaper even when the
// entire error object is itself encoded as a JSON string.
struct ToolText<'a>(&'a [ToolReplyPart]);

impl fmt::Display for ToolText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, part) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str("\n")?;
            }
            if let ToolReplyPart::Text { text } = part {
                f.write_str(text)?;
            }
        }
        Ok(())
    }
}

fn tool_message(out: &mut Json<'_>, result: &ToolReply) -> Result<(), Error> {
    #[derive(Serialize)]
    struct Failure<'a> {
        error: fmt::Arguments<'a>,
    }

    if result
        .content
        .iter()
        .any(|p| !matches!(p, ToolReplyPart::Text { .. }))
    {
        return Err(Error::invalid_request(
            "Chat Completions requires text tool results",
        ));
    }
    out.raw(r#"{"role":"tool","tool_call_id":"#);
    out.string(&result.call_id);
    out.raw(r#","content":"#);
    let text = ToolText(&result.content);
    if result.is_error {
        out.quoted_json(&Failure {
            error: format_args!("{text}"),
        });
    } else {
        out.value(&format_args!("{text}"));
    }
    out.raw("}");
    Ok(())
}

fn message(out: &mut Json<'_>, provider: &str, group: &[SharedItem]) -> Result<(), Error> {
    let role = group[0].role;
    let mistral = provider == "mistral" && role == MessageRole::Assistant;
    let blocks = || group.iter().flat_map(|m| &m.blocks);
    let multipart = blocks().any(|b| {
        matches!(b.kind, BlockContent::Image(_) | BlockContent::Document(_))
            || (mistral && matches!(b.kind, BlockContent::Reasoning { .. }))
    });
    out.raw(r#"{"role":"#);
    out.value(&role);
    out.raw(r#","content":"#);
    if multipart {
        out.raw("[");
    } else {
        out.open_string();
    }
    let mut first_part = true;
    let mut has_text = false;
    let mut has_reasoning = false;
    let mut has_refusal = false;
    let mut has_calls = false;
    for item in group {
        if role != MessageRole::Assistant && !first_part {
            out.raw(r#",{"type":"text","text":"\n\n"}"#);
        }
        let mut paragraph = role != MessageRole::Assistant && has_text;
        for block in &item.blocks {
            match &block.kind {
                BlockContent::Text { text, .. } if !has_calls && !has_refusal => {
                    if multipart {
                        separate(out, &mut first_part);
                        out.raw(r#"{"type":"text","text":"#);
                        out.string(text);
                        out.raw("}");
                    } else if !text.is_empty() {
                        if paragraph {
                            out.fragment("\n\n");
                            paragraph = false;
                        }
                        out.fragment(text);
                        has_text = true;
                    }
                }
                BlockContent::Image(image) if role == MessageRole::User => {
                    separate(out, &mut first_part);
                    out.raw(r#"{"type":"image_url","image_url":{"url":"#);
                    out.string(&image.url);
                    out.raw("}}");
                }
                BlockContent::Document(doc)
                    if role == MessageRole::User && doc.url.starts_with("data:") =>
                {
                    separate(out, &mut first_part);
                    out.raw(r#"{"type":"file","file":{"filename":"document","file_data":"#);
                    out.string(&doc.url);
                    out.raw("}}");
                }
                // Mistral replays the complete ordered chunk list, including
                // a thinking-only prefix to a tool call.
                BlockContent::Reasoning { text: Some(piece) }
                    if mistral && !has_calls && !has_refusal =>
                {
                    separate(out, &mut first_part);
                    out.raw(r#"{"type":"thinking","thinking":[{"type":"text","text":"#);
                    out.string(piece);
                    out.raw("}]");
                    if let Some(data) = &block.replay {
                        for key in ["signature", "closed"] {
                            if let Some(value) = data.payload.get(key) {
                                field(out, key, value);
                            }
                        }
                    }
                    out.raw("}");
                }
                BlockContent::Reasoning { text: Some(piece) }
                    if block.replay.is_none() && !has_calls && !has_text && !has_refusal =>
                {
                    has_reasoning |= !piece.is_empty();
                }
                BlockContent::Refusal { text } if !has_calls => {
                    has_refusal |= !text.is_empty();
                }
                BlockContent::ToolCall(call) if call.executor == ToolExecutor::Client => {
                    has_calls = true;
                }
                _ => {
                    return Err(Error::invalid_request(
                        "Chat Completions cannot preserve this block or its position",
                    ));
                }
            }
        }
    }
    if multipart {
        out.raw("]");
    } else {
        out.close_string();
    }
    if has_reasoning {
        out.raw(r#","reasoning_content":"#);
        out.open_string();
        for block in blocks() {
            if let BlockContent::Reasoning { text: Some(text) } = &block.kind {
                out.fragment(text);
            }
        }
        out.close_string();
    }
    if has_refusal {
        out.raw(r#","refusal":"#);
        out.open_string();
        for block in blocks() {
            if let BlockContent::Refusal { text } = &block.kind {
                out.fragment(text);
            }
        }
        out.close_string();
    }
    if has_calls {
        out.raw(r#","tool_calls":["#);
        let mut first = true;
        for block in blocks() {
            let BlockContent::ToolCall(call) = &block.kind else {
                continue;
            };
            separate(out, &mut first);
            out.raw(r#"{"type":"function","id":"#);
            out.string(&call.id);
            out.raw(r#","function":{"name":"#);
            out.string(&call.name);
            out.raw(r#","arguments":"#);
            out.quoted_json(&call.arguments);
            out.raw("}");
            if let Some(data) = &block.replay {
                if data.format == "google_thought_signature.v1" {
                    out.raw(r#","extra_content":{"google":{"thought_signature":"#);
                    out.value(&data.payload["signature"]);
                    out.raw("}}");
                } else {
                    field(out, "thought_signature", &data.payload["signature"]);
                }
            }
            out.raw("}");
        }
        out.raw("]");
    }
    out.raw("}");
    Ok(())
}

#[cfg(test)]
#[path = "openai-tests.rs"]
mod tests;
