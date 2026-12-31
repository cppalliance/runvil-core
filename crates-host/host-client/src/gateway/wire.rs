//! Wire protocol types and SSE framing for `/runvil/v1/infer` and `/v1/models`.

use host_providers::{SseSplitter, sse_lines};
use runvil_context::{InferenceRequest, InferenceResponse, SharedItem};
use runvil_types::{
    Error, InferenceOptions, ModelCatalog, ModelDescriptor, ModelId, ModelSelection, StreamEvent,
    ToolOffer,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Canonical route path for universal lossless Runvil inference.
pub const ROUTE_INFER: &str = "/runvil/v1/infer";

/// Canonical route path for industry-standard model discovery with Runvil
/// capability metadata.
pub const ROUTE_MODELS: &str = "/v1/models";

/// Wire request body for `POST /runvil/v1/infer`.
///
/// Serializes the validated [`InferenceRequest`] fields (`model`, `messages`,
/// optional `tools` and `options`) alongside the `stream` flag in a flat JSON
/// object. Deserialization rejects unknown fields and validates history and
/// tool schemas through [`InferenceRequest::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferWireRequest {
    /// Validated inference request.
    pub request: InferenceRequest,
    /// When `true`, the server responds with `text/event-stream` carrying
    /// [`InferWireEvent`] frames. When `false`, the server responds with a
    /// single JSON [`InferenceResponse`].
    pub stream: bool,
}

impl InferWireRequest {
    /// Builds a wire request from a validated [`InferenceRequest`] and stream
    /// mode.
    #[must_use]
    pub fn new(request: InferenceRequest, stream: bool) -> Self {
        Self { request, stream }
    }
}

fn is_default_options(options: &InferenceOptions) -> bool {
    *options == InferenceOptions::default()
}

impl Serialize for InferWireRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            model: &'a ModelId,
            messages: &'a [SharedItem],
            #[serde(skip_serializing_if = "<[ToolOffer]>::is_empty")]
            tools: &'a [ToolOffer],
            #[serde(skip_serializing_if = "is_default_options")]
            options: &'a InferenceOptions,
            stream: bool,
        }

        Wire {
            model: self.request.model(),
            messages: self.request.messages(),
            tools: self.request.tools(),
            options: self.request.options(),
            stream: self.stream,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for InferWireRequest {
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
            #[serde(default)]
            stream: bool,
        }

        let wire = Wire::deserialize(deserializer)?;
        let request = InferenceRequest::new(wire.model, wire.messages, wire.tools, wire.options)
            .map_err(de::Error::custom)?;
        Ok(Self {
            request,
            stream: wire.stream,
        })
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for InferWireRequest {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("InferWireRequest")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        #[derive(schemars::JsonSchema)]
        #[serde(deny_unknown_fields)]
        #[expect(
            dead_code,
            reason = "fields exist solely to generate the matching JSON Schema"
        )]
        struct InferWireRequestWire {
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
            /// Whether to stream Server-Sent Events (`true`) or return one JSON
            /// response (`false`).
            #[serde(default)]
            stream: bool,
        }

        InferWireRequestWire::json_schema(generator)
    }
}

/// One Server-Sent Event payload emitted by `POST /runvil/v1/infer` when
/// `stream` is `true`.
///
/// Zero or more [`Self::Event`] preview frames are followed by exactly one
/// terminal [`Self::Response`] or [`Self::Error`] frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(
    tag = "type",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum InferWireEvent {
    /// One non-authoritative preview event while the turn is forming.
    Event(StreamEvent),
    /// Terminal validated response completing the turn.
    Response(Box<InferenceResponse>),
    /// Terminal structured error terminating the turn.
    Error(Error),
}

impl InferWireEvent {
    /// Returns the SSE `event:` name for this frame (`event`, `response`, or
    /// `error`).
    #[must_use]
    pub const fn event_name(&self) -> &'static str {
        match self {
            Self::Event(_) => "event",
            Self::Response(_) => "response",
            Self::Error(_) => "error",
        }
    }
}

/// Encodes one [`InferWireEvent`] as a complete Server-Sent Event frame ending
/// with a blank line (`\n\n`).
///
/// # Errors
/// Returns [`Error`] with [`ErrorCode::InvalidValue`](runvil_types::ErrorCode::InvalidValue)
/// if serialization fails.
pub fn encode_sse_event(frame: &InferWireEvent) -> Result<String, Error> {
    let data = serde_json::to_string(frame).map_err(|err| {
        Error::invalid_request("failed to encode gateway SSE event").with_cause(&err)
    })?;
    Ok(format!("event: {}\ndata: {data}\n\n", frame.event_name()))
}

/// Decodes one complete Server-Sent Event frame into an [`InferWireEvent`].
///
/// Comment-only or blank keep-alive frames with no `data:` lines return
/// `Ok(None)`.
///
/// # Errors
/// Returns [`Error`] with
/// [`ErrorCode::MalformedResponse`](runvil_types::ErrorCode::MalformedResponse)
/// when `raw_frame` is not valid UTF-8, its `data:` payload is not a valid
/// [`InferWireEvent`], or its `event:` header contradicts the payload variant.
pub fn decode_sse_event(raw_frame: &[u8]) -> Result<Option<InferWireEvent>, Error> {
    let text = std::str::from_utf8(raw_frame)
        .map_err(|err| Error::malformed("gateway event stream was not UTF-8").with_cause(&err))?;
    let mut event_name: Option<&str> = None;
    let mut data_lines: Vec<&str> = Vec::new();
    for line in sse_lines(text) {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let Some((field, raw_value)) = line.split_once(':') else {
            continue;
        };
        let value = raw_value.strip_prefix(' ').unwrap_or(raw_value);
        match field {
            "event" => {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    event_name = Some(trimmed);
                }
            }
            "data" => data_lines.push(value),
            _ => {}
        }
    }
    if data_lines.is_empty() {
        return Ok(None);
    }
    let payload = data_lines.join("\n");
    let frame: InferWireEvent = serde_json::from_str(&payload)
        .map_err(|err| Error::malformed("gateway SSE frame was not valid JSON").with_cause(&err))?;
    if let Some(name) = event_name
        && name != "message"
        && name != frame.event_name()
    {
        return Err(Error::malformed(format!(
            "gateway SSE event name `{name}` did not match payload type `{}`",
            frame.event_name()
        )));
    }
    Ok(Some(frame))
}

/// Industry-standard `GET /v1/models` response body (`{"object":"list","data":[...]}`)
/// carrying lossless Runvil capability metadata and optional role bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ModelsListResponse {
    /// Always `"list"`.
    pub object: String,
    /// Ordered model entries.
    pub data: Vec<ModelsListEntry>,
    /// Optional broker selection defaults and role bindings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<ModelSelection>,
}

/// One entry in [`ModelsListResponse::data`], compatible with OpenAI's
/// `/v1/models` shape while carrying the full [`ModelDescriptor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ModelsListEntry {
    /// Selector string `"<server>/<name>"`.
    pub id: String,
    /// Always `"model"`.
    pub object: String,
    /// Provider slug owning this deployment, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
    /// Lossless Runvil deployment descriptor.
    pub runvil: ModelDescriptor,
}

impl ModelsListEntry {
    /// Builds one `/v1/models` entry from a Runvil [`ModelDescriptor`].
    #[must_use]
    pub fn from_descriptor(descriptor: ModelDescriptor) -> Self {
        let id = format!("{}/{}", descriptor.id().server(), descriptor.id().name());
        let owned_by = descriptor.provider().map(str::to_owned);
        Self {
            id,
            object: "model".to_owned(),
            owned_by,
            runvil: descriptor,
        }
    }

    fn validate(&self) -> Result<(), Error> {
        if self.object != "model" {
            return Err(Error::malformed(
                "models list entry `object` must be \"model\"",
            ));
        }
        let expected_id = format!("{}/{}", self.runvil.id().server(), self.runvil.id().name());
        if self.id != expected_id {
            return Err(Error::malformed(format!(
                "models list entry id `{}` did not match descriptor id `{expected_id}`",
                self.id
            )));
        }
        Ok(())
    }
}

impl ModelsListResponse {
    /// Builds a `GET /v1/models` response from a [`ModelCatalog`].
    #[must_use]
    pub fn from_catalog(catalog: &ModelCatalog) -> Self {
        let data = catalog
            .models()
            .iter()
            .cloned()
            .map(ModelsListEntry::from_descriptor)
            .collect();
        Self {
            object: "list".to_owned(),
            data,
            selection: None,
        }
    }

    /// Attaches broker selection defaults and role bindings to this response.
    #[must_use]
    pub fn with_selection(mut self, selection: ModelSelection) -> Self {
        self.selection = Some(selection);
        self
    }

    /// Checks the envelope, entry shapes, and model ID uniqueness.
    ///
    /// # Errors
    /// Returns [`Error`] with
    /// [`ErrorCode::MalformedResponse`](runvil_types::ErrorCode::MalformedResponse)
    /// when `object` is not `"list"`, any entry is malformed, or two entries
    /// share the same [`ModelId`].
    pub fn validate(&self) -> Result<(), Error> {
        let _ = self.to_catalog()?;
        Ok(())
    }

    /// Validates and builds a [`ModelCatalog`] by cloning the descriptors.
    ///
    /// # Errors
    /// As for [`Self::validate`].
    pub fn to_catalog(&self) -> Result<ModelCatalog, Error> {
        if self.object != "list" {
            return Err(Error::malformed("models list `object` must be \"list\""));
        }
        for entry in &self.data {
            entry.validate()?;
        }
        ModelCatalog::new(self.data.iter().map(|entry| entry.runvil.clone())).map_err(|err| {
            Error::malformed("models list contained duplicate model ids").with_cause(&err)
        })
    }

    /// Validates and consumes this response into its [`ModelCatalog`].
    ///
    /// # Errors
    /// As for [`Self::validate`].
    pub fn into_catalog(self) -> Result<ModelCatalog, Error> {
        self.into_parts().map(|(catalog, _)| catalog)
    }

    /// Validates and consumes this response into its [`ModelCatalog`] and
    /// [`ModelSelection`] (defaulting to an empty selection when omitted).
    ///
    /// # Errors
    /// As for [`Self::validate`].
    pub fn into_parts(self) -> Result<(ModelCatalog, ModelSelection), Error> {
        if self.object != "list" {
            return Err(Error::malformed("models list `object` must be \"list\""));
        }
        for entry in &self.data {
            entry.validate()?;
        }
        let catalog =
            ModelCatalog::new(self.data.into_iter().map(|entry| entry.runvil)).map_err(|err| {
                Error::malformed("models list contained duplicate model ids").with_cause(&err)
            })?;
        Ok((catalog, self.selection.unwrap_or_default()))
    }
}

/// Structured JSON error envelope returned for non-2xx responses from
/// `/runvil/v1/infer`, `/runvil/v1/search`, and `/v1/models`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct GatewayErrorResponse {
    /// Structured Runvil error.
    pub error: Error,
}

impl GatewayErrorResponse {
    /// Wraps a Runvil [`Error`] in its HTTP error envelope.
    #[must_use]
    pub fn new(error: Error) -> Self {
        Self { error }
    }

    /// Extracts the inner [`Error`].
    #[must_use]
    pub fn into_error(self) -> Error {
        self.error
    }
}

impl From<Error> for GatewayErrorResponse {
    fn from(error: Error) -> Self {
        Self::new(error)
    }
}

/// Incremental SSE decoder for `POST /runvil/v1/infer` streams.
#[derive(Debug)]
pub(crate) struct GatewaySseDecoder {
    splitter: SseSplitter,
    partial_utf8: Vec<u8>,
    terminal: Option<InferenceResponse>,
}

impl GatewaySseDecoder {
    pub(crate) fn new(max_event_bytes: usize) -> Self {
        Self {
            splitter: SseSplitter::new().with_max_event_bytes(max_event_bytes),
            partial_utf8: Vec::new(),
            terminal: None,
        }
    }

    pub(crate) fn push(
        &mut self,
        chunk: &[u8],
        emit: &impl Fn(StreamEvent),
    ) -> Result<Option<InferenceResponse>, Error> {
        check_incremental_utf8(chunk, &mut self.partial_utf8).map_err(|err| {
            Error::malformed("gateway event stream was not UTF-8").with_cause(&err)
        })?;
        for raw_frame in self.splitter.push(chunk)? {
            let Some(frame) = decode_sse_event(&raw_frame)? else {
                continue;
            };
            if self.terminal.is_some() {
                return Err(Error::malformed(
                    "gateway stream sent data after terminal response",
                ));
            }
            match frame {
                InferWireEvent::Event(event) => emit(event),
                InferWireEvent::Response(response) => self.terminal = Some(*response),
                InferWireEvent::Error(error) => return Err(super::sanitize_gateway_error(error)),
            }
        }
        Ok(self.terminal.take())
    }

    pub(crate) fn finish(mut self) -> Result<InferenceResponse, Error> {
        std::str::from_utf8(&self.partial_utf8).map_err(|err| {
            Error::malformed("gateway event stream was not UTF-8").with_cause(&err)
        })?;
        let trailing = self.splitter.take();
        if !trailing.is_empty() && !trailing.iter().all(u8::is_ascii_whitespace) {
            return Err(Error::malformed(
                "gateway stream ended with an incomplete SSE frame",
            ));
        }
        self.terminal
            .ok_or_else(|| Error::malformed("gateway stream ended without a terminal response"))
    }
}

fn check_incremental_utf8(
    mut bytes: &[u8],
    partial: &mut Vec<u8>,
) -> Result<(), std::str::Utf8Error> {
    while !partial.is_empty() {
        let Some((&next, rest)) = bytes.split_first() else {
            return Ok(());
        };
        partial.push(next);
        bytes = rest;
        match std::str::from_utf8(partial) {
            Ok(_) => partial.clear(),
            Err(error) => {
                if error.error_len().is_some() {
                    return Err(error);
                }
            }
        }
    }
    if let Err(error) = std::str::from_utf8(bytes) {
        if error.error_len().is_some() {
            return Err(error);
        }
        partial.extend_from_slice(&bytes[error.valid_up_to()..]);
    }
    Ok(())
}
