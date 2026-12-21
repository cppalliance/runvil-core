//! An OpenAI-style chat translated to Anthropic's Messages format and
//! back: the request ([`request`]), the plain
//! reply ([`reply`]) and the stream ([`AnthropicStream`]).
//!
//! The request: `model` is the model's `upstream`; `system` and
//! `developer` turns are joined into `system`; assistant turns keep their
//! text and their tool calls as `tool_use` blocks; `tool` turns become
//! `tool_result` blocks in a user message; other turns are user messages
//! (a user's empty message is left out, the owner's decision 477).
//! Text and picture parts become blocks, other known parts are dropped;
//! messages left without blocks are skipped, and neighbours of
//! the same role are merged. `max_tokens` is 4096 unless the chat gives
//! one; `temperature`, `top_p`, `stream`, `stop`, `tools` and
//! `tool_choice` are carried over in Anthropic's terms, and every other
//! field is left out.
//!
//! ## Ephemeral KV Prefix Cache Checkpoints
//!
//! Anthropic's `POST /v1/messages` endpoint caches prefixes only up to
//! explicit `cache_control: {"type": "ephemeral"}` breakpoints (up to 4 per
//! request, evaluated in `tools -> system -> messages` order). Payloads below
//! `CACHE_CHECKPOINT_MIN_BYTES` (`4,096` UTF-8 bytes, roughly `1,024` tokens)
//! stay untouched so small requests keep compact wire shapes; at or above
//! `4,096` bytes:
//!
//! - When `system` holds at least `4,096` UTF-8 bytes of non-whitespace text,
//!   [`request`] emits `system` as a single text-block array carrying
//!   `"cache_control": {"type": "ephemeral"}` instead of a bare JSON string.
//! - When `messages` has at least two turns and the content across
//!   `messages[..len - 1]` totals at least `4,096` bytes, [`request`] stamps
//!   `"cache_control": {"type": "ephemeral"}` on the last cacheable content
//!   block of `messages[len - 2]`.
//! - When the final message in `messages` holds multiple content blocks (such
//!   as merged consecutive `user` turns or a `tool_result` followed by user
//!   text) whose leading blocks `content[..len - 1]` total at least `4,096`
//!   bytes, [`request`] stamps `"cache_control": {"type": "ephemeral"}` on
//!   the last cacheable block in `content[..len - 1]`.

use crate::sse::{DONE, SseEvent};
use crate::translate::{
    CACHE_CHECKPOINT_MIN_BYTES, Provider, chunk, given, stream_error, texts, usage, usage_chunk,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// The reply length asked for when the chat gives none.
const DEFAULT_MAX_TOKENS: u64 = 4096;

/// The id used until `message_start` gives the message's own.
const NO_ID: &str = "chatcmpl-anthropic";

/// The request's body for Anthropic, `upstream` naming the model.
#[must_use]
pub fn request(chat: &Map<String, Value>, upstream: &str) -> Map<String, Value> {
    let (system, mut messages) = messages(chat.get("messages"));
    stamp_message_cache_checkpoints(&mut messages);
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(upstream.to_owned()));
    if let Some(system) = system {
        let value = if system.len() >= CACHE_CHECKPOINT_MIN_BYTES && !system.trim().is_empty() {
            json!([{
                "type": "text",
                "text": system,
                "cache_control": {"type": "ephemeral"},
            }])
        } else {
            Value::String(system)
        };
        body.insert("system".to_owned(), value);
    }
    body.insert("messages".to_owned(), Value::Array(messages));
    let length = given(chat, "max_completion_tokens")
        .or_else(|| given(chat, "max_tokens"))
        .cloned()
        .unwrap_or_else(|| json!(DEFAULT_MAX_TOKENS));
    body.insert("max_tokens".to_owned(), length);
    for field in ["temperature", "top_p", "stream"] {
        if let Some(value) = given(chat, field) {
            body.insert(field.to_owned(), value.clone());
        }
    }
    match chat.get("stop") {
        Some(Value::String(stop)) => {
            body.insert("stop_sequences".to_owned(), json!([stop]));
        }
        Some(Value::Array(stops)) => {
            body.insert("stop_sequences".to_owned(), Value::Array(stops.clone()));
        }
        _ => {}
    }
    if let Some(Value::Array(tools)) = chat.get("tools") {
        body.insert(
            "tools".to_owned(),
            tools.iter().filter_map(tool).collect::<Vec<_>>().into(),
        );
    }
    if let Some(choice) = chat.get("tool_choice").and_then(tool_choice) {
        body.insert("tool_choice".to_owned(), choice);
    }
    body
}

/// The `system` text and the messages, skipped and merged.
fn messages(turns: Option<&Value>) -> (Option<String>, Vec<Value>) {
    let mut system: Vec<String> = Vec::new();
    let mut out: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for turn in turns.and_then(Value::as_array).into_iter().flatten() {
        let content = turn.get("content");
        let (role, blocks) = match turn.get("role").and_then(Value::as_str) {
            Some("system" | "developer") => {
                system.push(texts(content));
                continue;
            }
            Some("assistant") => ("assistant", assistant(turn)),
            Some("tool") => ("user", vec![tool_result(turn)]),
            // A user's empty message is left out.
            _ if content.and_then(Value::as_str) == Some("") => continue,
            _ => ("user", blocks(content)),
        };
        if blocks.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some((last, held)) if *last == role => held.extend(blocks),
            _ => out.push((role, blocks)),
        }
    }
    let messages = out
        .into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect();
    ((!system.is_empty()).then(|| system.join("\n\n")), messages)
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
        Some("tool_result") => block
            .get("content")
            .and_then(Value::as_str)
            .map_or(0, str::len),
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

/// A content's blocks: a string as one text block, parts as [`part`] says.
fn blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(text)) => vec![json!({"type": "text", "text": text})],
        Some(Value::Array(parts)) => parts.iter().filter_map(part).collect(),
        _ => Vec::new(),
    }
}

/// An assistant turn's blocks: its content (an empty string dropped), then
/// each tool call as `tool_use`.
fn assistant(turn: &Value) -> Vec<Value> {
    let mut out = match turn.get("content") {
        Some(Value::String(text)) if text.is_empty() => Vec::new(),
        content => blocks(content),
    };
    for call in turn
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let function = call.get("function");
        let field = |name: &str| function.and_then(|f| f.get(name));
        let input = field("arguments")
            .and_then(Value::as_str)
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .unwrap_or_else(|| json!({}));
        out.push(json!({
            "type": "tool_use",
            "id": call.get("id").cloned().unwrap_or(Value::Null),
            "name": field("name").cloned().unwrap_or(Value::Null),
            "input": input,
        }));
    }
    out
}

/// A tool turn as a `tool_result` block.
fn tool_result(turn: &Value) -> Value {
    json!({
        "type": "tool_result",
        "tool_use_id": turn.get("tool_call_id").cloned().unwrap_or(Value::Null),
        "content": texts(turn.get("content")),
    })
}

/// A content part as a block: text and pictures; other parts dropped.
fn part(part: &Value) -> Option<Value> {
    match part.get("type").and_then(Value::as_str)? {
        "text" => Some(json!({"type": "text", "text": part.get("text").cloned()?})),
        "image_url" => {
            let image = part.get("image_url")?;
            let url = image
                .as_str()
                .or_else(|| image.get("url").and_then(Value::as_str))?;
            let source = match url.strip_prefix("data:") {
                Some(rest) => {
                    let (media_type, data) = rest.split_once(";base64,")?;
                    json!({"type": "base64", "media_type": media_type, "data": data})
                }
                None => json!({"type": "url", "url": url}),
            };
            Some(json!({"type": "image", "source": source}))
        }
        _ => None,
    }
}

/// A `function` tool in Anthropic's terms; `None` for other kinds.
fn tool(tool: &Value) -> Option<Value> {
    if tool.get("type").and_then(Value::as_str) != Some("function") {
        return None;
    }
    let function = tool.get("function");
    let field = |name: &str| function.and_then(|f| f.get(name));
    let schema = field("parameters")
        .filter(|parameters| parameters.is_object())
        .cloned()
        .unwrap_or_else(|| json!({"type": "object"}));
    Some(json!({
        "name": field("name").cloned().unwrap_or(Value::Null),
        "description": field("description").and_then(Value::as_str).unwrap_or_default(),
        "input_schema": schema,
    }))
}

/// `tool_choice` in Anthropic's terms; `None` for any other value.
fn tool_choice(choice: &Value) -> Option<Value> {
    match choice {
        Value::String(choice) => match choice.as_str() {
            "auto" => Some(json!({"type": "auto"})),
            "none" => Some(json!({"type": "none"})),
            "required" => Some(json!({"type": "any"})),
            _ => None,
        },
        Value::Object(choice) if choice.get("type") == Some(&json!("function")) => {
            let name = choice.get("function")?.get("name")?;
            Some(json!({"type": "tool", "name": name}))
        }
        _ => None,
    }
}

/// Anthropic's `message` as a chat completion for the public model `model`,
/// made at `created` (Unix seconds).
pub(crate) fn reply(message: &Value, model: &str, created: u64) -> Value {
    let (mut text, mut thinking, mut calls) = (String::new(), String::new(), Vec::new());
    for block in message
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let field = |name: &str| block.get(name).and_then(Value::as_str).unwrap_or_default();
        match block.get("type").and_then(Value::as_str) {
            Some("text") => text.push_str(field("text")),
            Some("thinking") => thinking.push_str(field("thinking")),
            Some("tool_use") => {
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                calls.push(json!({
                    "id": block.get("id").cloned().unwrap_or(Value::Null),
                    "type": "function",
                    "function": {
                        "name": block.get("name").cloned().unwrap_or(Value::Null),
                        "arguments": input.to_string(),
                    },
                }));
            }
            _ => {}
        }
    }
    let mut answer = Map::new();
    answer.insert("role".to_owned(), json!("assistant"));
    let content = if text.is_empty() && !calls.is_empty() {
        Value::Null
    } else {
        Value::String(text)
    };
    answer.insert("content".to_owned(), content);
    if !thinking.is_empty() {
        answer.insert("reasoning_content".to_owned(), Value::String(thinking));
    }
    if !calls.is_empty() {
        answer.insert("tool_calls".to_owned(), Value::Array(calls));
    }
    let counts = message.get("usage");
    let count = |name: &str| {
        counts
            .and_then(|usage| usage.get(name))
            .and_then(Value::as_u64)
    };
    json!({
        "id": message.get("id").cloned().unwrap_or(Value::Null),
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": answer,
            "finish_reason": finish_reason(message.get("stop_reason").and_then(Value::as_str)),
        }],
        "usage": usage_of(
            count("input_tokens"),
            count("cache_creation_input_tokens"),
            count("cache_read_input_tokens"),
            count("output_tokens"),
        ),
    })
}

fn usage_of(
    input: Option<u64>,
    cache_creation: Option<u64>,
    cache_read: Option<u64>,
    output: Option<u64>,
) -> Value {
    let prompt = input
        .unwrap_or(0)
        .saturating_add(cache_creation.unwrap_or(0))
        .saturating_add(cache_read.unwrap_or(0));
    let mut out = usage(Some(prompt), output);
    if let Some(cached) = cache_read {
        out["prompt_tokens_details"] = json!({"cached_tokens": cached});
    }
    out
}

/// The `finish_reason` for Anthropic's `stop_reason`.
pub(crate) fn finish_reason(stop_reason: Option<&str>) -> &'static str {
    match stop_reason {
        Some("max_tokens") => "length",
        Some("tool_use") => "tool_calls",
        Some("refusal") => "content_filter",
        _ => "stop",
    }
}

/// Translates one Anthropic Messages SSE stream into OpenAI chunks; all fields
/// are private.
#[derive(Debug)]
pub struct AnthropicStream {
    /// The chunks' `id`.
    id: String,
    /// The chunks' `created`.
    created: u64,
    /// The public model's name.
    model: String,
    /// Whether the usage chunk is sent.
    usage: bool,
    /// `message_start`'s uncached input token count.
    input: Option<u64>,
    /// Tokens written to create a prompt cache entry.
    cache_creation: Option<u64>,
    /// Tokens read from an existing prompt cache entry.
    cache_read: Option<u64>,
    /// `message_delta`'s output token count.
    output: Option<u64>,
    /// The `finish_reason` kept from `message_delta`.
    finish: Option<&'static str>,
    /// Each `tool_use` block's tool index, by Anthropic's block index.
    tools: HashMap<u64, u64>,
    /// The next tool index.
    next_tool: u64,
    /// Whether the stream is over.
    finished: bool,
}

impl AnthropicStream {
    /// A stream for the public model `model`, started at `created` (Unix
    /// seconds); `usage` when the chat asked for the usage chunk.
    #[must_use]
    pub fn new(model: &str, created: u64, usage: bool) -> Self {
        Self {
            id: NO_ID.to_owned(),
            created,
            model: model.to_owned(),
            usage,
            input: None,
            cache_creation: None,
            cache_read: None,
            output: None,
            finish: None,
            tools: HashMap::new(),
            next_tool: 0,
            finished: false,
        }
    }

    /// What `event` sends, each an event written out.
    pub fn event(&mut self, event: &SseEvent) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let data = event
            .data
            .as_deref()
            .and_then(|data| serde_json::from_str::<Value>(data).ok())
            .unwrap_or(Value::Null);
        let kind = event
            .name
            .as_deref()
            .filter(|name| !name.is_empty())
            .or_else(|| data.get("type").and_then(Value::as_str))
            .unwrap_or_default();
        let number = |value: Option<&Value>| value.and_then(Value::as_u64);
        match kind {
            "message_start" => {
                let message = data.get("message");
                if let Some(id) = message.and_then(|m| m.get("id")).and_then(Value::as_str) {
                    id.clone_into(&mut self.id);
                }
                let usage = message.and_then(|m| m.get("usage"));
                if let Some(input) = number(usage.and_then(|u| u.get("input_tokens"))) {
                    self.input = Some(input);
                }
                if let Some(created) =
                    number(usage.and_then(|u| u.get("cache_creation_input_tokens")))
                {
                    self.cache_creation = Some(created);
                }
                if let Some(cached) = number(usage.and_then(|u| u.get("cache_read_input_tokens"))) {
                    self.cache_read = Some(cached);
                }
                vec![self.chunk(&json!({"role": "assistant", "content": ""}), None)]
            }
            "content_block_start" => self.block_start(&data),
            "content_block_delta" => self.delta(&data),
            "message_delta" => {
                let stop = data.get("delta").and_then(|d| d.get("stop_reason"));
                if let Some(stop) = stop {
                    self.finish = Some(finish_reason(stop.as_str()));
                }
                let delta_usage = data.get("usage");
                if let Some(input) = number(delta_usage.and_then(|u| u.get("input_tokens"))) {
                    self.input = Some(input);
                }
                if let Some(created) =
                    number(delta_usage.and_then(|u| u.get("cache_creation_input_tokens")))
                {
                    self.cache_creation = Some(created);
                }
                if let Some(cached) =
                    number(delta_usage.and_then(|u| u.get("cache_read_input_tokens")))
                {
                    self.cache_read = Some(cached);
                }
                if let Some(output) = number(delta_usage.and_then(|u| u.get("output_tokens"))) {
                    self.output = Some(output);
                }
                Vec::new()
            }
            "message_stop" => self.end(),
            "error" => {
                self.finished = true;
                vec![stream_error(data.get("error"))]
            }
            _ => Vec::new(),
        }
    }

    /// The provider's stream ended: the ending, unless already sent.
    pub fn end(&mut self) -> Vec<String> {
        if std::mem::replace(&mut self.finished, true) {
            return Vec::new();
        }
        let mut out = vec![self.chunk(&json!({}), Some(self.finish.unwrap_or("stop")))];
        if self.usage {
            let usage = usage_of(
                self.input,
                self.cache_creation,
                self.cache_read,
                self.output,
            );
            out.push(usage_chunk(&self.id, self.created, &self.model, &usage));
        }
        out.push(DONE.to_owned());
        out
    }

    /// Whether the stream is over (ended, or ended by an error event), so
    /// nothing more from the provider is read.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.finished
    }

    /// `content_block_start`: a `tool_use` block gets the next tool index.
    fn block_start(&mut self, data: &Value) -> Vec<String> {
        let block = data.get("content_block");
        let field = |name: &str| block.and_then(|b| b.get(name));
        if field("type").and_then(Value::as_str) != Some("tool_use") {
            return Vec::new();
        }
        let index = self.next_tool;
        self.next_tool = self.next_tool.saturating_add(1);
        if let Some(block) = data.get("index").and_then(Value::as_u64) {
            self.tools.insert(block, index);
        }
        let call = json!({
            "index": index,
            "id": field("id").cloned().unwrap_or(Value::Null),
            "type": "function",
            "function": {
                "name": field("name").cloned().unwrap_or(Value::Null),
                "arguments": "",
            },
        });
        vec![self.chunk(&json!({"tool_calls": [call]}), None)]
    }

    /// `content_block_delta`: text, thinking and tool arguments. Empty
    /// `text_delta` and `thinking_delta` chunks are suppressed, matching Gemini.
    fn delta(&self, data: &Value) -> Vec<String> {
        let Some(delta) = data.get("delta") else {
            return Vec::new();
        };
        let sent = match delta.get("type").and_then(Value::as_str) {
            Some("text_delta") => match delta.get("text") {
                Some(Value::String(text)) if !text.is_empty() => json!({"content": text}),
                Some(other) if !other.is_string() && !other.is_null() => {
                    json!({"content": other})
                }
                _ => return Vec::new(),
            },
            Some("thinking_delta") => match delta.get("thinking") {
                Some(Value::String(thinking)) if !thinking.is_empty() => {
                    json!({"reasoning_content": thinking})
                }
                Some(other) if !other.is_string() && !other.is_null() => {
                    json!({"reasoning_content": other})
                }
                _ => return Vec::new(),
            },
            Some("input_json_delta") => {
                let index = data
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|block| self.tools.get(&block).copied())
                    .unwrap_or(0);
                let partial = delta
                    .get("partial_json")
                    .cloned()
                    .unwrap_or_else(|| json!(""));
                json!({"tool_calls": [{
                    "index": index,
                    "function": {"arguments": partial},
                }]})
            }
            _ => return Vec::new(),
        };
        vec![self.chunk(&sent, None)]
    }

    /// One chunk with `delta` and `finish`, written out.
    fn chunk(&self, delta: &Value, finish: Option<&str>) -> String {
        chunk(&self.id, self.created, &self.model, delta, finish)
    }
}

impl Provider for AnthropicStream {
    fn start(model: &str, created: u64, usage: bool) -> Self {
        Self::new(model, created, usage)
    }
    fn reply(answer: &Value, model: &str, created: u64) -> Value {
        reply(answer, model, created)
    }
    fn event(&mut self, event: &SseEvent) -> Vec<String> {
        Self::event(self, event)
    }
    fn end(&mut self) -> Vec<String> {
        Self::end(self)
    }
    fn finished(&self) -> bool {
        Self::finished(self)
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
