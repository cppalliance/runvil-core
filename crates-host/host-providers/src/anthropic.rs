//! Anthropic Messages: ordered content blocks and ephemeral cache breakpoints.

use crate::translate::{CACHE_CHECKPOINT_MIN_BYTES, inline_data};
use crate::writer::{Json, json_len};
use runvil_context::SharedItem;
use runvil_types::{
    BlockContent, Error, InferenceOptions, MessageBlock, MessageRole, ModelDescriptor, ModelId,
    ThinkingRequest, ToolExecutor, ToolOffer, ToolReply, ToolReplyPart,
};
use serde_json::json;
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
    messages_in: &[SharedItem],
    tools: &[ToolOffer],
    options: &InferenceOptions,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let mut json = Json::new(out);
    let max = options.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS).get();
    json.raw(r#"{"model":"#);
    json.string(model_id.name());
    json.raw(r#","max_tokens":"#);
    json.value(&max);
    json.raw(r#","stream":true,"messages":["#);
    let checkpoints = cache_checkpoints(messages_in)?;
    let mut previous = None;
    for (index, (role, block)) in dialogue(messages_in).enumerate() {
        if previous == Some(role) {
            json.raw(",");
        } else {
            if previous.is_some() {
                json.raw("]},");
            }
            json.raw(r#"{"role":"#);
            json.string(role);
            json.raw(r#","content":["#);
            previous = Some(role);
        }
        encode_block(&mut json, block, checkpoints.contains(&Some(index)))?;
    }
    if previous.is_some() {
        json.raw("]}");
    }
    json.raw("]");
    system(&mut json, messages_in);
    if !tools.is_empty() {
        json.raw(r#","tools":["#);
        for (index, tool) in tools.iter().enumerate() {
            if index != 0 {
                json.raw(",");
            }
            json.raw(r#"{"name":"#);
            json.string(&tool.name);
            json.raw(r#","description":"#);
            json.string(&tool.description);
            json.raw(r#","input_schema":"#);
            json.value(&tool.input_schema);
            json.raw("}");
        }
        json.raw(r#"],"tool_choice":{"type":"auto"}"#);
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
        json.raw(r#","temperature":"#);
        json.value(&temperature);
    }
    if let Some(thinking) = options.thinking {
        let config = match thinking {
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
        json.raw(r#","thinking":"#);
        json.value(&config);
    }
    if let Some(effort) = &options.effort {
        json.raw(r#","output_config":{"effort":"#);
        json.value(effort);
        json.raw("}");
    }
    json.raw("}");
    json.finish()
}

const CACHE_CONTROL: &str = r#","cache_control":{"type":"ephemeral"}"#;

fn system(json: &mut Json<'_>, messages: &[SharedItem]) {
    let fragments = messages
        .iter()
        .filter(|m| m.role == MessageRole::System)
        .enumerate()
        .flat_map(|(index, message)| {
            let separator = if index == 0 { "" } else { "\n\n" };
            std::iter::once(separator).chain(message.blocks.iter().filter_map(|block| {
                match &block.kind {
                    BlockContent::Text { text, .. } | BlockContent::Refusal { text } => {
                        Some(text.as_str())
                    }
                    _ => None,
                }
            }))
        });
    let mut bytes = 0_usize;
    let mut nonblank = false;
    let mut present = false;
    for piece in fragments.clone() {
        present = true;
        bytes = bytes.saturating_add(piece.len());
        nonblank |= !piece.trim().is_empty();
        if nonblank && bytes >= CACHE_CHECKPOINT_MIN_BYTES {
            break;
        }
    }
    if !present {
        return;
    }
    let cache = bytes >= CACHE_CHECKPOINT_MIN_BYTES && nonblank;
    json.raw(r#","system":"#);
    if cache {
        json.raw(r#"[{"type":"text","text":"#);
    }
    json.open_string();
    for piece in fragments {
        json.fragment(piece);
    }
    json.close_string();
    if cache {
        json.raw(CACHE_CONTROL);
        json.raw("}]");
    }
}

fn start_media(json: &mut Json<'_>, kind: &str, url: &str) -> Result<(), Error> {
    json.raw(r#"{"type":"#);
    json.string(kind);
    if let Some((mime, bytes)) = inline_data(url)? {
        json.raw(r#","source":{"type":"base64","media_type":"#);
        json.string(mime);
        json.raw(r#","data":"#);
        json.string(bytes);
    } else {
        json.raw(r#","source":{"type":"url","url":"#);
        json.string(url);
    }
    json.raw("}");
    Ok(())
}

fn start_tool_result(json: &mut Json<'_>, result: &ToolReply) -> Result<(), Error> {
    json.raw(r#"{"type":"tool_result","tool_use_id":"#);
    json.string(&result.call_id);
    json.raw(r#","content":"#);
    if let [ToolReplyPart::Text { text }] = result.content.as_slice() {
        json.string(text);
    } else {
        json.raw("[");
        for (index, part) in result.content.iter().enumerate() {
            if index != 0 {
                json.raw(",");
            }
            match part {
                ToolReplyPart::Text { text } => {
                    json.raw(r#"{"type":"text","text":"#);
                    json.string(text);
                }
                ToolReplyPart::Image(image) => start_media(json, "image", &image.url)?,
            }
            json.raw("}");
        }
        json.raw("]");
    }
    if result.is_error {
        json.raw(r#","is_error":true"#);
    }
    Ok(())
}

fn encode_block(json: &mut Json<'_>, block: &MessageBlock, cache: bool) -> Result<(), Error> {
    match &block.kind {
        BlockContent::Text { text, .. } | BlockContent::Refusal { text } => {
            json.raw(r#"{"type":"text","text":"#);
            json.string(text);
        }
        BlockContent::Reasoning { text: Some(text) } => {
            let data = block
                .replay
                .as_ref()
                .ok_or_else(|| Error::invalid_request("Anthropic thinking requires a signature"))?;
            json.raw(r#"{"type":"thinking","thinking":"#);
            json.string(text);
            json.raw(r#","signature":"#);
            json.value(&data.payload["signature"]);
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
            json.raw(r#"{"type":"#);
            json.string(kind);
            json.raw(r#","id":"#);
            json.string(call.id());
            json.raw(r#","name":"#);
            json.string(call.name());
            json.raw(r#","input":"#);
            json.value(&call.arguments);
        }
        BlockContent::ToolReply(result) => start_tool_result(json, result)?,
        BlockContent::Image(image) => start_media(json, "image", &image.url)?,
        BlockContent::Document(doc) => start_media(json, "document", &doc.url)?,
        BlockContent::Opaque(data) => {
            json.value(&data.payload);
            return Ok(());
        }
    }
    if cache {
        json.raw(CACHE_CONTROL);
    }
    json.raw("}");
    Ok(())
}

fn dialogue(messages: &[SharedItem]) -> impl Iterator<Item = (&'static str, &MessageBlock)> {
    messages
        .iter()
        .filter(|m| m.role != MessageRole::System)
        .flat_map(|m| {
            let role = if m.role == MessageRole::Assistant {
                "assistant"
            } else {
                "user"
            };
            m.blocks.iter().filter_map(move |block| {
                if matches!(&block.kind, BlockContent::Text { text, .. } if text.is_empty()) {
                    None
                } else {
                    Some((role, block.as_ref()))
                }
            })
        })
}

/// The penultimate turn uses the size of all completed turns, but its
/// target must belong to that turn. The final turn excludes its last block.
fn cache_checkpoints(messages: &[SharedItem]) -> Result<[Option<usize>; 2], Error> {
    let mut blocks = dialogue(messages).enumerate().peekable();
    let mut history_bytes = 0_usize;
    let mut turn_bytes = 0_usize;
    let mut history_target = None;
    let mut turn_target = None;
    while let Some((index, (role, block))) = blocks.next() {
        let Some((_, (next_role, _))) = blocks.peek() else {
            break;
        };
        if turn_bytes < CACHE_CHECKPOINT_MIN_BYTES {
            turn_bytes = turn_bytes.saturating_add(block_content_bytes(&block.kind)?);
        }
        if is_cacheable(&block.kind) {
            turn_target = Some(index);
        }
        if role != *next_role {
            history_bytes = history_bytes.saturating_add(turn_bytes);
            history_target = turn_target.take();
            turn_bytes = 0;
        }
    }
    Ok([
        history_target.filter(|_| history_bytes >= CACHE_CHECKPOINT_MIN_BYTES),
        turn_target.filter(|_| turn_bytes >= CACHE_CHECKPOINT_MIN_BYTES),
    ])
}

fn is_cacheable(kind: &BlockContent) -> bool {
    match kind {
        BlockContent::Text { text, .. } | BlockContent::Refusal { text } => !text.trim().is_empty(),
        BlockContent::ToolCall(call) => call.executor == ToolExecutor::Client,
        BlockContent::ToolReply(_) | BlockContent::Image(_) => true,
        _ => false,
    }
}

fn image_bytes(url: &str) -> Result<usize, Error> {
    Ok(inline_data(url)?.map_or(url.len(), |(_, data)| data.len()))
}

fn block_content_bytes(kind: &BlockContent) -> Result<usize, Error> {
    Ok(match kind {
        BlockContent::Text { text, .. } | BlockContent::Refusal { text } => text.len(),
        BlockContent::ToolCall(call) if call.executor == ToolExecutor::Client => {
            call.name().len().saturating_add(json_len(&call.arguments))
        }
        BlockContent::ToolReply(result) => {
            let mut size = 0_usize;
            for part in &result.content {
                size = size.saturating_add(match part {
                    ToolReplyPart::Text { text } => text.len(),
                    ToolReplyPart::Image(image) => image_bytes(&image.url)?,
                });
            }
            size
        }
        BlockContent::Image(image) => image_bytes(&image.url)?,
        _ => 0,
    })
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
