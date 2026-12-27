//! Anthropic content deltas refer to the original block, not the call ordinal.

use crate::Dialect::Anthropic;
use crate::replay;
use crate::translate::{Turn, capture_model, count, index, string};
use runvil_types::{
    BlockContent, Error, InferenceStopReason, MessageBlock, MessageRole, StreamDelta, StreamEvent,
    TextCitation, TokenUsage, ToolCall, ToolExecutor,
};
use serde_json::Value;

#[derive(Default, Debug)]
pub(crate) struct Decoder {
    started: bool,
    reason: Option<InferenceStopReason>,
    open: Vec<Option<Pending>>,
    tokens: Tokens,
}

#[derive(Default, Debug)]
struct Pending {
    arguments: Option<String>,
}

#[derive(Default, Debug)]
struct Tokens {
    input: u32,
    creation: u32,
    read: Option<u32>,
    output: u32,
}

impl Tokens {
    fn update(
        &mut self,
        data: &Value,
        turn: &mut Turn,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), Error> {
        if data.is_null() {
            return Ok(());
        }
        if !data.is_object() {
            return Err(Error::malformed("expected Anthropic usage object"));
        }
        self.input = count(data, "input_tokens")?.unwrap_or(self.input);
        self.creation = count(data, "cache_creation_input_tokens")?.unwrap_or(self.creation);
        self.read = count(data, "cache_read_input_tokens")?.or(self.read);
        self.output = count(data, "output_tokens")?.unwrap_or(self.output);
        let prompt = self
            .input
            .saturating_add(self.creation)
            .saturating_add(self.read.unwrap_or_default());
        let mut usage = TokenUsage::new(prompt, self.output, prompt.saturating_add(self.output));
        usage.cached_tokens = self.read;
        turn.usage(usage, events);
        Ok(())
    }
}

fn reason(data: &Value) -> Result<InferenceStopReason, Error> {
    Ok(match string(data, "stop_reason")? {
        "end_turn" | "stop_sequence" => InferenceStopReason::Stop,
        "tool_use" => InferenceStopReason::ToolCalls,
        "max_tokens" | "model_context_window_exceeded" => InferenceStopReason::Length,
        "refusal" => InferenceStopReason::ContentFilter,
        other if other.trim().is_empty() => {
            return Err(Error::malformed("empty Anthropic stop reason"));
        }
        other => InferenceStopReason::Unknown(other.into()),
    })
}

fn citation(value: &Value) -> Result<TextCitation, Error> {
    Ok(TextCitation {
        url: string(value, "url")?.into(),
        title: value["title"].as_str().map(str::to_owned),
    })
}

fn block(data: &Value, streaming: bool) -> Result<MessageBlock, Error> {
    Ok(match string(data, "type")? {
        "text" => {
            let mut citations = Vec::new();
            if let Some(items) = data["citations"].as_array() {
                for item in items {
                    citations.push(citation(item)?);
                }
            }
            MessageBlock::new(BlockContent::Text {
                text: string(data, "text")?.into(),
                citations,
            })
        }
        "thinking" => {
            let thinking = MessageBlock::new(BlockContent::Reasoning {
                text: Some(string(data, "thinking")?.into()),
            });
            match data.get("signature") {
                None if streaming => thinking,
                Some(Value::String(sig)) if sig.is_empty() && streaming => thinking,
                _ => thinking.with_replay(replay::signature(Anthropic, string(data, "signature")?)),
            }
        }
        "redacted_thinking" => replay::opaque(Anthropic, "redacted_thinking.v1", data.clone()),
        kind @ ("tool_use" | "server_tool_use") => {
            let call = ToolCall::from_parts(
                string(data, "id")?,
                string(data, "name")?,
                data["input"].clone(),
            )
            .map_err(|e| Error::malformed(e.message))?;
            let executor = if kind == "server_tool_use" {
                ToolExecutor::Provider
            } else {
                ToolExecutor::Client
            };
            MessageBlock::tool_call(call.with_executor(executor))
        }
        kind if replay::is_server_result(kind) => {
            replay::opaque(Anthropic, "server_result.v1", data.clone())
        }
        _ => return Err(Error::malformed("unsupported Anthropic content block")),
    })
}

fn position(data: &Value) -> Result<usize, Error> {
    data["index"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| Error::malformed("expected Anthropic block index"))
}

impl Decoder {
    pub(crate) fn buffered(&mut self, body: &Value, turn: &mut Turn) -> Result<(), Error> {
        if body.get("role").is_some_and(|role| role != "assistant") {
            return Err(Error::malformed("expected Anthropic assistant response"));
        }
        let content = body["content"]
            .as_array()
            .ok_or_else(|| Error::malformed("expected Anthropic content array"))?;
        let mut ignored = Vec::new();
        for item in content {
            turn.start_block(Anthropic, block(item, false)?, &mut ignored)?;
        }
        turn.stop = Some(reason(body)?);
        capture_model(&mut turn.reported_model, &body["model"]);
        self.tokens.update(&body["usage"], turn, &mut ignored)
    }

    pub(crate) fn event(
        &mut self,
        name: Option<&str>,
        data: &Value,
        turn: &mut Turn,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), Error> {
        let tag = data["type"].as_str();
        if name.is_some() && tag.is_some() && name != tag {
            return Err(Error::malformed("conflicting Anthropic event types"));
        }
        let kind = name
            .or(tag)
            .ok_or_else(|| Error::malformed("expected Anthropic event type"))?;
        if kind == "ping" {
            return Ok(());
        }
        if turn.stop.is_some() || (!self.started && kind != "message_start") {
            return Err(Error::malformed("Anthropic event outside message"));
        }
        match kind {
            "message_start" if !self.started => {
                let message = &data["message"];
                if !message.is_object()
                    || message.get("role").is_some_and(|r| r != "assistant")
                    || message
                        .get("content")
                        .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
                {
                    return Err(Error::malformed(
                        "expected initial empty Anthropic assistant message",
                    ));
                }
                self.started = true;
                events.push(StreamEvent::MessageStart {
                    index: 0,
                    role: MessageRole::Assistant,
                });
                capture_model(&mut turn.reported_model, &message["model"]);
                self.tokens.update(&message["usage"], turn, events)?;
            }
            "content_block_start" if self.reason.is_none() => {
                if position(data)? != turn.blocks.len() {
                    return Err(Error::malformed("expected next Anthropic block index"));
                }
                turn.start_block(Anthropic, block(&data["content_block"], true)?, events)?;
                self.open.push(Some(Pending::default()));
            }
            "content_block_delta" => self.delta(position(data)?, &data["delta"], turn, events)?,
            "content_block_stop" if self.reason.is_none() => {
                let pos = position(data)?;
                let pending = self
                    .open
                    .get_mut(pos)
                    .and_then(Option::take)
                    .ok_or_else(|| Error::malformed("stop for unopened Anthropic block"))?;
                if let Some(raw) = pending.arguments
                    && let BlockContent::ToolCall(call) = &mut turn.blocks[pos].kind
                {
                    call.arguments = serde_json::from_str(&raw).map_err(|e| {
                        Error::malformed("expected complete Anthropic tool argument object")
                            .with_cause(&e)
                    })?;
                }
                events.push(StreamEvent::BlockEnd { at: index(pos)? });
            }
            "message_delta" if self.reason.is_none() => {
                if self.open.iter().any(Option::is_some) {
                    return Err(Error::malformed(
                        "Anthropic message ended with an open block",
                    ));
                }
                if !data["delta"]["stop_reason"].is_null() {
                    self.reason = Some(reason(&data["delta"])?);
                }
                self.tokens.update(&data["usage"], turn, events)?;
            }
            "message_stop" => {
                if turn.blocks.iter().any(|block| {
                    matches!(block.kind, BlockContent::Reasoning { .. }) && block.replay.is_none()
                }) {
                    return Err(Error::malformed("missing Anthropic thinking signature"));
                }
                turn.stop = Some(
                    self.reason
                        .take()
                        .ok_or_else(|| Error::malformed("missing Anthropic stop reason"))?,
                );
                events.push(StreamEvent::MessageEnd { index: 0 });
            }
            _ => return Err(Error::malformed("unexpected Anthropic event")),
        }
        Ok(())
    }

    fn delta(
        &mut self,
        pos: usize,
        data: &Value,
        turn: &mut Turn,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), Error> {
        let at = index(pos)?;
        let block = turn
            .blocks
            .get_mut(pos)
            .ok_or_else(|| Error::malformed("delta for unknown Anthropic block"))?;
        let kind = string(data, "type")?;
        // Signatures may trail the final visible fragment, even after the
        // corresponding block closed. They never generate display events.
        if kind == "signature_delta" && matches!(block.kind, BlockContent::Reasoning { .. }) {
            let sig = string(data, "signature")?;
            if block.replay.is_some() {
                return Err(Error::malformed("duplicate Anthropic signature"));
            }
            block.replay = Some(replay::signature(Anthropic, sig));
            return replay::validate(Anthropic, MessageRole::Assistant, block)
                .map_err(|e| Error::malformed(e.message));
        }
        let pending = self.open[pos]
            .as_mut()
            .ok_or_else(|| Error::malformed("delta for closed Anthropic block"))?;
        let (target, piece, reasoning) = match (&mut block.kind, kind) {
            (BlockContent::Text { text, .. }, "text_delta") => (text, string(data, "text")?, false),
            (BlockContent::Reasoning { text: Some(text) }, "thinking_delta") => {
                (text, string(data, "thinking")?, true)
            }
            (BlockContent::Text { citations, .. }, "citations_delta") => {
                citations.push(citation(&data["citation"])?);
                return Ok(());
            }
            (BlockContent::ToolCall(call), "input_json_delta") if call.arguments.is_empty() => {
                let fragment = string(data, "partial_json")?;
                pending
                    .arguments
                    .get_or_insert_with(String::new)
                    .push_str(fragment);
                if !fragment.is_empty() {
                    events.push(StreamEvent::ArgumentDelta {
                        at,
                        fragment: fragment.into(),
                    });
                }
                return Ok(());
            }
            _ => {
                return Err(Error::malformed(
                    "delta type does not match Anthropic block",
                ));
            }
        };
        if !piece.is_empty() {
            target.push_str(piece);
            let piece = if reasoning {
                StreamDelta::Reasoning(piece.into())
            } else {
                StreamDelta::Text(piece.into())
            };
            events.push(StreamEvent::BlockDelta { at, piece });
        }
        Ok(())
    }
}
