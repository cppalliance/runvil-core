//! Resolve the caller's settings against one model's capabilities.

use std::fmt;
use std::num::NonZeroU32;

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;

use crate::{
    ContextWindowLayout, Error, ErrorCode, ErrorFact, ModelBindingOptions, ModelControlSupport,
    ModelDescriptor, ModelId, ModelWorkload, ThinkingActivation, ThinkingEffort, ThinkingRequest,
    ThinkingSupport, is_active_effort_name, with_fact,
};

#[cfg(test)]
#[path = "options-tests.rs"]
mod tests;

/// The largest sampling temperature the backend accepts.
const TEMPERATURE_MAX: f64 = 2.0;

/// How much randomness the model uses when choosing the next token.
///
/// Lower values favor the most likely choices. Higher values allow more
/// variety. Set this in [`InferenceOptions`] to override the server default.
/// The value must be finite and between 0 and 2 inclusive. A server can set a
/// lower maximum or restrict when you can change it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct SamplingTemperature(f64);

#[cfg(feature = "schema")]
impl schemars::JsonSchema for SamplingTemperature {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("SamplingTemperature")
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "number",
            "minimum": 0.0,
            "maximum": 2.0,
            "description": "Finite sampling temperature within [0.0, 2.0]."
        })
    }
}

impl Eq for SamplingTemperature {}

impl<'de> Deserialize<'de> for SamplingTemperature {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TemperatureVisitor;

        impl de::Visitor<'_> for TemperatureVisitor {
            type Value = SamplingTemperature;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a finite number in [0.0, 2.0]")
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                SamplingTemperature::new(value).map_err(E::custom)
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "integers outside [0, 2] fail the range check in SamplingTemperature::new"
                )]
                let float = value as f64;
                SamplingTemperature::new(float).map_err(E::custom)
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "integers outside [0, 2] fail the range check in SamplingTemperature::new"
                )]
                let float = value as f64;
                SamplingTemperature::new(float).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(TemperatureVisitor)
    }
}

impl SamplingTemperature {
    /// Builds a temperature from a finite `value` within `[0.0, 2.0]`.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](ErrorCode::InvalidValue) error with the
    /// reason `not_finite` when `value` is `NaN` or an infinity, or
    /// `out_of_range` when it falls outside `[0.0, 2.0]`.
    pub fn new(value: f64) -> std::result::Result<SamplingTemperature, Error> {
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
        Ok(SamplingTemperature(value))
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

/// Settings for one model request: temperature, output limit, and reasoning
/// choices.
///
/// Start with [`Self::default`] to use server defaults. Set only what you need.
/// [`Self::resolve_for`] checks the combination against a catalog entry,
/// selects an exact effort level, and supplies any settings the server
/// requires. Pass `true` for a request that offers tools or continues a tool
/// exchange.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct InferenceOptions {
    /// Sampling temperature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<SamplingTemperature>,
    /// Maximum generated tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<NonZeroU32>,
    /// Reasoning preference.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingRequest>,
    /// Ordered effort selection. After resolution this is a literal level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<ThinkingEffort>,
    /// Native budget, not a guaranteed token count or spending limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<NonZeroU32>,
}

impl InferenceOptions {
    /// Sets an advertised level, `"lowest"` or `"highest"`.
    #[must_use]
    pub fn with_effort(mut self, effort: impl Into<ThinkingEffort>) -> Self {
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
    pub fn with_thinking(mut self, thinking: ThinkingRequest) -> Self {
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
    pub fn with_temperature(mut self, temperature: SamplingTemperature) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// Returns `true` when no sampling, token-cap, or reasoning field is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.max_tokens.is_none()
            && self.thinking.is_none()
            && self.effort.is_none()
            && self.thinking_budget.is_none()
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
    pub fn resolve_for(&self, info: &ModelDescriptor, has_tools: bool) -> Result<Self, Error> {
        resolve(info, self.clone(), None, has_tools)
    }
}

impl From<&ModelBindingOptions> for InferenceOptions {
    fn from(invocation: &ModelBindingOptions) -> Self {
        Self {
            temperature: invocation.temperature,
            max_tokens: invocation.max_tokens,
            effort: invocation.effort.clone(),
            thinking_budget: invocation.thinking_budget,
            thinking: invocation.thinking.map(|enabled| {
                if enabled {
                    ThinkingRequest::Enabled
                } else {
                    ThinkingRequest::Disabled
                }
            }),
        }
    }
}

pub(crate) fn setting_error(id: &ModelId, reason: &'static str, text: impl fmt::Display) -> Error {
    Error::setup(reason, format!("{}/{}: {text}", id.server(), id.name()))
}

impl ModelId {
    /// Reports a conflict between a selection requirement and this deployment.
    #[must_use]
    pub fn requirement_conflict(&self, text: impl fmt::Display) -> Error {
        setting_error(self, "requirement_conflict", text)
    }
}

impl ModelDescriptor {
    /// Whether the deployment and all capabilities used to resolve chat
    /// settings match. Presentation and lifecycle edits (`description`,
    /// `display_name`, `deprecation`, and `voices`) preserve the route.
    #[must_use]
    pub fn same_route(&self, other: &Self) -> bool {
        self.id == other.id
            && self.provider == other.provider
            && self.kind == other.kind
            && self.controls == other.controls
            && self.thinking == other.thinking
            && self.adaptive_thinking == other.adaptive_thinking
            && self.effort_levels == other.effort_levels
            && self.default_effort == other.default_effort
            && self.context == other.context
            && self.max_output == other.max_output
            && self.default_temperature == other.default_temperature
            && self.input == other.input
            && self.output == other.output
            && self.parallel_tool_calls == other.parallel_tool_calls
    }

    fn reject(&self, reason: &'static str, text: impl fmt::Display) -> Error {
        setting_error(self.id(), reason, text)
    }

    fn select_effort(
        &self,
        choice: &ThinkingEffort,
        requested_level: bool,
    ) -> Result<ThinkingEffort, Error> {
        let levels = self.effort_levels();
        let level = match choice {
            ThinkingEffort::Lowest => levels.first(),
            ThinkingEffort::Highest => levels.last(),
            ThinkingEffort::Exact(name) => levels.iter().find(|level| *level == name),
        };
        if let Some(level) = level {
            if !is_active_effort_name(level) {
                return Err(
                    self.reject("invalid_value", "catalog effort must name an active level")
                );
            }
            return Ok(ThinkingEffort::Exact(level.clone()));
        }
        let alternatives = if levels.is_empty() {
            "omit effort".to_owned()
        } else {
            format!("choose {} or highest", levels.join(", "))
        };
        let error = self.reject(
            "unsupported_setting",
            format_args!("effort {} unavailable; {alternatives}", choice.as_str()),
        );
        if requested_level && levels.iter().any(|level| is_active_effort_name(level)) {
            return Err(with_fact(error, ErrorFact::Name, "effort"));
        }
        Err(error)
    }

    fn check_mode(&self, enabled: bool, required: Option<bool>) -> Result<(), Error> {
        match self.thinking {
            None => Err(self.reject("unknown_capability", "thinking support is unknown")),
            Some(ThinkingSupport::Never) if enabled => Err(self.reject(
                if required == Some(true) {
                    "requirement_conflict"
                } else {
                    "unsupported_setting"
                },
                "thinking cannot be enabled",
            )),
            Some(ThinkingSupport::Always) if !enabled => Err(self.reject(
                if required == Some(false) {
                    "requirement_conflict"
                } else {
                    "unsupported_setting"
                },
                "thinking cannot be disabled",
            )),
            _ => Ok(()),
        }
    }

    fn select_thinking(
        &self,
        options: &mut InferenceOptions,
        required: Option<bool>,
    ) -> Result<(), Error> {
        let effort = options.effort.is_some();
        let budget = options.thinking_budget.is_some();
        let explicit = options
            .thinking
            .map(|mode| mode != ThinkingRequest::Disabled);
        let selection = explicit
            .or(required)
            .or_else(|| (effort || budget).then_some(true));
        let Some(enabled) = selection else {
            return Ok(());
        };
        let needs_on = budget || (effort && !self.controls.effort_when_off);
        if required.is_some_and(|role| role != enabled || (!role && needs_on)) {
            return Err(self.reject(
                "requirement_conflict",
                "reasoning selection conflicts with the role's thinking requirement",
            ));
        }
        if !enabled && needs_on {
            return Err(self.reject(
                "conflicting_settings",
                "selected reasoning controls require thinking on",
            ));
        }
        self.check_mode(enabled, required)?;
        if !enabled {
            options.thinking = Some(ThinkingRequest::Disabled);
            return Ok(());
        }
        if options.thinking == Some(ThinkingRequest::Adaptive) {
            if !self.adaptive_thinking {
                return Err(self.reject("unsupported_setting", "adaptive thinking unavailable"));
            }
            if budget {
                return Err(self.reject(
                    "conflicting_settings",
                    "adaptive thinking cannot use a manual budget",
                ));
            }
            return Ok(());
        }
        if !budget {
            match self.controls.thinking_on {
                ThinkingActivation::DefaultEffort if !effort => {
                    let name = self.default_effort().ok_or_else(|| {
                        self.reject(
                            "unknown_capability",
                            "thinking requires a known active default effort",
                        )
                    })?;
                    options.effort = Some(ThinkingEffort::Exact(name.to_owned()));
                }
                ThinkingActivation::Budget(tokens) => options.thinking_budget = Some(tokens),
                ThinkingActivation::Enabled | ThinkingActivation::DefaultEffort => {}
            }
        }
        options.thinking = Some(
            if self.adaptive_thinking && options.thinking_budget.is_none() {
                ThinkingRequest::Adaptive
            } else {
                ThinkingRequest::Enabled
            },
        );
        Ok(())
    }

    fn check_limits(&self, options: &InferenceOptions) -> Result<(), Error> {
        if let Some(cap) = options.max_tokens {
            if let Some(limit) = self.max_output
                && cap > limit
            {
                return Err(self.reject(
                    "invalid_value",
                    format_args!("max_tokens {cap} exceeds max_output {limit}"),
                ));
            }
            if self.controls.context_kind == ContextWindowLayout::Shared
                && let Some(window) = self.context
                && cap >= window
            {
                return Err(self.reject(
                    "invalid_value",
                    format_args!(
                        "max_tokens {cap} must leave room for input in shared context {window}"
                    ),
                ));
            }
        }
        let Some(budget) = options.thinking_budget else {
            return Ok(());
        };
        let Some(range) = &self.controls.budget_range else {
            return Err(self.reject("unsupported_setting", "native thinking_budget unavailable"));
        };
        if !range.contains(&budget) {
            return Err(self.reject(
                "invalid_value",
                format_args!(
                    "thinking_budget {budget} must be between {} and {}",
                    range.start(),
                    range.end()
                ),
            ));
        }
        if options.effort.is_some() && !self.controls.effort_with_budget {
            return Err(self.reject(
                "conflicting_settings",
                "choose effort or thinking_budget, not both",
            ));
        }
        if self.controls.budget_below_max_tokens
            && options.max_tokens.is_none_or(|cap| budget >= cap)
        {
            return Err(self.reject(
                "conflicting_settings",
                format_args!("thinking_budget {budget} requires max_tokens greater than {budget}"),
            ));
        }
        Ok(())
    }

    fn check_control(
        &self,
        options: &InferenceOptions,
        name: &str,
        support: ModelControlSupport,
    ) -> Result<(), Error> {
        match support {
            ModelControlSupport::Unsupported => {
                Err(self.reject("unsupported_setting", format_args!("{name} unavailable")))
            }
            ModelControlSupport::WithoutThinking => {
                let off = match options.thinking {
                    Some(mode) => mode == ThinkingRequest::Disabled,
                    None => match self.thinking {
                        Some(ThinkingSupport::Never) => true,
                        Some(ThinkingSupport::Switchable) => {
                            self.controls.default_thinking == Some(false)
                        }
                        Some(ThinkingSupport::Always) | None => false,
                    },
                };
                if off {
                    Ok(())
                } else {
                    Err(self.reject(
                        "conflicting_settings",
                        format_args!("set thinking to false to use {name} on this deployment"),
                    ))
                }
            }
            ModelControlSupport::Unknown | ModelControlSupport::Supported => Ok(()),
        }
    }

    /// Checks whether the provider still serves the requested model itself.
    ///
    /// A date or a suggested replacement alone does not block use.
    ///
    /// # Errors
    /// Returns `model_unavailable` for `retired` and `rerouted`. Choose a
    /// different model explicitly. The catalog and selection stay unchanged.
    ///
    /// # Examples
    /// ```text
    /// info.validate_available()?;
    /// info.validate_image_output()?;
    /// ```
    pub fn validate_available(&self) -> Result<(), Error> {
        if let Some(entry) = self.deprecation()
            && matches!(entry.status.as_str(), "retired" | "rerouted")
        {
            let suggestion = entry.replacement.as_deref().map_or_else(
                || "choose another model".to_owned(),
                |name| format!("consider {name} instead"),
            );
            return Err(self.reject(
                "model_unavailable",
                format_args!("model is {}; {suggestion}", entry.status),
            ));
        }
        Ok(())
    }

    /// Checks availability and workload before using a chat transport.
    ///
    /// An unknown workload is allowed. Check the modalities separately.
    ///
    /// # Errors
    /// Returns `model_unavailable` as in [`Self::validate_available`] or
    /// `unsupported_workload` for a known non-chat model. Choose a chat model.
    ///
    /// # Examples
    /// ```text
    /// info.validate_chat()?;
    /// info.validate_text_output()?;
    /// ```
    pub fn validate_chat(&self) -> Result<(), Error> {
        self.validate_available()?;
        if let Some(kind) = self.kind
            && kind != ModelWorkload::Chat
        {
            return Err(self.reject(
                "unsupported_workload",
                format_args!("expected chat, found {kind} workload"),
            ));
        }
        Ok(())
    }

    fn check_ability(&self, supported: Option<bool>, ability: &str) -> Result<(), Error> {
        if supported == Some(false) {
            return Err(self.reject("unsupported_setting", format_args!("cannot {ability}")));
        }
        Ok(())
    }

    /// Checks text output, allowing unknown support.
    ///
    /// # Errors
    /// Returns `unsupported_setting` for an explicit refusal. Choose a model
    /// that can produce text.
    ///
    /// # Examples
    /// ```text
    /// info.validate_text_output()?;
    /// ```
    pub fn validate_text_output(&self) -> Result<(), Error> {
        self.check_ability(self.output.text, "produce text")
    }

    /// Checks image input independently of image output, allowing unknown support.
    ///
    /// # Errors
    /// Returns `unsupported_setting` for an explicit refusal. Remove the
    /// images or choose a model that can read them.
    ///
    /// # Examples
    /// ```text
    /// info.validate_image_input()?;
    /// ```
    pub fn validate_image_input(&self) -> Result<(), Error> {
        self.check_ability(self.input.image, "read images")
    }

    /// Checks image output independently of image input, allowing unknown support.
    ///
    /// # Errors
    /// Returns `unsupported_setting` for an explicit refusal. Choose a model
    /// that can produce images.
    ///
    /// # Examples
    /// ```text
    /// info.validate_image_output()?;
    /// ```
    pub fn validate_image_output(&self) -> Result<(), Error> {
        self.check_ability(self.output.image, "produce images")
    }

    /// Checks only the restriction on using tools and image input together.
    ///
    /// Unknown combinations pass. Check each individual ability first.
    ///
    /// # Errors
    /// Returns `unsupported_setting` for an explicit refusal. Separate the
    /// requests or choose a model that supports the combination.
    ///
    /// # Examples
    /// ```text
    /// info.validate_tools(options)?;
    /// info.validate_image_input()?;
    /// info.validate_tools_with_image_input()?;
    /// ```
    pub fn validate_tools_with_image_input(&self) -> Result<(), Error> {
        self.check_ability(
            self.controls.tools_with_image_input,
            "call tools while reading images",
        )
    }

    /// Checks tool support without reselecting effective reasoning settings.
    ///
    /// # Errors
    /// Returns `unsupported_setting` if this model rejects tools or
    /// `conflicting_settings` if tools require thinking to be off.
    pub fn validate_tools(&self, options: &InferenceOptions) -> Result<(), Error> {
        self.check_control(options, "tools", self.controls.tools)
    }
}

pub(crate) fn resolve(
    info: &ModelDescriptor,
    mut options: InferenceOptions,
    required: Option<bool>,
    has_tools: bool,
) -> Result<InferenceOptions, Error> {
    if let Some(ThinkingEffort::Exact(level)) = &options.effort
        && !is_active_effort_name(level)
    {
        return Err(info.reject(
            "invalid_value",
            "effort must name an active level, lowest or highest; use thinking to switch off",
        ));
    }
    // Turning thinking on can supply a catalog default, not a caller preference.
    let requested_level = matches!(options.effort, Some(ThinkingEffort::Exact(_)));
    info.select_thinking(&mut options, required)?;
    if let Some(choice) = &options.effort {
        options.effort = Some(info.select_effort(choice, requested_level)?);
    }
    options.max_tokens = options.max_tokens.or(info.controls.default_max_tokens);
    info.check_limits(&options)?;
    if let Some(temperature) = options.temperature {
        info.check_control(&options, "temperature", info.controls.temperature)?;
        if let Some(limit) = info.controls.max_temperature
            && temperature.get() > limit.get()
        {
            return Err(info.reject(
                "invalid_value",
                format_args!(
                    "temperature {} exceeds deployment limit {}",
                    temperature.get(),
                    limit.get()
                ),
            ));
        }
    }
    if has_tools {
        info.validate_tools(&options)?;
    }
    Ok(options)
}
