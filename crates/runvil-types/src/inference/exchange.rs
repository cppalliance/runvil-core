//! Validated requests and completed model turns.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;

use super::options::{setting_error, validate_tools};
use crate::{
    BlockContent, Error, InferenceMetrics, InferenceOptions, Message, MessageBlock, MessageRole,
    ModelBinding, ModelDescriptor, ModelId, TokenUsage, ToolCall, ToolDescriptor, ToolExecutor,
    ToolOffer, ToolReply, make_invalid_parts_error, make_schema_error, validate_tool_schema,
};

#[cfg(test)]
#[path = "exchange-tests-reply.rs"]
mod reply_tests;
#[cfg(test)]
#[path = "exchange-tests-request.rs"]
mod request_tests;

/// Everything a broker needs for one model turn: the target model, ordered
/// conversation, tools on offer, and settings.
///
/// Use [`Self::prompt`] for a question or [`Self::new`] for a full history.
/// [`Self::resolve_for`] checks the settings against the selected model and
/// locks that choice for later rounds. [`Self::with_messages`] updates the
/// conversation while keeping the same model and settings.
/// [`Self::from_binding`] takes the model and settings from a named
/// [`ModelBinding`]. It locks the choice immediately if the binding includes
/// a catalog entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferenceRequest {
    model: ModelId,
    messages: Vec<Message>,
    tools: Vec<ToolOffer>,
    options: InferenceOptions,
    frozen: Option<Arc<FrozenSelection>>,
}

/// Local continuation guard. Only the effective options cross the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FrozenSelection {
    requested: InferenceOptions,
    info: Arc<ModelDescriptor>,
}

/// Whether the round advertises tools or continues a tool exchange.
/// Pass the full history, including any prefix reused from an earlier round.
#[must_use]
pub fn chat_has_tools<T>(messages: &[Message], tools: &[T]) -> bool {
    !tools.is_empty()
        || messages.iter().any(|message| {
            message.role == MessageRole::Tool || message.tool_calls().next().is_some()
        })
}

impl InferenceRequest {
    /// Asks one question using provider defaults.
    #[must_use]
    pub fn prompt(model: ModelId, text: impl Into<String>) -> Self {
        Self {
            model,
            messages: vec![Message::user(text)],
            tools: Vec::new(),
            options: InferenceOptions::default(),
            frozen: None,
        }
    }

    /// Builds a request from complete conversation history.
    ///
    /// # Errors
    /// Rejects invalid blocks, unpaired calls and results, invalid tool
    /// schemas, and repeated tool definitions.
    pub fn new(
        model: ModelId,
        messages: Vec<Message>,
        tools: Vec<ToolOffer>,
        options: InferenceOptions,
    ) -> Result<Self, Error> {
        validate_history(&messages)?;
        validate_tool_offers(&tools)?;
        Ok(Self {
            model,
            messages,
            tools,
            options,
            frozen: None,
        })
    }

    /// Uses the bound identity and settings and projects just the advertised
    /// name, description and input schema of each tool.
    ///
    /// # Errors
    /// Returns the history and tool errors of [`Self::new`] and the selection
    /// errors of [`ModelBinding::effective_options`].
    pub fn from_binding(
        binding: &ModelBinding,
        messages: Vec<Message>,
        tools: &[Arc<ToolDescriptor>],
    ) -> Result<Self, Error> {
        let mut request = Self::new(
            binding.id().clone(),
            messages,
            tools
                .iter()
                .map(|tool| ToolOffer::from(tool.as_ref()))
                .collect(),
            binding.invocation().into(),
        )?;
        let effective = binding.effective_options(request.has_tools())?;
        if let Some(info) = binding.catalog_info() {
            request.freeze(Arc::clone(info), effective);
        } else {
            request.options = effective;
        }
        Ok(request)
    }

    fn has_tools(&self) -> bool {
        chat_has_tools(&self.messages, &self.tools)
    }

    fn freeze(&mut self, info: Arc<ModelDescriptor>, effective: InferenceOptions) {
        self.frozen = Some(Arc::new(FrozenSelection {
            requested: std::mem::replace(&mut self.options, effective),
            info,
        }));
    }

    /// Selects effective options for this deployment. Call before encoding.
    /// Repeating this operation checks the frozen profile without recomputing
    /// relative effort. Only the effective options are serialized, never the
    /// local profile or requested aliases.
    ///
    /// # Errors
    /// Returns [`InferenceOptions::resolve_for`] errors or `requirement_conflict`
    /// when the target or its selection-relevant profile has changed.
    pub fn resolve_for(self, info: &ModelDescriptor) -> Result<Self, Error> {
        self.resolve_inner(info, None)
    }

    /// Like [`Self::resolve_for`], reusing `info` via [`Arc::clone`] when
    /// freezing the selection for the first time.
    ///
    /// # Errors
    /// Returns [`InferenceOptions::resolve_for`] errors or `requirement_conflict`
    /// when the target or its selection-relevant profile has changed.
    pub fn resolve_for_shared(self, info: &Arc<ModelDescriptor>) -> Result<Self, Error> {
        self.resolve_inner(info.as_ref(), Some(info))
    }

    fn resolve_inner(
        mut self,
        info: &ModelDescriptor,
        shared: Option<&Arc<ModelDescriptor>>,
    ) -> Result<Self, Error> {
        if self.model() != info.id()
            || self
                .frozen
                .as_ref()
                .is_some_and(|selection| !selection.info.same_route(info))
        {
            return Err(setting_error(
                self.model(),
                "requirement_conflict",
                "selected deployment or its capabilities changed; start a new selection",
            ));
        }
        if self.frozen.is_none() {
            let effective = self.options.resolve_for(info, self.has_tools())?;
            let frozen_info = shared.map_or_else(|| Arc::new(info.clone()), Arc::clone);
            self.freeze(frozen_info, effective);
        }
        Ok(self)
    }

    /// Replaces the history for another round, preserving the frozen selection
    /// and tool definitions. A client can check it again with [`Self::resolve_for`].
    ///
    /// # Errors
    /// Refuses invalid history or an unsupported tool exchange.
    pub fn with_messages(mut self, messages: Vec<Message>) -> Result<Self, Error> {
        validate_history(&messages)?;
        self.messages = messages;
        if let Some(selection) = &self.frozen {
            validate_tools(&selection.info, &self.options, self.has_tools())?;
        }
        Ok(self)
    }

    /// Selects a deployment for an unresolved request.
    ///
    /// # Errors
    /// Changing a frozen selection returns `requirement_conflict`. To start
    /// a new selection, first supply fresh settings with [`Self::with_options`].
    pub fn with_model(mut self, model: ModelId) -> Result<Self, Error> {
        if self.frozen.is_some() && self.model != model {
            return Err(setting_error(
                self.model(),
                "requirement_conflict",
                "cannot change the model of a resolved request; start a new selection",
            ));
        }
        self.model = model;
        Ok(self)
    }

    /// Starts a fresh selection, discarding any previous resolution.
    #[must_use]
    pub fn with_options(mut self, options: InferenceOptions) -> Self {
        self.options = options;
        self.frozen = None;
        self
    }

    /// Exact target including its local server namespace.
    #[must_use]
    pub fn model(&self) -> &ModelId {
        &self.model
    }

    /// Ordered conversation to send.
    #[must_use]
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Advertised tools in caller order.
    #[must_use]
    pub fn tools(&self) -> &[ToolOffer] {
        &self.tools
    }

    /// Original settings, including relative effort. Use these for recording.
    #[must_use]
    pub fn requested_options(&self) -> &InferenceOptions {
        self.frozen
            .as_ref()
            .map_or(&self.options, |selection| &selection.requested)
    }

    /// Sampling, output and reasoning settings. After [`Self::resolve_for`]
    /// or [`Self::from_binding`], these are the effective options to encode.
    #[must_use]
    pub fn options(&self) -> &InferenceOptions {
        &self.options
    }
}

/// Validates tool schemas and rejects duplicate wire names.
///
/// # Errors
/// Returns [`ErrorCode::ToolSchemaInvalid`](crate::ErrorCode::ToolSchemaInvalid)
/// for an invalid name, non-object schema, or duplicate wire name.
pub fn validate_tool_offers(tools: &[ToolOffer]) -> Result<(), Error> {
    let mut seen = HashSet::with_capacity(tools.len());
    for tool in tools {
        validate_tool_schema(&tool.name, &tool.input_schema)?;
        if !seen.insert(&tool.name) {
            return Err(make_schema_error(
                "duplicate_name",
                format!("duplicate tool wire name {:?}", tool.name),
                &tool.name,
            ));
        }
    }
    Ok(())
}

/// Validates conversation message blocks and call/reply pairing.
///
/// # Errors
/// Returns an invalid-request error for malformed blocks, unpaired tool calls
/// or results, or duplicate tool call IDs within one turn.
pub fn validate_history(messages: &[Message]) -> Result<(), Error> {
    let mut batch = HashSet::new();
    let mut pending = HashSet::new();
    let mut previous = None;
    for message in messages {
        message.validate()?;
        if message.role == MessageRole::Tool {
            for block in &message.blocks {
                if let BlockContent::ToolReply(result) = &block.kind
                    && !pending.remove(result.call_id.as_str())
                {
                    return Err(Error::invalid_request(
                        "tool result needs a matching unanswered client call",
                    ));
                }
            }
        } else {
            // Multiple output items can belong to one provider turn. Once
            // results begin, finish the batch before starting another turn.
            if previous != Some(MessageRole::Assistant) || message.role != MessageRole::Assistant {
                if !pending.is_empty() {
                    return Err(Error::invalid_request(
                        "missing tool result before the next turn",
                    ));
                }
                batch.clear();
            }
            for call in message.tool_calls() {
                if !batch.insert(call.id()) {
                    return Err(Error::invalid_request(
                        "duplicate tool call id within one turn",
                    ));
                }
                if call.executor == ToolExecutor::Client {
                    pending.insert(call.id());
                }
            }
        }
        previous = Some(message.role);
    }
    if !pending.is_empty() {
        return Err(Error::invalid_request(
            "missing tool result at end of history",
        ));
    }
    Ok(())
}

/// Why the provider ended a model turn.
///
/// Read this on the completed response. A normal `Stop` can include tool calls,
/// and `ToolCalls` requires at least one. Only those endings establish that the
/// whole batch is complete. A token limit, content filter, or unknown ending
/// can interrupt a call, so Runvil rejects any calls in such a response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InferenceStopReason {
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

impl InferenceStopReason {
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

/// The request sent to the model provider and the response the client captured
/// for debugging.
///
/// A client can attach these JSON values to an [`InferenceResponse`] with
/// [`InferenceResponse::with_raw`]. Use them to inspect the provider's original
/// format, which may include private conversation data. Serializing the
/// response omits this local capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawProviderExchange {
    /// The request as it left for the backend.
    pub request: Value,
    /// The response as the client captured it.
    pub response: Value,
}

impl RawProviderExchange {
    /// Creates a raw exchange from the request that was sent and the
    /// response that was read. It accepts any two JSON values and stores
    /// them as given.
    #[must_use]
    pub fn new(request: Value, response: Value) -> RawProviderExchange {
        RawProviderExchange { request, response }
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

/// The checked answer a broker returns for one model turn.
///
/// Use [`Self::visible_text`] for display. Only [`Self::pending_calls`] from a
/// finished response are candidates for local execution. Authorize each one and
/// pass its success or failure to [`Self::exchange`] to keep all output and
/// replies in order. Of the optional measurements and diagnostics, only token
/// usage travels in the serialized response.
#[derive(Debug, Clone, PartialEq)]
pub struct InferenceResponse {
    model: String,
    output: Vec<Message>,
    stop_reason: InferenceStopReason,
    /// The nonblank model name the provider sent, if any. This local
    /// diagnostic is omitted from serialization and survives [`Self::with_model`].
    pub reported_model: Option<String>,
    /// Usage, backend measurements and local timings.
    pub metrics: Option<InferenceMetrics>,
    /// Diagnostic warnings collected while normalizing metadata.
    pub metadata_diagnostics: Vec<String>,
    /// Raw request and response JSON bodies when captured.
    pub raw: Option<RawProviderExchange>,
}

impl Serialize for InferenceResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            model: &'a str,
            output: &'a [Message],
            stop_reason: &'a InferenceStopReason,
            #[serde(skip_serializing_if = "Option::is_none")]
            usage: Option<&'a TokenUsage>,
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
            stop_reason: InferenceStopReason,
            usage: Option<TokenUsage>,
        }
        let wire = Wire::deserialize(de)?;
        let mut reply =
            Self::new(wire.model, wire.output, wire.stop_reason).map_err(de::Error::custom)?;
        reply.metrics = wire
            .usage
            .map(|usage| InferenceMetrics::new().with_usage(Some(usage)));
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
        stop_reason: InferenceStopReason,
    ) -> Result<Self, Error> {
        let model = model.into();
        validate_model(&model)?;
        if output.is_empty() {
            return Err(Error::empty_reply(false));
        }
        let mut seen = HashMap::new();
        for message in &output {
            if message.role != MessageRole::Assistant {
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
        if stop_reason == InferenceStopReason::ToolCalls && seen.is_empty() {
            return Err(Error::empty_reply(false));
        }
        if !seen.is_empty()
            && !matches!(
                stop_reason,
                InferenceStopReason::Stop | InferenceStopReason::ToolCalls
            )
        {
            return Err(make_invalid_parts_error(
                "tool calls require a normal stop or a tool stop",
            ));
        }
        Ok(Self {
            model,
            output,
            stop_reason,
            reported_model: None,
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
        Self::new(
            model,
            vec![Message::assistant(text)],
            InferenceStopReason::Stop,
        )
    }

    /// Constructs a tool-only turn.
    ///
    /// # Errors
    /// Rejects an empty batch and violations of [`Self::new`].
    pub fn tool_calls(model: impl Into<String>, calls: Vec<ToolCall>) -> Result<Self, Error> {
        if calls.is_empty() {
            return Err(Error::empty_reply(false));
        }
        let blocks = calls.into_iter().map(MessageBlock::tool_call).collect();
        Self::new(
            model,
            vec![Message::new(MessageRole::Assistant, blocks)],
            InferenceStopReason::ToolCalls,
        )
    }

    /// Original output items in provider order, including replay data.
    #[must_use]
    pub fn output(&self) -> &[Message] {
        &self.output
    }

    /// Why this turn ended.
    #[must_use]
    pub fn stop_reason(&self) -> &InferenceStopReason {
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
            if let BlockContent::Reasoning { text: Some(piece) } = &block.kind {
                text.get_or_insert_with(String::new).push_str(piece);
            }
        }
        text
    }

    /// Client calls in provider order. The caller decides which to authorize.
    #[must_use]
    pub fn pending_calls(&self) -> Vec<&ToolCall> {
        self.iter_pending_calls().collect()
    }

    /// Visits client calls in provider order without collecting a batch.
    pub fn iter_pending_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.output
            .iter()
            .flat_map(Message::tool_calls)
            .filter(|call| call.executor == ToolExecutor::Client)
    }

    /// Appends one result message per pending call after the original output.
    /// Results may arrive in any order. The returned messages are ready to
    /// extend history in one operation.
    ///
    /// # Errors
    /// Rejects malformed, duplicate, missing, and unrequested results,
    /// including answers to provider-executed calls.
    pub fn exchange(&self, results: Vec<ToolReply>) -> Result<Vec<Message>, Error> {
        let mut by_id = HashMap::with_capacity(results.len());
        for result in results {
            result.validate()?;
            if by_id.insert(result.call_id.clone(), result).is_some() {
                return Err(make_invalid_parts_error("duplicate tool result"));
            }
        }
        let mut messages = self.output.clone();
        for call in self.iter_pending_calls() {
            let result = by_id
                .remove(call.id())
                .ok_or_else(|| make_invalid_parts_error("missing result for a client tool call"))?;
            messages.push(Message::tool_reply(result));
        }
        if !by_id.is_empty() {
            return Err(make_invalid_parts_error("unexpected tool result"));
        }
        Ok(messages)
    }

    /// Attaches measurements, including token usage.
    #[must_use]
    pub fn with_metrics(mut self, metrics: InferenceMetrics) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Returns the completion with `raw` set to the request and response
    /// that debug capture records.
    ///
    /// Only a caller that has the request and response attaches them.
    /// Debug capture runs only when the application turns it on.
    #[must_use]
    pub fn with_raw(mut self, raw: RawProviderExchange) -> Self {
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

    /// Replaces the completion's model label, preserving [`Self::reported_model`].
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
    pub fn usage(&self) -> Option<&TokenUsage> {
        self.metrics.as_ref()?.usage.as_ref()
    }

    /// Returns one line for each metadata section of the response that was
    /// present but malformed and so was treated as absent. The list is
    /// empty for a well-formed response.
    #[must_use]
    pub fn metadata_diagnostics(&self) -> &[String] {
        &self.metadata_diagnostics
    }

    /// Returns the completion's model label. A client can use the requested
    /// name here even when the provider sent a different [`Self::reported_model`].
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns what the call measured, or `None` when nothing reported. It
    /// covers token usage, llama.cpp's `timings`, vLLM's `metrics`, and the
    /// timing the client measured on its own clock. Each section is present
    /// only when its source reported it.
    #[must_use]
    pub fn metrics(&self) -> Option<&InferenceMetrics> {
        self.metrics.as_ref()
    }

    /// Returns the raw request and response the caller attached for debug
    /// capture, if it attached them.
    #[must_use]
    pub fn raw(&self) -> Option<&RawProviderExchange> {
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
