//! Gemini content parts, generation settings and implicit cache boundaries.

use crate::translate::{CACHE_CHECKPOINT_MIN_BYTES, inline_data};
use percent_encoding::percent_decode_str;
use runvil_types::{
    BlockContent, Error, ErrorCode, InferenceOptions, Message, MessageBlock, MessageRole,
    ThinkingRequest, ToolExecutor, ToolOffer, ToolReply, ToolReplyPart, make_schema_error,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt::Write as _;
use url::Url;

pub(crate) use crate::gemini_reply::Decoder;

#[derive(Default)]
struct Entry {
    role: &'static str,
    parts: Vec<Value>,
    has_response: bool,
    text_bytes: usize,
}

impl Entry {
    fn blank(role: &'static str) -> Self {
        Self {
            role,
            parts: vec![json!({"text":" "})],
            ..Self::default()
        }
    }
}

pub(crate) fn request(
    messages: &[Message],
    tools: &[ToolOffer],
    options: &InferenceOptions,
) -> Result<Value, Error> {
    let mut system = Vec::new();
    let mut entries: Vec<Entry> = Vec::new();
    let mut names = HashMap::new();
    for message in messages {
        let role = match message.role {
            MessageRole::System => {
                system.push(message.visible_text());
                continue;
            }
            MessageRole::Assistant => "model",
            MessageRole::Tool | MessageRole::User => "user",
        };
        let mut parts = Vec::new();
        for block in &message.blocks {
            if matches!(&block.kind, BlockContent::Text {text,..} if text.is_empty() && block.replay.is_none())
            {
                continue;
            }
            parts.push(encode_part(block, &mut names)?);
        }
        if parts.is_empty() {
            continue;
        }
        // Keep parallel responses together even when they exceed the cache threshold.
        if message.role == MessageRole::User
            && entries.last().is_some_and(|last| {
                last.role == "user"
                    && !last.has_response
                    && last.text_bytes >= CACHE_CHECKPOINT_MIN_BYTES
            })
        {
            entries.push(Entry::blank("model"));
        }
        if entries.last().is_none_or(|last| last.role != role) {
            entries.push(Entry {
                role,
                ..Entry::default()
            });
        }
        if let Some(last) = entries.last_mut() {
            last.has_response |= message.role == MessageRole::Tool;
            for part in parts {
                last.text_bytes += part["text"].as_str().map_or(0, str::len);
                last.parts.push(part);
            }
        }
    }
    let mut body = json!({});
    if !system.is_empty() {
        let text = system.join("\n\n");
        if text.len() >= CACHE_CHECKPOINT_MIN_BYTES
            && matches!(entries.as_slice(), [one] if one.role == "user" && !one.has_response)
        {
            entries.splice(..0, [Entry::blank("user"), Entry::blank("model")]);
        }
        body["systemInstruction"] = json!({"parts":[{"text":text}]});
    }
    body["contents"] = entries
        .into_iter()
        .map(|entry| json!({"role":entry.role,"parts":entry.parts}))
        .collect();
    if let Some(value) = options.temperature {
        body["generationConfig"]["temperature"] = json!(value);
    }
    if let Some(value) = options.max_tokens {
        body["generationConfig"]["maxOutputTokens"] = json!(value);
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
        body["generationConfig"]["thinkingConfig"] = config;
    }
    if !tools.is_empty() {
        let mut declarations = Vec::with_capacity(tools.len());
        for tool in tools {
            let schema = cleaned(&tool.input_schema, &tool.name)?;
            declarations.push(json!({
                "name":tool.name,"description":tool.description,"parametersJsonSchema":schema
            }));
        }
        body["tools"] = json!([{"functionDeclarations":declarations}]);
    }
    Ok(body)
}

fn media(url: &str) -> Result<Value, Error> {
    Ok(match inline_data(url)? {
        Some((mime, bytes)) => json!({"inlineData":{"mimeType":mime,"data":bytes}}),
        None => json!({"fileData":{"fileUri":url}}),
    })
}

fn response(result: &ToolReply, name: &str, has_id: bool) -> Result<Value, Error> {
    let mut texts = Vec::new();
    let mut media_parts = Vec::new();
    for part in &result.content {
        match part {
            ToolReplyPart::Text { text } => texts.push(text.as_str()),
            ToolReplyPart::Image(image) => media_parts.push(media(&image.url)?),
        }
    }
    let key = if result.is_error { "error" } else { "content" };
    let mut value = json!({"name":name,"response":{(key):texts.join("\n")}});
    if has_id {
        value["id"] = json!(result.call_id);
    }
    if !media_parts.is_empty() {
        value["parts"] = Value::Array(media_parts);
    }
    Ok(json!({"functionResponse":value}))
}

fn encode_part<'a>(
    block: &'a MessageBlock,
    names: &mut HashMap<&'a str, (&'a str, bool)>,
) -> Result<Value, Error> {
    let mut part = match &block.kind {
        BlockContent::Text { text, .. } | BlockContent::Refusal { text } => json!({"text":text}),
        BlockContent::Reasoning { text: Some(text) } => json!({"thought":true,"text":text}),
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
            json!({"executableCode":call.arguments})
        }
        BlockContent::ToolCall(call) => {
            let has_id = block
                .replay
                .as_ref()
                .is_some_and(|r| r.format == "function_call.v1");
            names.insert(call.id(), (call.name(), has_id));
            let mut value = json!({"functionCall":{"name":call.name,"args":call.arguments}});
            if has_id {
                value["functionCall"]["id"] = json!(call.id);
            }
            value
        }
        BlockContent::ToolReply(result) => {
            let (name, has_id) = names.remove(result.call_id.as_str()).ok_or_else(|| {
                Error::invalid_request("Gemini result requires a matching function call")
            })?;
            response(result, name, has_id)?
        }
        BlockContent::Image(image) => media(&image.url)?,
        BlockContent::Document(doc) => media(&doc.url)?,
        BlockContent::Opaque(data) => data.payload.clone(),
    };
    if let Some(signature) = block
        .replay
        .as_ref()
        .and_then(|r| r.payload.get("signature"))
    {
        part["thoughtSignature"] = signature.clone();
    }
    Ok(part)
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

fn cleaned(schema: &Value, tool: &str) -> Result<Value, Error> {
    let map = match schema {
        Value::Object(map) => map,
        Value::Array(items) => return items.iter().map(|item| cleaned(item, tool)).collect(),
        other => return Ok(other.clone()),
    };
    let mut out = serde_json::Map::new();
    for (key, value) in map {
        let next = match (key.as_str(), value) {
            (key, _) if REFUSED_KEYS.contains(&key) => continue,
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
                let mut entries = serde_json::Map::new();
                for (name, sub) in properties {
                    entries.insert(name.clone(), cleaned(sub, tool)?);
                }
                Value::Object(entries)
            }
            (key, _) if SUBSCHEMA_KEYS.contains(&key) => cleaned(value, tool)?,
            _ => value.clone(),
        };
        out.insert(key.clone(), next);
    }
    Ok(Value::Object(out))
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
