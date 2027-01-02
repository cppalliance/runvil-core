//! Responses events are previews. Only a validated terminal snapshot supplies calls.
use crate::responses::{Item, Metadata, Origin};
use crate::translate::{capture_model, count, string};
use runvil_context::{InferenceResponse, SharedItem};
use runvil_types::{
    BlockContent, Error, ErrorCode, ErrorFact, InferenceMetrics, InferenceStopReason, MessageBlock,
    MessageRole, StreamBlockKind, StreamBlockPosition, StreamDelta, StreamEvent, TextCitation,
    TokenUsage, ToolCall, classify_http_failure,
};
use serde_json::Value;

fn malformed() -> Error {
    Error::malformed("invalid Responses output item")
}

fn array<'a>(data: &'a Value, key: &str) -> Result<&'a [Value], Error> {
    data[key]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(malformed)
}

fn part(data: &Value, ranges: &mut Vec<(u32, u32)>) -> Result<MessageBlock, Error> {
    Ok(MessageBlock::new(match string(data, "type")? {
        "output_text" => {
            let mut citations = Vec::new();
            if let Some(annotations) = data.get("annotations") {
                for annotation in annotations.as_array().ok_or_else(malformed)? {
                    if string(annotation, "type")? != "url_citation" {
                        return Err(Error::malformed("unsupported Responses citation"));
                    }
                    let start = count(annotation, "start_index")?.ok_or_else(malformed)?;
                    let end = count(annotation, "end_index")?.ok_or_else(malformed)?;
                    if end < start {
                        return Err(malformed());
                    }
                    ranges.push((start, end));
                    citations.push(TextCitation {
                        url: string(annotation, "url")?.into(),
                        title: annotation["title"].as_str().map(str::to_owned),
                    });
                }
            }
            BlockContent::Text {
                text: string(data, "text")?.into(),
                citations,
            }
        }
        "refusal" => BlockContent::Refusal {
            text: string(data, "refusal")?.into(),
        },
        _ => return Err(malformed()),
    }))
}

fn message(
    data: &Value,
    origin: Option<Origin>,
    stop: &InferenceStopReason,
) -> Result<SharedItem, Error> {
    let complete = *stop == InferenceStopReason::Stop;
    let id = string(data, "id")?;
    if id.trim().is_empty() {
        return Err(malformed());
    }
    let (blocks, item) = match string(data, "type")? {
        "message" => {
            if string(data, "role")? != "assistant"
                || (complete && data.get("status").is_some_and(|s| s != "completed"))
            {
                return Err(malformed());
            }
            let phase = optional(data, "phase")?;
            let mut blocks = Vec::new();
            let mut annotations = Vec::new();
            for content in array(data, "content")? {
                let mut ranges = Vec::new();
                blocks.push(part(content, &mut ranges)?);
                annotations.push(ranges);
            }
            let completed = match data.get("status").and_then(Value::as_str) {
                Some("completed") => true,
                Some("incomplete") if !complete => false,
                None => complete,
                _ => return Err(malformed()),
            };
            (
                blocks,
                Item::Message {
                    phase,
                    completed,
                    annotations,
                },
            )
        }
        "reasoning" => {
            let summary = array(data, "summary")?
                .iter()
                .map(|part| {
                    if string(part, "type")? != "summary_text" {
                        return Err(malformed());
                    }
                    Ok(string(part, "text")?.to_owned())
                })
                .collect::<Result<Vec<_>, Error>>()?;
            let text = (!summary.is_empty()).then(|| summary.concat());
            (
                vec![MessageBlock::new(BlockContent::Reasoning { text })],
                Item::Reasoning {
                    encrypted_content: optional(data, "encrypted_content")?,
                    summary,
                },
            )
        }
        "function_call" => {
            if !complete || data.get("status").is_some_and(|s| s != "completed") {
                let mut error = Error::malformed("incomplete Responses call batch");
                if matches!(
                    stop,
                    InferenceStopReason::Length | InferenceStopReason::ContentFilter
                ) {
                    error
                        .facts
                        .insert(ErrorFact::FinishReason, Value::from(stop.as_str()));
                }
                return Err(error);
            }
            let arguments = string(data, "arguments")?;
            let call = ToolCall::from_parts(
                string(data, "call_id")?,
                string(data, "name")?,
                serde_json::from_str(arguments).map_err(|_| malformed())?,
            )
            .map_err(|_| malformed())?;
            (
                vec![MessageBlock::tool_call(call)],
                Item::Call {
                    arguments: arguments.into(),
                },
            )
        }
        _ => return Err(Error::malformed("unsupported Responses output item type")),
    };
    let mut result = SharedItem::new(MessageRole::Assistant, blocks);
    Metadata {
        origin,
        id: id.into(),
        item,
    }
    .attach(&mut result)?;
    Ok(result)
}

fn optional(value: &Value, key: &str) -> Result<Option<String>, Error> {
    match &value[key] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err(malformed()),
    }
}

fn failure(error: &Value) -> Error {
    let status = match error["code"].as_str() {
        Some("rate_limit_exceeded" | "insufficient_quota") => 429,
        Some("server_error") => 500,
        _ => 400,
    };
    classify_http_failure(
        status,
        &error.to_string(),
        "Responses request failed",
        false,
    )
}

pub(crate) fn decode(
    model: &str,
    origin: Option<&Origin>,
    body: &Value,
) -> Result<InferenceResponse, Error> {
    if !body["error"].is_null() {
        return Err(if body["error"].is_object() {
            failure(&body["error"])
        } else {
            malformed()
        });
    }
    let mut stop = match string(body, "status")? {
        "completed" => InferenceStopReason::Stop,
        "incomplete" => match body["incomplete_details"]["reason"].as_str() {
            Some("max_output_tokens") => InferenceStopReason::Length,
            Some("content_filter") => InferenceStopReason::ContentFilter,
            _ => return Err(Error::malformed("unknown Responses incomplete reason")),
        },
        _ => return Err(Error::malformed("expected terminal Responses result")),
    };
    let mut output = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in array(body, "output")? {
        if !seen.insert(string(item, "id")?) {
            return Err(Error::malformed("duplicate Responses item ID"));
        }
        output.push(message(item, origin.cloned(), &stop)?);
    }
    if output.iter().any(|m| m.tool_calls().next().is_some()) {
        stop = InferenceStopReason::ToolCalls;
    } else if output.iter().all(|m| m.visible_text().trim().is_empty()) {
        if stop == InferenceStopReason::ContentFilter {
            return Err(Error::phrased(ErrorCode::Refused));
        }
        return Err(Error::empty_reply_for(
            !output.is_empty(),
            Some(stop.as_str()),
        ));
    }
    let mut reply = InferenceResponse::new(model, output, stop).map_err(|_| malformed())?;
    capture_model(&mut reply.reported_model, &body["model"]);
    let data = &body["usage"];
    if !data.is_null() {
        let input = count(data, "input_tokens")?.ok_or_else(malformed)?;
        let generated = count(data, "output_tokens")?.ok_or_else(malformed)?;
        let mut usage = TokenUsage::new(
            input,
            generated,
            count(data, "total_tokens")?.unwrap_or_else(|| input.saturating_add(generated)),
        );
        usage.cached_tokens = count(&data["input_tokens_details"], "cached_tokens")?;
        usage.reasoning_tokens = count(&data["output_tokens_details"], "reasoning_tokens")?;
        reply = reply.with_metrics(InferenceMetrics::new().with_usage(Some(usage)));
    }
    Ok(reply)
}

#[derive(Default, Debug)]
pub(crate) struct Decoder {
    pub(crate) origin: Option<Origin>,
    pub(crate) reply: Option<InferenceResponse>,
    reported_model: Option<String>,
}

impl Decoder {
    pub(crate) fn event(
        &mut self,
        model: &str,
        data: &Value,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), Error> {
        if self.reply.is_some() {
            return Err(Error::malformed("event after Responses terminal"));
        }
        let name = string(data, "type")?;
        if !data["error"].is_null() {
            return Err(failure(&data["error"]));
        }
        match name {
            "error" => return Err(failure(data)),
            "response.failed" | "response.cancelled" => {
                return Err(failure(&data["response"]["error"]));
            }
            "response.created" | "response.queued" | "response.in_progress" => {
                capture_model(&mut self.reported_model, &data["response"]["model"]);
            }
            "response.completed" | "response.incomplete" => {
                let body = &data["response"];
                if name.strip_prefix("response.") != body["status"].as_str() {
                    return Err(malformed());
                }
                let mut reply = decode(model, self.origin.as_ref(), body)?;
                if reply.reported_model.is_none() {
                    reply.reported_model = self.reported_model.take();
                }
                if let Some(usage) = reply.usage() {
                    events.push(StreamEvent::Usage(usage.clone()));
                }
                self.reply = Some(reply);
            }
            _ if data.get("output_index").is_some() => preview(name, data, events)?,
            _ => {}
        }
        Ok(())
    }
}

fn preview(name: &str, data: &Value, events: &mut Vec<StreamEvent>) -> Result<(), Error> {
    let index = count(data, "output_index")?.ok_or_else(malformed)?;
    let block = count(data, "content_index")?.unwrap_or(0);
    let at = StreamBlockPosition {
        message: index,
        block,
    };
    match name {
        "response.output_item.added" => {
            events.push(StreamEvent::MessageStart {
                index,
                role: MessageRole::Assistant,
            });
            let kind = match string(&data["item"], "type")? {
                "reasoning" => StreamBlockKind::Reasoning,
                "function_call" => StreamBlockKind::ToolCall,
                _ => return Ok(()),
            };
            events.push(StreamEvent::BlockStart { at, kind });
        }
        "response.output_item.done" => {
            if matches!(
                data["item"]["type"].as_str(),
                Some("reasoning" | "function_call")
            ) {
                events.push(StreamEvent::BlockEnd { at });
            }
            events.push(StreamEvent::MessageEnd { index });
        }
        "response.content_part.added" => {
            let kind = match string(&data["part"], "type")? {
                "output_text" => StreamBlockKind::Text,
                "refusal" => StreamBlockKind::Refusal,
                _ => return Err(malformed()),
            };
            events.push(StreamEvent::BlockStart { at, kind });
        }
        "response.content_part.done" => events.push(StreamEvent::BlockEnd { at }),
        "response.output_text.delta" | "response.refusal.delta" => {
            events.push(StreamEvent::BlockDelta {
                at,
                piece: StreamDelta::Text(string(data, "delta")?.into()),
            });
        }
        "response.reasoning_summary_text.delta" => events.push(StreamEvent::BlockDelta {
            at,
            piece: StreamDelta::Reasoning(string(data, "delta")?.into()),
        }),
        "response.function_call_arguments.delta" => events.push(StreamEvent::ArgumentDelta {
            at,
            fragment: string(data, "delta")?.into(),
        }),
        _ => {}
    }
    Ok(())
}
