//! Gemini streams contain complete ordered parts. A candidate finish reason,
//! not the last token count or the end of the connection, completes the turn.

use crate::Dialect::Gemini;
use crate::replay;
use crate::translate::{Turn, capture_model, count, string};
use runvil_types::{
    BlockContent, DocumentSource, Error, ErrorCode, ImageSource, InferenceStopReason, MessageBlock,
    MessageRole, StreamEvent, TokenUsage, ToolCall, ToolExecutor,
};
use serde_json::{Value, json};

#[derive(Debug, Default)]
pub(crate) struct Decoder {
    started: bool,
    calls: usize,
}

fn reason(raw: &str) -> Result<InferenceStopReason, Error> {
    Ok(match raw {
        "STOP" => InferenceStopReason::Stop,
        "MAX_TOKENS" => InferenceStopReason::Length,
        "SAFETY"
        | "RECITATION"
        | "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT" => InferenceStopReason::ContentFilter,
        "MALFORMED_FUNCTION_CALL"
        | "UNEXPECTED_TOOL_CALL"
        | "TOO_MANY_TOOL_CALLS"
        | "FINISH_REASON_UNSPECIFIED" => {
            return Err(Error::malformed(format!(
                "Gemini aborted turn with finishReason {raw}"
            )));
        }
        other if other.trim().is_empty() => {
            return Err(Error::malformed("empty Gemini finishReason"));
        }
        other => InferenceStopReason::Unknown(other.into()),
    })
}

fn usage(metadata: &Value) -> Result<TokenUsage, Error> {
    if !metadata.is_object() {
        return Err(Error::malformed("expected Gemini usageMetadata object"));
    }
    let prompt = count(metadata, "promptTokenCount")?.unwrap_or_default();
    let thoughts = count(metadata, "thoughtsTokenCount")?;
    let completion = count(metadata, "candidatesTokenCount")?
        .unwrap_or_default()
        .saturating_add(thoughts.unwrap_or_default());
    let total =
        count(metadata, "totalTokenCount")?.unwrap_or_else(|| prompt.saturating_add(completion));
    let mut result = TokenUsage::new(prompt, completion, total);
    result.cached_tokens = count(metadata, "cachedContentTokenCount")?;
    result.reasoning_tokens = thoughts;
    Ok(result)
}

impl Decoder {
    pub(crate) fn event(
        &mut self,
        data: &Value,
        turn: &mut Turn,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), Error> {
        if data["promptFeedback"].get("blockReason").is_some() {
            return Err(Error::phrased(ErrorCode::Refused));
        }
        let candidates = match data.get("candidates") {
            Some(Value::Array(values)) => values.as_slice(),
            None if data.get("usageMetadata").is_some() => &[],
            _ => return Err(Error::malformed("expected Gemini candidate array")),
        };
        if let [candidate] = candidates {
            if turn.stop.is_some()
                || candidate.get("index").is_some_and(|v| v != 0)
                || !candidate.is_object()
            {
                return Err(Error::malformed("unexpected Gemini candidate"));
            }
            if !self.started {
                self.started = true;
                events.push(StreamEvent::MessageStart {
                    index: 0,
                    role: MessageRole::Assistant,
                });
            }
            if let Some(content) = candidate.get("content") {
                if !content.is_object() || content.get("role").is_some_and(|role| role != "model") {
                    return Err(Error::malformed("expected Gemini model content"));
                }
                if let Some(parts) = content.get("parts") {
                    let parts = parts
                        .as_array()
                        .ok_or_else(|| Error::malformed("expected Gemini parts array"))?;
                    for part in parts {
                        self.part(part, turn, events)?;
                    }
                }
            }
            if candidate.get("finishReason").is_some() {
                turn.stop = Some(reason(string(candidate, "finishReason")?)?);
                events.push(StreamEvent::MessageEnd { index: 0 });
            }
        } else if !candidates.is_empty() {
            return Err(Error::malformed("expected one Gemini candidate"));
        }
        capture_model(&mut turn.reported_model, &data["modelVersion"]);
        if let Some(metadata) = data.get("usageMetadata") {
            turn.usage(usage(metadata)?, events);
        }
        Ok(())
    }

    fn part(
        &mut self,
        data: &Value,
        turn: &mut Turn,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), Error> {
        let fields = data
            .as_object()
            .ok_or_else(|| Error::malformed("expected Gemini part object"))?;
        let signature = data
            .get("thoughtSignature")
            .map(|_| string(data, "thoughtSignature"))
            .transpose()?;
        if fields.len() == 1
            && let Some(sig) = signature
        {
            let previous = turn
                .blocks
                .last_mut()
                .ok_or_else(|| Error::malformed("Gemini signature without a part"))?;
            if let Some(replay) = &mut previous.replay {
                if replay.format != "function_call.v1" || replay.payload.get("signature").is_some()
                {
                    return Err(Error::malformed("duplicate Gemini thought signature"));
                }
                replay.payload["signature"] = json!(sig);
            } else {
                previous.replay = Some(replay::signature(Gemini, sig));
            }
            return replay::validate(Gemini, MessageRole::Assistant, previous)
                .map_err(|e| Error::malformed(e.message));
        }
        let mut kinds = fields
            .keys()
            .map(String::as_str)
            .filter(|key| !matches!(*key, "thoughtSignature" | "thought"));
        let kind = kinds
            .next()
            .ok_or_else(|| Error::malformed("missing Gemini part kind"))?;
        if kinds.next().is_some()
            || data
                .get("thought")
                .is_some_and(|v| !v.is_boolean() || kind != "text")
        {
            return Err(Error::malformed("ambiguous Gemini part"));
        }
        let mut block = match kind {
            "text" if data["thought"] == true => MessageBlock::new(BlockContent::Reasoning {
                text: Some(string(data, "text")?.into()),
            }),
            "text" => MessageBlock::text(string(data, "text")?),
            "functionCall" => self.call(&data["functionCall"])?,
            "executableCode" => {
                let code = &data["executableCode"];
                string(code, "code")?;
                string(code, "language")?;
                let call = ToolCall::from_parts(
                    format!("code_{}", turn.blocks.len()),
                    "executableCode",
                    code.clone(),
                )
                .map_err(|e| Error::malformed(e.message))?;
                MessageBlock::tool_call(call.with_executor(ToolExecutor::Provider))
            }
            "codeExecutionResult" => replay::opaque(Gemini, "code_result.v1", data.clone()),
            "inlineData" => {
                let media = &data["inlineData"];
                let mime = string(media, "mimeType")?;
                let url = format!("data:{mime};base64,{}", string(media, "data")?);
                if mime.starts_with("image/") {
                    MessageBlock::new(BlockContent::Image(ImageSource { url }))
                } else {
                    MessageBlock::new(BlockContent::Document(DocumentSource { url }))
                }
            }
            _ => return Err(Error::malformed("unsupported Gemini part")),
        };
        if let Some(sig) = signature {
            if let Some(data) = &mut block.replay {
                data.payload["signature"] = json!(sig);
            } else {
                block.replay = Some(replay::signature(Gemini, sig));
            }
        }
        let at = turn.start_block(Gemini, block, events)?;
        events.push(StreamEvent::BlockEnd { at });
        Ok(())
    }

    fn call(&mut self, value: &Value) -> Result<MessageBlock, Error> {
        if value.get("partialArgs").is_some()
            || value.get("willContinue").is_some_and(|v| v != false)
        {
            return Err(Error::malformed("incomplete Gemini function call"));
        }
        let provided = value.get("id").map(|_| string(value, "id")).transpose()?;
        let id = provided.map_or_else(|| format!("call_{}", self.calls), str::to_owned);
        self.calls += 1;
        let call = ToolCall::from_parts(id, string(value, "name")?, value["args"].clone())
            .map_err(|e| Error::malformed(e.message))?;
        let mut block = MessageBlock::tool_call(call);
        // A native id must be echoed on the response. A synthesized id is
        // local bookkeeping and must not change the original function part.
        if let Some(id) = provided {
            block.replay = Some(runvil_types::ProviderReplayData {
                provider: "gemini".into(),
                format: "function_call.v1".into(),
                payload: json!({"id":id}),
            });
        }
        Ok(block)
    }
}
