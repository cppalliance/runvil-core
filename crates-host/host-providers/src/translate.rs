//! Portable turn boundary and bounded native stream driver.

use crate::sse::{SseEvent, SseReader};
use crate::{Dialect, Endpoint, anthropic, gemini, openai, replay};
use crate::{responses, responses_reply};
use std::sync::Arc;

use runvil_context::{
    InferenceRequest, InferenceResponse, SharedItem, validate_history, validate_tool_offers,
};
use runvil_types::{
    BlockContent, Error, ErrorCode, ErrorFact, InferenceMetrics, InferenceOptions,
    InferenceStopReason, MessageBlock, MessageRole, ModelDescriptor, ModelId, StreamBlockKind,
    StreamBlockPosition, StreamDelta, StreamEvent, ThinkingRequest, TokenUsage, ToolOffer,
    classify_http_failure, escape_controls, is_active_effort_name,
};
use serde_json::Value;

pub(crate) const CACHE_CHECKPOINT_MIN_BYTES: usize = 4096;

impl Endpoint {
    /// Records required wire defaults for selection and input planning.
    /// Apply after overlaying deployment facts on the built-in profile.
    pub fn apply_transport_defaults(&self, info: &mut ModelDescriptor) {
        match self.dialect() {
            Dialect::Anthropic => {
                info.controls.default_max_tokens = Some(anthropic::default_max_tokens(info));
            }
            Dialect::OpenAi | Dialect::OpenAiResponses => {
                openai::apply_defaults(&self.provider().name, info);
            }
            Dialect::Gemini => {}
        }
    }

    /// Resolves and encodes a streaming request for this exact deployment.
    /// A verified template receives a boolean only for an explicit selection.
    /// Omission leaves the template's own default in effect.
    ///
    /// # Errors
    /// Rejects inconsistent profiles as in [`Self::validate_model_info`],
    /// changed or unsupported selections as in [`InferenceRequest::resolve_for`],
    /// and unrepresentable history as in [`encode_for_provider`].
    pub fn encode_request(
        &self,
        info: &ModelDescriptor,
        request: InferenceRequest,
    ) -> Result<Value, Error> {
        self.validate_model_info(info)?;
        // Callers can supply a raw snapshot without a Messages output cap.
        // Resolve budgets and shared input limits against the cap we will send.
        let mut bounded;
        let info = if self.needs_anthropic_default(info, request.options()) {
            bounded = info.clone();
            self.apply_transport_defaults(&mut bounded);
            &bounded
        } else {
            info
        };
        let request = request.resolve_for(info)?;
        encode_parts(
            &self.provider().name,
            self.dialect(),
            request.model(),
            request.messages(),
            request.tools(),
            request.options(),
            Some(info),
            Some(self),
        )
    }

    /// Like [`Self::encode_request`], reusing `info` via [`Arc::clone`] when
    /// freezing an unresolved request.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::encode_request`].
    pub fn encode_request_shared(
        &self,
        info: &Arc<ModelDescriptor>,
        request: InferenceRequest,
    ) -> Result<Value, Error> {
        inspect(|out| self.encode_request_shared_into(info, request, out))
    }

    /// Append a prepared request directly to the transport's buffer.
    ///
    /// # Errors
    /// As for [`Self::encode_request`]. Discard any partial bytes on failure.
    pub fn encode_request_shared_into(
        &self,
        info: &Arc<ModelDescriptor>,
        request: InferenceRequest,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        self.validate_model_info(info)?;
        let bounded_arc;
        let info = if self.needs_anthropic_default(info, request.options()) {
            let mut bounded = (**info).clone();
            self.apply_transport_defaults(&mut bounded);
            bounded_arc = Arc::new(bounded);
            &bounded_arc
        } else {
            info
        };
        let request = request.resolve_for_shared(info)?;
        write_parts(
            &self.provider().name,
            self.dialect(),
            request.model(),
            request.messages(),
            request.tools(),
            request.options(),
            Some(info.as_ref()),
            Some(self),
            out,
        )
    }

    /// Validates `messages` and `tools`, resolves options, and encodes borrowed
    /// request parts for this deployment without constructing an owned
    /// [`InferenceRequest`].
    ///
    /// # Errors
    /// Rejects invalid history or tool definitions, inconsistent profiles,
    /// mismatched models, unsupported inputs or options, and unrepresentable replay
    /// payloads.
    pub fn encode_parts(
        &self,
        info: &ModelDescriptor,
        model_id: &ModelId,
        messages: &[SharedItem],
        tools: &[ToolOffer],
        options: &InferenceOptions,
    ) -> Result<Value, Error> {
        inspect(|out| self.encode_parts_into(info, model_id, messages, tools, options, out))
    }

    /// Append a borrowed conversation to the transport's request buffer.
    ///
    /// # Errors
    /// As for [`Self::encode_parts`]. A refusal from [`InferenceRequest::resolve_parts`]
    /// leaves the buffer untouched. Discard partial bytes if encoding fails.
    pub fn encode_parts_into(
        &self,
        info: &ModelDescriptor,
        model_id: &ModelId,
        messages: &[SharedItem],
        tools: &[ToolOffer],
        options: &InferenceOptions,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        validate_history(messages)?;
        validate_tool_offers(tools)?;
        self.validate_model_info(info)?;
        let mut bounded;
        let info = if self.needs_anthropic_default(info, options) {
            bounded = info.clone();
            self.apply_transport_defaults(&mut bounded);
            &bounded
        } else {
            info
        };
        let effective = InferenceRequest::resolve_parts(info, model_id, messages, tools, options)?;
        write_parts(
            &self.provider().name,
            self.dialect(),
            model_id,
            messages,
            tools,
            &effective,
            Some(info),
            Some(self),
            out,
        )
    }

    fn needs_anthropic_default(&self, info: &ModelDescriptor, options: &InferenceOptions) -> bool {
        self.dialect() == Dialect::Anthropic
            && options.max_tokens.is_none()
            && info.controls.default_max_tokens != Some(anthropic::default_max_tokens(info))
    }
}

/// Builds a streaming provider request. Gemini selects streaming in its URL.
/// Chat Completions uses the compatible `max_tokens` field and rejects
/// provider-specific reasoning settings. Use [`encode_for_provider`] for
/// first-party OpenAI and other named deployments.
///
/// ```text
/// use runvil_host::client::Dialect;
/// use runvil_host::providers::encode_request;
/// use runvil_context::{InferenceRequest, SharedItem};
/// use runvil_types::{Error, InferenceOptions, ModelId};
///
/// let request = InferenceRequest::new(
///     ModelId::new("openai", "gpt-4o")?,
///     vec![SharedItem::system("Be brief."), SharedItem::user("What is a byte?")],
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
    let options = request.options();
    if dialect == Dialect::Gemini
        && options.thinking == Some(ThinkingRequest::Enabled)
        && options.effort.is_none()
        && options.thinking_budget.is_none()
    {
        return Err(Error::setup(
            "unknown_capability",
            "Gemini thinking on requires a resolved provider default, level or budget",
        ));
    }
    encode_for_provider("", dialect, request)
}

/// Encodes a streaming request after [`InferenceRequest::resolve_for`].
/// Pass the endpoint's canonical provider slug, independent of the model's
/// local server name. Only `openai` uses `max_completion_tokens`.
/// This function uses pinned reasoning defaults. Use [`Endpoint::encode_request`]
/// for verified deployment facts and template switches.
///
/// # Errors
/// Rejects unresolved selections, controls the endpoint cannot express,
/// and invalid history or private replay data as in [`encode_request`].
pub fn encode_for_provider(
    provider: &str,
    dialect: Dialect,
    request: &InferenceRequest,
) -> Result<Value, Error> {
    encode(provider, dialect, request, None, None)
}

fn encode(
    provider: &str,
    dialect: Dialect,
    request: &InferenceRequest,
    deployment: Option<&ModelDescriptor>,
    endpoint: Option<&Endpoint>,
) -> Result<Value, Error> {
    encode_parts(
        provider,
        dialect,
        request.model(),
        request.messages(),
        request.tools(),
        request.options(),
        deployment,
        endpoint,
    )
}

fn inspect(write: impl FnOnce(&mut Vec<u8>) -> Result<(), Error>) -> Result<Value, Error> {
    let mut bytes = Vec::new();
    write(&mut bytes)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| Error::invalid_request("invalid request JSON").with_cause(&e))
}

fn encode_parts(
    provider: &str,
    dialect: Dialect,
    model_id: &ModelId,
    messages: &[SharedItem],
    tools: &[ToolOffer],
    options: &InferenceOptions,
    deployment: Option<&ModelDescriptor>,
    endpoint: Option<&Endpoint>,
) -> Result<Value, Error> {
    inspect(|out| {
        write_parts(
            provider, dialect, model_id, messages, tools, options, deployment, endpoint, out,
        )
    })
}

fn write_parts(
    provider: &str,
    dialect: Dialect,
    model_id: &ModelId,
    messages: &[SharedItem],
    tools: &[ToolOffer],
    options: &InferenceOptions,
    deployment: Option<&ModelDescriptor>,
    endpoint: Option<&Endpoint>,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    if options
        .effort
        .as_ref()
        .is_some_and(|level| !is_active_effort_name(level.as_str()))
        || (options.thinking.is_none()
            && (options.effort.is_some() || options.thinking_budget.is_some()))
    {
        return Err(Error::setup(
            "invalid_value",
            "resolve the reasoning selection against the deployment before encoding",
        ));
    }
    if options.thinking_budget.is_some() && options.thinking != Some(ThinkingRequest::Enabled) {
        return Err(Error::setup(
            "conflicting_settings",
            "a manual thinking budget requires thinking enabled",
        ));
    }
    if dialect != Dialect::OpenAiResponses {
        for item in messages {
            if item.replay.is_some() {
                return Err(Error::invalid_request("unsupported message replay format"));
            }
            for block in &item.blocks {
                replay::validate(dialect, item.role, block)?;
            }
        }
    }
    match dialect {
        Dialect::Anthropic => anthropic::request(model_id, messages, tools, options, out),
        Dialect::Gemini => gemini::request(messages, tools, options, out),
        Dialect::OpenAi => openai::request(
            provider, model_id, messages, tools, options, deployment, out,
        ),
        Dialect::OpenAiResponses => responses::request(
            model_id,
            messages,
            tools,
            options,
            provider,
            deployment,
            endpoint.map(responses::Origin::new).as_ref(),
            out,
        ),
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

/// Decodes a buffered response. `model` labels the reply. A provider-supplied
/// name is recorded separately in `reported_model`. Use [`Endpoint::decode_reply`]
/// to retain Responses replay ownership.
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
    if !matches!(stream.decoder, Decoder::Responses(_)) {
        check_error(body)?;
    }
    match &mut stream.decoder {
        Decoder::Anthropic(state) => state.buffered(body, &mut stream.turn)?,
        Decoder::Gemini(state) => state.event(body, &mut stream.turn, &mut Vec::new())?,
        Decoder::Responses(_) => return responses_reply::decode(model, None, body),
    }
    stream.finish()
}

#[derive(Debug)]
enum Decoder {
    Responses(Box<responses_reply::Decoder>),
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

impl Endpoint {
    /// Decode a buffered reply bound to this endpoint for subsequent replay.
    ///
    /// # Errors
    /// Rejects invalid replies and unsupported dialects.
    pub fn decode_reply(&self, model: &str, body: &Value) -> Result<InferenceResponse, Error> {
        if self.dialect() == Dialect::OpenAiResponses {
            return responses_reply::decode(model, Some(&responses::Origin::new(self)), body);
        }
        decode_reply(self.dialect(), model, body)
    }
}

impl NativeStream {
    /// Start a decoder that preserves endpoint ownership for replay.
    ///
    /// # Errors
    /// Rejects invalid model names and Chat Completions.
    pub fn for_endpoint(endpoint: &Endpoint, model: &str) -> Result<Self, Error> {
        let mut stream = Self::new(endpoint.dialect(), model)?;
        if let Decoder::Responses(state) = &mut stream.decoder {
            state.origin = Some(responses::Origin::new(endpoint));
        }
        Ok(stream)
    }
    /// Starts a native decoder without endpoint ownership.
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
            Dialect::OpenAiResponses => Decoder::Responses(Box::default()),
            Dialect::OpenAi => {
                return Err(Error::invalid_request("expected a native stream dialect"));
            }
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
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<StreamEvent>, Error> {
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

    fn read(&mut self, events: Vec<SseEvent>) -> Result<Vec<StreamEvent>, Error> {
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
            if !matches!(self.decoder, Decoder::Responses(_)) {
                check_error(&data)?;
                if event.name.as_deref() == Some("error") {
                    return Err(provider_error(&data));
                }
            }
            match &mut self.decoder {
                Decoder::Anthropic(state) => {
                    state.event(event.name.as_deref(), &data, &mut self.turn, &mut previews)?;
                }
                Decoder::Gemini(state) => state.event(&data, &mut self.turn, &mut previews)?,
                Decoder::Responses(state) => {
                    if let Some(name) = event.name.as_deref()
                        && name != "message"
                        && Some(name) != data["type"].as_str()
                    {
                        return Err(Error::malformed("Responses event type mismatch"));
                    }
                    state.event(&self.model, &data, &mut previews)?;
                }
            }
        }
        Ok(previews)
    }

    /// Whether a provider completion signal or failure has arrived.
    /// A completion signal can precede later events such as Gemini token counts.
    /// Keep passing bytes to [`Self::push`] until the response body ends or a
    /// read or decode fails. Call [`Self::finish`] at the end of the body.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.failed.is_some()
            || self.turn.stop.is_some()
            || matches!(&self.decoder,Decoder::Responses(state) if state.reply.is_some())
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
        if let Decoder::Responses(state) = self.decoder {
            return state
                .reply
                .ok_or_else(|| Error::malformed("Responses stream ended before terminal event"));
        }
        let stop = self.turn.stop.ok_or_else(|| {
            Error::malformed("native stream ended before the provider terminal event")
        })?;
        if self.turn.blocks.is_empty() {
            return Err(if stop == InferenceStopReason::ContentFilter {
                Error::phrased(ErrorCode::Refused)
            } else {
                // A normal empty stop can finish a round after a tool result.
                // Only the conversation owner knows whether a tool ran.
                Error::empty_reply_for(false, Some(stop.as_str()))
            });
        }
        if self
            .turn
            .blocks
            .iter()
            .any(|block| matches!(block.kind, BlockContent::ToolCall(_)))
            && matches!(
                stop,
                InferenceStopReason::Length | InferenceStopReason::ContentFilter
            )
        {
            let mut error = Error::malformed(format!(
                "tool-call batch truncated by finish_reason {:?}: partial arguments must not execute",
                stop.as_str()
            ));
            error
                .facts
                .insert(ErrorFact::FinishReason, Value::from(stop.as_str()));
            return Err(error);
        }
        let output = vec![SharedItem::new(MessageRole::Assistant, self.turn.blocks)];
        let mut response = InferenceResponse::new(self.model, output, stop)
            .map_err(|e| Error::malformed(e.message))?;
        response.reported_model = self.turn.reported_model;
        if let Some(usage) = self.turn.usage {
            response = response.with_metrics(InferenceMetrics::new().with_usage(Some(usage)));
        }
        Ok(response)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Turn {
    pub(crate) blocks: Vec<MessageBlock>,
    pub(crate) stop: Option<InferenceStopReason>,
    pub(crate) reported_model: Option<String>,
    usage: Option<TokenUsage>,
}

impl Turn {
    pub(crate) fn start_block(
        &mut self,
        dialect: Dialect,
        block: MessageBlock,
        events: &mut Vec<StreamEvent>,
    ) -> Result<StreamBlockPosition, Error> {
        replay::validate(dialect, MessageRole::Assistant, &block)
            .map_err(|e| Error::malformed(e.message))?;
        let at = index(self.blocks.len())?;
        let kind = match &block.kind {
            BlockContent::Text { .. } => StreamBlockKind::Text,
            BlockContent::Image(_) => StreamBlockKind::Image,
            BlockContent::Document(_) => StreamBlockKind::Document,
            BlockContent::Reasoning { .. } => StreamBlockKind::Reasoning,
            BlockContent::ToolCall(_) => StreamBlockKind::ToolCall,
            BlockContent::ToolReply(_) => StreamBlockKind::ToolReply,
            BlockContent::Refusal { .. } => StreamBlockKind::Refusal,
            BlockContent::Opaque(_) => StreamBlockKind::Opaque,
        };
        events.push(StreamEvent::BlockStart { at, kind });
        match &block.kind {
            BlockContent::Text { text, .. } | BlockContent::Refusal { text }
                if !text.is_empty() =>
            {
                events.push(StreamEvent::BlockDelta {
                    at,
                    piece: StreamDelta::Text(text.clone()),
                });
            }
            BlockContent::Reasoning { text: Some(text) } if !text.is_empty() => {
                events.push(StreamEvent::BlockDelta {
                    at,
                    piece: StreamDelta::Reasoning(text.clone()),
                });
            }
            _ => {}
        }
        self.blocks.push(block);
        Ok(at)
    }

    pub(crate) fn usage(&mut self, usage: TokenUsage, events: &mut Vec<StreamEvent>) {
        events.push(StreamEvent::Usage(usage.clone()));
        self.usage = Some(usage);
    }
}

/// Later events can omit the model or repeat it on every chunk.
pub(crate) fn capture_model(reported: &mut Option<String>, value: &Value) {
    if let Some(name) = value.as_str()
        && reported.as_deref() != Some(name)
        && !name.trim().is_empty()
    {
        *reported = Some(name.to_owned());
    }
}

pub(crate) fn index(block: usize) -> Result<StreamBlockPosition, Error> {
    Ok(StreamBlockPosition {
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
    if let Some(error) = body.get("error").filter(|value| !value.is_null()) {
        return if error.is_object() {
            Err(provider_error(error))
        } else {
            Err(Error::malformed("expected provider error object"))
        };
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

#[cfg(test)]
#[path = "translate-tests-reasoning.rs"]
mod reasoning_tests;
