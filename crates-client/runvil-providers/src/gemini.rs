//! Gemini content parts, generation settings and implicit cache boundaries.

use crate::translate::{CACHE_CHECKPOINT_MIN_BYTES, inline_data};
use runvil_types::{
    Block, BlockKind, Error, ErrorCode, Executor, InferenceRequest, ResultPart, Role, Thinking,
    ToolResult,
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

pub(crate) fn request(req: &InferenceRequest) -> Result<Value, Error> {
    let mut system = Vec::new();
    let mut entries: Vec<Entry> = Vec::new();
    let mut names = HashMap::new();
    for message in req.messages() {
        let role = match message.role {
            Role::System => {
                system.push(message.visible_text());
                continue;
            }
            Role::Assistant => "model",
            Role::Tool | Role::User => "user",
        };
        let mut parts = Vec::new();
        for block in &message.blocks {
            if matches!(&block.kind, BlockKind::Text {text,..} if text.is_empty() && block.replay.is_none())
            {
                continue;
            }
            parts.push(encode_part(block, &mut names)?);
        }
        if parts.is_empty() {
            continue;
        }
        // Keep parallel responses together even when they exceed the cache threshold.
        if message.role == Role::User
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
            last.has_response |= message.role == Role::Tool;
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
    let options = req.options();
    if let Some(value) = options.temperature {
        body["generationConfig"]["temperature"] = json!(value);
    }
    if let Some(value) = options.max_tokens {
        body["generationConfig"]["maxOutputTokens"] = json!(value);
    }
    // includeThoughts requests a summary, not a depth. Mandatory level-based
    // models can use their active default without a thinkingConfig.
    let config = match (options.thinking, &options.effort, options.thinking_budget) {
        (Some(Thinking::Disabled), None, None) => Some(json!({"thinkingBudget":0})),
        (Some(Thinking::Adaptive), None, None) => Some(json!({"thinkingBudget":-1})),
        (Some(Thinking::Enabled), None, Some(budget)) => Some(json!({"thinkingBudget":budget})),
        (Some(Thinking::Enabled | Thinking::Adaptive), Some(level), None) => {
            Some(json!({"thinkingLevel":level.as_str().to_ascii_uppercase()}))
        }
        (None | Some(Thinking::Enabled), None, None) => None,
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
    if !req.tools().is_empty() {
        let declarations: Vec<_> = req.tools().iter().map(|tool| json!({
            "name":tool.name,"description":tool.description,"parametersJsonSchema":cleaned(&tool.input_schema)
        })).collect();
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

fn response(result: &ToolResult, name: &str, has_id: bool) -> Result<Value, Error> {
    let mut texts = Vec::new();
    let mut media_parts = Vec::new();
    for part in &result.content {
        match part {
            ResultPart::Text { text } => texts.push(text.as_str()),
            ResultPart::Image(image) => media_parts.push(media(&image.url)?),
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
    block: &'a Block,
    names: &mut HashMap<&'a str, (&'a str, bool)>,
) -> Result<Value, Error> {
    let mut part = match &block.kind {
        BlockKind::Text { text, .. } | BlockKind::Refusal { text } => json!({"text":text}),
        BlockKind::Reasoning { text: Some(text) } => json!({"thought":true,"text":text}),
        BlockKind::Reasoning { text: None } => {
            return Err(Error::invalid_request("Gemini thought requires text"));
        }
        BlockKind::ToolCall(call) if call.executor == Executor::Provider => {
            if call.name != "executableCode"
                || !call.arguments.get("code").is_some_and(Value::is_string)
                || !call.arguments.get("language").is_some_and(Value::is_string)
            {
                return Err(Error::invalid_request("unsupported Gemini provider tool"));
            }
            json!({"executableCode":call.arguments})
        }
        BlockKind::ToolCall(call) => {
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
        BlockKind::ToolResult(result) => {
            let (name, has_id) = names.remove(result.call_id.as_str()).ok_or_else(|| {
                Error::invalid_request("Gemini result requires a matching function call")
            })?;
            response(result, name, has_id)?
        }
        BlockKind::Image(image) => media(&image.url)?,
        BlockKind::Document(doc) => media(&doc.url)?,
        BlockKind::Opaque(data) => data.payload.clone(),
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
