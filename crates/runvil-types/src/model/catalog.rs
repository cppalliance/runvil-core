//! Public model vocabulary: stable identity, catalog, and model info.
//!
//! The caller supplies a [`ModelCatalog`], and catalog entries are named by
//! their validated [`ModelId`]. These types are the shared vocabulary every
//! caller may name, with no transport, binding, or invocation machinery.

use std::collections::HashSet;
use std::fmt;
use std::num::NonZeroU32;
use std::ops::RangeInclusive;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};

use crate::{
    Error, SamplingTemperature, ThinkingActivation, ThinkingSupport, make_invalid_id_error,
};

/// The server and model name that together identify one model.
///
/// Use both parts to look up a model in the catalog or send it a request. Two
/// servers can offer the same name. Both parts must be nonempty and free of
/// control characters. The name must contain a character other than whitespace.
/// [`ModelId::new`] keeps the exact spelling.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub struct ModelId {
    server: String,
    name: String,
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for ModelId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("ModelId")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        #[derive(schemars::JsonSchema)]
        #[serde(deny_unknown_fields)]
        #[expect(
            dead_code,
            reason = "fields exist solely to generate the matching JSON Schema"
        )]
        struct ModelIdWire {
            /// Server namespace.
            server: String,
            /// Model name on that server.
            name: String,
        }

        ModelIdWire::json_schema(generator)
    }
}

impl<'de> Deserialize<'de> for ModelId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            server: String,
            name: String,
        }

        let wire = Wire::deserialize(deserializer)?;
        ModelId::new(wire.server, wire.name).map_err(serde::de::Error::custom)
    }
}

impl ModelId {
    /// Builds an identity from its server namespace and model name.
    ///
    /// # Errors
    /// Returns [`InvalidValue`](crate::ErrorCode::InvalidValue) for an empty
    /// server, a blank name or a control character in either part.
    pub fn new(
        server: impl Into<String>,
        name: impl Into<String>,
    ) -> std::result::Result<ModelId, Error> {
        let server = server.into();
        let name = name.into();
        Self::validate("server", &server)?;
        Self::validate("name", &name)?;
        if name.trim().is_empty() {
            return Err(make_invalid_id_error(
                "invalid model id: name must not be blank".into(),
                &name,
            ));
        }
        Ok(Self { server, name })
    }

    /// Validates one identity component, naming the field in any error.
    ///
    /// Rejection is by Unicode scalar, not raw byte: every control
    /// character is refused, including C1 controls such as U+0085 (NEL) whose
    /// UTF-8 encoding a byte-range scan would miss.
    fn validate(field: &'static str, value: &str) -> std::result::Result<(), Error> {
        let reason = if value.is_empty() {
            "must not be empty"
        } else if value.chars().any(char::is_control) {
            "must not contain a control character"
        } else {
            return Ok(());
        };
        Err(make_invalid_id_error(
            format!("invalid model id: {field} {reason}"),
            value,
        ))
    }

    /// Returns the server namespace.
    #[must_use]
    pub fn server(&self) -> &str {
        &self.server
    }

    /// Returns the model name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Which tokens count toward the model's context window, the token limit
/// reported in [`ModelDescriptor::context`].
///
/// With `Shared` (the default), input and output share that limit. With
/// `Independent`, the window limits only input and output has its own limit.
/// [`ModelControls::max_input`] can further restrict input in either layout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ContextWindowLayout {
    /// Input and generation share a window. The conservative default.
    #[default]
    Shared,
    /// The context limits input only. Generation has its own limit.
    Independent,
}

/// Whether a server accepts an explicit temperature or the use of tools.
///
/// The catalog reports each separately in [`ModelControls`]. For
/// `WithoutThinking`, Runvil accepts the setting only with reasoning off.
/// You can turn reasoning off explicitly on a switchable model. You can
/// also omit the switch if the catalog says reasoning is always off or
/// off by default. `Unknown` lets the request proceed, but the server may
/// still reject it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ModelControlSupport {
    /// Keep ordinary calls working when discovery omits this fact.
    #[default]
    Unknown,
    /// Supported with or without thinking.
    Supported,
    /// Supported only when thinking is off.
    WithoutThinking,
    /// Rejected on this deployment.
    Unsupported,
}

/// Rules and defaults for a model on a particular server.
///
/// Supply these facts with [`ModelDescriptor::with_controls`] so Runvil can
/// check requests. A supported setting is one the caller may choose. A default
/// describes what happens when the caller omits it. For example, a model may
/// let you turn reasoning on but normally run with it off.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag records a separate verified deployment capability"
)]
#[serde(default, deny_unknown_fields)]
pub struct ModelControls {
    /// How input and output share the window.
    pub context_kind: ContextWindowLayout,
    /// Additional input-only cap, applied after subtracting any reply reserve.
    pub max_input: Option<NonZeroU32>,
    /// Output cap the transport must send if the caller omits one.
    /// Leave unset for a provider-managed default.
    pub default_max_tokens: Option<NonZeroU32>,
    /// Whether a switchable deployment thinks when the caller omits the switch.
    /// Used to check conflicts, not to inject a request setting.
    pub default_thinking: Option<bool>,
    /// The caller verified both settings of this deployment's boolean chat
    /// template switch. Requires [`ThinkingSupport::Switchable`]. A model name or
    /// a reported thinking mode alone cannot establish this fact.
    pub verified_template_switch: bool,
    /// Rule for enabling thinking without an explicit native budget.
    pub thinking_on: ThinkingActivation,
    /// Inclusive native reasoning-token bounds, both positive.
    pub budget_range: Option<RangeInclusive<NonZeroU32>>,
    /// A budget must leave at least one token inside the generation cap.
    pub budget_below_max_tokens: bool,
    /// The deployment honors a budget and effort simultaneously.
    pub effort_with_budget: bool,
    /// Effort controls response work independently when thinking is off.
    pub effort_when_off: bool,
    /// Restrictions on an explicit sampling temperature.
    pub temperature: ModelControlSupport,
    /// Inclusive upper bound in addition to the portable range of 0 through 2.
    pub max_temperature: Option<SamplingTemperature>,
    /// Restrictions on offering tools or continuing a tool exchange.
    pub tools: ModelControlSupport,
    /// Reports whether tools and image input work in the same request.
    /// `None` means unknown, even when each works separately.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools_with_image_input: Option<bool>,
}

/// The kind of work a model does, such as chat or speech synthesis.
///
/// Use the catalog's [`ModelDescriptor::kind`] to find models for the task. For
/// example, a transcription model turns speech into text, while a speech model
/// turns text into audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ModelWorkload {
    /// Chat completions (`POST /v1/chat/completions`).
    Chat,
    /// Text embeddings (`POST /v1/embeddings`).
    Embedding,
    /// Classification or reranking.
    Classifier,
    /// Speech synthesis (`POST /v1/audio/speech`).
    Speech,
    /// Speech-to-text transcription (`POST /v1/audio/transcriptions`).
    Transcription,
    /// Image generation.
    Image,
    /// Video generation.
    Video,
}

impl ModelWorkload {
    /// Every model kind, in declaration order.
    pub const ALL: [ModelWorkload; 7] = [
        ModelWorkload::Chat,
        ModelWorkload::Embedding,
        ModelWorkload::Classifier,
        ModelWorkload::Speech,
        ModelWorkload::Transcription,
        ModelWorkload::Image,
        ModelWorkload::Video,
    ];

    /// Returns the lowercase wire name for this workload kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            ModelWorkload::Chat => "chat",
            ModelWorkload::Embedding => "embedding",
            ModelWorkload::Classifier => "classifier",
            ModelWorkload::Speech => "speech",
            ModelWorkload::Transcription => "transcription",
            ModelWorkload::Image => "image",
            ModelWorkload::Video => "video",
        }
    }
}

impl fmt::Display for ModelWorkload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Supported input modalities reported by a catalog for one model.
///
/// Each field distinguishes confirmed support (`Some(true)`), confirmed
/// non-support (`Some(false)`), and unreported metadata (`None`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
pub struct InputModalities {
    /// Accepts text input, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<bool>,
    /// Accepts image input, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<bool>,
    /// Accepts audio input, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<bool>,
    /// Accepts video input, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<bool>,
    /// Accepts PDF document input, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pdf: Option<bool>,
}

impl InputModalities {
    /// Returns whether every input modality is unknown (`None`).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.text.is_none()
            && self.image.is_none()
            && self.audio.is_none()
            && self.video.is_none()
            && self.pdf.is_none()
    }
}

/// Supported output modalities reported by a catalog for one model.
///
/// Each field distinguishes confirmed support (`Some(true)`), confirmed
/// non-support (`Some(false)`), and unreported metadata (`None`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
pub struct OutputModalities {
    /// Emits text output, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<bool>,
    /// Emits image output, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<bool>,
    /// Emits audio output, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<bool>,
    /// Emits video output, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<bool>,
    /// Emits vector embeddings, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding: Option<bool>,
    /// Emits generated files, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<bool>,
}

impl OutputModalities {
    /// Returns whether every output modality is unknown (`None`).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.text.is_none()
            && self.image.is_none()
            && self.audio.is_none()
            && self.video.is_none()
            && self.embedding.is_none()
            && self.file.is_none()
    }
}

/// Deprecation or shutdown metadata reported by a catalog for one model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ModelDeprecation {
    /// Lifecycle status reported by the catalog (for example `"deprecated"` or `"shutdown"`).
    pub status: String,
    /// Announced retirement or shutdown date (`YYYY-MM-DD`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Recommended or automatic replacement model ID, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement: Option<String>,
}

/// What the catalog reports about one model on one server.
///
/// Check the kind of work it does, the number of tokens it can handle, and the
/// settings it accepts before choosing it. An optional field set to `None`
/// means the catalog did not supply that fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ModelDescriptor {
    /// The model's stable identity.
    pub id: ModelId,
    /// The workload the model serves, when the server reports one.
    pub kind: Option<ModelWorkload>,
    /// Human-readable display title, when the catalog supplies one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Prose describing the model.
    pub description: String,
    /// The model's context window in tokens, when the server reports one.
    pub context: Option<NonZeroU32>,
    /// Deployment limits and control combinations.
    pub controls: ModelControls,
    /// Whether the model can emit thinking tokens, when the server reports it.
    pub thinking: Option<ThinkingSupport>,
    /// The provider id the catalog names for the model, when present.
    pub provider: Option<String>,
    /// The maximum output tokens the model can emit per completion, when
    /// the server reports one.
    pub max_output: Option<NonZeroU32>,
    /// The sampling temperature applied when a request omits one, when the
    /// server reports one.
    pub default_temperature: Option<SamplingTemperature>,
    /// Supported input modalities, distinguishing unknown from unsupported.
    #[serde(default, skip_serializing_if = "InputModalities::is_empty")]
    pub input: InputModalities,
    /// Supported output modalities, distinguishing unknown from unsupported.
    #[serde(default, skip_serializing_if = "OutputModalities::is_empty")]
    pub output: OutputModalities,
    /// Whether the model can emit parallel tool calls.
    pub parallel_tool_calls: bool,
    /// Active reasoning levels in ascending effort order, excluding off.
    pub effort_levels: Vec<String>,
    /// The default active effort when thinking is enabled. A deployment
    /// can still default to thinking off when all controls are omitted.
    pub default_effort: Option<String>,
    /// Whether the model adaptively chooses how much to think per request.
    pub adaptive_thinking: bool,
    /// The voices the model offers for speech synthesis.
    pub voices: Vec<String>,
    /// Lifecycle deprecation or shutdown metadata, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecation: Option<Box<ModelDeprecation>>,
}

impl ModelDescriptor {
    /// Builds a `ModelDescriptor` from its identity and core catalog fields, with
    /// optional capability fields set to their defaults.
    #[must_use]
    pub fn new(
        id: ModelId,
        description: impl Into<String>,
        context: impl Into<Option<NonZeroU32>>,
        thinking: impl Into<Option<ThinkingSupport>>,
    ) -> ModelDescriptor {
        ModelDescriptor {
            id,
            kind: None,
            display_name: None,
            description: description.into(),
            context: context.into(),
            controls: ModelControls::default(),
            thinking: thinking.into(),
            provider: None,
            max_output: None,
            default_temperature: None,
            input: InputModalities::default(),
            output: OutputModalities::default(),
            parallel_tool_calls: false,
            effort_levels: Vec::new(),
            default_effort: None,
            adaptive_thinking: false,
            voices: Vec::new(),
            deprecation: None,
        }
    }

    /// Sets deployment limits and control combinations.
    #[must_use]
    pub fn with_controls(mut self, controls: ModelControls) -> Self {
        self.controls = controls;
        self
    }

    /// Sets the workload kind the catalog names for this model.
    #[must_use]
    pub fn with_kind(mut self, kind: impl Into<Option<ModelWorkload>>) -> Self {
        self.kind = kind.into();
        self
    }

    /// Sets the human-readable display title for this model.
    #[must_use]
    pub fn with_display_name(mut self, display_name: impl Into<String>) -> Self {
        self.display_name = Some(display_name.into());
        self
    }

    /// Sets the provider id the catalog names for this model.
    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    /// Sets the maximum output tokens the model can emit per completion.
    #[must_use]
    pub fn with_max_output(mut self, max_output: impl Into<Option<NonZeroU32>>) -> Self {
        self.max_output = max_output.into();
        self
    }

    /// Sets the default sampling temperature advertised for this model.
    #[must_use]
    pub fn with_default_temperature(
        mut self,
        default_temperature: impl Into<Option<SamplingTemperature>>,
    ) -> Self {
        self.default_temperature = default_temperature.into();
        self
    }

    /// Sets whether the model accepts image inputs (`Some(true)`, `Some(false)`,
    /// or `None` when unknown).
    #[must_use]
    pub fn with_images(mut self, images: impl Into<Option<bool>>) -> Self {
        self.input.image = images.into();
        self
    }

    /// Sets the model's supported input modalities.
    #[must_use]
    pub fn with_input(mut self, input: InputModalities) -> Self {
        self.input = input;
        self
    }

    /// Sets the model's supported output modalities.
    #[must_use]
    pub fn with_output(mut self, output: OutputModalities) -> Self {
        self.output = output;
        self
    }

    /// Sets lifecycle deprecation or shutdown metadata for this model.
    #[must_use]
    pub fn with_deprecation(mut self, deprecation: ModelDeprecation) -> Self {
        self.deprecation = Some(Box::new(deprecation));
        self
    }

    /// Sets whether the model can emit parallel tool calls.
    #[must_use]
    pub fn with_parallel_tool_calls(mut self, parallel_tool_calls: bool) -> Self {
        self.parallel_tool_calls = parallel_tool_calls;
        self
    }

    /// Sets the reasoning-effort levels the model accepts.
    #[must_use]
    pub fn with_effort_levels(mut self, effort_levels: Vec<String>) -> Self {
        self.effort_levels = effort_levels;
        self
    }

    /// Sets the default reasoning-effort level advertised for this model.
    #[must_use]
    pub fn with_default_effort(mut self, default_effort: impl Into<String>) -> Self {
        self.default_effort = Some(default_effort.into());
        self
    }

    /// Sets whether the model adaptively chooses how much to think per request.
    #[must_use]
    pub fn with_adaptive_thinking(mut self, adaptive_thinking: bool) -> Self {
        self.adaptive_thinking = adaptive_thinking;
        self
    }

    /// Sets the voices the model offers for speech synthesis.
    #[must_use]
    pub fn with_voices(mut self, voices: Vec<String>) -> Self {
        self.voices = voices;
        self
    }

    /// Returns the stable identity.
    #[must_use]
    pub fn id(&self) -> &ModelId {
        &self.id
    }

    /// Returns the workload kind, when the catalog names one.
    #[must_use]
    pub fn kind(&self) -> Option<ModelWorkload> {
        self.kind
    }

    /// Returns the human-readable display title, when supplied.
    #[must_use]
    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    /// Returns the prose that describes the model.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Returns the context window size in tokens, when known.
    #[must_use]
    pub fn context(&self) -> Option<NonZeroU32> {
        self.context
    }

    /// Returns the thinking capability, when known.
    #[must_use]
    pub fn thinking(&self) -> Option<ThinkingSupport> {
        self.thinking
    }

    /// Returns the provider id, or `None` when the catalog names none.
    #[must_use]
    pub fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    /// Returns the maximum output tokens per completion, when known.
    #[must_use]
    pub fn max_output(&self) -> Option<NonZeroU32> {
        self.max_output
    }

    /// Returns the default sampling temperature, when known.
    #[must_use]
    pub fn default_temperature(&self) -> Option<SamplingTemperature> {
        self.default_temperature
    }

    /// Returns whether the model accepts image inputs, when known.
    #[must_use]
    pub fn images(&self) -> Option<bool> {
        self.input.image
    }

    /// Returns the model's supported input modalities.
    #[must_use]
    pub fn input(&self) -> InputModalities {
        self.input
    }

    /// Returns the model's supported output modalities.
    #[must_use]
    pub fn output(&self) -> OutputModalities {
        self.output
    }

    /// Returns lifecycle deprecation or shutdown metadata, when present.
    #[must_use]
    pub fn deprecation(&self) -> Option<&ModelDeprecation> {
        self.deprecation.as_deref()
    }

    /// Returns whether the model can emit parallel tool calls.
    #[must_use]
    pub fn parallel_tool_calls(&self) -> bool {
        self.parallel_tool_calls
    }

    /// Returns the reasoning-effort levels the model accepts.
    #[must_use]
    pub fn effort_levels(&self) -> &[String] {
        &self.effort_levels
    }

    /// Returns the default active level, when known. See
    /// [`ModelControls::default_thinking`] for the default switch position.
    #[must_use]
    pub fn default_effort(&self) -> Option<&str> {
        self.default_effort.as_deref()
    }

    /// Returns whether the model adaptively chooses how much to think per
    /// request.
    #[must_use]
    pub fn adaptive_thinking(&self) -> bool {
        self.adaptive_thinking
    }

    /// Returns the voices the model offers for speech synthesis.
    #[must_use]
    pub fn voices(&self) -> &[String] {
        &self.voices
    }
}

/// The models a broker makes available, in the order it lists them.
///
/// Build the catalog from one [`ModelDescriptor`] per model. Each [`ModelId`]
/// must be unique. Use [`Self::get`] to look up a selection. Catalog order
/// determines listing order. Only an explicit selection binds a default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCatalog {
    // A run and its replay driver can keep the same immutable catalog.
    models: Arc<[ModelDescriptor]>,
}

impl ModelCatalog {
    /// Builds a catalog from `ModelDescriptor` values, keeping the order they are
    /// given in.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](crate::ErrorCode::InvalidValue) error when two
    /// `ModelDescriptor` values share one stable [`ModelId`], so each identity in
    /// the catalog names exactly one model info.
    pub fn new(
        models: impl IntoIterator<Item = ModelDescriptor>,
    ) -> std::result::Result<ModelCatalog, Error> {
        let models: Vec<ModelDescriptor> = models.into_iter().collect();
        let mut seen = HashSet::with_capacity(models.len());
        for model in &models {
            if !seen.insert(model.id()) {
                let identity = format!("{}/{}", model.id().server(), model.id().name());
                return Err(make_invalid_id_error(
                    format!("duplicate model identity in catalog: {identity}"),
                    &identity,
                ));
            }
        }
        Ok(Self {
            models: models.into(),
        })
    }

    /// Returns an empty catalog.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Returns every model info.
    #[must_use]
    pub fn models(&self) -> &[ModelDescriptor] {
        &self.models
    }

    /// Looks up a model info by stable identity.
    #[must_use]
    pub fn get(&self, id: &ModelId) -> Option<&ModelDescriptor> {
        self.models.iter().find(|model| model.id() == id)
    }

    /// Returns whether the catalog contains a model info with `id`.
    #[must_use]
    pub fn contains(&self, id: &ModelId) -> bool {
        self.get(id).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_c0_c1_and_other_control_scalars() {
        // The C0 record separator (U+001E) must never survive into an id.
        assert!(ModelId::new("test", "a\u{001e}b").is_err());
        // A C1 control (NEL, U+0085) whose UTF-8 bytes (0xC2 0x85) a byte-range
        // scan would miss but a scalar `is_control` scan rejects.
        assert!(ModelId::new("test", "a\u{0085}b").is_err());
        // DEL (U+007F) and NUL are refused too.
        assert!(ModelId::new("test", "a\u{007f}b").is_err());
        assert!(ModelId::new("srv\u{0000}", "name").is_err());
        // A benign multi-byte non-ASCII name is still accepted.
        assert!(ModelId::new("test", "café-模型").is_ok());
    }

    #[test]
    fn model_id_rejects_empty_and_control_characters() {
        let message = |result: std::result::Result<ModelId, Error>| {
            result
                .expect_err("the model id must be rejected")
                .to_string()
        };
        assert_eq!(
            message(ModelId::new("test", "")),
            "invalid model id: name must not be empty"
        );
        assert_eq!(
            message(ModelId::new("", "name")),
            "invalid model id: server must not be empty"
        );
        assert_eq!(
            message(ModelId::new("server", "")),
            "invalid model id: name must not be empty"
        );
        assert_eq!(
            message(ModelId::new("server", "na\nme")),
            "invalid model id: name must not contain a control character"
        );
        assert!(ModelId::new("test", "valid-alias").is_ok());
    }

    #[test]
    fn a_model_id_exposes_its_server_and_name() {
        let id = ModelId::new("test", "claude-sonnet-4-6").expect("a valid model id");
        assert_eq!(id.server(), "test");
        assert_eq!(id.name(), "claude-sonnet-4-6");
    }

    #[test]
    fn a_model_info_keeps_its_context_window_and_thinking_mode() {
        let context = NonZeroU32::new(131_072).expect("test context window is non-zero");
        let max_output = NonZeroU32::new(16_384).expect("test max output is non-zero");
        let temp = SamplingTemperature::new(0.7).expect("test temperature is valid");
        let model = ModelDescriptor::new(
            ModelId::new("test", "analyst").expect("test model alias is valid"),
            "A careful analysis model",
            context,
            ThinkingSupport::Switchable,
        )
        .with_kind(ModelWorkload::Chat)
        .with_display_name("Acme Analyst")
        .with_provider("acme")
        .with_max_output(max_output)
        .with_default_temperature(temp)
        .with_images(true)
        .with_output(OutputModalities {
            text: Some(true),
            image: Some(false),
            ..OutputModalities::default()
        })
        .with_deprecation(ModelDeprecation {
            status: "deprecated".to_owned(),
            date: Some("2026-12-01".to_owned()),
            replacement: Some("analyst-v2".to_owned()),
        })
        .with_parallel_tool_calls(true)
        .with_effort_levels(vec!["low".to_owned(), "high".to_owned()])
        .with_default_effort("low")
        .with_adaptive_thinking(true)
        .with_voices(vec!["alloy".to_owned()]);
        assert_eq!(model.kind(), Some(ModelWorkload::Chat));
        assert_eq!(model.display_name(), Some("Acme Analyst"));
        assert_eq!(model.description(), "A careful analysis model");
        assert_eq!(model.context(), Some(context));
        assert_eq!(model.thinking(), Some(ThinkingSupport::Switchable));
        assert_eq!(model.provider(), Some("acme"));
        assert_eq!(model.max_output(), Some(max_output));
        assert_eq!(model.default_temperature(), Some(temp));
        assert_eq!(model.images(), Some(true));
        assert_eq!(model.input().image, Some(true));
        assert_eq!(model.input().pdf, None);
        assert_eq!(model.output().text, Some(true));
        assert_eq!(model.output().image, Some(false));
        assert_eq!(
            model.deprecation().map(|d| d.status.as_str()),
            Some("deprecated")
        );
        assert!(model.parallel_tool_calls());
        assert_eq!(model.effort_levels(), ["low", "high"]);
        assert_eq!(model.default_effort(), Some("low"));
        assert!(model.adaptive_thinking());
        assert_eq!(model.voices(), ["alloy"]);

        let unannotated = ModelDescriptor::new(
            ModelId::new("test", "stock").expect("test model alias is valid"),
            "",
            None,
            None,
        );
        assert_eq!(unannotated.kind(), None);
        assert_eq!(unannotated.display_name(), None);
        assert_eq!(unannotated.context(), None);
        assert_eq!(unannotated.thinking(), None);
        assert_eq!(unannotated.provider(), None);
        assert_eq!(unannotated.max_output(), None);
        assert_eq!(unannotated.default_temperature(), None);
        assert_eq!(unannotated.images(), None);
        assert!(unannotated.input().is_empty());
        assert!(unannotated.output().is_empty());
        assert_eq!(unannotated.deprecation(), None);
        assert!(!unannotated.parallel_tool_calls());
        assert!(unannotated.effort_levels().is_empty());
        assert_eq!(unannotated.default_effort(), None);
        assert!(!unannotated.adaptive_thinking());
        assert!(unannotated.voices().is_empty());
    }

    #[test]
    fn model_kind_all_lists_every_variant_and_round_trips_through_serde() {
        assert_eq!(
            ModelWorkload::ALL,
            [
                ModelWorkload::Chat,
                ModelWorkload::Embedding,
                ModelWorkload::Classifier,
                ModelWorkload::Speech,
                ModelWorkload::Transcription,
                ModelWorkload::Image,
                ModelWorkload::Video,
            ]
        );
        for kind in ModelWorkload::ALL {
            let wire = serde_json::to_string(&kind).expect("model kind serializes");
            assert_eq!(wire, format!("\"{}\"", kind.as_str()));
            assert_eq!(kind.to_string(), kind.as_str());
            let back: ModelWorkload = serde_json::from_str(&wire).expect("model kind deserializes");
            assert_eq!(back, kind);
        }
    }

    #[test]
    fn a_model_catalog_contains_each_model_info_it_was_built_from() {
        let ctx = NonZeroU32::new(8_192).expect("test context window is non-zero");
        let id = ModelId::new("test", "small").expect("test model alias is valid");
        let catalog = ModelCatalog::new([ModelDescriptor::new(
            id.clone(),
            "A tiny model",
            ctx,
            ThinkingSupport::Never,
        )])
        .expect("a catalog with one model info builds");
        assert!(catalog.contains(&id));
        assert!(
            !catalog.contains(&ModelId::new("test", "large").expect("test model alias is valid"))
        );
        assert_eq!(catalog.models().len(), 1);
    }

    #[test]
    fn model_catalog_rejects_duplicate_ids() {
        let ctx = NonZeroU32::new(8_192).expect("test context window is non-zero");
        let info = |name: &str| {
            ModelDescriptor::new(
                ModelId::new("test", name).expect("test model alias is valid"),
                "d",
                ctx,
                ThinkingSupport::Never,
            )
        };
        let err = ModelCatalog::new([info("dup"), info("dup")])
            .expect_err("a catalog with duplicate ids must be rejected");
        assert_eq!(
            err.to_string(),
            "duplicate model identity in catalog: test/dup"
        );
        assert!(ModelCatalog::new([info("a"), info("b")]).is_ok());
    }

    #[test]
    fn large_model_catalog_constructs_and_catches_trailing_duplicate() {
        let count = 25_000_usize;
        let ctx = NonZeroU32::new(4096).expect("non-zero");
        let models: Vec<ModelDescriptor> = (0..count)
            .map(|i| {
                ModelDescriptor::new(
                    ModelId::new("test", format!("model-{i:06}")).expect("valid id"),
                    "d",
                    ctx,
                    ThinkingSupport::Never,
                )
            })
            .collect();
        let catalog = ModelCatalog::new(models.clone()).expect("distinct models build catalog");
        assert_eq!(catalog.models().len(), count);
        assert_eq!(catalog, ModelCatalog::new(models.clone()).unwrap());
        assert!(Arc::ptr_eq(&catalog.models, &catalog.clone().models));

        let mut dup = models;
        dup.push(ModelDescriptor::new(
            ModelId::new("test", "model-000000").expect("valid id"),
            "d",
            ctx,
            ThinkingSupport::Never,
        ));
        let err = ModelCatalog::new(dup).expect_err("duplicate must fail");
        assert!(err.to_string().contains("test/model-000000"), "{err}");
    }

    #[test]
    fn model_id_and_descriptor_round_trip_and_validate_on_deserialize() {
        let info = ModelDescriptor::new(
            ModelId::new("srv", "m1").expect("valid id"),
            "desc",
            NonZeroU32::new(8192),
            ThinkingSupport::Switchable,
        )
        .with_provider("acme")
        .with_effort_levels(vec!["low".to_owned(), "high".to_owned()]);
        let raw = serde_json::to_value(&info).expect("descriptor serializes");
        assert_eq!(
            serde_json::from_value::<ModelDescriptor>(raw).expect("descriptor deserializes"),
            info
        );
        assert!(
            serde_json::from_value::<ModelId>(serde_json::json!({"server": "", "name": "m1"}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<ModelId>(serde_json::json!({"server": "srv", "name": " "}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<ModelId>(
                serde_json::json!({"server": "srv", "name": "m1", "extra": true})
            )
            .is_err()
        );
    }
}
