//! Validated requests and completed model turns.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use runvil_types::{
    BlockContent, Error, InferenceMetrics, InferenceOptions, InferenceStopReason, MessageBlock,
    MessageRole, ModelBinding, ModelDescriptor, ModelId, RawProviderExchange, TokenUsage, ToolCall,
    ToolDescriptor, ToolExecutor, ToolOffer, ToolReply, ToolReplyPart, make_invalid_parts_error,
    make_schema_error, validate_tool_schema,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::{Projection, SharedItem};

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
///
/// Resolving or editing an owned request consumes it, even on error. Clone
/// it first to keep the original for a retry. For a fresh request in borrowed
/// parts, use [`Self::resolve_parts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferenceRequest {
    model: ModelId,
    messages: Projection,
    tools: Arc<[ToolOffer]>,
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
pub fn chat_has_tools<T>(messages: &[SharedItem], tools: &[T]) -> bool {
    !tools.is_empty()
        || messages.iter().any(|message| {
            message.role == MessageRole::Tool || message.tool_calls().next().is_some()
        })
}

/// Checks a chat deployment against the complete validated history and offers.
///
/// Use this with effective settings from a binding or frozen request. For
/// fresh settings, [`InferenceRequest::resolve_parts`] includes this check.
/// It considers new offers and earlier exchanges, including tool reply images.
///
/// # Errors
/// Rejects unavailable or non-chat models, unsupported text output, image
/// input or tools, and incompatible combinations. Change the deployment,
/// inputs or settings before sending.
///
/// # Examples
/// ```text
/// let effective = binding.effective_options(false)?;
/// runvil_context::validate_chat_request(&info, messages, tools, &effective)?;
/// ```
pub fn validate_chat_request<T>(
    info: &ModelDescriptor,
    messages: &[SharedItem],
    tools: &[T],
    effective: &InferenceOptions,
) -> Result<(), Error> {
    info.validate_chat()?;
    let has_tools = chat_has_tools(messages, tools);
    if has_tools {
        info.validate_tools(effective)?;
    }
    let has_images = messages
        .iter()
        .flat_map(|item| &item.blocks)
        .any(|block| match &block.kind {
            BlockContent::Image(_) => true,
            BlockContent::ToolReply(reply) => reply
                .content
                .iter()
                .any(|part| matches!(part, ToolReplyPart::Image(_))),
            _ => false,
        });
    if has_images {
        info.validate_image_input()?;
        if has_tools {
            info.validate_tools_with_image_input()?;
        }
    }
    Ok(())
}

impl InferenceRequest {
    /// Asks one question using provider defaults.
    #[must_use]
    pub fn prompt(model: ModelId, text: impl Into<String>) -> Self {
        Self {
            model,
            messages: vec![SharedItem::user(text)].into(),
            tools: Arc::default(),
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
        messages: impl Into<Projection>,
        tools: Vec<ToolOffer>,
        options: InferenceOptions,
    ) -> Result<Self, Error> {
        let messages = messages.into();
        validate_history(&messages)?;
        validate_tool_offers(&tools)?;
        Ok(Self {
            model,
            messages,
            tools: tools.into(),
            options,
            frozen: None,
        })
    }

    /// Uses the bound identity and settings and projects just the advertised
    /// name, description and input schema of each tool.
    ///
    /// # Errors
    /// Returns the history and tool errors of [`Self::new`] and the selection
    /// errors of [`ModelBinding::effective_options`] and [`validate_chat_request`].
    pub fn from_binding(
        binding: &ModelBinding,
        messages: impl Into<Projection>,
        tools: &[Arc<ToolDescriptor>],
    ) -> Result<Self, Error> {
        let mut request = Self::new(
            binding.id().clone(),
            messages,
            tools
                .iter()
                .map(|tool| ToolOffer::from(tool.as_ref()))
                .collect(),
            (&binding.merged_options()).into(),
        )?;
        let effective = binding.effective_options(false)?;
        if let Some(info) = binding.catalog_info() {
            validate_chat_request(info, request.messages(), request.tools(), &effective)?;
            request.freeze(Arc::clone(info), effective);
        } else {
            validate_chat_request(
                &binding.render_info(),
                request.messages(),
                request.tools(),
                &effective,
            )?;
            request.options = effective;
        }
        Ok(request)
    }

    fn freeze(&mut self, info: Arc<ModelDescriptor>, effective: InferenceOptions) {
        self.frozen = Some(Arc::new(FrozenSelection {
            requested: std::mem::replace(&mut self.options, effective),
            info,
        }));
    }

    /// Resolves a fresh chat from borrowed parts and returns the settings to encode.
    ///
    /// Pass the full history and offers checked by [`validate_history`] and
    /// [`validate_tool_offers`]. Apply provider defaults to `info` first.
    /// This includes [`ModelDescriptor::validate_chat`] and checks tools and
    /// images in the conversation. It leaves the parts unchanged. To freeze
    /// a selection across rounds, use [`Self::resolve_for`] instead.
    ///
    /// # Errors
    /// Returns `requirement_conflict` for a different model ID, then checks
    /// settings with [`InferenceOptions::resolve_for`] and the conversation
    /// with [`validate_chat_request`]. Correct the inputs or choose another
    /// deployment before retrying.
    ///
    /// # Examples
    /// ```text
    /// let effective = InferenceRequest::resolve_parts(&info, &id, messages, tools, &options)?;
    /// ```
    pub fn resolve_parts(
        info: &ModelDescriptor,
        model_id: &ModelId,
        messages: &[SharedItem],
        tools: &[ToolOffer],
        options: &InferenceOptions,
    ) -> Result<InferenceOptions, Error> {
        Self::check_deployment(info, model_id, None)?;
        let effective = options.resolve_for(info, false)?;
        validate_chat_request(info, messages, tools, &effective)?;
        Ok(effective)
    }

    fn check_deployment(
        info: &ModelDescriptor,
        model_id: &ModelId,
        frozen: Option<&FrozenSelection>,
    ) -> Result<(), Error> {
        if model_id != info.id() || frozen.is_some_and(|selection| !selection.info.same_route(info))
        {
            return Err(model_id.requirement_conflict(
                "selected deployment or its capabilities changed; start a new selection",
            ));
        }
        Ok(())
    }

    /// Consumes the request and freezes the effective settings for this deployment.
    ///
    /// Repeating this operation checks the frozen profile without recomputing
    /// relative effort. Only the effective options are serialized, never the
    /// local profile or requested aliases.
    ///
    /// # Errors
    /// Returns [`InferenceOptions::resolve_for`] or [`validate_chat_request`]
    /// errors, or `requirement_conflict` when the target or its selection-relevant
    /// profile has changed.
    pub fn resolve_for(self, info: &ModelDescriptor) -> Result<Self, Error> {
        self.resolve_inner(info, None)
    }

    /// Like [`Self::resolve_for`], reusing `info` via [`Arc::clone`] when
    /// freezing the selection for the first time.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::resolve_for`].
    pub fn resolve_for_shared(self, info: &Arc<ModelDescriptor>) -> Result<Self, Error> {
        self.resolve_inner(info.as_ref(), Some(info))
    }

    fn resolve_inner(
        mut self,
        info: &ModelDescriptor,
        shared: Option<&Arc<ModelDescriptor>>,
    ) -> Result<Self, Error> {
        if let Some(selection) = self.frozen.as_deref() {
            Self::check_deployment(info, self.model(), Some(selection))?;
            // Same route and already checked history. Lifecycle edits alone
            // can still block this deployment.
            info.validate_available()?;
        } else {
            let effective = Self::resolve_parts(
                info,
                self.model(),
                self.messages(),
                self.tools(),
                self.options(),
            )?;
            let frozen_info = shared.map_or_else(|| Arc::new(info.clone()), Arc::clone);
            self.freeze(frozen_info, effective);
        }
        Ok(self)
    }

    /// Consumes the request and replaces its history for another round,
    /// preserving the frozen selection and tool definitions.
    ///
    /// # Errors
    /// Refuses invalid history or unsupported inputs on a frozen deployment.
    /// Clone the request before editing to keep it available on failure.
    pub fn with_messages(mut self, messages: impl Into<Projection>) -> Result<Self, Error> {
        let messages = messages.into();
        validate_history(&messages)?;
        self.messages = messages;
        if let Some(selection) = &self.frozen {
            validate_chat_request(
                &selection.info,
                self.messages(),
                self.tools(),
                self.options(),
            )?;
        }
        Ok(self)
    }

    /// Consumes an unresolved request and selects its deployment.
    ///
    /// # Errors
    /// Changing a frozen selection returns `requirement_conflict` and consumes
    /// the request. To start a new selection, first supply fresh settings
    /// with [`Self::with_options`].
    pub fn with_model(mut self, model: ModelId) -> Result<Self, Error> {
        if self.frozen.is_some() && self.model != model {
            return Err(self.model().requirement_conflict(
                "cannot change the model of a resolved request; start a new selection",
            ));
        }
        self.model = model;
        Ok(self)
    }

    /// Consumes the request and starts a fresh selection with these settings.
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

    /// Snapshot for this request. Clone it to reuse the same history.
    #[must_use]
    pub fn projection(&self) -> &Projection {
        &self.messages
    }

    /// Ordered conversation to send.
    #[must_use]
    pub fn messages(&self) -> &[SharedItem] {
        self.messages.as_ref()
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

fn is_default_options(options: &InferenceOptions) -> bool {
    *options == InferenceOptions::default()
}

impl Serialize for InferenceRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            model: &'a ModelId,
            messages: &'a [SharedItem],
            #[serde(skip_serializing_if = "<[ToolOffer]>::is_empty")]
            tools: &'a [ToolOffer],
            #[serde(skip_serializing_if = "is_default_options")]
            options: &'a InferenceOptions,
        }
        Wire {
            model: self.model(),
            messages: self.messages(),
            tools: self.tools(),
            options: self.options(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for InferenceRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            model: ModelId,
            messages: Vec<SharedItem>,
            #[serde(default)]
            tools: Vec<ToolOffer>,
            #[serde(default)]
            options: InferenceOptions,
        }
        let wire = Wire::deserialize(deserializer)?;
        Self::new(wire.model, wire.messages, wire.tools, wire.options).map_err(de::Error::custom)
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for InferenceRequest {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("InferenceRequest")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        #[derive(schemars::JsonSchema)]
        #[serde(deny_unknown_fields)]
        #[expect(
            dead_code,
            reason = "fields exist solely to generate the matching JSON Schema"
        )]
        struct InferenceRequestWire {
            /// Target model identity (`server` and `name`).
            model: ModelId,
            /// Ordered conversation history to send.
            messages: Vec<SharedItem>,
            /// Advertised tools in caller order.
            #[serde(default)]
            tools: Vec<ToolOffer>,
            /// Effective sampling, output and reasoning settings.
            #[serde(default)]
            options: InferenceOptions,
        }

        InferenceRequestWire::json_schema(generator)
    }
}

/// Validates tool schemas and rejects duplicate wire names.
///
/// # Errors
/// Returns [`ErrorCode::ToolSchemaInvalid`](runvil_types::ErrorCode::ToolSchemaInvalid)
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
pub fn validate_history(messages: &[SharedItem]) -> Result<(), Error> {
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
    output: Vec<SharedItem>,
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
            output: &'a [SharedItem],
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
            output: Vec<SharedItem>,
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

#[cfg(feature = "schema")]
impl schemars::JsonSchema for InferenceResponse {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("InferenceResponse")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        #[derive(schemars::JsonSchema)]
        #[serde(deny_unknown_fields)]
        #[expect(
            dead_code,
            reason = "fields exist solely to generate the matching JSON Schema"
        )]
        struct InferenceResponseWire {
            /// Model label for this completed turn.
            model: String,
            /// Ordered assistant output items including provider replay data.
            output: Vec<SharedItem>,
            /// Why this turn ended.
            stop_reason: InferenceStopReason,
            /// Token usage reported by the provider, when present.
            #[serde(skip_serializing_if = "Option::is_none")]
            usage: Option<TokenUsage>,
        }

        InferenceResponseWire::json_schema(generator)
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
        output: Vec<SharedItem>,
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
            vec![SharedItem::assistant(text)],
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
            vec![SharedItem::new(MessageRole::Assistant, blocks)],
            InferenceStopReason::ToolCalls,
        )
    }

    /// Original output items in provider order, including replay data.
    #[must_use]
    pub fn output(&self) -> &[SharedItem] {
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
        self.output
            .iter()
            .flat_map(SharedItem::visible_fragments)
            .collect()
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
            .flat_map(SharedItem::tool_calls)
            .filter(|call| call.executor == ToolExecutor::Client)
    }

    /// Appends one result message per pending call after the original output.
    /// Results may arrive in any order. The returned messages are ready to
    /// extend history in one operation.
    ///
    /// # Errors
    /// Rejects malformed, duplicate, missing, and unrequested results,
    /// including answers to provider-executed calls.
    pub fn exchange(&self, results: Vec<ToolReply>) -> Result<Vec<SharedItem>, Error> {
        let ordered = self.ordered_replies(results)?;
        let mut messages = Vec::with_capacity(self.output.len() + ordered.len());
        messages.extend_from_slice(&self.output);
        messages.extend(ordered.into_iter().map(SharedItem::tool_reply));
        Ok(messages)
    }

    pub(crate) fn ordered_replies(&self, results: Vec<ToolReply>) -> Result<Vec<ToolReply>, Error> {
        let mut by_id: HashMap<_, _> = self
            .iter_pending_calls()
            .map(|call| (call.id(), None))
            .collect();
        for result in results {
            result.validate()?;
            let slot = by_id
                .get_mut(result.call_id.as_str())
                .ok_or_else(|| make_invalid_parts_error("unexpected tool result"))?;
            if slot.replace(result).is_some() {
                return Err(make_invalid_parts_error("duplicate tool result"));
            }
        }
        let mut messages = Vec::with_capacity(by_id.len());
        for call in self.iter_pending_calls() {
            let result = by_id
                .remove(call.id())
                .flatten()
                .ok_or_else(|| make_invalid_parts_error("missing result for a client tool call"))?;
            messages.push(result);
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
