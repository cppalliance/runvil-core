//! An OpenAI-style chat translated to Google's Gemini format and back:
//! the request ([`request`], [`address`]),
//! the plain reply ([`reply`]) and the stream ([`GeminiStream`]).
//!
//! The request: `system` and `developer` turns are joined into
//! `systemInstruction`; assistant turns become `model` entries with their
//! text and their tool calls as `functionCall` parts; `tool` turns become
//! `functionResponse` parts in a user entry, named by the earlier call;
//! other turns are user entries. Text and `data:` pictures become parts,
//! other parts are dropped, and an empty text is left out (question 2's
//! recommendation). Entries left without parts are skipped, and
//! neighbours of the same role are merged unless implicit-cache boundary
//! shaping applies. `temperature`, `top_p`, the
//! reply length and `stop` go into `generationConfig`; `tools` and
//! `tool_choice` are carried over in Gemini's terms with the schema
//! cleaned; every other field (`model` and `stream` included) is left out.
//!
//! ## Implicit KV Prefix Cache Shaping
//!
//! Google's Gemini `generateContent` implicit cache indexer checkpoints a
//! request prefix only when `contents` contains at least one completed
//! `user -> model` turn pair ahead of the trailing `user` turn. Payloads
//! below `CACHE_CHECKPOINT_MIN_BYTES` (`4,096` UTF-8 bytes, roughly `1,024`
//! tokens) stay untouched; at or above `4,096` bytes:
//!
//! - When an accumulated plain `user` entry (carrying no `functionResponse`
//!   parts) already holds at least `4,096` text bytes and another plain `user`
//!   turn follows, [`request`] inserts `{"role": "model", "parts": [{"text": " "}]}`
//!   between them instead of merging them into one open turn. Consecutive
//!   `tool` (`functionResponse`) turns always merge into one `user` entry so
//!   parallel tool responses stay paired with the preceding `functionCall`
//!   batch.
//! - When `systemInstruction` holds at least `4,096` UTF-8 bytes and
//!   `contents` has only a single plain `user` turn (`contents.len() == 1`),
//!   [`request`] prepends a minimal `user(" ") -> model(" ")` turn pair ahead
//!   of `contents[0]` so Gemini checkpoints `systemInstruction` on the first
//!   call.

use crate::sse::{DONE, SseEvent};
use crate::translate::{
    CACHE_CHECKPOINT_MIN_BYTES, Provider, chunk, given, malformed_event, stream_error, texts,
    usage_chunk,
};
use runvil_types::{Error, ErrorCode};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fmt::Write as _;
use url::Url;

/// Non-keyword or draft metadata keys stripped from schema objects before
/// sending `parametersJsonSchema` to Gemini.
const REFUSED_KEYS: [&str; 4] = ["$schema", "$id", "$defs", "strict"];

/// Schema keywords whose object entries map caller-defined names (such as
/// parameter or definition names) to sub-schemas, so their entry keys must
/// never be filtered against [`REFUSED_KEYS`].
const PROPERTY_MAP_KEYS: [&str; 4] = [
    "properties",
    "patternProperties",
    "dependentSchemas",
    "definitions",
];

/// Schema keywords whose values are literal JSON data rather than sub-schemas,
/// so their contents must be copied verbatim without stripping keys.
const LITERAL_VALUE_KEYS: [&str; 4] = ["const", "default", "enum", "examples"];

/// The address for the model `upstream` at `base_url`, streamed when
/// `stream`. What an address can't carry in its path is percent-encoded, `/`
/// kept, so the name never changes the query.
///
/// # Errors
/// Returns [`Error`] with [`ErrorCode::InvalidValue`] when the name would
/// lead outside `<base_url>/models/`: a dot segment, its dots plain or written
/// `%2e` and its separator `/`, `\` or `%5c`, or an
/// address whose path, once read, leaves it.
pub fn address(base_url: &str, upstream: &str, stream: bool) -> Result<String, Error> {
    let outside = || {
        Error::specific(
            ErrorCode::InvalidValue,
            "its upstream name leads outside the endpoint's address",
        )
    };
    let read = upstream
        .to_ascii_lowercase()
        .replace("%2e", ".")
        .replace("%5c", "/")
        .replace('\\', "/");
    if read
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err(outside());
    }
    let mut name = String::new();
    for byte in upstream.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            name.push(char::from(byte));
        } else {
            let _ = write!(name, "%{byte:02X}");
        }
    }
    let method = if stream {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    let address = format!("{base_url}/models/{name}:{method}");
    let base = Url::parse(base_url).map_err(|_| outside())?;
    let place = format!("{}/models/", base.path().trim_end_matches('/'));
    let path = Url::parse(&address)
        .map_err(|_| outside())?
        .path()
        .to_owned();
    if path.starts_with(&place) {
        Ok(address)
    } else {
        Err(outside())
    }
}

/// The request's body for Gemini.
#[must_use]
pub fn request(chat: &Map<String, Value>) -> Map<String, Value> {
    let (system, mut contents) = contents(chat.get("messages"));
    let mut body = Map::new();
    if let Some(system) = system {
        if system.len() >= CACHE_CHECKPOINT_MIN_BYTES
            && contents.len() == 1
            && is_plain_user_entry(&contents[0])
        {
            contents.splice(
                0..0,
                [
                    json!({"role": "user", "parts": [{"text": " "}]}),
                    json!({"role": "model", "parts": [{"text": " "}]}),
                ],
            );
        }
        body.insert(
            "systemInstruction".to_owned(),
            json!({"parts": [{"text": system}]}),
        );
    }
    body.insert("contents".to_owned(), Value::Array(contents));
    let mut config = Map::new();
    for (field, name) in [("temperature", "temperature"), ("top_p", "topP")] {
        if let Some(value) = given(chat, field) {
            config.insert(name.to_owned(), value.clone());
        }
    }
    if let Some(length) = given(chat, "max_completion_tokens").or_else(|| given(chat, "max_tokens"))
    {
        config.insert("maxOutputTokens".to_owned(), length.clone());
    }
    match chat.get("stop") {
        Some(Value::String(stop)) => {
            config.insert("stopSequences".to_owned(), json!([stop]));
        }
        Some(Value::Array(stops)) => {
            config.insert("stopSequences".to_owned(), Value::Array(stops.clone()));
        }
        _ => {}
    }
    if let Some(enable_thinking) = chat
        .get("chat_template_kwargs")
        .and_then(|kwargs| kwargs.get("enable_thinking"))
        .and_then(Value::as_bool)
    {
        let thinking_config = if enable_thinking {
            json!({"includeThoughts": true})
        } else {
            json!({"thinkingBudget": 0})
        };
        config.insert("thinkingConfig".to_owned(), thinking_config);
    }
    if !config.is_empty() {
        body.insert("generationConfig".to_owned(), Value::Object(config));
    }
    let declarations: Vec<Value> = chat
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(declaration)
        .collect();
    // With no function tools, neither `tools` nor `toolConfig` is sent.
    if declarations.is_empty() {
        return body;
    }
    body.insert(
        "tools".to_owned(),
        json!([{"functionDeclarations": declarations}]),
    );
    if let Some(mode) = chat.get("tool_choice").and_then(tool_config) {
        body.insert(
            "toolConfig".to_owned(),
            json!({"functionCallingConfig": mode}),
        );
    }
    body
}

/// One accumulated `contents` turn before JSON assembly.
struct ContentEntry {
    role: &'static str,
    parts: Vec<Value>,
    has_tool_response: bool,
}

/// The system text and the contents, skipped and merged.
fn contents(turns: Option<&Value>) -> (Option<String>, Vec<Value>) {
    let mut system: Vec<String> = Vec::new();
    let mut out: Vec<ContentEntry> = Vec::new();
    // Each tool call's name, by its id, for the tool turns after it.
    let mut names: HashMap<&str, &Value> = HashMap::new();
    for turn in turns.and_then(Value::as_array).into_iter().flatten() {
        let content = turn.get("content");
        let (role, parts, is_tool) = match turn.get("role").and_then(Value::as_str) {
            Some("system" | "developer") => {
                system.push(texts(content));
                continue;
            }
            Some("assistant") => ("model", assistant(turn, &mut names), false),
            Some("tool") => {
                let id = turn.get("tool_call_id").and_then(Value::as_str);
                let name = id.and_then(|id| names.get(id).copied());
                let response = json!({
                    "name": name.cloned().unwrap_or_else(|| json!("")),
                    "response": {"content": texts(content)},
                });
                ("user", vec![json!({"functionResponse": response})], true)
            }
            _ => ("user", parts(content), false),
        };
        if parts.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last)
                if last.role == "user"
                    && role == "user"
                    && !last.has_tool_response
                    && !is_tool
                    && text_bytes(&last.parts) >= CACHE_CHECKPOINT_MIN_BYTES =>
            {
                out.push(ContentEntry {
                    role: "model",
                    parts: vec![json!({"text": " "})],
                    has_tool_response: false,
                });
                out.push(ContentEntry {
                    role,
                    parts,
                    has_tool_response: false,
                });
            }
            Some(last) if last.role == role => {
                last.parts.extend(parts);
                last.has_tool_response |= is_tool;
            }
            _ => out.push(ContentEntry {
                role,
                parts,
                has_tool_response: is_tool,
            }),
        }
    }
    let contents = out
        .into_iter()
        .map(|entry| json!({"role": entry.role, "parts": entry.parts}))
        .collect();
    ((!system.is_empty()).then(|| system.join("\n\n")), contents)
}

/// Total UTF-8 byte length across `"text"` parts in `parts`.
fn text_bytes(parts: &[Value]) -> usize {
    parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .map(str::len)
        .fold(0_usize, usize::saturating_add)
}

/// Whether `entry` is a `"user"` turn carrying no `functionResponse` parts.
fn is_plain_user_entry(entry: &Value) -> bool {
    entry.get("role").and_then(Value::as_str) == Some("user")
        && entry
            .get("parts")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts
                    .iter()
                    .all(|part| part.get("functionResponse").is_none())
            })
}

/// A content's parts: a string as one text part (an empty one left out),
/// list parts as [`part`] says.
fn parts(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(text)) if !text.is_empty() => vec![json!({"text": text})],
        Some(Value::Array(parts)) => parts.iter().filter_map(part).collect(),
        _ => Vec::new(),
    }
}

/// An assistant turn's parts: its content, then each tool call as
/// `functionCall`, its name kept in `names` by its id.
fn assistant<'a>(turn: &'a Value, names: &mut HashMap<&'a str, &'a Value>) -> Vec<Value> {
    let mut out = parts(turn.get("content"));
    for call in turn
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let function = call.get("function");
        let field = |name: &str| function.and_then(|f| f.get(name));
        let name = field("name").unwrap_or(&Value::Null);
        if let Some(id) = call.get("id").and_then(Value::as_str) {
            names.insert(id, name);
        }
        let args = field("arguments")
            .and_then(Value::as_str)
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .unwrap_or_else(|| json!({}));
        let mut part = json!({"functionCall": {"name": name, "args": args}});
        if let Some(sig) = call
            .get("thought_signature")
            .and_then(Value::as_str)
            .or_else(|| {
                call.pointer("/extra_content/google/thought_signature")
                    .and_then(Value::as_str)
            })
            .filter(|sig| !sig.is_empty())
        {
            part["thoughtSignature"] = Value::String(sig.to_owned());
        }
        out.push(part);
    }
    out
}

/// A content part in Gemini's terms: text, and pictures given as
/// `data:<type>;base64,<data>` in `image_url.url`; other parts dropped.
fn part(part: &Value) -> Option<Value> {
    match part.get("type").and_then(Value::as_str)? {
        "text" => Some(json!({"text": part.get("text").cloned()?})),
        "image_url" => {
            let url = part.get("image_url")?.get("url")?.as_str()?;
            let (mime_type, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
            Some(json!({"inline_data": {"mime_type": mime_type, "data": data}}))
        }
        _ => None,
    }
}

/// A `function` tool as a function declaration; `None` for other kinds.
fn declaration(tool: &Value) -> Option<Value> {
    if tool.get("type").and_then(Value::as_str) != Some("function") {
        return None;
    }
    let function = tool.get("function");
    let field = |name: &str| function.and_then(|f| f.get(name));
    let mut out = json!({
        "name": field("name").cloned().unwrap_or(Value::Null),
        "description": field("description").and_then(Value::as_str).unwrap_or_default(),
    });
    if let Some(parameters) = field("parameters").filter(|p| p.is_object()) {
        out["parametersJsonSchema"] = cleaned(parameters);
    }
    Some(out)
}

/// `schema` without [`REFUSED_KEYS`] at schema-keyword positions, preserving
/// user-defined entry names inside [`PROPERTY_MAP_KEYS`] maps and literal JSON
/// values under [`LITERAL_VALUE_KEYS`].
fn cleaned(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| !REFUSED_KEYS.contains(&key.as_str()))
                .map(|(key, value)| {
                    let next = if LITERAL_VALUE_KEYS.contains(&key.as_str()) {
                        value.clone()
                    } else if let Value::Object(entries) = value
                        && PROPERTY_MAP_KEYS.contains(&key.as_str())
                    {
                        Value::Object(
                            entries
                                .iter()
                                .map(|(prop, sub)| (prop.clone(), cleaned(sub)))
                                .collect(),
                        )
                    } else {
                        cleaned(value)
                    };
                    (key.clone(), next)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(cleaned).collect()),
        other => other.clone(),
    }
}

/// `tool_choice` as `functionCallingConfig`; `None` for `"auto"` and any other
/// value.
fn tool_config(choice: &Value) -> Option<Value> {
    match choice {
        Value::String(choice) => match choice.as_str() {
            "none" => Some(json!({"mode": "NONE"})),
            "required" => Some(json!({"mode": "ANY"})),
            _ => None,
        },
        Value::Object(choice) if choice.get("type") == Some(&json!("function")) => {
            let name = choice.get("function")?.get("name")?;
            Some(json!({"mode": "ANY", "allowedFunctionNames": [name]}))
        }
        _ => None,
    }
}

/// One function call read from a Gemini candidate part.
#[derive(Debug)]
struct GeminiCall {
    name: Value,
    arguments: String,
    thought_signature: Option<String>,
}

/// One reply's or event's parts, read.
#[derive(Debug, Default)]
struct Parts {
    text: String,
    thought: String,
    calls: Vec<GeminiCall>,
}

fn reply_parts(answer: &Value) -> Parts {
    let mut out = Parts::default();
    for part in candidate(answer)
        .and_then(|c| c.get("content"))
        .and_then(|content| content.get("parts"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(call) = part.get("functionCall") {
            let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
            let name = call.get("name").cloned().unwrap_or(Value::Null);
            let thought_signature = part
                .get("thoughtSignature")
                .and_then(Value::as_str)
                .filter(|sig| !sig.is_empty())
                .map(str::to_owned);
            out.calls.push(GeminiCall {
                name,
                arguments: args.to_string(),
                thought_signature,
            });
        } else if let Some(text) = part.get("text").and_then(Value::as_str) {
            if part.get("thought") == Some(&Value::Bool(true)) {
                out.thought.push_str(text);
            } else {
                out.text.push_str(text);
            }
        }
    }
    out
}

fn candidate(answer: &Value) -> Option<&Value> {
    answer.get("candidates")?.get(0)
}

fn tool_call(
    index: usize,
    name: &Value,
    arguments: &str,
    thought_signature: Option<&str>,
) -> Value {
    let mut call = json!({
        "id": format!("call_{index}"),
        "type": "function",
        "function": {"name": name, "arguments": arguments},
    });
    if let Some(sig) = thought_signature.filter(|sig| !sig.is_empty()) {
        call["thought_signature"] = Value::String(sig.to_owned());
    }
    call
}

fn usage_of(metadata: Option<&Value>) -> Value {
    let count = |name: &str| metadata.and_then(|m| m.get(name)).and_then(Value::as_u64);
    let prompt = count("promptTokenCount").unwrap_or(0);
    let candidates = count("candidatesTokenCount").unwrap_or(0);
    let thoughts = count("thoughtsTokenCount");
    let cached = count("cachedContentTokenCount");
    let completion = candidates.saturating_add(thoughts.unwrap_or(0));
    let mut out = json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": prompt.saturating_add(completion),
    });
    if let Some(cached) = cached {
        out["prompt_tokens_details"] = json!({"cached_tokens": cached});
    }
    if let Some(thoughts) = thoughts {
        out["completion_tokens_details"] = json!({"reasoning_tokens": thoughts});
    }
    out
}

fn id(created: u64) -> String {
    format!("chatcmpl-gemini-{created}")
}

/// Gemini's reply `answer` as a chat completion for the public model `model`,
/// made at `created` (Unix seconds).
pub(crate) fn reply(answer: &Value, model: &str, created: u64) -> Value {
    let Parts {
        text,
        thought,
        calls,
    } = reply_parts(answer);
    let mut message = Map::new();
    message.insert("role".to_owned(), json!("assistant"));
    let content = if text.is_empty() && !calls.is_empty() {
        Value::Null
    } else {
        Value::String(text)
    };
    message.insert("content".to_owned(), content);
    if !thought.is_empty() {
        message.insert("reasoning_content".to_owned(), Value::String(thought));
    }
    let mapped = finish_reason(
        candidate(answer)
            .and_then(|c| c.get("finishReason"))
            .and_then(Value::as_str),
    );
    let finish = match mapped {
        "stop" if !calls.is_empty() => "tool_calls",
        other => other,
    };
    if !calls.is_empty() {
        let calls = calls.into_iter().enumerate().map(|(index, call)| {
            tool_call(
                index,
                &call.name,
                &call.arguments,
                call.thought_signature.as_deref(),
            )
        });
        message.insert("tool_calls".to_owned(), calls.collect());
    }
    json!({
        "id": id(created),
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        "usage": usage_of(answer.get("usageMetadata")),
    })
}

/// The `finish_reason` for Gemini's `finishReason`.
pub(crate) fn finish_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("MAX_TOKENS") => "length",
        Some("SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII") => {
            "content_filter"
        }
        Some("MALFORMED_FUNCTION_CALL") => "malformed_function_call",
        Some("UNEXPECTED_TOOL_CALL") => "unexpected_tool_call",
        _ => "stop",
    }
}

/// Translates one Gemini SSE stream into OpenAI chunks; all fields are private.
#[derive(Debug)]
pub struct GeminiStream {
    id: String,
    created: u64,
    model: String,
    usage: bool,
    started: bool,
    metadata: Option<Value>,
    finish: Option<&'static str>,
    calls: usize,
    finished: bool,
}

impl GeminiStream {
    /// A stream for the public model `model`, started at `created` (Unix
    /// seconds); `usage` when the chat asked for the usage chunk.
    #[must_use]
    pub fn new(model: &str, created: u64, usage: bool) -> Self {
        Self {
            id: id(created),
            created,
            model: model.to_owned(),
            usage,
            started: false,
            metadata: None,
            finish: None,
            calls: 0,
            finished: false,
        }
    }

    /// What `event` sends, each an event written out.
    pub fn event(&mut self, event: &SseEvent) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let Some(raw) = event.data.as_deref() else {
            return Vec::new();
        };
        let data = match serde_json::from_str::<Value>(raw) {
            Ok(data) => data,
            Err(err) => {
                self.finished = true;
                return vec![malformed_event(&format!(
                    "Gemini stream data was not valid JSON: {err}"
                ))];
            }
        };
        if let Some(error) = data.get("error").filter(|e| e.is_object()) {
            self.finished = true;
            return vec![stream_error(Some(error))];
        }
        let raw_reason = candidate(&data)
            .and_then(|c| c.get("finishReason"))
            .and_then(Value::as_str);
        if let Some(reason @ ("MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL")) = raw_reason {
            self.finished = true;
            return vec![malformed_event(&format!(
                "Gemini aborted turn with finishReason {reason}"
            ))];
        }
        let mut out = Vec::new();
        if !std::mem::replace(&mut self.started, true) {
            out.push(self.chunk(&json!({"role": "assistant", "content": ""}), None));
        }
        let read = reply_parts(&data);
        if !read.thought.is_empty() {
            out.push(self.chunk(&json!({"reasoning_content": read.thought}), None));
        }
        if !read.text.is_empty() {
            out.push(self.chunk(&json!({"content": read.text}), None));
        }
        for read_call in read.calls {
            let mut call = tool_call(
                self.calls,
                &read_call.name,
                &read_call.arguments,
                read_call.thought_signature.as_deref(),
            );
            call["index"] = json!(self.calls);
            self.calls = self.calls.saturating_add(1);
            out.push(self.chunk(&json!({"tool_calls": [call]}), None));
        }
        if let Some(reason) = raw_reason {
            self.finish = Some(finish_reason(Some(reason)));
        }
        if let Some(metadata) = data.get("usageMetadata") {
            self.metadata = Some(metadata.clone());
        }
        out
    }

    /// The provider's stream ended: the ending, unless already sent.
    pub fn end(&mut self) -> Vec<String> {
        if std::mem::replace(&mut self.finished, true) {
            return Vec::new();
        }
        let finish = match self.finish {
            Some("stop") | None if self.calls > 0 => "tool_calls",
            Some(reason) => reason,
            None => "stop",
        };
        let mut out = vec![self.chunk(&json!({}), Some(finish))];
        if self.usage
            && let Some(metadata) = &self.metadata
        {
            let usage = usage_of(Some(metadata));
            out.push(usage_chunk(&self.id, self.created, &self.model, &usage));
        }
        out.push(DONE.to_owned());
        out
    }

    /// Whether the stream is over (ended, or ended by an error), so nothing
    /// more from the provider is read.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.finished
    }

    fn chunk(&self, delta: &Value, finish: Option<&str>) -> String {
        chunk(&self.id, self.created, &self.model, delta, finish)
    }
}

impl Provider for GeminiStream {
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
#[path = "gemini-tests.rs"]
mod tests;

#[cfg(test)]
#[path = "gemini-fields-tests.rs"]
mod fields_tests;

#[cfg(test)]
#[path = "gemini-reply-tests.rs"]
mod reply_tests;

#[cfg(test)]
#[path = "gemini-stream-tests.rs"]
mod stream_tests;
