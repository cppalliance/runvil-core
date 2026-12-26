//! SSE reassembly, capped body reading, and the always-streaming completion
//! read loop.
//!
//! [`read_body_capped`] and [`read_completion_stream`] form the
//! transport-independent half of reading a reply off the wire over a
//! caller-supplied async chunk closure. [`SseScanner`] splits the raw byte
//! stream into `data:` payloads, and [`StreamAccumulator`] folds those
//! payloads back into the buffered chat-completion body shape, then
//! [`finishes`](StreamAccumulator::finish) it into an [`InferenceResponse`]. The strict
//! turn rules stay in [`super::parse`]: the accumulator only reassembles, so
//! streamed and buffered turns are judged by one rule set.
//!
//! No HTTP happens here and no clock is read. The transport supplies the
//! chunks and the clock; this module applies the one rule set every transport
//! shares, so transports differ only in how they send.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use runvil_types::{
    BlockContent, ClientTimings, Error, InferenceMetrics, InferenceResponse, MessageRole,
    ProviderReplayData, RawProviderExchange, StreamBlockKind, StreamBlockPosition, StreamDelta,
    StreamEvent, escape_controls, make_classify_stream_error,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::parse::{SignatureField, Span, normalize, response_metadata};

/// Reads a whole response body from `next_chunk`, refusing it once it would
/// exceed `cap` bytes.
///
/// Use it for a body the transport decodes whole, such as the error body
/// of a status outside the 2xx range or a JSON document like the
/// provider's model list. `label` names the body in limit errors (for example,
/// `"response body"` or `"model list body"`).
///
/// `content_length` is the length the response advertises, when the
/// transport knows it. An advertised length over `cap` fails at once,
/// before any chunk is read. The function also counts bytes as the chunks
/// arrive, so a server that omits or misstates the length still cannot
/// force an unbounded allocation before the body is decoded.
///
/// # Errors
/// Returns an [`Error`] with code `MalformedResponse` when the body would
/// exceed `cap`, and the source's own error when a read fails.
pub(crate) async fn read_body_capped<C: AsRef<[u8]>>(
    mut next_chunk: impl AsyncFnMut() -> Result<Option<C>, Error>,
    content_length: Option<u64>,
    cap: u64,
    label: &str,
) -> Result<Vec<u8>, Error> {
    if let Some(len) = content_length
        && len > cap
    {
        return Err(Error::malformed(format!(
            "{label} of {len} bytes exceeds the {cap}-byte limit"
        )));
    }
    let initial_capacity = content_length
        .and_then(|len| usize::try_from(len).ok())
        .unwrap_or(0)
        .min(64 * 1024);
    let mut body = Vec::with_capacity(initial_capacity);
    while let Some(chunk) = next_chunk().await? {
        let bytes = chunk.as_ref();
        if body.len() as u64 + bytes.len() as u64 > cap {
            return Err(Error::malformed(format!(
                "{label} exceeds the {cap}-byte limit"
            )));
        }
        body.extend_from_slice(bytes);
    }
    Ok(body)
}

/// The route, not a model name or an effort field, determines which
/// extensions to Chat Completions the reader accepts.
#[derive(Debug)]
pub(crate) struct CompletionRequest {
    body: Value,
    mistral: bool,
}

impl CompletionRequest {
    pub(crate) fn new(provider: &str, body: Value) -> Self {
        Self {
            body,
            mistral: provider == "mistral",
        }
    }
}

impl From<Value> for CompletionRequest {
    fn from(body: Value) -> Self {
        Self::new("", body)
    }
}

/// Reads a streamed model reply from `next_chunk` and assembles it into a
/// [`InferenceResponse`].
///
/// The reply arrives as server-sent events (SSE). The `[DONE]` sentinel
/// ends the model data. The reader checks the rest of the HTTP body for
/// additional data and counts all bytes toward `max_bytes`.
/// It sends indexed previews as the reply arrives.
/// Only the validated response establishes which calls the caller can run.
///
/// `request_body` is the body the transport sent.
/// The completion holds it in its [`RawProviderExchange`], so a caller that records a
/// round has exactly what was sent. The completion is labeled with the model
/// that `request_body` names.
///
/// `started` is the transport's clock reading from just before it sent
/// the request, and `now` reads that same clock. The completion's
/// [`ClientTimings`] holds three figures measured against them: time to
/// first token, mean inter-token latency, and end-to-end time. It takes
/// every clock reading from `started` and `now`.
///
/// # Errors
/// Returns an [`Error`] with code `MalformedResponse` when the stream
/// exceeds `max_bytes` or ends before the sentinel, and the source's own
/// error when a read fails. Also returns the error that reassembling the
/// reply raises for a malformed chunk, a mid-stream error envelope, a
/// truncated tool-call batch, or an empty turn.
pub(crate) async fn read_completion_stream<C: AsRef<[u8]>>(
    mut next_chunk: impl AsyncFnMut() -> Result<Option<C>, Error>,
    request_body: impl Into<CompletionRequest>,
    max_bytes: u64,
    on_event: impl Fn(StreamEvent),
    started: Instant,
    now: impl Fn() -> Instant,
) -> Result<InferenceResponse, Error> {
    let mut scanner = SseScanner::new();
    let request = request_body.into();
    let mut accumulator = StreamAccumulator::new();
    accumulator.mistral = request.mistral;
    let mut received: u64 = 0;
    let mut first_delta: Option<Instant> = None;
    let mut last_delta: Option<Instant> = None;
    let mut delta_chunks: u32 = 0;
    let mut done = false;
    while let Some(chunk) = next_chunk().await? {
        let bytes = chunk.as_ref();
        received += bytes.len() as u64;
        if received > max_bytes {
            return Err(Error::malformed(format!(
                "response stream exceeds the {max_bytes}-byte limit"
            )));
        }
        scanner.extend(bytes);
        while let Some(data) = scanner.next_data()? {
            if done {
                return Err(Error::malformed("completion data after [DONE]"));
            }
            match accumulator.apply(&data, &on_event)? {
                Applied::Done => done = true,
                Applied::Chunk { delta: true } => {
                    let at = now();
                    first_delta.get_or_insert(at);
                    last_delta = Some(at);
                    delta_chunks += 1;
                }
                Applied::Chunk { delta: false } => {}
            }
        }
    }
    // A stream that ends without the sentinel was cut off; its
    // accumulation may be missing the tail, so it must never pass for a
    // complete turn.
    if !done {
        return Err(Error::malformed(
            "completion stream ended without the [DONE] sentinel",
        ));
    }
    // Check the last line even when the server omitted its newline.
    scanner.extend(b"\n");
    if scanner.next_data()?.is_some() {
        return Err(Error::malformed("completion data after [DONE]"));
    }
    let client_timing = ClientTimings::new(duration_ms(now().duration_since(started)))
        .with_ttft_ms(first_delta.map(|at| duration_ms(at.duration_since(started))))
        .with_mean_itl_ms(match (first_delta, last_delta) {
            (Some(first), Some(last)) if delta_chunks >= 2 => Some(round_to_microsecond(
                duration_ms(last.duration_since(first)) / f64::from(delta_chunks - 1),
            )),
            _ => None,
        });
    // The truncation rule, the strict turn normalizer, and the lenient
    // metadata parser all run inside `finish`: one rule set for every
    // transport.
    let response = accumulator.finish(request.body, Some(client_timing))?;
    if let Some(usage) = response.usage() {
        on_event(StreamEvent::Usage(usage.clone()));
    }
    on_event(StreamEvent::MessageEnd { index: 0 });
    Ok(response)
}

/// A duration as fractional milliseconds, rounded to a whole microsecond
/// so the text the run log stores parses back exactly.
fn duration_ms(duration: Duration) -> f64 {
    round_to_microsecond(duration.as_secs_f64() * 1000.0)
}

/// Rounds fractional-millisecond `ms` to the nearest whole microsecond.
///
/// A run log stores a timing as JSON text and parses that text back. A
/// whole-microsecond value has a short decimal form the parser reproduces
/// exactly, so the parsed timing equals the recorded one.
fn round_to_microsecond(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}

/// Splits a raw SSE byte stream into `data:` payloads.
///
/// Blank lines, `:` comments, and non-`data:` fields (`event:`, `id:`,
/// `retry:`) are skipped; the caller sees only payload text.
///
/// Module-private: a transport reaches it only through
/// [`read_completion_stream`].
#[derive(Debug, Default)]
struct SseScanner {
    buffer: Vec<u8>,
    /// How much of `buffer` is already known to hold no `\n`.
    scanned: usize,
}

impl SseScanner {
    /// A scanner with an empty buffer.
    #[must_use]
    fn new() -> SseScanner {
        SseScanner::default()
    }

    /// Buffers freshly received bytes for line extraction.
    fn extend(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// Returns the next complete `data:` payload, or `None` until one is
    /// fully buffered.
    fn next_data(&mut self) -> Result<Option<String>, Error> {
        loop {
            let Some(offset) = self.buffer[self.scanned..]
                .iter()
                .position(|byte| *byte == b'\n')
            else {
                self.scanned = self.buffer.len();
                return Ok(None);
            };
            let end = self.scanned + offset;
            self.scanned = 0;
            let line = std::str::from_utf8(&self.buffer[..end])
                .map_err(|e| Error::malformed("invalid completion stream UTF-8").with_cause(&e))?;
            let payload = line
                .strip_prefix("data:")
                .map(|rest| rest.trim_end_matches('\r').trim_start().to_owned());
            self.buffer.drain(..=end);
            if payload.is_some() {
                return Ok(payload);
            }
        }
    }
}

/// The outcome of applying one `data:` payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    /// The payload advanced the accumulation; `delta` is true when it
    /// included answer text, reasoning, or a tool-call fragment (the
    /// TTFT/ITL clock ticks on those, never on role or summary chunks).
    Chunk {
        /// Whether the chunk included generated content.
        delta: bool,
    },
    /// The payload was the terminal `[DONE]` sentinel.
    Done,
}

/// One tool call assembled from streamed fragments, keyed by the fragment
/// `index`. `id`, `name`, and `arguments` each grow by string concatenation
/// as fragments arrive, per the `OpenAI` streaming contract.
#[derive(Debug, Default)]
struct ToolCallParts {
    at: Option<StreamBlockPosition>,
    id: String,
    name: String,
    arguments: String,
    thought_signature: Option<(SignatureField, String)>,
}

/// Argument fragments belong to the indexed tool block. Only the
/// completed, validated call contributes to the pending-call view.
fn argument_preview(at: StreamBlockPosition, fragment: &str) -> StreamEvent {
    StreamEvent::ArgumentDelta {
        at,
        fragment: fragment.to_owned(),
    }
}

/// Accumulates streamed chunks into the buffered chat-completion shape.
///
/// Only the first choice (`index == 0`) is accumulated, mirroring the
/// buffered normalizer, which reads `choices[0]` alone. Metadata sections
/// (`usage`, llama.cpp `timings`, vLLM `metrics`) are kept verbatim from
/// whichever chunk held them last, including the empty-choices summary
/// chunk `stream_options.include_usage` appends, and are handed to the
/// lenient metadata parser unjudged.
///
/// Module-private: a transport reaches it only through
/// [`read_completion_stream`].
#[derive(Debug, Default)]
struct StreamAccumulator {
    mistral: bool,
    chunked_content: bool,
    /// Answer text; `None` until the first `content` fragment arrives.
    content: Option<String>,
    /// Reasoning side-channel text; `None` until the first fragment.
    reasoning: Option<String>,
    refusal: Option<String>,
    previews: Previews,
    tool_calls: BTreeMap<u64, ToolCallParts>,
    /// Next native call index that can start in provider order.
    next_call: u64,
    finish_reason: Option<String>,
    /// A blank summary can replace the raw field but not the last reported name.
    reported_model: Option<String>,
    /// Raw top-level metadata sections, latest occurrence wins.
    sections: Map<String, Value>,
}

/// Text runs close when a new block starts. Parallel calls may receive
/// additional arguments right up to the sentinel.
#[derive(Debug, Default)]
struct Previews {
    started: bool,
    order: Vec<Span>,
    open_text: Option<StreamBlockPosition>,
}

impl Previews {
    fn start_message(&mut self, emit: &impl Fn(StreamEvent)) {
        if !self.started {
            self.started = true;
            emit(StreamEvent::MessageStart {
                index: 0,
                role: MessageRole::Assistant,
            });
        }
    }

    fn close_text(&mut self, emit: &impl Fn(StreamEvent)) {
        if let Some(at) = self.open_text.take() {
            emit(StreamEvent::BlockEnd { at });
        }
    }

    fn start(
        &mut self,
        span: Span,
        kind: StreamBlockKind,
        emit: &impl Fn(StreamEvent),
    ) -> Result<StreamBlockPosition, Error> {
        let block = u32::try_from(self.order.len())
            .map_err(|_| Error::malformed("too many output blocks"))?;
        let at = StreamBlockPosition { message: 0, block };
        self.start_message(emit);
        self.close_text(emit);
        self.order.push(span);
        emit(StreamEvent::BlockStart { at, kind });
        Ok(at)
    }

    fn text(
        &mut self,
        kind: StreamBlockKind,
        text: String,
        end: usize,
        emit: &impl Fn(StreamEvent),
    ) -> Result<(), Error> {
        let at = match (self.open_text, self.order.last_mut(), kind) {
            (Some(at), Some(Span::Text(range)), StreamBlockKind::Text)
            | (Some(at), Some(Span::Reasoning(range, _)), StreamBlockKind::Reasoning)
            | (Some(at), Some(Span::Refusal(range)), StreamBlockKind::Refusal) => {
                range.end = end;
                at
            }
            _ => {
                let range = end - text.len()..end;
                let span = match kind {
                    StreamBlockKind::Reasoning => Span::Reasoning(range, None),
                    StreamBlockKind::Refusal => Span::Refusal(range),
                    _ => Span::Text(range),
                };
                let at = self.start(span, kind, emit)?;
                self.open_text = Some(at);
                at
            }
        };
        if text.is_empty() {
            return Ok(());
        }
        let piece = if kind == StreamBlockKind::Reasoning {
            StreamDelta::Reasoning(text)
        } else {
            StreamDelta::Text(text)
        };
        emit(StreamEvent::BlockDelta { at, piece });
        Ok(())
    }
}

impl StreamAccumulator {
    /// An empty accumulator.
    #[must_use]
    fn new() -> StreamAccumulator {
        StreamAccumulator::default()
    }

    /// Applies one `data:` payload and emits its indexed previews.
    ///
    /// # Errors
    /// Returns an [`Error`] with code `MalformedResponse` when the
    /// payload is not valid JSON or a recognized field has the wrong
    /// shape, and the [`make_classify_stream_error`] result when the payload is
    /// a mid-stream error envelope (`Transport` unless its text names a
    /// known cause).
    fn apply(&mut self, data: &str, emit: &impl Fn(StreamEvent)) -> Result<Applied, Error> {
        if data == "[DONE]" {
            self.previews.close_text(emit);
            for parts in self.tool_calls.values() {
                let at = parts
                    .at
                    .ok_or_else(|| Error::malformed("missing tool call index in stream"))?;
                emit(StreamEvent::BlockEnd { at });
            }
            return Ok(Applied::Done);
        }
        let Value::Object(mut chunk) = serde_json::from_str::<Value>(data).map_err(|error| {
            Error::malformed("stream chunk was not valid JSON").with_cause(&error)
        })?
        else {
            return Err(Error::malformed("expected a completion stream object"));
        };
        // A mid-stream `error` envelope is how servers such as llama.cpp
        // report a failure after the 200 has already been sent: the
        // completion died in flight, so it is a transport failure unless
        // the bounded, control-escaped message names a known cause.
        if let Some(envelope) = chunk.get("error").filter(|error| !error.is_null()) {
            let message = envelope
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("stream error envelope omitted its message");
            let escaped = escape_controls(message, 2000);
            if envelope.get("code").and_then(Value::as_str) == Some("malformed_response") {
                return Err(
                    Error::malformed("upstream stream reported a malformed response")
                        .with_detail(&escaped),
                );
            }
            return Err(make_classify_stream_error(&escaped));
        }
        if let Some((key, Value::String(model))) = chunk.remove_entry("model")
            && !model.is_empty()
        {
            if self.reported_model.as_deref() != Some(model.as_str()) && !model.trim().is_empty() {
                self.reported_model = Some(model.clone());
            }
            self.sections.insert(key, Value::String(model));
        }
        for key in ["usage", "timings", "metrics"] {
            if let Some((key, section)) = chunk.remove_entry(key)
                && !section.is_null()
            {
                self.sections.insert(key, section);
            }
        }
        // Absent or empty `choices` is the summary-chunk shape
        // (`stream_options.include_usage`): metadata only, nothing to index.
        let choices = match chunk.remove("choices") {
            None | Some(Value::Null) => return Ok(Applied::Chunk { delta: false }),
            Some(Value::Array(choices)) => choices,
            Some(_) => {
                return Err(Error::malformed(
                    "stream chunk `choices` was present but not an array",
                ));
            }
        };
        let mut held_delta = false;
        for choice in choices {
            if self.apply_choice(choice, emit)? {
                held_delta = true;
            }
        }
        Ok(Applied::Chunk { delta: held_delta })
    }

    /// Applies one streamed choice, returning whether it held content.
    fn apply_choice(&mut self, choice: Value, emit: &impl Fn(StreamEvent)) -> Result<bool, Error> {
        let Value::Object(mut choice) = choice else {
            return Err(Error::malformed("stream choice had no integer index"));
        };
        let Some(index) = choice.get("index").and_then(Value::as_u64) else {
            return Err(Error::malformed("stream choice had no integer index"));
        };
        // Mirror the buffered normalizer: the first choice is the turn.
        if index != 0 {
            return Ok(false);
        }
        if self.finish_reason.is_some() {
            return Err(Error::malformed(
                "stream choice continued after its finish reason",
            ));
        }
        match choice.remove("finish_reason") {
            None | Some(Value::Null) => {}
            Some(Value::String(reason)) => self.finish_reason = Some(reason),
            Some(_) => {
                return Err(Error::malformed(
                    "stream choice `finish_reason` was present but not a string",
                ));
            }
        }
        let mut delta = match choice.remove("delta") {
            // A finish-only chunk may omit the delta entirely.
            None | Some(Value::Null) => return Ok(false),
            Some(Value::Object(delta)) => delta,
            Some(_) => {
                return Err(Error::malformed(
                    "stream choice `delta` was present but not an object",
                ));
            }
        };
        if delta.get("thought_signature").is_some_and(|v| !v.is_null())
            || delta
                .get("extra_content")
                .is_some_and(|v| !v["google"]["thought_signature"].is_null())
        {
            return Err(Error::malformed(
                "Chat Completions requires thought_signature on a tool call",
            ));
        }
        if delta.get("role").and_then(Value::as_str) == Some("assistant") {
            self.previews.start_message(emit);
        }
        let mut held = false;
        for key in [
            "reasoning_content",
            "reasoning",
            "thinking",
            "content",
            "refusal",
        ] {
            if self.mistral && key == "content" && delta.get(key).is_some_and(Value::is_array) {
                let chunks = serde_json::from_value::<Vec<MistralChunk>>(delta[key].take())
                    .map_err(|_| Error::malformed("invalid Mistral content chunk"))?;
                self.chunked_content = true;
                for chunk in chunks {
                    held |= self.mistral_chunk(chunk, emit)?;
                }
                continue;
            }
            let (kind, slot) = match key {
                "content" => (StreamBlockKind::Text, &mut self.content),
                "refusal" => (StreamBlockKind::Refusal, &mut self.refusal),
                _ => (StreamBlockKind::Reasoning, &mut self.reasoning),
            };
            if let Some(text) = append_string_fragment(&mut delta, key, slot)?
                && !text.is_empty()
            {
                held = true;
                self.previews
                    .text(kind, text, slot.as_ref().map_or(0, String::len), emit)?;
            }
        }
        match delta.get("tool_calls") {
            None | Some(Value::Null) => {}
            Some(Value::Array(fragments)) => {
                for fragment in fragments {
                    self.apply_tool_fragment(fragment, emit)?;
                }
                if !fragments.is_empty() {
                    held = true;
                }
            }
            Some(_) => {
                return Err(Error::malformed(
                    "stream delta `tool_calls` was present but not an array",
                ));
            }
        }
        Ok(held)
    }

    // A transition delta can finish a ThinkChunk and start a TextChunk.
    // Later answer deltas can be plain strings again.
    // https://docs.mistral.ai/inference/conversations/reasoning
    fn mistral_chunk(
        &mut self,
        chunk: MistralChunk,
        emit: &impl Fn(StreamEvent),
    ) -> Result<bool, Error> {
        match chunk {
            MistralChunk::Text { text } => {
                if text.is_empty() {
                    return Ok(false);
                }
                let content = self.content.get_or_insert_default();
                content.push_str(&text);
                self.previews
                    .text(StreamBlockKind::Text, text, content.len(), emit)?;
                Ok(true)
            }
            MistralChunk::Thinking {
                thinking,
                signature,
                closed,
            } => {
                if signature.as_ref().is_some_and(|sig| sig.trim().is_empty()) {
                    return Err(Error::malformed("blank Mistral thinking signature"));
                }
                let text: String = thinking
                    .into_iter()
                    .map(|ThinkingPart::Text { text }| text)
                    .collect();
                let held = !text.is_empty();
                let reasoning = self.reasoning.get_or_insert_default();
                reasoning.push_str(&text);
                self.previews
                    .text(StreamBlockKind::Reasoning, text, reasoning.len(), emit)?;
                if signature.is_some() || closed.is_some() {
                    let Some(Span::Reasoning(_, replay)) = self.previews.order.last_mut() else {
                        return Err(Error::malformed("missing Mistral thinking block"));
                    };
                    let data = replay.get_or_insert_with(|| {
                        Box::new(ProviderReplayData {
                            provider: runvil_providers::Dialect::OpenAi.as_str().into(),
                            format: "mistral_thinking.v1".into(),
                            payload: json!({}),
                        })
                    });
                    if let Some(signature) = signature {
                        if !data.payload["signature"].is_null() {
                            return Err(Error::malformed("duplicate Mistral thinking signature"));
                        }
                        data.payload["signature"] = Value::String(signature);
                    }
                    if let Some(closed) = closed {
                        data.payload["closed"] = Value::Bool(closed);
                        if closed {
                            self.previews.close_text(emit);
                        }
                    }
                }
                Ok(held)
            }
        }
    }

    /// Merges one tool-call fragment into its index-keyed buffer.
    fn apply_tool_fragment(
        &mut self,
        fragment: &Value,
        emit: &impl Fn(StreamEvent),
    ) -> Result<(), Error> {
        let Some(index) = fragment.get("index").and_then(Value::as_u64) else {
            return Err(Error::malformed(
                "stream tool-call fragment had no integer index",
            ));
        };
        if let Some(kind) = fragment.get("type")
            && !kind.is_null()
            && kind != "function"
        {
            return Err(Error::malformed("stream tool call must be a function"));
        }
        let parts = self.tool_calls.entry(index).or_default();
        match fragment.get("id") {
            None | Some(Value::Null) => {}
            Some(Value::String(id)) => parts.id.push_str(id),
            Some(_) => {
                return Err(Error::malformed(
                    "stream tool-call fragment `id` was not a string",
                ));
            }
        }
        if let Some((field, piece)) = SignatureField::read(fragment)? {
            let (previous, signature) = parts
                .thought_signature
                .get_or_insert_with(|| (field, String::new()));
            if *previous != field {
                return Err(Error::malformed(
                    "tool call changed thought_signature field during streaming",
                ));
            }
            signature.push_str(piece);
        }
        let function = match fragment.get("function") {
            None | Some(Value::Null) => &Value::Null,
            Some(function @ Value::Object(_)) => function,
            Some(_) => {
                return Err(Error::malformed(
                    "stream tool-call fragment `function` was not an object",
                ));
            }
        };
        for (key, slot) in [
            ("name", &mut parts.name),
            ("arguments", &mut parts.arguments),
        ] {
            match function.get(key) {
                None | Some(Value::Null) => {}
                Some(Value::String(piece)) => {
                    slot.push_str(piece);
                    if key == "arguments"
                        && !piece.is_empty()
                        && let Some(at) = parts.at
                    {
                        emit(argument_preview(at, piece));
                    }
                }
                Some(_) => {
                    return Err(Error::malformed(format!(
                        "stream tool-call fragment `{key}` was not a string"
                    )));
                }
            }
        }
        // A parallel stream can introduce a later call first. Wait for
        // the missing index so previews and the final batch agree.
        while let Some(parts) = self.tool_calls.get_mut(&self.next_call) {
            let at = self
                .previews
                .start(Span::Call, StreamBlockKind::ToolCall, emit)?;
            parts.at = Some(at);
            self.next_call += 1;
            if !parts.arguments.is_empty() {
                emit(argument_preview(at, &parts.arguments));
            }
        }
        Ok(())
    }

    /// Builds the [`InferenceResponse`] with validated output and any
    /// available measurements. `request_body` is the body the
    /// transport sent. Its model labels the completion. The provider's name
    /// stays separate in `reported_model`. Both bodies are captured in the
    /// [`RawProviderExchange`].
    /// `client_timing` is what the transport measured on its own clock.
    ///
    /// # Errors
    /// Returns an [`Error`] with code `MalformedResponse` when a
    /// tool-call batch was cut short by a `length` or `content_filter`
    /// finish (partial arguments must not execute), the normalizer's own
    /// errors (`EmptyReply` for a turn with neither non-empty tool calls nor
    /// non-empty text), and the refusal of a batch that repeats a call id,
    /// reported as a `MalformedResponse`.
    fn finish(
        mut self,
        request_body: Value,
        client_timing: Option<ClientTimings>,
    ) -> Result<InferenceResponse, Error> {
        let order = std::mem::take(&mut self.previews.order);
        let chunked_content = self.chunked_content;
        let reported_model = self.reported_model.take();
        let mut response_body = self.into_body();
        let metadata = response_metadata(&response_body);
        let model = match request_body.get("model") {
            Some(Value::String(model)) => model.clone(),
            _ => metadata.model,
        };
        let mut completion = normalize(&response_body, model, order)?;
        completion.reported_model = reported_model;
        if chunked_content {
            // The normalizer works with flat strings. Restore native chunks
            // in the captured exchange, including any closing signature.
            let message = &mut response_body["choices"][0]["message"];
            if let Some(fields) = message.as_object_mut() {
                fields.remove("reasoning_content");
            }
            message["content"] = completion.output()[0]
                .blocks
                .iter()
                .filter_map(|block| match &block.kind {
                    BlockContent::Text { text, .. } => Some(json!({"type":"text","text":text})),
                    BlockContent::Reasoning { text: Some(text) } => {
                        let mut chunk = block
                            .replay
                            .as_ref()
                            .map_or_else(|| json!({}), |data| data.payload.clone());
                        chunk["type"] = json!("thinking");
                        chunk["thinking"] = json!([{"type":"text","text":text}]);
                        Some(chunk)
                    }
                    _ => None,
                })
                .collect();
        }
        let measured = metadata.usage.is_some()
            || metadata.llama.is_some()
            || metadata.vllm.is_some()
            || client_timing.is_some();
        let metrics = InferenceMetrics::new()
            .with_usage(metadata.usage)
            .with_llama(metadata.llama)
            .with_vllm(metadata.vllm)
            .with_client(client_timing);
        completion = completion.with_metadata_diagnostics(metadata.diagnostics);
        if measured {
            completion = completion.with_metrics(metrics);
        }
        Ok(completion.with_raw(RawProviderExchange::new(request_body, response_body)))
    }

    /// Reassembles the accumulation into the buffered chat-completion body
    /// shape, ready for the strict turn normalizer and the lenient metadata
    /// parser.
    fn into_body(self) -> Value {
        let mut message = Map::new();
        message.insert("role".to_owned(), Value::String("assistant".to_owned()));
        message.insert("content".to_owned(), Value::from(self.content));
        if let Some(refusal) = self.refusal {
            message.insert("refusal".to_owned(), Value::String(refusal));
        }
        if let Some(reasoning) = self.reasoning.filter(|text| !text.is_empty()) {
            message.insert("reasoning_content".to_owned(), Value::String(reasoning));
        }
        if !self.tool_calls.is_empty() {
            let calls: Vec<Value> = self
                .tool_calls
                .into_values()
                .map(|parts| {
                    let mut call = json!({
                        "id": parts.id,
                        "type": "function",
                        "function": { "name": parts.name, "arguments": parts.arguments },
                    });
                    if let Some((field, signature)) = parts.thought_signature {
                        let target = match field {
                            SignatureField::Flat => &mut call,
                            SignatureField::Google => &mut call["extra_content"]["google"],
                        };
                        target["thought_signature"] = Value::String(signature);
                    }
                    call
                })
                .collect();
            message.insert("tool_calls".to_owned(), Value::Array(calls));
        }
        let mut choice = Map::new();
        choice.insert("index".to_owned(), Value::from(0));
        choice.insert("message".to_owned(), Value::Object(message));
        if let Some(reason) = self.finish_reason {
            choice.insert("finish_reason".to_owned(), Value::String(reason));
        }
        let mut body = self.sections;
        body.insert(
            "choices".to_owned(),
            Value::Array(vec![Value::Object(choice)]),
        );
        Value::Object(body)
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum MistralChunk {
    Text {
        text: String,
    },
    Thinking {
        thinking: Vec<ThinkingPart>,
        signature: Option<String>,
        closed: Option<bool>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ThinkingPart {
    Text { text: String },
}

/// Appends a string fragment under `key` from `delta` into `slot`,
/// returning the fragment when one was present.
///
/// Absent and JSON-null are no fragment; a present non-string is a
/// malformed shape named after `key`.
fn append_string_fragment(
    delta: &mut Map<String, Value>,
    key: &str,
    slot: &mut Option<String>,
) -> Result<Option<String>, Error> {
    match delta.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            slot.get_or_insert_with(String::new).push_str(&text);
            Ok(Some(text))
        }
        Some(_) => Err(Error::malformed(format!(
            "stream delta `{key}` was present but not a string"
        ))),
    }
}

#[cfg(test)]
#[path = "stream-tests.rs"]
mod tests;
