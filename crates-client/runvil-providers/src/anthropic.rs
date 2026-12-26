//! Anthropic Messages: ordered content blocks and ephemeral cache breakpoints.

use crate::translate::{CACHE_CHECKPOINT_MIN_BYTES, inline_data};
use runvil_types::{
    BlockContent, Error, InferenceOptions, Message, MessageBlock, MessageRole, ModelDescriptor,
    ModelId, ThinkingRequest, ToolExecutor, ToolOffer, ToolReply, ToolReplyPart,
};
use serde_json::{Value, json};
use std::num::NonZeroU32;

pub(crate) use crate::anthropic_reply::Decoder;

pub(crate) const DEFAULT_MAX_TOKENS: NonZeroU32 = NonZeroU32::new(4096).expect("positive default");

pub(crate) fn default_max_tokens(info: &ModelDescriptor) -> NonZeroU32 {
    let default = info
        .controls
        .default_max_tokens
        .unwrap_or(DEFAULT_MAX_TOKENS);
    info.max_output()
        .map_or(default, |limit| default.min(limit))
}

pub(crate) fn request(
    model_id: &ModelId,
    messages_in: &[Message],
    tools: &[ToolOffer],
    options: &InferenceOptions,
) -> Result<Value, Error> {
    let mut system = Vec::new();
    let mut turns: Vec<(&str, Vec<Value>)> = Vec::new();
    for message in messages_in {
        let role = match message.role {
            MessageRole::System => {
                system.push(message.visible_text());
                continue;
            }
            MessageRole::Assistant => "assistant",
            MessageRole::Tool | MessageRole::User => "user",
        };
        for block in &message.blocks {
            if matches!(&block.kind, BlockContent::Text {text,..} if text.is_empty()) {
                continue;
            }
            let content = encode_block(block)?;
            match turns.last_mut() {
                Some((previous, blocks)) if *previous == role => blocks.push(content),
                _ => turns.push((role, vec![content])),
            }
        }
    }
    let mut messages: Vec<_> = turns
        .into_iter()
        .map(|(role, blocks)| json!({"role":role,"content":blocks}))
        .collect();
    stamp_message_cache_checkpoints(&mut messages);
    let max = options.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS).get();
    let mut body = json!({"model":model_id.name(),"max_tokens":max,"stream":true});
    body["messages"] = Value::Array(messages);
    if !system.is_empty() {
        let text = system.join("\n\n");
        body["system"] = if text.len() >= CACHE_CHECKPOINT_MIN_BYTES && !text.trim().is_empty() {
            json!([{"type":"text","text":text,"cache_control":{"type":"ephemeral"}}])
        } else {
            Value::String(text)
        };
    }
    if !tools.is_empty() {
        body["tools"] = tools
            .iter()
            .map(|tool| {
                json!({
                    "name":tool.name,"description":tool.description,"input_schema":tool.input_schema
                })
            })
            .collect();
        body["tool_choice"] = json!({"type":"auto"});
    }
    if let Some(temperature) = options.temperature {
        if temperature.get() > 1.0 {
            return Err(Error::invalid_request(
                "Anthropic temperature must be at most 1",
            ));
        }
        if options.thinking == Some(ThinkingRequest::Enabled)
            && (temperature.get() - 1.0).abs() > f64::EPSILON
        {
            return Err(Error::invalid_request(
                "Anthropic requires temperature to be unset or 1 when thinking is enabled",
            ));
        }
        body["temperature"] = json!(temperature);
    }
    if let Some(thinking) = options.thinking {
        body["thinking"] = match thinking {
            ThinkingRequest::Adaptive => json!({"type":"adaptive"}),
            ThinkingRequest::Disabled => json!({"type":"disabled"}),
            ThinkingRequest::Enabled => {
                let budget = options
                    .thinking_budget
                    .map_or(1024, std::num::NonZeroU32::get);
                if !(1024..max).contains(&budget) {
                    return Err(Error::setup(
                        "conflicting_settings",
                        format!(
                            "Anthropic budget_tokens {budget} must be at least 1024 and below max_tokens {max}"
                        ),
                    ));
                }
                json!({"type":"enabled","budget_tokens":budget})
            }
        };
    }
    if let Some(effort) = &options.effort {
        body["output_config"]["effort"] = json!(effort);
    }
    Ok(body)
}

fn media(kind: &str, url: &str) -> Result<Value, Error> {
    let source = match inline_data(url)? {
        Some((mime, bytes)) => json!({"type":"base64","media_type":mime,"data":bytes}),
        None => json!({"type":"url","url":url}),
    };
    Ok(json!({"type":kind,"source":source}))
}

fn tool_result(result: &ToolReply) -> Result<Value, Error> {
    let mut value = json!({"type":"tool_result","tool_use_id":result.call_id});
    value["content"] = match result.content.as_slice() {
        [ToolReplyPart::Text { text }] => json!(text),
        parts => Value::Array(
            parts
                .iter()
                .map(|part| match part {
                    ToolReplyPart::Text { text } => Ok(json!({"type":"text","text":text})),
                    ToolReplyPart::Image(image) => media("image", &image.url),
                })
                .collect::<Result<_, Error>>()?,
        ),
    };
    if result.is_error {
        value["is_error"] = Value::Bool(true);
    }
    Ok(value)
}

fn encode_block(block: &MessageBlock) -> Result<Value, Error> {
    Ok(match &block.kind {
        BlockContent::Text { text, .. } | BlockContent::Refusal { text } => {
            json!({"type":"text","text":text})
        }
        BlockContent::Reasoning { text: Some(text) } => {
            let data = block
                .replay
                .as_ref()
                .ok_or_else(|| Error::invalid_request("Anthropic thinking requires a signature"))?;
            json!({"type":"thinking","thinking":text,"signature":data.payload["signature"]})
        }
        BlockContent::Reasoning { text: None } => {
            return Err(Error::invalid_request(
                "Anthropic thinking requires a text field",
            ));
        }
        BlockContent::ToolCall(call) => {
            let kind = if call.executor == ToolExecutor::Client {
                "tool_use"
            } else {
                "server_tool_use"
            };
            json!({"type":kind,"id":call.id,"name":call.name,"input":call.arguments})
        }
        BlockContent::ToolReply(result) => tool_result(result)?,
        BlockContent::Image(image) => media("image", &image.url)?,
        BlockContent::Document(doc) => media("document", &doc.url)?,
        BlockContent::Opaque(data) => data.payload.clone(),
    })
}

/// Attaches ephemeral `cache_control` breakpoints on multi-turn history and
/// multi-block trailing messages once their leading content reaches
/// [`CACHE_CHECKPOINT_MIN_BYTES`].
fn stamp_message_cache_checkpoints(messages: &mut [Value]) {
    if messages.len() >= 2 {
        let history_bytes = messages[..messages.len() - 1]
            .iter()
            .map(message_content_bytes)
            .fold(0_usize, usize::saturating_add);
        if history_bytes >= CACHE_CHECKPOINT_MIN_BYTES
            && let Some(blocks) = messages[messages.len() - 2]
                .get_mut("content")
                .and_then(Value::as_array_mut)
            && let Some(target) = blocks.iter_mut().rev().find(|b| is_cacheable_block(b))
        {
            stamp_ephemeral(target);
        }
    }
    if let Some(last_blocks) = messages
        .last_mut()
        .and_then(|msg| msg.get_mut("content"))
        .and_then(Value::as_array_mut)
        && last_blocks.len() >= 2
    {
        let split = last_blocks.len() - 1;
        let leading_bytes = last_blocks[..split]
            .iter()
            .map(block_content_bytes)
            .fold(0_usize, usize::saturating_add);
        if leading_bytes >= CACHE_CHECKPOINT_MIN_BYTES
            && let Some(target) = last_blocks[..split]
                .iter_mut()
                .rev()
                .find(|b| is_cacheable_block(b))
        {
            stamp_ephemeral(target);
        }
    }
}

fn stamp_ephemeral(block: &mut Value) {
    if let Some(map) = block.as_object_mut() {
        map.insert("cache_control".to_owned(), json!({"type": "ephemeral"}));
    }
}

fn is_cacheable_block(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => block
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty()),
        Some("tool_result" | "tool_use" | "image") => true,
        _ => false,
    }
}

fn message_content_bytes(message: &Value) -> usize {
    message
        .get("content")
        .and_then(Value::as_array)
        .map_or(0, |blocks| {
            blocks
                .iter()
                .map(block_content_bytes)
                .fold(0_usize, usize::saturating_add)
        })
}

fn block_content_bytes(block: &Value) -> usize {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => block
            .get("text")
            .and_then(Value::as_str)
            .map_or(0, str::len),
        Some("tool_result") => block["content"]
            .as_str()
            .map_or_else(|| message_content_bytes(block), str::len),
        Some("tool_use") => {
            let name_len = block
                .get("name")
                .and_then(Value::as_str)
                .map_or(0, str::len);
            let input_len = block
                .get("input")
                .map_or(0, |input| input.to_string().len());
            name_len.saturating_add(input_len)
        }
        Some("image") => block
            .get("source")
            .and_then(|src| {
                src.get("data")
                    .or_else(|| src.get("url"))
                    .and_then(Value::as_str)
            })
            .map_or(0, str::len),
        _ => 0,
    }
}

#[cfg(test)]
#[path = "anthropic-tests.rs"]
mod tests;

#[cfg(test)]
#[path = "anthropic-fields-tests.rs"]
mod fields_tests;

#[cfg(test)]
#[path = "anthropic-reply-tests.rs"]
mod reply_tests;

#[cfg(test)]
#[path = "anthropic-stream-tests.rs"]
mod stream_tests;
