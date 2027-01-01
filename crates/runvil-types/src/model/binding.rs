//! Settings for the models a prompt can use.

use std::num::NonZeroU32;
use std::sync::Arc;

use crate::inference::options::{resolve, setting_error};
use crate::{
    Error, ErrorCode, ErrorFact, InferenceOptions, ModelDescriptor, ModelId, ModelRole,
    ModelTarget, SamplingTemperature, ThinkingEffort, is_active_effort_name,
};

#[cfg(test)]
#[path = "binding-tests.rs"]
mod tests;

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

/// Settings you request when creating or adjusting a [`ModelBinding`].
///
/// An initial `thinking` choice in [`ModelBinding::new`] is a requirement.
/// Later, [`ModelBinding::configure`] keeps the current temperature and output
/// limit if omitted. Changing any of `thinking`, `effort`, or `thinking_budget`
/// replaces all three choices together. If the binding requires reasoning
/// off, requesting an effort level fails. To restore the initial requirement
/// or server default, call `binding.configure(changes, true)` with all three
/// reasoning fields set to `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ModelBindingOptions {
    /// The sampling temperature, when the binding's builder or a `models.use`
    /// option set one.
    ///
    /// It is a validated [`SamplingTemperature`], so the binding and the request carry
    /// only finite values within `[0.0, 2.0]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<SamplingTemperature>,
    /// The maximum number of tokens to generate, when the binding's builder or
    /// a `models.use` option set a cap.
    ///
    /// The cap is at least one, so it always allows some output.
    /// `models.use` rejects a zero cap when it is called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<NonZeroU32>,
    /// Requested thinking switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    /// Literal or relative effort selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<ThinkingEffort>,
    /// Native reasoning-token allowance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<NonZeroU32>,
}

impl ModelBindingOptions {
    /// Builds settings that set no temperature, token cap, or thinking
    /// switch.
    #[must_use]
    pub fn new() -> ModelBindingOptions {
        ModelBindingOptions::default()
    }

    /// Sets the sampling temperature.
    #[must_use]
    pub fn with_temperature(
        mut self,
        temperature: Option<SamplingTemperature>,
    ) -> ModelBindingOptions {
        self.temperature = temperature;
        self
    }

    /// Sets the maximum number of tokens to generate.
    #[must_use]
    pub fn with_max_tokens(mut self, max_tokens: Option<NonZeroU32>) -> ModelBindingOptions {
        self.max_tokens = max_tokens;
        self
    }

    /// Sets the thinking switch.
    #[must_use]
    pub fn with_thinking(mut self, thinking: Option<bool>) -> ModelBindingOptions {
        self.thinking = thinking;
        self
    }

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

    /// Returns `true` when no sampling, token-cap, or reasoning field is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.max_tokens.is_none()
            && self.thinking.is_none()
            && self.effort.is_none()
            && self.thinking_budget.is_none()
    }

    /// Validates internal option consistency and compatibility with
    /// `required_thinking` without requiring a concrete [`ModelDescriptor`].
    ///
    /// # Errors
    /// Returns [`Error`] with `ErrorFact::Reason` set to `"invalid_value"` for
    /// an inactive literal effort name, `"requirement_conflict"` when reasoning
    /// conflicts with `required_thinking`, or `"conflicting_settings"` when
    /// `thinking == Some(false)` is combined with `thinking_budget`.
    pub fn validate_pending(&self, required_thinking: Option<bool>) -> Result<(), Error> {
        if let Some(ThinkingEffort::Exact(level)) = &self.effort
            && !is_active_effort_name(level)
        {
            return Err(Error::setup(
                "invalid_value",
                "effort must name an active level, lowest or highest; use thinking to switch off",
            ));
        }
        // Some deployments allow effort while thinking is off. A native
        // thinking budget, unlike effort, always requires thinking on.
        if required_thinking.is_some_and(|required| {
            self.thinking.is_some_and(|on| on != required)
                || (!required && self.thinking_budget.is_some())
        }) {
            return Err(Error::setup(
                "requirement_conflict",
                "reasoning selection conflicts with the role's thinking requirement",
            ));
        }
        if self.thinking == Some(false) && self.thinking_budget.is_some() {
            return Err(Error::setup(
                "conflicting_settings",
                "selected reasoning controls require thinking on",
            ));
        }
        Ok(())
    }
}

const EMPTY_BINDING_OPTIONS: ModelBindingOptions = ModelBindingOptions {
    temperature: None,
    max_tokens: None,
    thinking: None,
    effort: None,
    thinking_budget: None,
};

/// A prompt handle that selects one model target and its request settings.
///
/// For example, a declared `reviewer` role can refer to a deployment with
/// reasoning required, while a catalog target stays pinned to one [`ModelId`].
/// Caller-supplied per-binding defaults (`binding_options`) stay separate from
/// `required_thinking` and Lua overrides (`invocation`), so `thinking = "default"`
/// in Lua resets reasoning overrides back to the caller binding or role
/// requirement baseline. [`Self::configure`] returns a new binding with checked
/// settings. Use [`Self::effective_options`] to see what the next call will
/// send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelBinding {
    target: ModelTarget,
    alias: String,
    description: String,
    id: ModelId,
    anonymous: bool,
    binding_options: Option<Box<ModelBindingOptions>>,
    invocation: ModelBindingOptions,
    required_thinking: Option<bool>,
    minimum_context: Option<NonZeroU32>,
    context: Option<NonZeroU32>,
    /// The maximum output tokens per completion, when set without a catalog
    /// record.
    max_output: Option<NonZeroU32>,
    /// The model's provider id, when the catalog names one.
    provider: Option<String>,
    /// The catalog's description of the bound model, when the binding was
    /// filled from the catalog.
    catalog: Option<Arc<ModelDescriptor>>,
}

impl ModelBinding {
    /// Builds a binding from its structured [`ModelTarget`], description,
    /// identity, invocation settings, and context window.
    ///
    /// A thinking switch in the initial invocation is the role's binding
    /// requirement. Use [`Self::with_binding_options`] for caller-supplied
    /// binding defaults and [`Self::configure`] for a replaceable choice in
    /// Lua after construction.
    #[must_use]
    pub fn new(
        target: ModelTarget,
        description: impl Into<String>,
        id: ModelId,
        invocation: ModelBindingOptions,
        context: impl Into<Option<NonZeroU32>>,
    ) -> Self {
        let alias = target.to_alias();
        Self {
            target,
            alias,
            description: description.into(),
            id,
            anonymous: false,
            binding_options: None,
            required_thinking: invocation.thinking,
            minimum_context: None,
            invocation,
            context: context.into(),
            max_output: None,
            provider: None,
            catalog: None,
        }
    }

    /// Builds a catalog-pinned binding directly from a [`ModelDescriptor`].
    #[must_use]
    pub fn catalog(info: ModelDescriptor) -> Self {
        let id = info.id().clone();
        let description = info.description().to_owned();
        let context = info.context();
        Self::new(
            ModelTarget::catalog(id.clone()),
            description,
            id,
            ModelBindingOptions::new(),
            context,
        )
        .with_catalog_info(info)
    }

    /// Builds a logical role awaiting a deployment.
    ///
    /// Its identity is local to the role and cannot be used for inference.
    /// Call [`Self::rebind`] first.
    ///
    /// # Panics
    /// Only if a validated role name violates the [`ModelId`] grammar.
    #[must_use]
    pub fn anonymous(role: ModelRole, thinking: Option<bool>) -> Self {
        #[expect(
            clippy::expect_used,
            reason = "every validated ModelRole satisfies the ModelId name grammar"
        )]
        let id = ModelId::new("role", role.as_str()).expect("valid model role");
        let mut binding = Self::new(
            ModelTarget::role(role),
            "",
            id,
            ModelBindingOptions::new(),
            None,
        )
        .with_required_thinking(thinking);
        binding.anonymous = true;
        binding
    }

    /// Returns the structured selection identity for this binding.
    #[must_use]
    pub fn target(&self) -> &ModelTarget {
        &self.target
    }

    /// The configured model's identity, when the role has been resolved.
    #[must_use]
    pub fn deployment(&self) -> Option<&ModelId> {
        (!self.anonymous).then_some(&self.id)
    }

    /// Sets the minimum context required by the prompt, independently of
    /// the current model's window or the reply reserve.
    #[must_use]
    pub fn with_minimum_context(mut self, minimum: Option<NonZeroU32>) -> Self {
        self.minimum_context = minimum;
        self
    }

    /// Returns the minimum context the role requires on any deployment.
    #[must_use]
    pub fn minimum_context(&self) -> Option<NonZeroU32> {
        self.minimum_context
    }

    /// Moves the role and its requested settings to the current deployment.
    /// Relative choices stay relative until the request is resolved.
    ///
    /// # Errors
    /// Rejects an unknown or insufficient required window, unmet thinking
    /// requirements and settings the current deployment cannot honor.
    pub fn rebind(&self, info: ModelDescriptor) -> Result<Self, Error> {
        let bare = Self::new(
            self.target.clone(),
            info.description(),
            info.id().clone(),
            ModelBindingOptions::new(),
            info.context(),
        )
        .with_required_thinking(self.required_thinking)
        .with_minimum_context(self.minimum_context)
        .with_catalog_info(info);
        if self.required_thinking.is_some() {
            bare.effective_options(false)?;
        }
        let with_caller = bare.with_binding_options(self.binding_options().clone());
        if !self.binding_options().is_empty() {
            with_caller.effective_options(false)?;
        }
        let binding = with_caller.with_invocation(self.invocation.clone());
        binding.effective_options(false)?;
        Ok(binding)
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
    pub fn with_catalog_info(mut self, info: ModelDescriptor) -> Self {
        self.catalog = Some(Arc::new(info));
        self
    }

    /// The original catalog entry, if bound. Clone the shared handle to
    /// retain the exact deployment profile when freezing a selection.
    #[must_use]
    pub fn catalog_info(&self) -> Option<&Arc<ModelDescriptor>> {
        self.catalog.as_ref()
    }

    /// Replaces all Lua-requested settings, preserving the role requirement
    /// and caller binding defaults. Use [`Self::configure`] for checked
    /// partial changes.
    #[must_use]
    pub fn with_invocation(mut self, invocation: ModelBindingOptions) -> Self {
        self.invocation = invocation;
        self
    }

    /// Sets the prompt-declared `thinking` requirement, independent of caller
    /// binding defaults and Lua overrides.
    #[must_use]
    pub fn with_required_thinking(mut self, required: Option<bool>) -> Self {
        self.required_thinking = required;
        self
    }

    /// Replaces the caller-supplied per-binding defaults (`runvil.toml`
    /// `[models]`, MCP `roles`, or CLI `--role`), preserving the role
    /// requirement and any Lua overrides.
    #[must_use]
    pub fn with_binding_options(mut self, options: ModelBindingOptions) -> Self {
        self.binding_options = (!options.is_empty()).then(|| Box::new(options));
        self
    }

    /// Returns the caller-supplied per-binding defaults before Lua overrides.
    #[must_use]
    pub fn binding_options(&self) -> &ModelBindingOptions {
        self.binding_options
            .as_deref()
            .unwrap_or(&EMPTY_BINDING_OPTIONS)
    }

    /// Returns the combined caller-binding and Lua-override settings before
    /// resolving against a [`ModelDescriptor`].
    ///
    /// `temperature` and `max_tokens` inherit independently from
    /// [`Self::binding_options`] when omitted in [`Self::invocation`]. Any
    /// reasoning choice (`thinking`, `effort`, or `thinking_budget`) in
    /// [`Self::invocation`] replaces the entire reasoning group from
    /// [`Self::binding_options`]; when all three are `None` in
    /// [`Self::invocation`] (including after `thinking = "default"`), the
    /// reasoning group falls back to [`Self::binding_options`].
    #[must_use]
    pub fn merged_options(&self) -> ModelBindingOptions {
        let caller = self.binding_options();
        let lua_reasoning = self.invocation.thinking.is_some()
            || self.invocation.effort.is_some()
            || self.invocation.thinking_budget.is_some();
        let (thinking, effort, thinking_budget) = if lua_reasoning {
            (
                self.invocation.thinking,
                self.invocation.effort.clone(),
                self.invocation.thinking_budget,
            )
        } else {
            (
                caller.thinking,
                caller.effort.clone(),
                caller.thinking_budget,
            )
        };
        ModelBindingOptions {
            temperature: self.invocation.temperature.or(caller.temperature),
            max_tokens: self.invocation.max_tokens.or(caller.max_tokens),
            thinking,
            effort,
            thinking_budget,
        }
    }

    /// Returns the original role requirement, independent of handle overrides.
    #[must_use]
    pub fn required_thinking(&self) -> Option<bool> {
        self.required_thinking
    }

    /// Derives a new handle. Omitted temperature and output cap inherit.
    /// Any thinking, effort or budget selection replaces that entire group.
    /// `reset_thinking` implements `thinking = "default"`: restore the caller
    /// binding defaults, role requirement, or provider default while
    /// preserving unrelated settings. For an anonymous role, deployment checks
    /// wait until [`Self::rebind`].
    ///
    /// # Errors
    /// Rejects a reset combined with a reasoning choice, role conflicts and
    /// invalid selections before the caller changes its current handle.
    pub fn configure(
        &self,
        changes: ModelBindingOptions,
        reset_thinking: bool,
    ) -> Result<Self, Error> {
        let selected = changes.thinking.is_some()
            || changes.effort.is_some()
            || changes.thinking_budget.is_some();
        if selected && reset_thinking {
            let message = "thinking = \"default\" must be the only reasoning selection";
            return Err(if self.anonymous {
                Error::setup("conflicting_settings", message)
            } else {
                setting_error(self.id(), "conflicting_settings", message)
            });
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
        // Anonymous handles retain the prompt's request until the caller
        // can check it against a deployment at live dispatch.
        if next.anonymous {
            next.check_pending()?;
        } else {
            next.effective_options(false)?;
        }
        Ok(next)
    }

    fn check_pending(&self) -> Result<(), Error> {
        self.binding_options()
            .validate_pending(self.required_thinking)?;
        self.merged_options()
            .validate_pending(self.required_thinking)
    }

    /// Resolves the requested settings against this handle's frozen catalog.
    /// Pass `true` when offering tools or continuing a tool exchange.
    ///
    /// # Errors
    /// Returns the same errors as [`InferenceOptions::resolve_for`], including
    /// `requirement_conflict` if an override breaks the original role contract.
    /// An anonymous role needs a deployment first. An unknown or too-small
    /// required window fails with [`ErrorCode::RequirementsUnmet`].
    pub fn effective_options(&self, has_tools: bool) -> Result<InferenceOptions, Error> {
        if self.anonymous {
            return Err(Error::phrased(ErrorCode::ModelRequired));
        }
        if let Some(minimum) = self.minimum_context
            && self.context.is_none_or(|actual| actual < minimum)
        {
            let actual = self
                .context
                .map_or_else(|| "unknown".to_owned(), |n| n.to_string());
            let mut error = Error::from_text(
                ErrorCode::RequirementsUnmet,
                format!(
                    "role '{}' requires a context of at least {minimum} tokens; the current window is {actual}",
                    self.alias
                ),
            );
            error
                .facts
                .insert(ErrorFact::Reason, "model_requirements".into());
            return Err(error);
        }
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
        let merged = self.merged_options();
        resolve(
            info,
            InferenceOptions::from(&merged),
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

    /// Returns the binding's identity. For an anonymous role this is local
    /// to the role. Use [`Self::deployment`] for a configured identity.
    #[must_use]
    pub fn id(&self) -> &ModelId {
        &self.id
    }

    /// Returns the requested settings, preserving relative effort names.
    #[must_use]
    pub fn invocation(&self) -> &ModelBindingOptions {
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
            .and_then(ModelDescriptor::max_output)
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
            .and_then(ModelDescriptor::provider)
            .or(self.provider.as_deref())
    }

    /// Returns the model info a section entry's render receives for this
    /// binding: the catalog's, when the binding holds it, or else one built
    /// from the binding's id, description, context window, max output, and
    /// provider. A binding without a catalog has unknown reasoning support.
    #[must_use]
    pub fn render_info(&self) -> ModelDescriptor {
        if let Some(info) = self.catalog.as_deref() {
            return info.clone();
        }
        let info = ModelDescriptor::new(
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

/// The models a prompt can use, listed in the order their bindings were added.
///
/// Add a [`ModelBinding`] for each name the prompt uses. Look up a name such as
/// `fast` with [`Self::binding`] to get the first matching model and its
/// request settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelBindings {
    /// The bindings in the order they were pushed.
    bindings: Vec<ModelBinding>,
}

impl ModelBindings {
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
