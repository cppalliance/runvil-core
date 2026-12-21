//! Shared provider translation trait, streaming chunk builders, and SSE stream
//! driver.

pub(crate) use crate::sse::SseEvent;
use crate::sse::{SseReader, written};
use runvil_types::Error;
use serde_json::{Map, Value, json};
use std::fmt;

/// Minimum UTF-8 byte length (~1,024 tokens) before shaping outbound provider
/// requests for KV prefix caching while leaving smaller payloads unchanged.
pub(crate) const CACHE_CHECKPOINT_MIN_BYTES: usize = 4_096;

/// One provider's translation: its non-streaming reply converter and its
/// streaming event translator.
pub trait Provider: Send + fmt::Debug + 'static {
    /// Starts a streaming translator for the public model `model` at `created`
    /// (Unix seconds); `usage` when the chat asked for the usage chunk.
    fn start(model: &str, created: u64, usage: bool) -> Self;
    /// Translates the provider's non-streaming `answer` into an OpenAI chat
    /// completion.
    fn reply(answer: &Value, model: &str, created: u64) -> Value;
    /// Translates one upstream SSE event into zero or more OpenAI SSE event
    /// strings.
    fn event(&mut self, event: &SseEvent) -> Vec<String>;
    /// Flushes the stream's closing chunks (`finish_reason`, optional `usage`,
    /// and `data: [DONE]`).
    fn end(&mut self) -> Vec<String>;
    /// Whether the stream has already emitted its closing or error event.
    fn finished(&self) -> bool;
}

/// Pairs an SSE stream reader with a [`Provider`] stream translator (S-16.17,
/// S-16.20, S-16.23); all fields are private.
#[derive(Debug)]
pub struct ProviderStream<P> {
    reader: SseReader,
    translator: P,
}

impl<P: Provider> ProviderStream<P> {
    /// Creates a new [`ProviderStream`] starting `P` for `model`, `created`, and
    /// `usage`.
    #[must_use]
    pub fn start(model: &str, created: u64, usage: bool) -> Self {
        Self {
            reader: SseReader::new(),
            translator: P::start(model, created, usage),
        }
    }

    /// Feeds raw upstream `bytes`, returning `(spoke, chunks)` where `spoke` is
    /// `true` if at least one whole event carrying `data:` arrived (the first
    /// word, S-8.5, D-129).
    ///
    /// # Errors
    /// Returns [`Error`] with [`runvil_types::ErrorCode::MalformedResponse`]
    /// if an upstream SSE frame exceeds the reader's buffer cap.
    pub fn push(&mut self, bytes: &[u8]) -> Result<(bool, Vec<String>), Error> {
        let events = self.reader.push(bytes)?;
        let mut sent = Vec::new();
        for event in &events {
            sent.extend(self.translator.event(event));
        }
        let spoke = events.iter().any(|event| event.data.is_some());
        Ok((spoke, sent))
    }

    /// Flushes any trailing buffered event at upstream EOF, followed by the
    /// translator's closing chunks.
    ///
    /// # Errors
    /// Returns [`Error`] with [`runvil_types::ErrorCode::MalformedResponse`]
    /// if flushing exceeds the reader's buffer cap.
    pub fn end(&mut self) -> Result<Vec<String>, Error> {
        let mut sent = Vec::new();
        for event in self.reader.finish()? {
            sent.extend(self.translator.event(&event));
        }
        sent.extend(self.translator.end());
        Ok(sent)
    }

    /// Whether the translated stream has finished.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.translator.finished()
    }
}

/// A provider's error inside a translated stream, written out in the contract's
/// shape: `message`, and the `type` and `code` of S-16.21's rule for
/// the HTTP status `status` the error counts as.
pub(crate) fn error_event(message: &str, status: u16) -> String {
    let (kind, code) = match status {
        429 => ("rate_limit_error", "upstream_rate_limited"),
        401 | 403 => ("authentication_error", "upstream_client_error"),
        400..=499 => ("invalid_request_error", "upstream_client_error"),
        _ => ("server_error", "upstream_error"),
    };
    written(&json!({"error": {
        "message": message,
        "type": kind,
        "code": code,
    }}))
}

/// A provider's malformed payload or terminal malformed reason inside a
/// translated stream, written out with code `"malformed_response"` so the
/// downstream stream reader classifies it as `MalformedResponse`.
pub(crate) fn malformed_event(message: &str) -> String {
    written(&json!({"error": {
        "message": message,
        "type": "server_error",
        "code": "malformed_response",
    }}))
}

/// `chat`'s `field`, unless missing or `null`.
pub(crate) fn given<'a>(chat: &'a Map<String, Value>, field: &str) -> Option<&'a Value> {
    chat.get(field).filter(|value| !value.is_null())
}

/// Whether the chat asks for the usage chunk
/// (`stream_options.include_usage: true`, S-16.15, S-16.17, S-16.20).
#[must_use]
pub fn wants_usage(chat: &Map<String, Value>) -> bool {
    chat.get("stream_options")
        .and_then(|options| options.get("include_usage"))
        == Some(&Value::Bool(true))
}

/// A system or tool turn's text: the string, or the `text` of each text part
/// joined with a line break, other parts ignored.
pub(crate) fn texts(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The OpenAI `usage` for a provider's input and output token counts, a missing
/// one being 0.
pub(crate) fn usage(input: Option<u64>, output: Option<u64>) -> Value {
    let (prompt, completion) = (input.unwrap_or(0), output.unwrap_or(0));
    json!({
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": prompt.saturating_add(completion),
    })
}

/// One chunk of the stream `id`, made at `created` for the public model `model`,
/// with `delta` and `finish`, written out.
pub(crate) fn chunk(
    id: &str,
    created: u64,
    model: &str,
    delta: &Value,
    finish: Option<&str>,
) -> String {
    written(&json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    }))
}

/// The usage chunk of the stream `id`: no choices, and `usage`.
pub(crate) fn usage_chunk(id: &str, created: u64, model: &str, usage: &Value) -> String {
    written(&json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [],
        "usage": usage,
    }))
}

/// A provider's `error` object inside a stream as one event in the contract's
/// shape: its message (default `provider error`), and the type and
/// code for its numeric `code`, else for its name: Anthropic's `type`, or
/// Google's `status` (question 3's recommendation).
pub(crate) fn stream_error(error: Option<&Value>) -> String {
    let field = |name: &str| error.and_then(|e| e.get(name));
    let message = field("message")
        .and_then(Value::as_str)
        .unwrap_or("provider error");
    let status = match field("code").and_then(Value::as_u64) {
        Some(code) => u16::try_from(code).unwrap_or(500),
        None => match field("type")
            .or_else(|| field("status"))
            .and_then(Value::as_str)
        {
            Some("rate_limit_error" | "RESOURCE_EXHAUSTED") => 429,
            Some("authentication_error" | "UNAUTHENTICATED") => 401,
            Some("permission_error" | "PERMISSION_DENIED") => 403,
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
    };
    error_event(message, status)
}

#[cfg(test)]
pub(crate) const TEST_CREATED: u64 = 1_700_000_000;

#[cfg(test)]
pub(crate) fn read_sse_events(written: &[String]) -> Vec<Value> {
    written
        .iter()
        .map(|text| {
            let data = text
                .strip_prefix("data: ")
                .and_then(|rest| rest.strip_suffix("\n\n"))
                .unwrap_or_else(|| panic!("not one data event: {text:?}"));
            if data == "[DONE]" {
                json!(data)
            } else {
                serde_json::from_str(data)
                    .unwrap_or_else(|err| panic!("invalid JSON SSE payload `{data}`: {err}"))
            }
        })
        .collect()
}

#[cfg(test)]
#[path = "translate-tests.rs"]
mod tests;
