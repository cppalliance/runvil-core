//! Gemini content parts, generation settings and implicit cache boundaries.

use crate::translate::{CACHE_CHECKPOINT_MIN_BYTES, inline_data};
use crate::writer::Json;
use percent_encoding::percent_decode_str;
use runvil_context::SharedItem;
use runvil_types::{
    BlockContent, Error, ErrorCode, InferenceOptions, MessageBlock, MessageRole, ThinkingRequest,
    ToolExecutor, ToolOffer, ToolReply, ToolReplyPart, make_schema_error,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt::Write as _;
use url::Url;

pub(crate) use crate::gemini_reply::Decoder;

pub(crate) fn request(
    messages: &[SharedItem],
    tools: &[ToolOffer],
    options: &InferenceOptions,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let mut json = Json::new(out);
    json.raw("{");
    let system_bytes = system_instruction(&mut json, messages);
    json.raw(r#""contents":["#);
    let mut dialogue = dialogue(messages).peekable();
    if system_bytes >= CACHE_CHECKPOINT_MIN_BYTES
        && dialogue.peek().is_some()
        && dialogue
            .clone()
            .all(|(message, split)| message.role == MessageRole::User && !split)
    {
        json.raw(
            r#"{"role":"user","parts":[{"text":" "}]},{"role":"model","parts":[{"text":" "}]},"#,
        );
    }
    let mut names = HashMap::new();
    let mut previous = None;
    for (message, split) in dialogue {
        let role = if message.role == MessageRole::Assistant {
            "model"
        } else {
            "user"
        };
        if previous == Some(role) && !split {
            json.raw(",");
        } else {
            if previous.is_some() {
                json.raw("]},");
            }
            if split {
                json.raw(r#"{"role":"model","parts":[{"text":" "}]},"#);
            }
            json.raw(r#"{"role":"#);
            json.string(role);
            json.raw(r#","parts":["#);
            previous = Some(role);
        }
        for (i, block) in parts(message).enumerate() {
            if i != 0 {
                json.raw(",");
            }
            encode_part(&mut json, block, &mut names)?;
        }
    }
    if previous.is_some() {
        json.raw("]}");
    }
    json.raw("]");
    let config = generation_config(options)?;
    if !config.is_null() {
        json.raw(r#","generationConfig":"#);
        json.value(&config);
    }
    if !tools.is_empty() {
        json.raw(r#","tools":[{"functionDeclarations":["#);
        for (index, tool) in tools.iter().enumerate() {
            if index != 0 {
                json.raw(",");
            }
            json.raw(r#"{"name":"#);
            json.string(&tool.name);
            json.raw(r#","description":"#);
            json.string(&tool.description);
            json.raw(r#","parametersJsonSchema":"#);
            write_schema(&mut json, &tool.input_schema, &tool.name)?;
            json.raw("}");
        }
        json.raw("]}]");
    }
    json.raw("}");
    json.finish()
}

fn system_instruction(json: &mut Json<'_>, messages: &[SharedItem]) -> usize {
    let mut bytes = 0_usize;
    let mut started = false;
    for message in messages.iter().filter(|m| m.role == MessageRole::System) {
        if started {
            json.fragment("\n\n");
            bytes = bytes.saturating_add(2);
        } else {
            json.raw(r#""systemInstruction":{"parts":[{"text":"#);
            json.open_string();
            started = true;
        }
        for block in &message.blocks {
            if let BlockContent::Text { text, .. } | BlockContent::Refusal { text } = &block.kind {
                json.fragment(text);
                bytes = bytes.saturating_add(text.len());
            }
        }
    }
    if started {
        json.close_string();
        json.raw("}]},");
    }
    bytes
}

fn parts(message: &SharedItem) -> impl Iterator<Item = &MessageBlock> {
    message.blocks.iter().map(AsRef::as_ref).filter(|block| {
        block.replay.is_some()
            || !matches!(&block.kind, BlockContent::Text { text, .. } if text.is_empty())
    })
}

/// Mark the user messages that need a blank model turn before them.
/// A tool response keeps its entire user turn together, even across the threshold.
fn dialogue(messages: &[SharedItem]) -> impl Iterator<Item = (&SharedItem, bool)> + Clone {
    let mut user_bytes = 0_usize;
    let mut has_response = false;
    messages
        .iter()
        .filter(|m| m.role != MessageRole::System && parts(m).next().is_some())
        .map(move |message| {
            let split = message.role == MessageRole::User
                && !has_response
                && user_bytes >= CACHE_CHECKPOINT_MIN_BYTES;
            if split || message.role == MessageRole::Assistant {
                user_bytes = 0;
                has_response = false;
            }
            has_response |= message.role == MessageRole::Tool;
            if message.role == MessageRole::User && !has_response {
                for part in parts(message) {
                    if let BlockContent::Text { text, .. }
                    | BlockContent::Refusal { text }
                    | BlockContent::Reasoning { text: Some(text) } = &part.kind
                    {
                        user_bytes = user_bytes.saturating_add(text.len());
                    }
                }
            }
            (message, split)
        })
}

fn generation_config(options: &InferenceOptions) -> Result<Value, Error> {
    let mut generation = Value::Null;
    if let Some(value) = options.temperature {
        generation["temperature"] = json!(value);
    }
    if let Some(value) = options.max_tokens {
        generation["maxOutputTokens"] = json!(value);
    }
    // includeThoughts requests a summary, not a depth. Mandatory level-based
    // models can use their active default without a thinkingConfig.
    let config = match (options.thinking, &options.effort, options.thinking_budget) {
        (Some(ThinkingRequest::Disabled), None, None) => Some(json!({"thinkingBudget":0})),
        (Some(ThinkingRequest::Adaptive), None, None) => Some(json!({"thinkingBudget":-1})),
        (Some(ThinkingRequest::Enabled), None, Some(budget)) => {
            Some(json!({"thinkingBudget":budget}))
        }
        (Some(ThinkingRequest::Enabled | ThinkingRequest::Adaptive), Some(level), None) => {
            Some(json!({"thinkingLevel":level.as_str().to_ascii_uppercase()}))
        }
        (None | Some(ThinkingRequest::Enabled), None, None) => None,
        _ => {
            return Err(Error::setup(
                "conflicting_settings",
                "Gemini accepts one thinking level or budget, or thinking off",
            ));
        }
    };
    if let Some(config) = config {
        generation["thinkingConfig"] = config;
    }
    Ok(generation)
}

fn start_media(json: &mut Json<'_>, url: &str) -> Result<(), Error> {
    if let Some((mime, bytes)) = inline_data(url)? {
        json.raw(r#"{"inlineData":{"mimeType":"#);
        json.string(mime);
        json.raw(r#","data":"#);
        json.string(bytes);
    } else {
        json.raw(r#"{"fileData":{"fileUri":"#);
        json.string(url);
    }
    json.raw("}");
    Ok(())
}

fn response(
    json: &mut Json<'_>,
    result: &ToolReply,
    name: &str,
    has_id: bool,
) -> Result<(), Error> {
    json.raw(r#"{"functionResponse":{"name":"#);
    json.string(name);
    if has_id {
        json.raw(r#","id":"#);
        json.string(&result.call_id);
    }
    json.raw(r#","response":{"#);
    json.raw(if result.is_error {
        r#""error":"#
    } else {
        r#""content":"#
    });
    json.open_string();
    let mut first = true;
    for part in &result.content {
        if let ToolReplyPart::Text { text } = part {
            if !first {
                json.fragment("\n");
            }
            json.fragment(text);
            first = false;
        }
    }
    json.close_string();
    json.raw("}");
    let mut has_media = false;
    for part in &result.content {
        if let ToolReplyPart::Image(image) = part {
            json.raw(if has_media { "," } else { r#","parts":["# });
            start_media(json, &image.url)?;
            json.raw("}");
            has_media = true;
        }
    }
    if has_media {
        json.raw("]");
    }
    json.raw("}");
    Ok(())
}

fn encode_part<'a>(
    json: &mut Json<'_>,
    block: &'a MessageBlock,
    names: &mut HashMap<&'a str, (&'a str, bool)>,
) -> Result<(), Error> {
    match &block.kind {
        BlockContent::Text { text, .. } | BlockContent::Refusal { text } => {
            json.raw(r#"{"text":"#);
            json.string(text);
        }
        BlockContent::Reasoning { text: Some(text) } => {
            json.raw(r#"{"thought":true,"text":"#);
            json.string(text);
        }
        BlockContent::Reasoning { text: None } => {
            return Err(Error::invalid_request("Gemini thought requires text"));
        }
        BlockContent::ToolCall(call) if call.executor == ToolExecutor::Provider => {
            if call.name != "executableCode"
                || !call.arguments.get("code").is_some_and(Value::is_string)
                || !call.arguments.get("language").is_some_and(Value::is_string)
            {
                return Err(Error::invalid_request("unsupported Gemini provider tool"));
            }
            json.raw(r#"{"executableCode":"#);
            json.value(&call.arguments);
        }
        BlockContent::ToolCall(call) => {
            let has_id = block
                .replay
                .as_ref()
                .is_some_and(|r| r.format == "function_call.v1");
            names.insert(call.id(), (call.name(), has_id));
            json.raw(r#"{"functionCall":{"name":"#);
            json.string(call.name());
            json.raw(r#","args":"#);
            json.value(&call.arguments);
            if has_id {
                json.raw(r#","id":"#);
                json.string(call.id());
            }
            json.raw("}");
        }
        BlockContent::ToolReply(result) => {
            let (name, has_id) = names.remove(result.call_id.as_str()).ok_or_else(|| {
                Error::invalid_request("Gemini result requires a matching function call")
            })?;
            response(json, result, name, has_id)?;
        }
        BlockContent::Image(image) => start_media(json, &image.url)?,
        BlockContent::Document(doc) => start_media(json, &doc.url)?,
        BlockContent::Opaque(data) => {
            json.value(&data.payload);
            return Ok(());
        }
    }
    if let Some(signature) = block
        .replay
        .as_ref()
        .and_then(|r| r.payload.get("signature"))
    {
        json.raw(r#","thoughtSignature":"#);
        json.value(signature);
    }
    json.raw("}");
    Ok(())
}

/// Non-keyword or draft metadata keys stripped from schema objects before
/// sending `parametersJsonSchema` to Gemini.
const REFUSED_KEYS: [&str; 4] = ["$schema", "$id", "$defs", "strict"];

/// Schema keywords whose object entries map caller-defined names (such as
/// parameter or definition names) to sub-schemas, so their entry keys must
/// never be filtered against [`REFUSED_KEYS`].
const PROPERTY_MAP_KEYS: [&str; 5] = [
    "properties",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
    "definitions",
];

/// Only descend through schema positions. An annotation or extension can
/// contain arbitrary data that looks exactly like a schema.
const SUBSCHEMA_KEYS: &[&str] = &[
    "additionalProperties",
    "unevaluatedProperties",
    "propertyNames",
    "items",
    "prefixItems",
    "additionalItems",
    "unevaluatedItems",
    "contains",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "if",
    "then",
    "else",
    "contentSchema",
];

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

fn references_definitions(reference: &str) -> bool {
    let Some(fragment) = reference.strip_prefix('#') else {
        return false;
    };
    let pointer = percent_decode_str(fragment).decode_utf8_lossy();
    let Some(path) = pointer.strip_prefix('/') else {
        return false;
    };
    let mut parts = path.split('/');
    while let Some(key) = parts.next() {
        if key == "$defs" {
            return true;
        }
        if PROPERTY_MAP_KEYS.contains(&key) {
            // A property named `$defs` is retained.
            let _ = parts.next();
        } else if !SUBSCHEMA_KEYS.contains(&key) && key.parse::<usize>().is_err() {
            return false;
        }
    }
    false
}

fn write_schema(json: &mut Json<'_>, schema: &Value, tool: &str) -> Result<(), Error> {
    let map = match schema {
        Value::Object(map) => map,
        Value::Array(items) => {
            json.raw("[");
            for (i, item) in items.iter().enumerate() {
                if i != 0 {
                    json.raw(",");
                }
                write_schema(json, item, tool)?;
            }
            json.raw("]");
            return Ok(());
        }
        other => {
            json.value(other);
            return Ok(());
        }
    };
    json.raw("{");
    let fields = map
        .iter()
        .filter(|(key, _)| !REFUSED_KEYS.contains(&key.as_str()));
    for (i, (key, value)) in fields.enumerate() {
        if i != 0 {
            json.raw(",");
        }
        json.string(key);
        json.raw(":");
        match (key.as_str(), value) {
            ("$ref" | "$dynamicRef" | "$recursiveRef", Value::String(reference))
                if references_definitions(reference) =>
            {
                return Err(make_schema_error(
                    "unsupported_reference",
                    format!(
                        "tool {tool:?} references $defs that Gemini removes; inline the schema"
                    ),
                    tool,
                ));
            }
            (key, Value::Object(properties)) if PROPERTY_MAP_KEYS.contains(&key) => {
                json.raw("{");
                for (i, (name, sub)) in properties.iter().enumerate() {
                    if i != 0 {
                        json.raw(",");
                    }
                    json.string(name);
                    json.raw(":");
                    write_schema(json, sub, tool)?;
                }
                json.raw("}");
            }
            (key, _) if SUBSCHEMA_KEYS.contains(&key) => write_schema(json, value, tool)?,
            _ => json.value(value),
        }
    }
    json.raw("}");
    Ok(())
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
