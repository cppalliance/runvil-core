//! Responses input items and endpoint-bound private metadata.
#[cfg(test)]
#[path = "responses-tests.rs"]
mod tests;
use crate::{Dialect, Endpoint, apply_profile, replay::MAX_REPLAY_BYTES};
use runvil_types::{
    BlockKind, Error, Executor, InferenceRequest, Message, ModelInfo, ProviderData, ResultPart,
    Role, Thinking, ThinkingMode, ToolResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Origin {
    endpoint: String,
    root: [u8; 32],
}

impl Origin {
    pub(crate) fn new(endpoint: &Endpoint) -> Self {
        Self {
            endpoint: endpoint.id().into(),
            root: Sha256::digest(endpoint.base_url().url().as_bytes()).into(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Metadata {
    pub(crate) origin: Option<Origin>,
    pub(crate) id: String,
    pub(crate) item: Item,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Item {
    Message {
        phase: Option<String>,
        completed: bool,
        annotations: Vec<Vec<(u32, u32)>>,
    },
    Reasoning {
        encrypted_content: Option<String>,
        summary: Vec<String>,
    },
    Call {
        arguments: String,
    },
}

fn invalid() -> Error {
    Error::invalid_request("invalid or foreign Responses replay metadata")
}

impl Metadata {
    pub(crate) fn attach(self, message: &mut Message) -> Result<(), Error> {
        let payload = serde_json::to_value(self).map_err(|_| invalid())?;
        if payload.to_string().len() > MAX_REPLAY_BYTES {
            return Err(Error::malformed("Responses replay item exceeds size limit"));
        }
        message.replay = Some(ProviderData {
            provider: Dialect::OpenAiResponses.as_str().into(),
            format: "item.v1".into(),
            payload,
        });
        Ok(())
    }
}

fn metadata(message: &Message, origin: Option<&Origin>) -> Result<Option<Metadata>, Error> {
    if message.blocks.iter().any(|block| block.replay.is_some()) {
        return Err(invalid());
    }
    let Some(data) = &message.replay else {
        return Ok(None);
    };
    if message.role != Role::Assistant
        || data.provider != Dialect::OpenAiResponses.as_str()
        || data.format != "item.v1"
        || data.payload.to_string().len() > MAX_REPLAY_BYTES
    {
        return Err(invalid());
    }
    let meta: Metadata = serde_json::from_value(data.payload.clone()).map_err(|_| invalid())?;
    if origin.is_none() || meta.origin.as_ref() != origin || meta.id.trim().is_empty() {
        return Err(invalid());
    }
    Ok(Some(meta))
}

pub(crate) fn request(
    req: &InferenceRequest,
    provider: &str,
    info: Option<&ModelInfo>,
    origin: Option<&Origin>,
) -> Result<Value, Error> {
    let mut input = Vec::new();
    for message in req.messages() {
        let meta = metadata(message, origin)?;
        append(&mut input, message, meta)?;
    }
    let mut body = json!({"model":req.model().name(),"input":input,"store":false,"stream":true});
    if !req.tools().is_empty() {
        body["tools"] = req
            .tools()
            .iter()
            .map(|tool| {
                json!({
                    "type":"function","name":tool.name,"description":tool.description,
                    "parameters":tool.input_schema,"strict":false
                })
            })
            .collect();
    }
    let options = req.options();
    if let Some(max) = options.max_tokens {
        body["max_output_tokens"] = json!(max);
    }
    if let Some(t) = options.temperature {
        body["temperature"] = json!(t);
    }
    if options.thinking_budget.is_some() || options.thinking == Some(Thinking::Adaptive) {
        return Err(Error::invalid_request(
            "Responses does not support manual reasoning budgets or adaptive mode",
        ));
    }
    let mut pinned;
    let facts = if let Some(f) = info {
        f
    } else {
        pinned = ModelInfo::new(req.model().clone(), "", None, None);
        apply_profile(provider, Dialect::OpenAiResponses, &mut pinned);
        &pinned
    };
    let effort = match (options.thinking, options.effort.as_ref()) {
        (None, None) => None,
        (Some(Thinking::Disabled), None) => match facts.thinking() {
            Some(ThinkingMode::Never) => None,
            Some(ThinkingMode::Switchable) => Some("none"),
            _ => {
                return Err(Error::invalid_request(
                    "cannot disable reasoning on this Responses deployment",
                ));
            }
        },
        (Some(Thinking::Enabled), Some(level)) => Some(level.as_str()),
        (Some(Thinking::Enabled), None)
            if facts.thinking() == Some(ThinkingMode::Always)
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
        body["reasoning"] = json!({"effort":level});
    }
    Ok(body)
}

fn image(url: &str) -> Result<Value, Error> {
    if !url.starts_with("https://")
        && !url.starts_with("http://")
        && !url.starts_with("data:image/")
    {
        return Err(Error::invalid_request(
            "Responses requires an image URL or inline image",
        ));
    }
    Ok(json!({"type":"input_image","image_url":url,"detail":"auto"}))
}

fn result_output(result: &ToolResult) -> Result<Value, Error> {
    let mut parts = Vec::new();
    for part in &result.content {
        let item = match part {
            ResultPart::Text { text } => {
                let value = if result.is_error {
                    json!({"error":text}).to_string()
                } else {
                    text.clone()
                };
                if result.content.len() == 1 {
                    return Ok(Value::String(value));
                }
                json!({"type":"input_text","text":value})
            }
            ResultPart::Image(img) => image(&img.url)?,
        };
        parts.push(item);
    }
    if result.is_error
        && !result
            .content
            .iter()
            .any(|p| matches!(p, ResultPart::Text { .. }))
    {
        parts.insert(0, json!({"type":"input_text","text":"Tool failed"}));
    }
    Ok(Value::Array(parts))
}

fn append(
    input: &mut Vec<Value>,
    message: &Message,
    mut meta: Option<Metadata>,
) -> Result<(), Error> {
    let mut parts = Vec::new();
    for (index, block) in message.blocks.iter().enumerate() {
        match &block.kind {
            BlockKind::ToolResult(result) => input.push(json!({
                "type":"function_call_output",
                "call_id":result.call_id,
                "output":result_output(result)?
            })),
            BlockKind::ToolCall(call) if call.executor == Executor::Client => {
                if meta.is_some() && message.blocks.len() != 1 {
                    return Err(invalid());
                }
                if !parts.is_empty() {
                    input.push(json!({"role":"assistant","content":std::mem::take(&mut parts)}));
                }
                input.push(function_call(call, meta.take())?);
            }
            BlockKind::Reasoning { text } => {
                if message.blocks.len() != 1 {
                    return Err(invalid());
                }
                input.push(reasoning(
                    meta.take().ok_or_else(invalid)?,
                    text.as_deref(),
                )?);
            }
            BlockKind::Text { text, citations } if meta.is_some() => {
                let Some(Metadata {
                    item: Item::Message { annotations, .. },
                    ..
                }) = &meta
                else {
                    return Err(invalid());
                };
                let sources = annotations.get(index).ok_or_else(invalid)?;
                if sources.len() != citations.len() {
                    return Err(invalid());
                }
                let annotations = sources
                    .iter()
                    .zip(citations)
                    .map(|(range, c)| {
                        json!({
                            "type":"url_citation","url":c.url,"title":c.title,
                            "start_index":range.0,"end_index":range.1
                        })
                    })
                    .collect::<Vec<_>>();
                parts.push(json!({"type":"output_text","text":text,"annotations":annotations}));
            }
            BlockKind::Text { text, .. } => parts.push(json!({"type":"input_text","text":text})),
            BlockKind::Refusal { text } if meta.is_some() => {
                parts.push(json!({"type":"refusal","refusal":text}));
            }
            BlockKind::Image(img) if message.role == Role::User => parts.push(image(&img.url)?),
            BlockKind::Document(doc) if message.role == Role::User => {
                parts.push(document(&doc.url)?);
            }
            _ => {
                return Err(Error::invalid_request(
                    "unsupported block in Responses input",
                ));
            }
        }
    }
    if !parts.is_empty() {
        let mut item = json!({"role":message.role.as_str(),"content":parts});
        if let Some(data) = meta {
            let Item::Message {
                phase,
                annotations,
                completed,
            } = data.item
            else {
                return Err(invalid());
            };
            if annotations.len() != parts.len() {
                return Err(invalid());
            }
            item["id"] = data.id.into();
            item["type"] = "message".into();
            item["status"] = if completed { "completed" } else { "incomplete" }.into();
            if let Some(value) = phase {
                item["phase"] = value.into();
            }
        }
        input.push(item);
    }
    Ok(())
}

fn document(url: &str) -> Result<Value, Error> {
    if url.starts_with("https://") || url.starts_with("http://") {
        Ok(json!({"type":"input_file","file_url":url}))
    } else if url.starts_with("data:application/pdf;base64,") {
        Ok(json!({"type":"input_file","filename":"document.pdf","file_data":url}))
    } else {
        Err(Error::invalid_request(
            "Responses requires a document URL or inline PDF",
        ))
    }
}

fn function_call(call: &runvil_types::ToolCall, meta: Option<Metadata>) -> Result<Value, Error> {
    let args = Value::Object(call.arguments.clone());
    let mut item = json!({"type":"function_call","call_id":call.id,"name":call.name});
    if let Some(data) = meta {
        let Item::Call { arguments } = data.item else {
            return Err(invalid());
        };
        // Keep the provider's original whitespace without trusting stale arguments.
        if serde_json::from_str::<Value>(&arguments).map_err(|_| invalid())? != args {
            return Err(invalid());
        }
        item["arguments"] = arguments.into();
        item["id"] = data.id.into();
        item["status"] = "completed".into();
    } else {
        item["arguments"] = args.to_string().into();
    }
    Ok(item)
}

fn reasoning(data: Metadata, text: Option<&str>) -> Result<Value, Error> {
    let Item::Reasoning {
        encrypted_content,
        summary,
    } = data.item
    else {
        return Err(invalid());
    };
    if summary.concat() != text.unwrap_or_default() {
        return Err(invalid());
    }
    let parts = summary
        .iter()
        .map(|s| json!({"type":"summary_text","text":s}))
        .collect::<Vec<_>>();
    let mut item = json!({"type":"reasoning","id":data.id,"summary":parts});
    if let Some(encrypted) = encrypted_content {
        item["encrypted_content"] = encrypted.into();
    }
    Ok(item)
}
