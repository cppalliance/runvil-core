//! Portable turn boundary and bounded native stream driver.

use crate::sse::{SseEvent, SseReader};
use crate::{Dialect, anthropic, gemini, openai, replay};
use runvil_types::{
    Block, BlockIndex, BlockKind, BlockType, CallMetrics, Delta, Error, ErrorCode, ErrorFact,
    InferenceEvent, InferenceRequest, InferenceResponse, Message, Role, StopReason, Usage,
    classify_http_failure, escape_controls, with_fact,
};
use serde_json::Value;

pub(crate) const CACHE_CHECKPOINT_MIN_BYTES: usize = 4096;

/// Builds a streaming provider request. Gemini selects streaming in its URL.
///
/// ```text
/// use runvil_providers::{Dialect, encode_request};
/// use runvil_types::{Error, InferenceOptions, InferenceRequest, Message, ModelId};
///
/// let request = InferenceRequest::new(
///     ModelId::new("openai", "gpt-4o")?,
///     vec![Message::system("Be brief."), Message::user("What is a byte?")],
///     vec![],
///     InferenceOptions::default(),
/// )?;
/// let body = encode_request(Dialect::OpenAi, &request)?;
/// assert_eq!(body["messages"][1]["content"], "What is a byte?");
/// ```
///
/// # Errors
/// Rejects options and history the target cannot represent, including unknown,
/// misplaced, foreign or oversized private replay payloads.
pub fn encode_request(dialect: Dialect, request: &InferenceRequest) -> Result<Value, Error> {
    for item in request.messages() {
        if item.replay.is_some() {
            return Err(Error::invalid_request("unsupported message replay format"));
        }
        for block in &item.blocks {
            replay::validate(dialect, item.role, block)?;
        }
    }
    match dialect {
        Dialect::Anthropic => anthropic::request(request),
        Dialect::Gemini => gemini::request(request),
        Dialect::OpenAi => openai::request(request),
    }
}

pub(crate) fn inline_data(url: &str) -> Result<Option<(&str, &str)>, Error> {
    url.strip_prefix("data:")
        .map(|data| {
            data.split_once(";base64,")
                .filter(|(mime, bytes)| !mime.is_empty() && !bytes.is_empty())
                .ok_or_else(|| {
                    Error::invalid_request("inline media requires a MIME type and base64 data")
                })
        })
        .transpose()
}

/// Decodes one buffered Anthropic Messages or Gemini response.
///
/// # Errors
/// Rejects an unsupported dialect, provider errors, incomplete replies and
/// malformed output using the same rules as [`NativeStream`].
pub fn decode_reply(
    dialect: Dialect,
    model: &str,
    body: &Value,
) -> Result<InferenceResponse, Error> {
    let mut stream = NativeStream::new(dialect, model)?;
    check_error(body)?;
    match &mut stream.decoder {
        Decoder::Anthropic(state) => state.buffered(body, &mut stream.turn)?,
        Decoder::Gemini(state) => state.event(body, &mut stream.turn, &mut Vec::new())?,
    }
    stream.finish()
}

#[derive(Debug)]
enum Decoder {
    Anthropic(anthropic::Decoder),
    Gemini(gemini::Decoder),
}

/// A single native SSE response. A failed stream stays failed, including
/// when the caller attempts to finish it after a preview.
#[derive(Debug)]
pub struct NativeStream {
    reader: SseReader,
    decoder: Decoder,
    turn: Turn,
    model: String,
    failed: Option<Error>,
}

impl NativeStream {
    /// Starts an Anthropic Messages or Gemini decoder.
    ///
    /// # Errors
    /// Rejects Chat Completions and invalid model names.
    pub fn new(dialect: Dialect, model: &str) -> Result<Self, Error> {
        if model.trim().is_empty() || model.chars().any(char::is_control) {
            return Err(Error::invalid_request("expected a valid model name"));
        }
        let decoder = match dialect {
            Dialect::Anthropic => Decoder::Anthropic(anthropic::Decoder::default()),
            Dialect::Gemini => Decoder::Gemini(gemini::Decoder::default()),
            Dialect::OpenAi => return Err(Error::invalid_request("expected Anthropic or Gemini")),
        };
        Ok(Self {
            reader: SseReader::new(),
            decoder,
            turn: Turn::default(),
            model: model.into(),
            failed: None,
        })
    }

    /// Accepts arbitrarily chunked SSE bytes and returns indexed previews.
    ///
    /// # Errors
    /// Reports oversized frames, provider failures and invalid events.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<InferenceEvent>, Error> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        self.reader
            .push(bytes)
            .and_then(|events| self.read(events))
            .inspect_err(|error| {
                self.failed = Some(error.clone());
            })
    }

    fn read(&mut self, events: Vec<SseEvent>) -> Result<Vec<InferenceEvent>, Error> {
        let mut previews = Vec::new();
        for event in events {
            let Some(raw) = event.data else {
                if event.name.as_deref() == Some("error") {
                    return Err(Error::malformed("provider error event missing data"));
                }
                continue;
            };
            let data: Value = serde_json::from_str(&raw)
                .map_err(|e| Error::malformed("invalid native SSE JSON").with_cause(&e))?;
            check_error(&data)?;
            if event.name.as_deref() == Some("error") {
                return Err(provider_error(&data));
            }
            match &mut self.decoder {
                Decoder::Anthropic(state) => {
                    state.event(event.name.as_deref(), &data, &mut self.turn, &mut previews)?;
                }
                Decoder::Gemini(state) => state.event(&data, &mut self.turn, &mut previews)?,
            }
        }
        Ok(previews)
    }

    /// Whether a terminal event or failure has arrived. Call [`Self::finish`]
    /// to validate the entire batch before acting on it.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.failed.is_some() || self.turn.stop.is_some()
    }

    /// Flushes a trailing frame, then validates and returns the complete turn.
    ///
    /// # Errors
    /// EOF alone never completes a turn. Rejects missing provider terminals,
    /// duplicate ids, malformed output and interrupted call batches.
    pub fn finish(mut self) -> Result<InferenceResponse, Error> {
        if let Some(error) = self.failed.take() {
            return Err(error);
        }
        let events = self.reader.finish()?;
        self.read(events)?;
        let stop = self.turn.stop.ok_or_else(|| {
            Error::malformed("native stream ended before the provider terminal event")
        })?;
        if self.turn.blocks.is_empty() {
            return Err(if stop == StopReason::ContentFilter {
                Error::phrased(ErrorCode::Refused)
            } else {
                // A normal empty stop can finish a round after a tool result.
                // Only the conversation owner knows whether a tool ran.
                with_fact(
                    Error::empty_reply(false),
                    ErrorFact::FinishReason,
                    stop.as_str(),
                )
            });
        }
        let output = vec![Message::new(Role::Assistant, self.turn.blocks)];
        let mut response = InferenceResponse::new(self.model, output, stop)
            .map_err(|e| Error::malformed(e.message))?;
        if let Some(usage) = self.turn.usage {
            response = response.with_metrics(CallMetrics::new().with_usage(Some(usage)));
        }
        Ok(response)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Turn {
    pub(crate) blocks: Vec<Block>,
    pub(crate) stop: Option<StopReason>,
    usage: Option<Usage>,
}

impl Turn {
    pub(crate) fn start_block(
        &mut self,
        dialect: Dialect,
        block: Block,
        events: &mut Vec<InferenceEvent>,
    ) -> Result<BlockIndex, Error> {
        replay::validate(dialect, Role::Assistant, &block)
            .map_err(|e| Error::malformed(e.message))?;
        let at = index(self.blocks.len())?;
        let kind = match &block.kind {
            BlockKind::Text { .. } => BlockType::Text,
            BlockKind::Image(_) => BlockType::Image,
            BlockKind::Document(_) => BlockType::Document,
            BlockKind::Reasoning { .. } => BlockType::Reasoning,
            BlockKind::ToolCall(_) => BlockType::ToolCall,
            BlockKind::ToolResult(_) => BlockType::ToolResult,
            BlockKind::Refusal { .. } => BlockType::Refusal,
            BlockKind::Opaque(_) => BlockType::Opaque,
        };
        events.push(InferenceEvent::BlockStart { at, kind });
        match &block.kind {
            BlockKind::Text { text, .. } | BlockKind::Refusal { text } if !text.is_empty() => {
                events.push(InferenceEvent::BlockDelta {
                    at,
                    piece: Delta::Text(text.clone()),
                });
            }
            BlockKind::Reasoning { text: Some(text) } if !text.is_empty() => {
                events.push(InferenceEvent::BlockDelta {
                    at,
                    piece: Delta::Reasoning(text.clone()),
                });
            }
            _ => {}
        }
        self.blocks.push(block);
        Ok(at)
    }

    pub(crate) fn usage(&mut self, usage: Usage, events: &mut Vec<InferenceEvent>) {
        events.push(InferenceEvent::Usage(usage.clone()));
        self.usage = Some(usage);
    }
}

pub(crate) fn index(block: usize) -> Result<BlockIndex, Error> {
    Ok(BlockIndex {
        message: 0,
        block: u32::try_from(block).map_err(|_| Error::malformed("too many output blocks"))?,
    })
}

pub(crate) fn string<'a>(object: &'a Value, key: &str) -> Result<&'a str, Error> {
    object[key]
        .as_str()
        .ok_or_else(|| Error::malformed(format!("expected string field {key}")))
}

pub(crate) fn count(data: &Value, key: &str) -> Result<Option<u32>, Error> {
    data.get(key)
        .map(|v| {
            v.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| Error::malformed(format!("invalid token count {key}")))
        })
        .transpose()
}

fn check_error(body: &Value) -> Result<(), Error> {
    if !body.is_object() {
        return Err(Error::malformed("expected native provider object"));
    }
    if let Some(error) = body.get("error") {
        return Err(provider_error(error));
    }
    Ok(())
}

fn provider_error(error: &Value) -> Error {
    let message = error["message"].as_str().unwrap_or("provider error");
    let status = error["code"]
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or_else(
            || match error["type"].as_str().or_else(|| error["status"].as_str()) {
                Some("rate_limit_error" | "RESOURCE_EXHAUSTED") => 429,
                Some("authentication_error" | "UNAUTHENTICATED") => 401,
                Some("permission_error" | "PERMISSION_DENIED") => 403,
                Some("overloaded_error" | "UNAVAILABLE") => 503,
                Some(
                    "invalid_request_error"
                    | "not_found_error"
                    | "request_too_large"
                    | "INVALID_ARGUMENT"
                    | "NOT_FOUND"
                    | "FAILED_PRECONDITION"
                    | "OUT_OF_RANGE",
                ) => 400,
                _ => 500,
            },
        );
    classify_http_failure(status, message, &escape_controls(message, 1024), false)
}

#[cfg(test)]
#[path = "translate-tests.rs"]
mod tests;
