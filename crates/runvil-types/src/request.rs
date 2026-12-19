//! Chat-completions request vocabulary, model bindings, and request-body
//! construction: [`Role`], [`Message`], [`Temperature`], [`ModelInvocation`],
//! [`CompletionOptions`], [`ModelBinding`], [`ModelSet`], and
//! [`build_request_body`].
//!
//! [`build_request_body`] takes any slice of items that `serde` writes as
//! chat-completions message objects, together with optional [`ToolInfo`]
//! definitions and [`CompletionOptions`], and returns the one JSON request
//! body every streaming chat-completions transport sends.

use std::collections::HashSet;
use std::fmt;
use std::num::NonZeroU32;
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalog::{ModelId, ModelInfo, ThinkingMode};
use crate::error::{Error, ErrorCode, ErrorFact};
use crate::tool::ToolInfo;

#[cfg(test)]
#[path = "request-tests.rs"]
mod tests;

/// The largest sampling temperature the backend accepts.
const TEMPERATURE_MAX: f64 = 2.0;

/// Names who speaks one message in a chat-completions conversation.
///
/// It serializes as its lowercase wire name: `system`, `user`, `assistant`,
/// or `tool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Instructions that frame the conversation.
    System,
    /// A turn from the user.
    User,
    /// A turn from the model.
    Assistant,
    /// The result of a tool call the model requested.
    Tool,
}

impl Role {
    /// Lists every role, in declaration order.
    pub const ALL: &'static [Role] = &[Role::System, Role::User, Role::Assistant, Role::Tool];

    /// Returns the role's wire name: `system`, `user`, `assistant`, or
    /// `tool`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = Error;

    /// Parses a role from its exact wire name, never case-folded. Other text
    /// is an [`InvalidValue`](ErrorCode::InvalidValue) error that names it
    /// and lists every role.
    fn from_str(name: &str) -> Result<Role, Error> {
        if let Some(role) = Role::ALL.iter().copied().find(|role| role.as_str() == name) {
            return Ok(role);
        }
        let text =
            format!("invalid role `{name}`: required one of `system`, `user`, `assistant`, `tool`");
        let mut error = Error::new(ErrorCode::InvalidValue, text.clone(), text);
        error.facts.insert(ErrorFact::Name, Value::from(name));
        Err(error)
    }
}

/// One message in a chat-completions conversation.
///
/// A message serializes to a JSON object with `role` and `content` keys.
/// The optional `tool_call_id` and `tool_calls` keys appear only when set,
/// so a plain `user` message serializes to just `{"role":..,"content":..}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    /// Who speaks the message.
    pub role: Role,
    /// The message content, serialized into the request verbatim: a JSON
    /// string for a plain text message, or an `OpenAI` content-parts array for
    /// a multimodal message built through [`Message::from_parts`].
    pub content: Value,
    /// For a `tool` message, the id of the tool call this result answers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// For an `assistant` turn that requested tools, the `tool_calls` array
    /// as received from the backend or reprojected into `OpenAI` function-call
    /// shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<Value>>,
}

impl Message {
    /// Constructs a plain text message for `role`.
    #[must_use]
    pub fn text(role: Role, content: impl Into<String>) -> Message {
        Message {
            role,
            content: Value::String(content.into()),
            tool_call_id: None,
            tool_calls: None,
        }
    }

    /// Constructs a `system` message.
    #[must_use]
    pub fn system(content: impl Into<String>) -> Message {
        Message::text(Role::System, content)
    }

    /// Constructs a `user` message.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Message {
        Message::text(Role::User, content)
    }

    /// Constructs a plain `assistant` text turn that serializes to just
    /// `role` and `content`.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Message {
        Message::text(Role::Assistant, content)
    }

    /// Constructs a `tool` message holding the result of a tool call.
    ///
    /// `tool_call_id` must match the `id` of the tool call this answers.
    #[must_use]
    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Message {
        Message {
            role: Role::Tool,
            content: Value::String(content.into()),
            tool_call_id: Some(tool_call_id.into()),
            tool_calls: None,
        }
    }

    /// Constructs a message from parts a caller has already validated.
    #[must_use]
    pub fn from_parts(
        role: Role,
        content: Value,
        tool_call_id: Option<String>,
        tool_calls: Option<Vec<Value>>,
    ) -> Message {
        Message {
            role,
            content,
            tool_call_id,
            tool_calls,
        }
    }

    /// Returns who speaks the message.
    #[must_use]
    pub fn role(&self) -> Role {
        self.role
    }

    /// Returns the message text, or `""` when the content is a multimodal
    /// content-parts array.
    #[must_use]
    pub fn content(&self) -> &str {
        self.content.as_str().unwrap_or("")
    }
}

/// Returns whether `name` follows the prompt-local alias grammar
/// `[A-Za-z][A-Za-z0-9_-]{0,63}`: 1 to 64 bytes, an ASCII letter first, then
/// ASCII letters, digits, `_`, or `-`.
#[must_use]
pub fn is_alias(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphabetic()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Validates a tool's wire name and input parameters schema.
///
/// # Errors
/// Returns [`ToolSchemaInvalid`](ErrorCode::ToolSchemaInvalid) with reason
/// `invalid_name` when `name` is not a valid alias, or `non_object_schema`
/// when `parameters` is not a JSON object.
pub fn validate_tool_schema(name: &str, parameters: &Value) -> Result<(), Error> {
    if !is_alias(name) {
        return Err(make_schema_error(
            "invalid_name",
            format!("invalid tool wire name {name:?}: expected [A-Za-z][A-Za-z0-9_-]{{0,63}}"),
            name,
        ));
    }
    if !parameters.is_object() {
        return Err(make_schema_error(
            "non_object_schema",
            format!("tool {name:?} parameters schema must be a JSON object"),
            name,
        ));
    }
    Ok(())
}

/// The error for a refused tool schema: a `ToolSchemaInvalid` that names the
/// tool, with the broken rule as its reason.
fn make_schema_error(reason: &'static str, message: String, name: &str) -> Error {
    let mut error = Error::new(
        ErrorCode::ToolSchemaInvalid,
        message,
        ErrorCode::ToolSchemaInvalid.prose(),
    );
    error.facts.insert(ErrorFact::Name, Value::from(name));
    error.facts.insert(ErrorFact::Reason, Value::from(reason));
    error
}

/// A validated sampling temperature: finite and within `[0.0, 2.0]`.
///
/// A temperature enters a request only as a `Temperature`, so the backend
/// receives only valid temperatures. Being finite, it compares as a total
/// equivalence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Temperature(f64);

impl Eq for Temperature {}

impl Temperature {
    /// Builds a temperature from a finite `value` within `[0.0, 2.0]`.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](ErrorCode::InvalidValue) error with the
    /// reason `not_finite` when `value` is `NaN` or an infinity, or
    /// `out_of_range` when it falls outside `[0.0, 2.0]`.
    pub fn new(value: f64) -> std::result::Result<Temperature, Error> {
        if !value.is_finite() {
            return Err(make_invalid_temperature_error(
                "not_finite",
                "temperature must be finite".to_owned(),
            ));
        }
        if !(0.0..=TEMPERATURE_MAX).contains(&value) {
            return Err(make_invalid_temperature_error(
                "out_of_range",
                format!("temperature {value} is outside the supported range [0.0, 2.0]"),
            ));
        }
        Ok(Temperature(value))
    }

    /// Returns the validated value.
    #[must_use]
    pub fn get(self) -> f64 {
        self.0
    }
}

/// The error for a rejected temperature: an `InvalidValue` that names the
/// `temperature` setting, with the broken rule as its reason.
fn make_invalid_temperature_error(reason: &'static str, message: String) -> Error {
    let mut error = Error::new(
        ErrorCode::InvalidValue,
        message,
        "The temperature must be a finite number from 0.0 to 2.0. Use a value in that range.",
    );
    error
        .facts
        .insert(ErrorFact::Name, Value::from("temperature"));
    error.facts.insert(ErrorFact::Reason, Value::from(reason));
    error
}

/// The fixed request settings that a model binding applies to every completion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelInvocation {
    /// The sampling temperature, when the binding's builder or a `models.use`
    /// option set one.
    ///
    /// It is a validated [`Temperature`], so the binding and the request carry
    /// only finite values within `[0.0, 2.0]`.
    pub temperature: Option<Temperature>,
    /// The maximum number of tokens to generate, when the binding's builder or
    /// a `models.use` option set a cap.
    ///
    /// The cap is at least one, so it always allows some output.
    /// `models.use` rejects a zero cap when it is called.
    pub max_tokens: Option<NonZeroU32>,
    /// The thinking switch, sent as `chat_template_kwargs.enable_thinking`,
    /// when set.
    pub thinking: Option<bool>,
}

impl ModelInvocation {
    /// Builds settings that set no temperature, token cap, or thinking
    /// switch.
    #[must_use]
    pub fn new() -> ModelInvocation {
        ModelInvocation::default()
    }

    /// Sets the sampling temperature.
    #[must_use]
    pub fn with_temperature(mut self, temperature: Option<Temperature>) -> ModelInvocation {
        self.temperature = temperature;
        self
    }

    /// Sets the maximum number of tokens to generate.
    #[must_use]
    pub fn with_max_tokens(mut self, max_tokens: Option<NonZeroU32>) -> ModelInvocation {
        self.max_tokens = max_tokens;
        self
    }

    /// Sets the thinking switch.
    #[must_use]
    pub fn with_thinking(mut self, thinking: Option<bool>) -> ModelInvocation {
        self.thinking = thinking;
        self
    }
}

/// A prompt-local alias bound to one model and its fixed request settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelBinding {
    alias: String,
    description: String,
    id: ModelId,
    invocation: ModelInvocation,
    context: Option<NonZeroU32>,
    /// The maximum output tokens per completion, when set without a catalog
    /// record.
    max_output: Option<NonZeroU32>,
    /// The model's provider id, when the catalog names one.
    provider: Option<String>,
    /// The catalog's description of the bound model, when the binding was
    /// filled from the catalog.
    catalog: Option<ModelInfo>,
}

impl ModelBinding {
    /// Builds a binding from its alias, description, identity, invocation
    /// settings, and context window.
    #[must_use]
    pub fn new(
        alias: impl Into<String>,
        description: impl Into<String>,
        id: ModelId,
        invocation: ModelInvocation,
        context: impl Into<Option<NonZeroU32>>,
    ) -> Self {
        Self {
            alias: alias.into(),
            description: description.into(),
            id,
            invocation,
            context: context.into(),
            max_output: None,
            provider: None,
            catalog: None,
        }
    }

    /// Sets the maximum output token limit for a binding built without
    /// catalog info. A held catalog's `max_output` wins.
    #[must_use]
    pub fn with_max_output(mut self, max_output: impl Into<Option<NonZeroU32>>) -> Self {
        self.max_output = max_output.into();
        self
    }

    /// Sets the provider id for a binding built without catalog info. A held
    /// catalog's provider wins.
    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    /// Sets the catalog's description of the bound model, which
    /// [`render_info`](Self::render_info) returns.
    #[must_use]
    pub fn with_catalog_info(mut self, info: ModelInfo) -> Self {
        self.catalog = Some(info);
        self
    }

    /// Replaces the binding's request settings.
    #[must_use]
    pub fn with_invocation(mut self, invocation: ModelInvocation) -> Self {
        self.invocation = invocation;
        self
    }

    /// Returns the exact prompt-local alias.
    #[must_use]
    pub fn alias(&self) -> &str {
        &self.alias
    }

    /// Returns the description of the bound model.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Returns the stable identity of the bound model.
    #[must_use]
    pub fn id(&self) -> &ModelId {
        &self.id
    }

    /// Returns the binding's request settings.
    #[must_use]
    pub fn invocation(&self) -> &ModelInvocation {
        &self.invocation
    }

    /// Returns the context window size in tokens, when known.
    #[must_use]
    pub fn context(&self) -> Option<NonZeroU32> {
        self.context
    }

    /// Returns the maximum output tokens per completion, or `None` when
    /// neither a held catalog nor the binding's own field names one.
    ///
    /// A held catalog's `max_output` wins, because the catalog is the record
    /// the binding was filled from.
    #[must_use]
    pub fn max_output(&self) -> Option<NonZeroU32> {
        self.catalog
            .as_ref()
            .and_then(ModelInfo::max_output)
            .or(self.max_output)
    }

    /// Returns the provider id, or `None` when neither a held catalog nor the
    /// binding's own field names one.
    ///
    /// A held catalog's provider wins, because the catalog is the record the
    /// binding was filled from.
    #[must_use]
    pub fn provider(&self) -> Option<&str> {
        self.catalog
            .as_ref()
            .and_then(ModelInfo::provider)
            .or(self.provider.as_deref())
    }

    /// Returns the model info a section entry's render receives for this
    /// binding: the catalog's, when the binding holds it, or else one built
    /// from the binding's id, description, context window, max output, and
    /// provider that claims [`ThinkingMode::Never`], the claim that asks
    /// least of the model.
    #[must_use]
    pub fn render_info(&self) -> ModelInfo {
        if let Some(info) = &self.catalog {
            return info.clone();
        }
        let info = ModelInfo::new(
            self.id.clone(),
            self.description.clone(),
            self.context,
            Some(ThinkingMode::Never),
        )
        .with_max_output(self.max_output);
        match self.provider() {
            Some(provider) => info.with_provider(provider.to_owned()),
            None => info,
        }
    }

    /// Builds the [`CompletionOptions`] for a completion made under this
    /// binding, from the model's name and the binding's request settings.
    #[must_use]
    pub fn completion_options(&self) -> CompletionOptions {
        CompletionOptions::new(self.id.name()).with_invocation(self.invocation.clone())
    }
}

/// Per-call settings merged into a chat-completions request body.
///
/// Build one with [`CompletionOptions::new`] and its `with_*` setters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionOptions {
    /// The caller-facing model name sent on the wire.
    model: String,
    /// Every request setting the options apply, held as one value so the
    /// getters and the setters cannot disagree.
    invocation: ModelInvocation,
}

impl CompletionOptions {
    /// Builds options for `model`, with the temperature, token cap, and
    /// thinking switch set to `None`.
    #[must_use]
    pub fn new(model: impl Into<String>) -> CompletionOptions {
        CompletionOptions {
            model: model.into(),
            invocation: ModelInvocation::new(),
        }
    }

    /// Sets the sampling temperature after validating it is finite and within
    /// the backend-supported range `[0.0, 2.0]`.
    ///
    /// # Errors
    /// Returns the [`InvalidValue`](ErrorCode::InvalidValue) error of
    /// [`Temperature::new`] when `temperature` is `NaN` or an infinity, or
    /// falls outside `[0.0, 2.0]`, so only a valid temperature is sent.
    pub fn with_temperature(
        mut self,
        temperature: f64,
    ) -> std::result::Result<CompletionOptions, Error> {
        self.invocation.temperature = Some(Temperature::new(temperature)?);
        Ok(self)
    }

    /// Sets the maximum number of tokens to generate.
    ///
    /// The cap is a [`NonZeroU32`], so it always allows some output.
    #[must_use]
    pub fn with_max_tokens(mut self, max_tokens: NonZeroU32) -> CompletionOptions {
        self.invocation.max_tokens = Some(max_tokens);
        self
    }

    /// Sets the thinking switch, sent as `chat_template_kwargs.enable_thinking`.
    #[must_use]
    pub fn with_thinking(mut self, thinking: bool) -> CompletionOptions {
        self.invocation.thinking = Some(thinking);
        self
    }

    /// Replaces the request settings the options carry.
    ///
    /// A binding passes its own frozen [`ModelInvocation`] here, so the
    /// options apply exactly the settings the binding holds.
    #[must_use]
    pub fn with_invocation(mut self, invocation: ModelInvocation) -> CompletionOptions {
        self.invocation = invocation;
        self
    }

    /// Replaces the model name sent in the request and keeps every other
    /// setting.
    ///
    /// When the caller serves a request with a substitute for the bound model,
    /// it sets the substitute's name here so the request names it.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> CompletionOptions {
        self.model = model.into();
        self
    }

    /// Returns the caller-facing model name sent in the request.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns the request settings the options apply.
    #[must_use]
    pub fn invocation(&self) -> &ModelInvocation {
        &self.invocation
    }

    /// Returns the sampling temperature, when one was set.
    #[must_use]
    pub fn temperature(&self) -> Option<Temperature> {
        self.invocation.temperature
    }

    /// Returns the maximum number of tokens to generate, when a cap was set.
    #[must_use]
    pub fn max_tokens(&self) -> Option<NonZeroU32> {
        self.invocation.max_tokens
    }

    /// Returns the `enable_thinking` switch, when it was set.
    #[must_use]
    pub fn thinking(&self) -> Option<bool> {
        self.invocation.thinking
    }
}

/// One prompt's model set: the five role bindings that prompt builds, shared
/// unchanged by its section VMs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelSet {
    /// The bindings in the order they were pushed.
    bindings: Vec<ModelBinding>,
}

impl ModelSet {
    /// Returns bindings in the order they were pushed.
    #[must_use]
    pub fn bindings(&self) -> &[ModelBinding] {
        &self.bindings
    }

    /// Returns the binding for `alias`, if the set holds one.
    #[must_use]
    pub fn binding(&self, alias: &str) -> Option<&ModelBinding> {
        self.bindings.iter().find(|binding| binding.alias == alias)
    }

    /// Appends `binding` after every binding already in the set.
    pub fn push(&mut self, binding: ModelBinding) {
        self.bindings.push(binding);
    }
}

/// Builds the JSON body of a streaming chat-completions request.
///
/// The body names the model given by `options.model()` and holds `messages`
/// as `serde` writes them. Every request streams, so `stream` is always true.
/// The body also sets `stream_options.include_usage`. That asks the backend
/// to send token usage in a final chunk with an empty `choices` list, so
/// token counts still arrive when the reply streams as server-sent events.
///
/// When `tools` is `Some` and holds at least one tool, the body validates each
/// tool's [`ToolInfo::effective_wire_name`] and [`ToolInfo::input_schema`] via
/// [`validate_tool_schema`] and sends each tool in its `tools` array as an
/// `OpenAI` function tool. Each entry is an object with `type` set to
/// `"function"` and a `function` object that holds the tool's effective wire
/// `name`, `description`, and `parameters`. The body then also sets
/// `tool_choice` to `"auto"`. When `tools` is `None` or an empty slice, the
/// body omits both fields and the request is a plain chat completion.
///
/// The optional settings in `options` extend the body only when set.
/// `temperature` and `max_tokens` become fields of the same name. `thinking`
/// becomes `chat_template_kwargs.enable_thinking`.
///
/// # Errors
/// Returns an [`Error`] with code [`ErrorCode::InvalidValue`] when the
/// messages do not write as JSON, or do not write as an array of objects that
/// each have a string `role`, or [`ErrorCode::ToolSchemaInvalid`] when a tool
/// in a non-empty `tools` slice fails [`validate_tool_schema`] or shares an
/// effective wire name with an earlier tool.
pub fn build_request_body<M: Serialize>(
    messages: &[M],
    tools: Option<&[Arc<ToolInfo>]>,
    options: &CompletionOptions,
) -> Result<Value, Error> {
    let messages = serde_json::to_value(messages).map_err(|error| {
        Error::invalid_request("the messages could not be written as JSON").with_cause(&error)
    })?;
    build_request_body_inner(messages, tools, options)
}

fn build_request_body_inner(
    messages: Value,
    tools: Option<&[Arc<ToolInfo>]>,
    options: &CompletionOptions,
) -> Result<Value, Error> {
    let Value::Array(items) = &messages else {
        return Err(Error::invalid_request(
            "the messages did not write as a JSON array",
        ));
    };
    for (index, item) in items.iter().enumerate() {
        if !matches!(item.get("role"), Some(Value::String(_))) {
            return Err(Error::invalid_request(format!(
                "message {index} has no string `role`"
            )));
        }
    }
    let mut body = json!({
        "model": options.model(),
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    body["messages"] = messages;
    if let Some(tools) = tools.filter(|tools| !tools.is_empty()) {
        let mut seen = HashSet::with_capacity(tools.len());
        let mut wrapped = Vec::with_capacity(tools.len());
        for tool in tools {
            let wire_name = tool.effective_wire_name();
            validate_tool_schema(&wire_name, &tool.input_schema)?;
            if !seen.insert(wire_name.clone()) {
                return Err(make_schema_error(
                    "duplicate_name",
                    format!("duplicate tool wire name {wire_name:?}"),
                    &wire_name,
                ));
            }
            wrapped.push(json!({
                "type": "function",
                "function": {
                    "name": wire_name,
                    "description": &tool.description,
                    "parameters": &tool.input_schema,
                },
            }));
        }
        body["tools"] = Value::Array(wrapped);
        body["tool_choice"] = Value::String("auto".into());
    }
    if let Some(temperature) = options.temperature() {
        body["temperature"] = json!(temperature.get());
    }
    if let Some(max_tokens) = options.max_tokens() {
        body["max_tokens"] = json!(max_tokens.get());
    }
    if let Some(thinking) = options.thinking() {
        body["chat_template_kwargs"] = json!({
            "enable_thinking": thinking,
        });
    }
    Ok(body)
}
