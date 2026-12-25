//! Validated model output and the exchange that extends its conversation.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::{Map, Value};

use crate::error::{Error, make_invalid_parts_error};
use crate::message::nonblank;
use crate::{Block, BlockKind, CallMetrics, Executor, Message, Role, ToolResult, Usage};

#[cfg(test)]
#[path = "reply-tests.rs"]
mod tests;

/// A tool call with parsed arguments. Signatures belong to the enclosing block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    /// The id the model assigned to this call, echoed back with its result.
    #[serde(deserialize_with = "nonblank")]
    pub id: String,
    /// The name of the tool to invoke.
    #[serde(deserialize_with = "nonblank")]
    pub name: String,
    /// The parsed arguments for the call, as a JSON object.
    pub arguments: Map<String, Value>,
    /// Who executes the call.
    pub executor: Executor,
}

impl ToolCall {
    /// Builds a client tool call from its id, tool name, and arguments.
    ///
    /// `arguments` is the parsed argument payload, already decoded from
    /// JSON text.
    ///
    /// # Errors
    /// Returns an [`Error`] with code `InvalidParts` when `id` or `name` is
    /// blank or `arguments` is not a JSON object. It is not retryable: the
    /// same parts fail the same way.
    pub fn from_parts(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
    ) -> Result<ToolCall, Error> {
        let Value::Object(arguments) = arguments else {
            return Err(make_invalid_parts_error(
                "tool call arguments were not a JSON object",
            ));
        };
        let call = Self {
            id: id.into(),
            name: name.into(),
            arguments,
            executor: Executor::Client,
        };
        call.validate()?;
        Ok(call)
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.id.trim().is_empty() {
            return Err(make_invalid_parts_error("tool call id was blank"));
        }
        if self.name.trim().is_empty() {
            return Err(make_invalid_parts_error("tool call name was blank"));
        }
        Ok(())
    }

    /// Sets the party that executes this call.
    #[must_use]
    pub fn with_executor(mut self, executor: Executor) -> Self {
        self.executor = executor;
        self
    }

    /// Returns the id the model assigned to this call.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the name of the tool to invoke.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns a borrowed view of the call's arguments.
    ///
    /// The [`ToolArguments`] view gives the arguments as canonical JSON text,
    /// says whether a key is present, and lists the argument names.
    #[must_use]
    pub fn arguments(&self) -> ToolArguments<'_> {
        ToolArguments {
            map: &self.arguments,
        }
    }
}

/// A borrowed, read-only view of one [`ToolCall`]'s arguments.
///
/// The arguments are always a JSON object: decoding and
/// [`ToolCall::from_parts`] both reject any other value.
#[derive(Debug, Clone, Copy)]
pub struct ToolArguments<'a> {
    map: &'a Map<String, Value>,
}

impl ToolArguments<'_> {
    /// Returns the arguments object serialized as canonical JSON text.
    #[must_use]
    pub fn to_json_string(&self) -> String {
        // A map built from a `Value` tree always serializes, so the fallback
        // arm is unreachable. `unwrap_or_default` is still wrong here: it
        // would publish an empty arguments string, which a tool cannot parse.
        serde_json::to_string(self.map).unwrap_or_else(|_| "{}".to_owned())
    }

    /// Returns whether the arguments object is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Returns whether the arguments object has a top-level key named `key`.
    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    /// Returns the top-level argument names of the arguments object.
    pub fn names(&self) -> ArgumentNames<'_> {
        ArgumentNames {
            keys: self.map.keys(),
        }
    }
}

/// Yields the top-level argument names of one [`ToolCall`]'s arguments.
///
/// [`ToolArguments::names`] returns it.
#[derive(Debug, Clone)]
#[must_use = "an iterator does nothing until it is consumed"]
pub struct ArgumentNames<'a> {
    /// The object's keys.
    keys: serde_json::map::Keys<'a>,
}

impl<'a> Iterator for ArgumentNames<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        self.keys.next().map(String::as_str)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.keys.size_hint()
    }
}

/// Why the provider ended this turn. Only normal stops and explicit tool
/// stops establish that a client call batch is complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model stopped normally, possibly after emitting calls.
    Stop,
    /// The model requested tools.
    ToolCalls,
    /// Output reached a token limit.
    Length,
    /// A content filter interrupted the reply.
    ContentFilter,
    /// A provider-specific ending without a neutral interpretation.
    Unknown(String),
}

impl StopReason {
    /// Returns the normalized label or the provider's unknown label.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Stop => "stop",
            Self::ToolCalls => "tool_calls",
            Self::Length => "length",
            Self::ContentFilter => "content_filter",
            Self::Unknown(value) => value,
        }
    }
}

/// The raw JSON request and response of one model call, kept for debug
/// capture.
///
/// [`InferenceResponse::with_raw`] attaches it locally. Wire responses omit it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawExchange {
    /// The request as it left for the backend.
    pub request: Value,
    /// The response as the client captured it.
    pub response: Value,
}

impl RawExchange {
    /// Creates a raw exchange from the request that was sent and the
    /// response that was read. It accepts any two JSON values and stores
    /// them as given.
    #[must_use]
    pub fn new(request: Value, response: Value) -> RawExchange {
        RawExchange { request, response }
    }

    /// Returns the request as it left for the backend.
    #[must_use]
    pub fn request(&self) -> &Value {
        &self.request
    }

    /// Returns the response as the backend returned it.
    #[must_use]
    pub fn response(&self) -> &Value {
        &self.response
    }
}

/// A validated turn. The ordered output is the sole source of the text,
/// reasoning, and pending-call views. Only usage crosses the wire from the
/// local metadata. A journal can store [`Self::output`], [`Self::model`],
/// [`Self::stop_reason`] and the local fields, then restore with [`Self::new`].
#[derive(Debug, Clone, PartialEq)]
pub struct InferenceResponse {
    model: String,
    output: Vec<Message>,
    stop_reason: StopReason,
    /// Usage, backend measurements and local timings.
    pub metrics: Option<CallMetrics>,
    /// Diagnostic warnings collected while normalizing metadata.
    pub metadata_diagnostics: Vec<String>,
    /// Raw request and response JSON bodies when captured.
    pub raw: Option<RawExchange>,
}

impl Serialize for InferenceResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            model: &'a str,
            output: &'a [Message],
            stop_reason: &'a StopReason,
            #[serde(skip_serializing_if = "Option::is_none")]
            usage: Option<&'a Usage>,
        }
        Wire {
            model: self.model(),
            output: self.output(),
            stop_reason: self.stop_reason(),
            usage: self.usage(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for InferenceResponse {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            model: String,
            output: Vec<Message>,
            stop_reason: StopReason,
            usage: Option<Usage>,
        }
        let wire = Wire::deserialize(de)?;
        let mut reply =
            Self::new(wire.model, wire.output, wire.stop_reason).map_err(de::Error::custom)?;
        reply.metrics = wire
            .usage
            .map(|usage| CallMetrics::new().with_usage(Some(usage)));
        Ok(reply)
    }
}

impl InferenceResponse {
    /// Checks every output item before making any calls available.
    ///
    /// # Errors
    /// Rejects a blank model, empty output, invalid assistant blocks, duplicate
    /// ids, interrupted call batches, and a tool stop without calls.
    pub fn new(
        model: impl Into<String>,
        output: Vec<Message>,
        stop_reason: StopReason,
    ) -> Result<Self, Error> {
        let model = model.into();
        validate_model(&model)?;
        if output.is_empty() {
            return Err(Error::empty_reply(false));
        }
        let mut seen = HashMap::new();
        for message in &output {
            if message.role != Role::Assistant {
                return Err(make_invalid_parts_error(
                    "model output requires assistant messages",
                ));
            }
            message.validate()?;
            for call in message.tool_calls() {
                let position = seen.len() + 1;
                match seen.entry(call.id()) {
                    Entry::Occupied(entry) => {
                        return Err(make_invalid_parts_error(format!(
                            "duplicate tool call id at call {position} (matches call {}) within one turn",
                            entry.get()
                        )));
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(position);
                    }
                }
            }
        }
        if stop_reason == StopReason::ToolCalls && seen.is_empty() {
            return Err(Error::empty_reply(false));
        }
        if !seen.is_empty() && !matches!(stop_reason, StopReason::Stop | StopReason::ToolCalls) {
            return Err(make_invalid_parts_error(
                "tool calls require a normal stop or a tool stop",
            ));
        }
        Ok(Self {
            model,
            output,
            stop_reason,
            metrics: None,
            metadata_diagnostics: Vec::new(),
            raw: None,
        })
    }

    /// Constructs a normally stopped text reply.
    ///
    /// # Errors
    /// Rejects an invalid model name.
    pub fn text(model: impl Into<String>, text: impl Into<String>) -> Result<Self, Error> {
        Self::new(model, vec![Message::assistant(text)], StopReason::Stop)
    }

    /// Constructs a tool-only turn.
    ///
    /// # Errors
    /// Rejects an empty batch and violations of [`Self::new`].
    pub fn tool_calls(model: impl Into<String>, calls: Vec<ToolCall>) -> Result<Self, Error> {
        if calls.is_empty() {
            return Err(Error::empty_reply(false));
        }
        let blocks = calls.into_iter().map(Block::tool_call).collect();
        Self::new(
            model,
            vec![Message::new(Role::Assistant, blocks)],
            StopReason::ToolCalls,
        )
    }

    /// Original output items in provider order, including replay data.
    #[must_use]
    pub fn output(&self) -> &[Message] {
        &self.output
    }

    /// Why this turn ended.
    #[must_use]
    pub fn stop_reason(&self) -> &StopReason {
        &self.stop_reason
    }

    /// Joins all visible text in order, excluding reasoning.
    #[must_use]
    pub fn visible_text(&self) -> String {
        self.output.iter().map(Message::visible_text).collect()
    }

    /// Joins reasoning text separately. A signed empty string stays `Some("")`.
    #[must_use]
    pub fn reasoning_content(&self) -> Option<String> {
        let mut text = None;
        for block in self.output.iter().flat_map(|item| &item.blocks) {
            if let BlockKind::Reasoning { text: Some(piece) } = &block.kind {
                text.get_or_insert_with(String::new).push_str(piece);
            }
        }
        text
    }

    /// Client calls in provider order. The caller decides which to authorize.
    #[must_use]
    pub fn pending_calls(&self) -> Vec<&ToolCall> {
        self.output
            .iter()
            .flat_map(Message::tool_calls)
            .filter(|call| call.executor == Executor::Client)
            .collect()
    }

    /// Appends one result message per pending call after the original output.
    /// Results may arrive in any order. The returned messages are ready to
    /// extend history in one operation.
    ///
    /// # Errors
    /// Rejects malformed, duplicate, missing, and unrequested results,
    /// including answers to provider-executed calls.
    pub fn exchange(&self, results: Vec<ToolResult>) -> Result<Vec<Message>, Error> {
        let mut by_id = HashMap::with_capacity(results.len());
        for result in results {
            result.validate()?;
            if by_id.insert(result.call_id.clone(), result).is_some() {
                return Err(make_invalid_parts_error("duplicate tool result"));
            }
        }
        let mut messages = self.output.clone();
        for call in self.pending_calls() {
            let result = by_id
                .remove(call.id())
                .ok_or_else(|| make_invalid_parts_error("missing result for a client tool call"))?;
            messages.push(Message::tool_result(result));
        }
        if !by_id.is_empty() {
            return Err(make_invalid_parts_error("unexpected tool result"));
        }
        Ok(messages)
    }

    /// Attaches measurements, including token usage.
    #[must_use]
    pub fn with_metrics(mut self, metrics: CallMetrics) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Returns the completion with `raw` set to the request and response
    /// that debug capture records.
    ///
    /// Only a caller that has the request and response attaches them.
    /// Debug capture runs only when the application turns it on.
    #[must_use]
    pub fn with_raw(mut self, raw: RawExchange) -> Self {
        self.raw = Some(raw);
        self
    }

    /// Returns the completion with `diagnostics` as its metadata
    /// diagnostics, replacing any it held.
    ///
    /// Each diagnostic is one line about a metadata section of the response
    /// that was present but malformed.
    #[must_use]
    pub fn with_metadata_diagnostics(mut self, diagnostics: Vec<String>) -> Self {
        self.metadata_diagnostics = diagnostics;
        self
    }

    /// Returns the completion with `model` as the name of the model that
    /// served it, replacing the name it held.
    ///
    /// A caller that routed the round to a model labels the completion with
    /// that model's name. The round's reply and thinking events and its
    /// answer record report this name.
    ///
    /// # Errors
    /// Rejects a blank name or one containing control characters.
    pub fn with_model(mut self, model: impl Into<String>) -> Result<Self, Error> {
        let model = model.into();
        validate_model(&model)?;
        self.model = model;
        Ok(self)
    }

    /// Token accounting shared with the wire response.
    #[must_use]
    pub fn usage(&self) -> Option<&Usage> {
        self.metrics.as_ref()?.usage.as_ref()
    }

    /// Returns one line for each metadata section of the response that was
    /// present but malformed and so was treated as absent. The list is
    /// empty for a well-formed response.
    #[must_use]
    pub fn metadata_diagnostics(&self) -> &[String] {
        &self.metadata_diagnostics
    }

    /// Returns the name of the model that served the call.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns what the call measured, or `None` when nothing reported. It
    /// covers token usage, llama.cpp's `timings`, vLLM's `metrics`, and the
    /// timing the client measured on its own clock. Each section is present
    /// only when its source reported it.
    #[must_use]
    pub fn metrics(&self) -> Option<&CallMetrics> {
        self.metrics.as_ref()
    }

    /// Returns the raw request and response the caller attached for debug
    /// capture, if it attached them.
    #[must_use]
    pub fn raw(&self) -> Option<&RawExchange> {
        self.raw.as_ref()
    }
}

fn validate_model(model: &str) -> Result<(), Error> {
    if model.trim().is_empty() || model.chars().any(char::is_control) {
        return Err(make_invalid_parts_error(
            "expected a non-blank model name without control characters",
        ));
    }
    Ok(())
}
