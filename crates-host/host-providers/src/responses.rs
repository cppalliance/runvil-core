//! Responses input items and endpoint-bound private metadata.
#[cfg(test)]
#[path = "responses-tests.rs"]
mod tests;
use crate::writer::{Json, json_len};
use crate::{Dialect, Endpoint, apply_profile, replay::MAX_REPLAY_BYTES};
use runvil_context::SharedItem;
use runvil_types::{
    BlockContent, Error, InferenceOptions, MessageBlock, MessageRole, ModelDescriptor, ModelId,
    ProviderReplayData, ThinkingRequest, ThinkingSupport, ToolCall, ToolExecutor, ToolOffer,
    ToolReply, ToolReplyPart,
};
use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Origin<S = String> {
    endpoint: S,
    root: [u8; 32],
}

impl Origin {
    pub(crate) fn new(endpoint: &Endpoint) -> Self {
        Self {
            endpoint: endpoint.id().into(),
            root: Sha256::digest(endpoint.base_url().url().as_bytes()).into(),
        }
    }

    fn borrowed(&self) -> Origin<&str> {
        Origin {
            endpoint: &self.endpoint,
            root: self.root,
        }
    }
}

// Decode owns the strings. Resending borrows them from the same replay payload.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Metadata<S = String> {
    pub(crate) origin: Option<Origin<S>>,
    pub(crate) id: S,
    pub(crate) item: Item<S>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Item<S = String> {
    Message {
        phase: Option<S>,
        completed: bool,
        annotations: Vec<Vec<(u32, u32)>>,
    },
    Reasoning {
        encrypted_content: Option<S>,
        summary: Vec<S>,
    },
    Call {
        arguments: S,
    },
}

fn invalid() -> Error {
    Error::invalid_request("invalid or foreign Responses replay metadata")
}

impl Metadata {
    pub(crate) fn attach(self, message: &mut SharedItem) -> Result<(), Error> {
        let payload = serde_json::to_value(self).map_err(|_| invalid())?;
        if json_len(&payload) > MAX_REPLAY_BYTES {
            return Err(Error::malformed("Responses replay item exceeds size limit"));
        }
        *message = message.clone().with_replay(ProviderReplayData {
            provider: Dialect::OpenAiResponses.as_str().into(),
            format: "item.v1".into(),
            payload,
        });
        Ok(())
    }
}

fn metadata<'a>(
    message: &'a SharedItem,
    origin: Option<&Origin>,
) -> Result<Option<Metadata<&'a str>>, Error> {
    if message.blocks.iter().any(|block| block.replay.is_some()) {
        return Err(invalid());
    }
    let Some(data) = &message.replay else {
        return Ok(None);
    };
    if message.role != MessageRole::Assistant
        || data.provider != Dialect::OpenAiResponses.as_str()
        || data.format != "item.v1"
        || json_len(&data.payload) > MAX_REPLAY_BYTES
    {
        return Err(invalid());
    }
    let meta: Metadata<&str> = Metadata::deserialize(&data.payload).map_err(|_| invalid())?;
    if origin.is_none() || meta.origin != origin.map(Origin::borrowed) || meta.id.trim().is_empty()
    {
        return Err(invalid());
    }
    Ok(Some(meta))
}

pub(crate) fn request(
    model_id: &ModelId,
    messages: &[SharedItem],
    tools: &[ToolOffer],
    options: &InferenceOptions,
    provider: &str,
    info: Option<&ModelDescriptor>,
    origin: Option<&Origin>,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let mut body = Json::new(out);
    body.raw(r#"{"model":"#);
    body.string(model_id.name());
    body.raw(r#","input":["#);
    let mut first = true;
    for message in messages {
        let meta = metadata(message, origin)?;
        append(&mut body, &mut first, message, meta.as_ref())?;
    }
    body.raw(r#"],"store":false,"stream":true"#);
    if !tools.is_empty() {
        body.raw(r#","tools":["#);
        for (index, tool) in tools.iter().enumerate() {
            if index != 0 {
                body.raw(",");
            }
            body.raw(r#"{"type":"function","name":"#);
            body.string(&tool.name);
            body.raw(r#","description":"#);
            body.string(&tool.description);
            body.raw(r#","parameters":"#);
            body.value(&tool.input_schema);
            body.raw(r#","strict":false}"#);
        }
        body.raw("]");
    }
    if let Some(max) = options.max_tokens {
        body.raw(r#","max_output_tokens":"#);
        body.value(&max);
    }
    if let Some(t) = options.temperature {
        body.raw(r#","temperature":"#);
        body.value(&t);
    }
    if options.thinking_budget.is_some() || options.thinking == Some(ThinkingRequest::Adaptive) {
        return Err(Error::invalid_request(
            "Responses does not support manual reasoning budgets or adaptive mode",
        ));
    }
    let mut pinned;
    let facts = if let Some(f) = info {
        f
    } else {
        pinned = ModelDescriptor::new(model_id.clone(), "", None, None);
        apply_profile(provider, Dialect::OpenAiResponses, &mut pinned);
        &pinned
    };
    let effort = match (options.thinking, options.effort.as_ref()) {
        (None, None) => None,
        (Some(ThinkingRequest::Disabled), None) => match facts.thinking() {
            Some(ThinkingSupport::Never) => None,
            Some(ThinkingSupport::Switchable) => Some("none"),
            _ => {
                return Err(Error::invalid_request(
                    "cannot disable reasoning on this Responses deployment",
                ));
            }
        },
        (Some(ThinkingRequest::Enabled), Some(level)) => Some(level.as_str()),
        (Some(ThinkingRequest::Enabled), None)
            if facts.thinking() == Some(ThinkingSupport::Always)
                || facts.controls.default_thinking == Some(true) =>
        {
            None
        }
        _ => {
            return Err(Error::invalid_request(
                "Responses requires a resolved reasoning effort",
            ));
        }
    };
    if let Some(level) = effort {
        body.raw(r#","reasoning":{"effort":"#);
        body.string(level);
        body.raw("}");
    }
    body.raw("}");
    body.finish()
}

fn image(out: &mut Json<'_>, url: &str) -> Result<(), Error> {
    if !url.starts_with("https://")
        && !url.starts_with("http://")
        && !url.starts_with("data:image/")
    {
        return Err(Error::invalid_request(
            "Responses requires an image URL or inline image",
        ));
    }
    out.raw(r#"{"type":"input_image","image_url":"#);
    out.string(url);
    out.raw(r#","detail":"auto"}"#);
    Ok(())
}

fn result_output(out: &mut Json<'_>, result: &ToolReply) -> Result<(), Error> {
    #[derive(Serialize)]
    struct Failure<'a> {
        error: &'a str,
    }
    let write_text = |out: &mut Json<'_>, text: &str| {
        if result.is_error {
            out.quoted_json(&Failure { error: text });
        } else {
            out.string(text);
        }
    };
    if let [ToolReplyPart::Text { text }] = result.content.as_slice() {
        write_text(out, text);
        return Ok(());
    }
    out.raw("[");
    let fallback = result.is_error
        && !result
            .content
            .iter()
            .any(|p| matches!(p, ToolReplyPart::Text { .. }));
    if fallback {
        out.raw(r#"{"type":"input_text","text":"Tool failed"}"#);
    }
    for (index, part) in result.content.iter().enumerate() {
        if fallback || index != 0 {
            out.raw(",");
        }
        match part {
            ToolReplyPart::Text { text } => {
                out.raw(r#"{"type":"input_text","text":"#);
                write_text(out, text);
                out.raw("}");
            }
            ToolReplyPart::Image(img) => image(out, &img.url)?,
        }
    }
    out.raw("]");
    Ok(())
}

fn append(
    out: &mut Json<'_>,
    first: &mut bool,
    message: &SharedItem,
    meta: Option<&Metadata<&str>>,
) -> Result<(), Error> {
    // Calls, results and reasoning are standalone input items. Each contiguous
    // run of ordinary blocks between them is a single message.
    let content = |b: &MessageBlock| {
        !matches!(
            b.kind,
            BlockContent::ToolCall(_) | BlockContent::ToolReply(_) | BlockContent::Reasoning { .. }
        )
    };
    for blocks in message.blocks.chunk_by(|a, b| content(a) && content(b)) {
        if !*first {
            out.raw(",");
        }
        *first = false;
        match &blocks[0].kind {
            BlockContent::ToolReply(result) => {
                out.raw(r#"{"type":"function_call_output","call_id":"#);
                out.string(&result.call_id);
                out.raw(r#","output":"#);
                result_output(out, result)?;
                out.raw("}");
            }
            BlockContent::ToolCall(call) if call.executor == ToolExecutor::Client => {
                if meta.is_some() && message.blocks.len() != 1 {
                    return Err(invalid());
                }
                function_call(out, call, meta)?;
            }
            BlockContent::Reasoning { text } => {
                if message.blocks.len() != 1 {
                    return Err(invalid());
                }
                reasoning(out, meta.ok_or_else(invalid)?, text.as_deref())?;
            }
            _ => message_item(out, message.role, blocks, meta)?,
        }
    }
    Ok(())
}

fn message_item(
    out: &mut Json<'_>,
    role: MessageRole,
    blocks: &[std::sync::Arc<MessageBlock>],
    meta: Option<&Metadata<&str>>,
) -> Result<(), Error> {
    out.raw(r#"{"role":"#);
    out.string(role.as_str());
    let ranges = if let Some(data) = meta {
        let Item::Message {
            phase,
            annotations,
            completed,
        } = &data.item
        else {
            return Err(invalid());
        };
        if annotations.len() != blocks.len() {
            return Err(invalid());
        }
        out.raw(r#","type":"message","id":"#);
        out.string(data.id);
        out.raw(r#","status":"#);
        out.string(if *completed {
            "completed"
        } else {
            "incomplete"
        });
        if let Some(value) = phase {
            out.raw(r#","phase":"#);
            out.string(value);
        }
        Some(annotations)
    } else {
        None
    };
    out.raw(r#","content":["#);
    for (index, block) in blocks.iter().enumerate() {
        if index != 0 {
            out.raw(",");
        }
        match &block.kind {
            BlockContent::Text { text, citations } => {
                if let Some(ranges) = ranges {
                    let sources = &ranges[index];
                    if sources.len() != citations.len() {
                        return Err(invalid());
                    }
                    out.raw(r#"{"type":"output_text","annotations":["#);
                    for (i, (range, citation)) in sources.iter().zip(citations).enumerate() {
                        if i != 0 {
                            out.raw(",");
                        }
                        out.raw(r#"{"type":"url_citation","url":"#);
                        out.string(&citation.url);
                        out.raw(r#","title":"#);
                        out.value(&citation.title);
                        out.raw(r#","start_index":"#);
                        out.value(&range.0);
                        out.raw(r#","end_index":"#);
                        out.value(&range.1);
                        out.raw("}");
                    }
                    out.raw(r#"],"text":"#);
                } else {
                    out.raw(r#"{"type":"input_text","text":"#);
                }
                out.string(text);
                out.raw("}");
            }
            BlockContent::Refusal { text } if meta.is_some() => {
                out.raw(r#"{"type":"refusal","refusal":"#);
                out.string(text);
                out.raw("}");
            }
            BlockContent::Image(img) if role == MessageRole::User => image(out, &img.url)?,
            BlockContent::Document(doc) if role == MessageRole::User => document(out, &doc.url)?,
            _ => {
                return Err(Error::invalid_request(
                    "unsupported block in Responses input",
                ));
            }
        }
    }
    out.raw("]}");
    Ok(())
}

fn document(out: &mut Json<'_>, url: &str) -> Result<(), Error> {
    if url.starts_with("https://") || url.starts_with("http://") {
        out.raw(r#"{"type":"input_file","file_url":"#);
    } else if url.starts_with("data:application/pdf;base64,") {
        out.raw(r#"{"type":"input_file","filename":"document.pdf","file_data":"#);
    } else {
        return Err(Error::invalid_request(
            "Responses requires a document URL or inline PDF",
        ));
    }
    out.string(url);
    out.raw("}");
    Ok(())
}

fn function_call(
    out: &mut Json<'_>,
    call: &ToolCall,
    meta: Option<&Metadata<&str>>,
) -> Result<(), Error> {
    out.raw(r#"{"type":"function_call","call_id":"#);
    out.string(&call.id);
    out.raw(r#","name":"#);
    out.string(&call.name);
    out.raw(r#","arguments":"#);
    if let Some(data) = meta {
        let Item::Call { arguments } = &data.item else {
            return Err(invalid());
        };
        let mut parser = serde_json::Deserializer::from_str(arguments);
        if !Expected::Object(&call.arguments)
            .deserialize(&mut parser)
            .map_err(|_| invalid())?
            || parser.end().is_err()
        {
            return Err(invalid());
        }
        out.string(arguments);
        out.raw(r#","status":"completed","id":"#);
        out.string(data.id);
    } else {
        out.quoted_json(&call.arguments);
    }
    out.raw("}");
    Ok(())
}

fn reasoning(out: &mut Json<'_>, data: &Metadata<&str>, text: Option<&str>) -> Result<(), Error> {
    let Item::Reasoning {
        encrypted_content,
        summary,
    } = &data.item
    else {
        return Err(invalid());
    };
    let mut remaining = text.unwrap_or_default();
    out.raw(r#"{"type":"reasoning","id":"#);
    out.string(data.id);
    out.raw(r#","summary":["#);
    for (index, &piece) in summary.iter().enumerate() {
        remaining = remaining.strip_prefix(piece).ok_or_else(invalid)?;
        if index != 0 {
            out.raw(",");
        }
        out.raw(r#"{"type":"summary_text","text":"#);
        out.string(piece);
        out.raw("}");
    }
    if !remaining.is_empty() {
        return Err(invalid());
    }
    out.raw("]");
    if let Some(encrypted) = encrypted_content {
        out.raw(r#","encrypted_content":"#);
        out.string(encrypted);
    }
    out.raw("}");
    Ok(())
}

// Replay keeps the original spelling, including whitespace and key order.
// Compare tokens against the current call without building another JSON tree.
enum Expected<'a> {
    Object(&'a Map<String, Value>),
    Value(&'a Value),
    // Superseded values still have to parse, including numbers and escapes.
    Skip,
}

impl<'de> DeserializeSeed<'de> for Expected<'_> {
    type Value = bool;

    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<bool, D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Expected<'_> {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the current call arguments")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<bool, A::Error> {
        #[derive(Deserialize)]
        struct Key<'a>(#[serde(borrow)] Cow<'a, str>);

        let expected = match self {
            Self::Object(map) | Self::Value(Value::Object(map)) => Some(map),
            Self::Value(_) | Self::Skip => None,
        };
        // Track borrowed keys, not a count: a repeated key replaces its
        // earlier value when serde_json decodes the provider's original call.
        let mut matching = HashSet::new();
        let mut extra = false;
        while let Some(Key(key)) = input.next_key()? {
            if let Some((name, value)) = expected.and_then(|map| map.get_key_value(key.as_ref())) {
                if input.next_value_seed(Self::Value(value))? {
                    matching.insert(name);
                } else {
                    matching.remove(name);
                }
            } else {
                input.next_value_seed(Self::Skip)?;
                extra = true;
            }
        }
        Ok(!extra && expected.is_some_and(|map| matching.len() == map.len()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<bool, A::Error> {
        let mut matches = false;
        if let Self::Value(Value::Array(expected)) = self {
            matches = true;
            for value in expected {
                let Some(equal) = input.next_element_seed(Self::Value(value))? else {
                    return Ok(false);
                };
                matches &= equal;
            }
        }
        while input.next_element_seed(Self::Skip)?.is_some() {
            matches = false;
        }
        Ok(matches)
    }

    fn visit_unit<E>(self) -> Result<bool, E> {
        Ok(matches!(self, Self::Value(Value::Null)))
    }

    fn visit_bool<E>(self, actual: bool) -> Result<bool, E> {
        Ok(matches!(self, Self::Value(Value::Bool(value)) if *value == actual))
    }

    fn visit_str<E>(self, actual: &str) -> Result<bool, E> {
        Ok(matches!(self, Self::Value(Value::String(value)) if value == actual))
    }

    fn visit_i64<E>(self, actual: i64) -> Result<bool, E> {
        Ok(matches!(self, Self::Value(value) if value.as_i64() == Some(actual)))
    }

    fn visit_u64<E>(self, actual: u64) -> Result<bool, E> {
        Ok(matches!(self, Self::Value(value) if value.as_u64() == Some(actual)))
    }

    fn visit_f64<E>(self, actual: f64) -> Result<bool, E> {
        Ok(matches!(self, Self::Value(value) if value == &Value::from(actual)))
    }
}
