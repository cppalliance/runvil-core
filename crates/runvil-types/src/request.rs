//! Model bindings and portable inference requests.

use std::collections::HashSet;
use std::fmt;
use std::num::NonZeroU32;
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;

use crate::catalog::{ModelId, ModelInfo};
use crate::error::{Error, ErrorCode, ErrorFact};
use crate::resolution::{Effort, resolve, setting_error};
use crate::tool::ToolInfo;
use crate::{BlockKind, Executor, Message};

#[cfg(test)]
#[path = "request-tests.rs"]
mod tests;

/// The largest sampling temperature the backend accepts.
const TEMPERATURE_MAX: f64 = 2.0;

/// Names who speaks one message in a conversation.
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
        let mut error = Error::from_text(ErrorCode::InvalidValue, text);
        error.facts.insert(ErrorFact::Name, Value::from(name));
        Err(error)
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
#[must_use]
pub fn make_schema_error(reason: &'static str, message: String, name: &str) -> Error {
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
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Temperature(f64);

impl Eq for Temperature {}

impl<'de> Deserialize<'de> for Temperature {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        Self::new(f64::deserialize(de)?).map_err(de::Error::custom)
    }
}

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

/// Requested handle settings. [`ModelBinding::configure`] merges changes and
/// [`ModelBinding::effective_options`] returns the validated selection.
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
    /// Requested thinking switch.
    pub thinking: Option<bool>,
    /// Literal or relative effort selection.
    pub effort: Option<Effort>,
    /// Native reasoning-token allowance.
    pub thinking_budget: Option<NonZeroU32>,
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

    /// Sets an advertised level, `"lowest"` or `"highest"`.
    #[must_use]
    pub fn with_effort(mut self, effort: impl Into<Effort>) -> Self {
        self.effort = Some(effort.into());
        self
    }

    /// Sets a positive native reasoning budget.
    #[must_use]
    pub fn with_thinking_budget(mut self, budget: NonZeroU32) -> Self {
        self.thinking_budget = Some(budget);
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
    required_thinking: Option<bool>,
    context: Option<NonZeroU32>,
    /// The maximum output tokens per completion, when set without a catalog
    /// record.
    max_output: Option<NonZeroU32>,
    /// The model's provider id, when the catalog names one.
    provider: Option<String>,
    /// The catalog's description of the bound model, when the binding was
    /// filled from the catalog.
    catalog: Option<Arc<ModelInfo>>,
}

impl ModelBinding {
    /// Builds a binding from its alias, description, identity, invocation
    /// settings, and context window. A thinking switch in the initial invocation
    /// is the role's binding requirement. Use [`Self::configure`] for a
    /// replaceable choice after construction.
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
            required_thinking: invocation.thinking,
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
        self.catalog = Some(Arc::new(info));
        self
    }

    /// Replaces all requested settings, preserving the role requirement.
    /// Use [`Self::configure`] for checked partial changes.
    #[must_use]
    pub fn with_invocation(mut self, invocation: ModelInvocation) -> Self {
        self.invocation = invocation;
        self
    }

    /// Returns the original role requirement, independent of handle overrides.
    #[must_use]
    pub fn required_thinking(&self) -> Option<bool> {
        self.required_thinking
    }

    /// Derives a new handle. Omitted temperature and output cap inherit.
    /// Any thinking, effort or budget selection replaces that entire group.
    /// `reset_thinking` implements `thinking = "default"`: restore the role
    /// requirement or provider default while preserving unrelated settings.
    ///
    /// # Errors
    /// Rejects a reset combined with a reasoning choice, role conflicts and
    /// invalid selections before the caller changes its current handle.
    pub fn configure(&self, changes: ModelInvocation, reset_thinking: bool) -> Result<Self, Error> {
        let selected = changes.thinking.is_some()
            || changes.effort.is_some()
            || changes.thinking_budget.is_some();
        if selected && reset_thinking {
            return Err(setting_error(
                self.id(),
                "conflicting_settings",
                "thinking = \"default\" must be the only reasoning selection",
            ));
        }
        let mut next = self.clone();
        let settings = &mut next.invocation;
        settings.temperature = changes.temperature.or(settings.temperature);
        settings.max_tokens = changes.max_tokens.or(settings.max_tokens);
        if selected || reset_thinking {
            settings.thinking = changes.thinking;
            settings.effort = changes.effort;
            settings.thinking_budget = changes.thinking_budget;
        }
        next.effective_options(false)?;
        Ok(next)
    }

    /// Resolves the requested settings against this handle's frozen catalog.
    /// Pass `true` when offering tools or continuing a tool exchange.
    ///
    /// # Errors
    /// Returns the same errors as [`InferenceOptions::resolve_for`], including
    /// `requirement_conflict` if an override breaks the original role contract.
    pub fn effective_options(&self, has_tools: bool) -> Result<InferenceOptions, Error> {
        let fallback;
        let info = if let Some(info) = self.catalog.as_deref() {
            info
        } else {
            fallback = self.render_info();
            &fallback
        };
        if self.id() != info.id() {
            return Err(setting_error(
                self.id(),
                "requirement_conflict",
                "binding and catalog identities differ",
            ));
        }
        resolve(
            info,
            InferenceOptions::from(&self.invocation),
            self.required_thinking,
            has_tools,
        )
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

    /// Returns the requested settings, preserving relative effort names.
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
            .as_deref()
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
            .as_deref()
            .and_then(ModelInfo::provider)
            .or(self.provider.as_deref())
    }

    /// Returns the model info a section entry's render receives for this
    /// binding: the catalog's, when the binding holds it, or else one built
    /// from the binding's id, description, context window, max output, and
    /// provider. A binding without a catalog has unknown reasoning support.
    #[must_use]
    pub fn render_info(&self) -> ModelInfo {
        if let Some(info) = self.catalog.as_deref() {
            return info.clone();
        }
        let info = ModelInfo::new(
            self.id.clone(),
            self.description.clone(),
            self.context,
            None,
        )
        .with_max_output(self.max_output);
        match self.provider() {
            Some(provider) => info.with_provider(provider.to_owned()),
            None => info,
        }
    }
}

/// Thinking requested for this turn. Resolution checks deployment support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Thinking {
    /// Request reasoning using the model's configured budget.
    Enabled,
    /// Request a turn without reasoning.
    Disabled,
    /// Let the model choose its reasoning budget.
    Adaptive,
}

/// Portable request settings. Model selection lives on the request alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceOptions {
    /// Sampling temperature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<Temperature>,
    /// Maximum generated tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<NonZeroU32>,
    /// Reasoning preference.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Thinking>,
    /// Ordered effort selection. After resolution this is a literal level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Native budget, not a guaranteed token count or spending limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<NonZeroU32>,
}

impl InferenceOptions {
    /// Sets an advertised level, `"lowest"` or `"highest"`.
    #[must_use]
    pub fn with_effort(mut self, effort: impl Into<Effort>) -> Self {
        self.effort = Some(effort.into());
        self
    }

    /// Sets a positive native reasoning budget.
    #[must_use]
    pub fn with_thinking_budget(mut self, budget: NonZeroU32) -> Self {
        self.thinking_budget = Some(budget);
        self
    }

    /// Requests thinking on, off or explicitly adaptive.
    #[must_use]
    pub fn with_thinking(mut self, thinking: Thinking) -> Self {
        self.thinking = Some(thinking);
        self
    }

    /// Sets the total generation cap, including reasoning where counted.
    #[must_use]
    pub fn with_max_tokens(mut self, cap: NonZeroU32) -> Self {
        self.max_tokens = Some(cap);
        self
    }

    /// Sets a validated sampling temperature.
    #[must_use]
    pub fn with_temperature(mut self, temperature: Temperature) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// Returns a validated selection without changing the request. First checks
    /// thinking and role compatibility, then selects any required on default,
    /// resolves ordered effort, checks combinations and limits, and finally
    /// checks sampling and tools. Only required transport defaults are injected.
    /// Pass `true` when offering tools or continuing an exchange.
    ///
    /// # Errors
    /// [`ErrorFact::Reason`] is `invalid_value` for malformed values or limits,
    /// `unknown_capability` for unverified reasoning, `unsupported_setting` for
    /// a setting the deployment lacks, `conflicting_settings` for incompatible
    /// choices, or `requirement_conflict` for a broken binding or frozen route.
    pub fn resolve_for(&self, info: &ModelInfo, has_tools: bool) -> Result<Self, Error> {
        resolve(info, self.clone(), None, has_tools)
    }
}

impl From<&ModelInvocation> for InferenceOptions {
    fn from(invocation: &ModelInvocation) -> Self {
        Self {
            temperature: invocation.temperature,
            max_tokens: invocation.max_tokens,
            effort: invocation.effort.clone(),
            thinking_budget: invocation.thinking_budget,
            thinking: invocation.thinking.map(|enabled| {
                if enabled {
                    Thinking::Enabled
                } else {
                    Thinking::Disabled
                }
            }),
        }
    }
}

/// The part of a tool definition that the model sees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDefinition {
    /// Effective wire name.
    pub name: String,
    /// Description shown to the model.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// JSON Schema for the arguments.
    pub input_schema: Value,
}

impl From<&ToolInfo> for ToolDefinition {
    fn from(tool: &ToolInfo) -> Self {
        Self {
            name: tool.effective_wire_name().into_owned(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
        }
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

/// A single validated invocation. Serialization sends the model name alone;
/// deserialization places that public selector in the Gateway namespace.
/// Resolve it locally and use [`Self::with_model`] to select a deployment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InferenceRequest {
    #[serde(serialize_with = "selector")]
    model: ModelId,
    messages: Vec<Message>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ToolDefinition>,
    #[serde(skip_serializing_if = "default_options")]
    options: InferenceOptions,
    #[serde(skip)]
    frozen: Option<Arc<FrozenSelection>>,
}

/// Local continuation guard. Only the effective options cross the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FrozenSelection {
    requested: InferenceOptions,
    info: Arc<ModelInfo>,
}

fn selector<S: Serializer>(model: &ModelId, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(model.name())
}

fn default_options(options: &InferenceOptions) -> bool {
    options == &InferenceOptions::default()
}

impl<'de> Deserialize<'de> for InferenceRequest {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            model: String,
            messages: Vec<Message>,
            #[serde(default)]
            tools: Vec<ToolDefinition>,
            #[serde(default)]
            options: InferenceOptions,
        }
        let wire = Wire::deserialize(de)?;
        let model = ModelId::gateway(wire.model).map_err(de::Error::custom)?;
        Self::new(model, wire.messages, wire.tools, wire.options).map_err(de::Error::custom)
    }
}

/// Whether the round advertises tools or continues a tool exchange.
/// Pass the full history, including any prefix reused from an earlier round.
#[must_use]
pub fn chat_has_tools<T>(messages: &[Message], tools: &[T]) -> bool {
    !tools.is_empty()
        || messages
            .iter()
            .any(|message| message.role == Role::Tool || message.tool_calls().next().is_some())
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
        tools: Vec<ToolDefinition>,
        options: InferenceOptions,
    ) -> Result<Self, Error> {
        validate_history(&messages)?;
        let mut seen = HashSet::with_capacity(tools.len());
        for tool in &tools {
            validate_tool_schema(&tool.name, &tool.input_schema)?;
            if !seen.insert(&tool.name) {
                return Err(make_schema_error(
                    "duplicate_name",
                    format!("duplicate tool wire name {:?}", tool.name),
                    &tool.name,
                ));
            }
        }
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
        tools: &[Arc<ToolInfo>],
    ) -> Result<Self, Error> {
        let mut request = Self::new(
            binding.id().clone(),
            messages,
            tools
                .iter()
                .map(|tool| ToolDefinition::from(tool.as_ref()))
                .collect(),
            binding.invocation().into(),
        )?;
        let effective = binding.effective_options(request.has_tools())?;
        if let Some(info) = &binding.catalog {
            request.freeze(Arc::clone(info), effective);
        } else {
            request.options = effective;
        }
        Ok(request)
    }

    fn has_tools(&self) -> bool {
        chat_has_tools(&self.messages, &self.tools)
    }

    fn freeze(&mut self, info: Arc<ModelInfo>, effective: InferenceOptions) {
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
    pub fn resolve_for(mut self, info: &ModelInfo) -> Result<Self, Error> {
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
            self.freeze(Arc::new(info.clone()), effective);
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
            crate::resolution::validate_tools(&selection.info, &self.options, self.has_tools())?;
        }
        Ok(self)
    }

    /// Selects a deployment for an unresolved request, for example after
    /// decoding a public selector at the Gateway.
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
    pub fn tools(&self) -> &[ToolDefinition] {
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

fn validate_history(messages: &[Message]) -> Result<(), Error> {
    let mut batch = HashSet::new();
    let mut pending = HashSet::new();
    let mut previous = None;
    for message in messages {
        message.validate()?;
        if message.role == Role::Tool {
            for block in &message.blocks {
                if let BlockKind::ToolResult(result) = &block.kind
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
            if previous != Some(Role::Assistant) || message.role != Role::Assistant {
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
                if call.executor == Executor::Client {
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
