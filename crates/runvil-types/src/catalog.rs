//! Public model vocabulary: stable identity, catalog, and model info.
//!
//! The caller supplies a [`ModelCatalog`], and catalog entries are named by
//! their validated [`ModelId`]. These types are the shared vocabulary every
//! caller may name, with no transport, binding, or invocation machinery.

use std::collections::HashSet;
use std::fmt;
use std::num::NonZeroU32;
use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, ErrorCode, ErrorFact};
use crate::request::Temperature;

/// The error for an invalid id, or for a catalog that repeats one: an
/// [`InvalidValue`](ErrorCode::InvalidValue) whose message says what was
/// rejected and why, with the rejected text as its `Name` fact.
fn make_invalid_id_error(message: String, rejected: &str) -> Error {
    let mut error = Error::new(
        ErrorCode::InvalidValue,
        message,
        ErrorCode::InvalidValue.prose(),
    );
    error.facts.insert(ErrorFact::Name, Value::from(rejected));
    error
}

/// The stable identity of one catalogued model.
///
/// An identity pairs a server namespace with a model name. A model the
/// gateway serves uses the namespace `"gateway"` and the name the gateway
/// lists it under. That name is the `name` key of the model's entry in the
/// gateway configuration and the `id` field in the OpenAI-compatible model
/// list.
///
/// Both parts are always non-empty and free of control characters.
/// [`ModelId::new`] and [`ModelId::gateway`] reject any other value.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModelId {
    server: String,
    name: String,
}

impl ModelId {
    /// The namespace for models the gateway serves.
    pub const GATEWAY: &'static str = "gateway";

    /// Builds an identity from its server namespace and model name.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](ErrorCode::InvalidValue) error if `server`
    /// or `name` is empty or contains a control character, so every `ModelId`
    /// is usable.
    pub fn new(
        server: impl Into<String>,
        name: impl Into<String>,
    ) -> std::result::Result<ModelId, Error> {
        let server = server.into();
        let name = name.into();
        Self::validate("server", &server)?;
        Self::validate("name", &name)?;
        Ok(Self { server, name })
    }

    /// Builds an identity in the `"gateway"` namespace.
    ///
    /// `name` is the name the gateway lists the model under.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](ErrorCode::InvalidValue) error if `name` is
    /// empty or contains a control character.
    pub fn gateway(name: impl Into<String>) -> std::result::Result<ModelId, Error> {
        Self::new(Self::GATEWAY, name)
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

/// Whether a catalogued model can think. `None` in the catalog means unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingMode {
    /// The backend always runs with thinking off.
    Never,
    /// The backend always runs with reasoning enabled.
    Always,
    /// The client may turn thinking on or off per request.
    Switchable,
}

/// What the deployment's [`ModelInfo::context`] counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextKind {
    /// Input and generation share a window. The conservative default.
    #[default]
    Shared,
    /// The context limits input only. Generation has its own limit.
    Independent,
}

/// Deployment rules for sampling or tool calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlSupport {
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

/// Controls required to turn thinking on. A supplied native budget takes
/// precedence; a supplied level replaces only a default effort.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingOn {
    /// Use the switch, preferring adaptive mode where available.
    #[default]
    Enabled,
    /// The route requires the advertised active default effort to enable thinking.
    DefaultEffort,
    /// The route requires this explicit native budget to enable thinking.
    Budget(NonZeroU32),
}

/// Additional per-deployment facts, separate from the caller's choices.
///
/// Supply these with [`ModelInfo::with_controls`]. List only active levels in
/// [`ModelInfo::effort_levels`], ordered from least to most effort. Advertise
/// the switch separately in [`ModelInfo::thinking`]. Omitted controls never
/// imply support for new reasoning settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag records a separate verified deployment capability"
)]
#[serde(default, deny_unknown_fields)]
pub struct ModelControls {
    /// How input and output share the window.
    pub context_kind: ContextKind,
    /// Additional input-only cap, applied after subtracting any reply reserve.
    pub max_input: Option<NonZeroU32>,
    /// Output cap the transport must send if the caller omits one.
    /// Leave unset for a provider-managed default.
    pub default_max_tokens: Option<NonZeroU32>,
    /// Whether a switchable deployment thinks when the caller omits the switch.
    /// Used to check conflicts, not to inject a request setting.
    pub default_thinking: Option<bool>,
    /// The caller verified both settings of this deployment's boolean chat
    /// template switch. Requires [`ThinkingMode::Switchable`]. A model name or
    /// a reported thinking mode alone cannot establish this fact.
    pub verified_template_switch: bool,
    /// Rule for enabling thinking without an explicit native budget.
    pub thinking_on: ThinkingOn,
    /// Inclusive native reasoning-token bounds, both positive.
    pub budget_range: Option<RangeInclusive<NonZeroU32>>,
    /// A budget must leave at least one token inside the generation cap.
    pub budget_below_max_tokens: bool,
    /// The deployment honors a budget and effort simultaneously.
    pub effort_with_budget: bool,
    /// Effort controls response work independently when thinking is off.
    pub effort_when_off: bool,
    /// Restrictions on an explicit sampling temperature.
    pub temperature: ControlSupport,
    /// Inclusive upper bound in addition to the portable range of 0 through 2.
    pub max_temperature: Option<Temperature>,
    /// Restrictions on offering tools or continuing a tool exchange.
    pub tools: ControlSupport,
}

/// The workload a catalogued model serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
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

impl ModelKind {
    /// Every model kind, in declaration order.
    pub const ALL: [ModelKind; 7] = [
        ModelKind::Chat,
        ModelKind::Embedding,
        ModelKind::Classifier,
        ModelKind::Speech,
        ModelKind::Transcription,
        ModelKind::Image,
        ModelKind::Video,
    ];

    /// Returns the lowercase wire name for this workload kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            ModelKind::Chat => "chat",
            ModelKind::Embedding => "embedding",
            ModelKind::Classifier => "classifier",
            ModelKind::Speech => "speech",
            ModelKind::Transcription => "transcription",
            ModelKind::Image => "image",
            ModelKind::Video => "video",
        }
    }
}

impl fmt::Display for ModelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One of the five fixed model tiers a prompt can ask for.
///
/// Each role is a tier the caller maps to a model. A role with no model of its
/// own uses the model mapped to [`ModelRole::Default`]. The names are
/// lowercase on the wire, and [`ModelRole::ALL`] lists them in a fixed order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelRole {
    /// The model every other role falls back to.
    Default,
    /// The most capable tier, for hard reasoning.
    Strong,
    /// A compact tier, for light work.
    Small,
    /// The lowest-latency tier.
    Fast,
    /// The tier for open-ended writing.
    Creative,
}

impl ModelRole {
    /// Every role, in declaration order.
    pub const ALL: [ModelRole; 5] = [
        ModelRole::Default,
        ModelRole::Strong,
        ModelRole::Small,
        ModelRole::Fast,
        ModelRole::Creative,
    ];

    /// Returns the role's lowercase name, the text a prompt writes.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            ModelRole::Default => "default",
            ModelRole::Strong => "strong",
            ModelRole::Small => "small",
            ModelRole::Fast => "fast",
            ModelRole::Creative => "creative",
        }
    }
}

/// Describes one catalogued model.
///
/// It holds the model's identity, workload kind, description, context
/// window, thinking mode, provider id, and the capability metadata the
/// catalog advertises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    /// The model's stable identity.
    pub id: ModelId,
    /// The workload the model serves, when the server reports one.
    pub kind: Option<ModelKind>,
    /// Prose describing the model.
    pub description: String,
    /// The model's context window in tokens, when the server reports one.
    pub context: Option<NonZeroU32>,
    /// Deployment limits and control combinations.
    pub controls: ModelControls,
    /// Whether the model can emit thinking tokens, when the server reports it.
    pub thinking: Option<ThinkingMode>,
    /// The provider id the catalog names for the model, when present.
    pub provider: Option<String>,
    /// The maximum output tokens the model can emit per completion, when
    /// the server reports one.
    pub max_output: Option<NonZeroU32>,
    /// The sampling temperature applied when a request omits one, when the
    /// server reports one.
    pub default_temperature: Option<Temperature>,
    /// Whether the model accepts image inputs.
    pub images: bool,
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
}

impl ModelInfo {
    /// Builds a `ModelInfo` from its identity and core catalog fields, with
    /// optional capability fields set to their defaults.
    #[must_use]
    pub fn new(
        id: ModelId,
        description: impl Into<String>,
        context: impl Into<Option<NonZeroU32>>,
        thinking: impl Into<Option<ThinkingMode>>,
    ) -> ModelInfo {
        ModelInfo {
            id,
            kind: None,
            description: description.into(),
            context: context.into(),
            controls: ModelControls::default(),
            thinking: thinking.into(),
            provider: None,
            max_output: None,
            default_temperature: None,
            images: false,
            parallel_tool_calls: false,
            effort_levels: Vec::new(),
            default_effort: None,
            adaptive_thinking: false,
            voices: Vec::new(),
        }
    }

    /// Sets deployment limits and control combinations.
    #[must_use]
    pub fn with_controls(mut self, controls: ModelControls) -> Self {
        self.controls = controls;
        self
    }

    /// Returns the reply reserve deducted from the input window.
    ///
    /// Shared windows reserve the entire explicit or required transport cap.
    /// With provider-managed generation this is an estimate, bounded by half
    /// the window, the advertised output limit and the normal reply allowance.
    /// Independent windows charge generation separately.
    #[must_use]
    pub fn output_reserve(&self, max_tokens: Option<NonZeroU32>) -> u32 {
        if self.controls.context_kind == ContextKind::Independent {
            return 0;
        }
        if let Some(cap) = max_tokens.or(self.controls.default_max_tokens) {
            return cap.get();
        }
        let Some(window) = self.context.map(NonZeroU32::get) else {
            return 0;
        };
        let estimate = match self.max_output {
            Some(limit) => limit.get().min((window / 4).clamp(8192, 20_000)),
            None => (window / 8).min(8192),
        };
        estimate.min(window / 2)
    }

    /// Returns the usable input allowance, or `None` if unbounded by known
    /// facts. Pass the selected `max_tokens`. This subtracts the reply reserve
    /// once, then applies the input-only cap. A zero result means exhausted.
    /// Use the reported window itself for role requirements, never an estimate.
    #[must_use]
    pub fn input_limit(&self, max_tokens: Option<NonZeroU32>) -> Option<u32> {
        let window = self
            .context
            .map(|n| n.get().saturating_sub(self.output_reserve(max_tokens)));
        match (window, self.controls.max_input.map(NonZeroU32::get)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Sets the workload kind the catalog names for this model.
    #[must_use]
    pub fn with_kind(mut self, kind: impl Into<Option<ModelKind>>) -> Self {
        self.kind = kind.into();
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
        default_temperature: impl Into<Option<Temperature>>,
    ) -> Self {
        self.default_temperature = default_temperature.into();
        self
    }

    /// Sets whether the model accepts image inputs.
    #[must_use]
    pub fn with_images(mut self, images: bool) -> Self {
        self.images = images;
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
    pub fn kind(&self) -> Option<ModelKind> {
        self.kind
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
    pub fn thinking(&self) -> Option<ThinkingMode> {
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
    pub fn default_temperature(&self) -> Option<Temperature> {
        self.default_temperature
    }

    /// Returns whether the model accepts image inputs.
    #[must_use]
    pub fn images(&self) -> bool {
        self.images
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

/// A list of available models, each with a distinct identity.
///
/// [`ModelCatalog::new`] rejects a repeated `ModelId`, and
/// [`ModelCatalog::empty`] returns an empty catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCatalog {
    models: Vec<ModelInfo>,
}

impl ModelCatalog {
    /// Builds a catalog from `ModelInfo` values, keeping the order they are
    /// given in.
    ///
    /// # Errors
    /// Returns an [`InvalidValue`](ErrorCode::InvalidValue) error when two
    /// `ModelInfo` values share one stable [`ModelId`], so each identity in
    /// the catalog names exactly one model info.
    pub fn new(
        models: impl IntoIterator<Item = ModelInfo>,
    ) -> std::result::Result<ModelCatalog, Error> {
        let models: Vec<ModelInfo> = models.into_iter().collect();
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
        Ok(Self { models })
    }

    /// Returns an empty catalog.
    #[must_use]
    pub fn empty() -> Self {
        Self { models: Vec::new() }
    }

    /// Returns every model info.
    #[must_use]
    pub fn models(&self) -> &[ModelInfo] {
        &self.models
    }

    /// Looks up a model info by stable identity.
    #[must_use]
    pub fn get(&self, id: &ModelId) -> Option<&ModelInfo> {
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
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn rejects_c0_c1_and_other_control_scalars() {
        // The C0 record separator (U+001E) must never survive into an id.
        assert!(ModelId::new(ModelId::GATEWAY, "a\u{001e}b").is_err());
        // A C1 control (NEL, U+0085) whose UTF-8 bytes (0xC2 0x85) a byte-range
        // scan would miss but a scalar `is_control` scan rejects.
        assert!(ModelId::new(ModelId::GATEWAY, "a\u{0085}b").is_err());
        // DEL (U+007F) and NUL are refused too.
        assert!(ModelId::new(ModelId::GATEWAY, "a\u{007f}b").is_err());
        assert!(ModelId::new("srv\u{0000}", "name").is_err());
        // A benign multi-byte non-ASCII name is still accepted.
        assert!(ModelId::new(ModelId::GATEWAY, "café-模型").is_ok());
    }

    #[test]
    fn model_id_rejects_empty_and_control_characters() {
        let message = |result: std::result::Result<ModelId, Error>| {
            result
                .expect_err("the model id must be rejected")
                .to_string()
        };
        assert_eq!(
            message(ModelId::gateway("")),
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
        assert!(ModelId::gateway("valid-alias").is_ok());
    }

    #[test]
    fn a_model_id_exposes_its_server_and_name() {
        let id = ModelId::new(ModelId::GATEWAY, "claude-sonnet-4-6").expect("a valid model id");
        assert_eq!(id.server(), "gateway");
        assert_eq!(id.name(), "claude-sonnet-4-6");
    }

    #[test]
    fn a_thinking_mode_deserializes_from_its_lowercase_wire_form() {
        let mode: ThinkingMode =
            serde_json::from_str("\"switchable\"").expect("a thinking mode deserializes");
        assert_eq!(mode, ThinkingMode::Switchable);
    }

    #[test]
    fn a_model_info_keeps_its_context_window_and_thinking_mode() {
        let context = NonZeroU32::new(131_072).expect("test context window is non-zero");
        let max_output = NonZeroU32::new(16_384).expect("test max output is non-zero");
        let temp = Temperature::new(0.7).expect("test temperature is valid");
        let model = ModelInfo::new(
            ModelId::gateway("analyst").expect("test model alias is valid"),
            "A careful analysis model",
            context,
            ThinkingMode::Switchable,
        )
        .with_kind(ModelKind::Chat)
        .with_provider("acme")
        .with_max_output(max_output)
        .with_default_temperature(temp)
        .with_images(true)
        .with_parallel_tool_calls(true)
        .with_effort_levels(vec!["low".to_owned(), "high".to_owned()])
        .with_default_effort("low")
        .with_adaptive_thinking(true)
        .with_voices(vec!["alloy".to_owned()]);
        assert_eq!(model.kind(), Some(ModelKind::Chat));
        assert_eq!(model.description(), "A careful analysis model");
        assert_eq!(model.context(), Some(context));
        assert_eq!(model.thinking(), Some(ThinkingMode::Switchable));
        assert_eq!(model.provider(), Some("acme"));
        assert_eq!(model.max_output(), Some(max_output));
        assert_eq!(model.default_temperature(), Some(temp));
        assert!(model.images());
        assert!(model.parallel_tool_calls());
        assert_eq!(model.effort_levels(), ["low", "high"]);
        assert_eq!(model.default_effort(), Some("low"));
        assert!(model.adaptive_thinking());
        assert_eq!(model.voices(), ["alloy"]);

        let unannotated = ModelInfo::new(
            ModelId::gateway("stock").expect("test model alias is valid"),
            "",
            None,
            None,
        );
        assert_eq!(unannotated.kind(), None);
        assert_eq!(unannotated.context(), None);
        assert_eq!(unannotated.thinking(), None);
        assert_eq!(unannotated.provider(), None);
        assert_eq!(unannotated.max_output(), None);
        assert_eq!(unannotated.default_temperature(), None);
        assert!(!unannotated.images());
        assert!(!unannotated.parallel_tool_calls());
        assert!(unannotated.effort_levels().is_empty());
        assert_eq!(unannotated.default_effort(), None);
        assert!(!unannotated.adaptive_thinking());
        assert!(unannotated.voices().is_empty());
    }

    #[test]
    fn model_kind_all_lists_every_variant_and_round_trips_through_serde() {
        assert_eq!(
            ModelKind::ALL,
            [
                ModelKind::Chat,
                ModelKind::Embedding,
                ModelKind::Classifier,
                ModelKind::Speech,
                ModelKind::Transcription,
                ModelKind::Image,
                ModelKind::Video,
            ]
        );
        for kind in ModelKind::ALL {
            let wire = serde_json::to_string(&kind).expect("model kind serializes");
            assert_eq!(wire, format!("\"{}\"", kind.as_str()));
            assert_eq!(kind.to_string(), kind.as_str());
            let back: ModelKind = serde_json::from_str(&wire).expect("model kind deserializes");
            assert_eq!(back, kind);
        }
    }

    #[test]
    fn a_model_catalog_contains_each_model_info_it_was_built_from() {
        let ctx = NonZeroU32::new(8_192).expect("test context window is non-zero");
        let id = ModelId::gateway("small").expect("test model alias is valid");
        let catalog = ModelCatalog::new([ModelInfo::new(
            id.clone(),
            "A tiny model",
            ctx,
            ThinkingMode::Never,
        )])
        .expect("a catalog with one model info builds");
        assert!(catalog.contains(&id));
        assert!(!catalog.contains(&ModelId::gateway("large").expect("test model alias is valid")));
        assert_eq!(catalog.models().len(), 1);
    }

    #[test]
    fn model_catalog_rejects_duplicate_ids() {
        let ctx = NonZeroU32::new(8_192).expect("test context window is non-zero");
        let info = |name: &str| {
            ModelInfo::new(
                ModelId::gateway(name).expect("test model alias is valid"),
                "d",
                ctx,
                ThinkingMode::Never,
            )
        };
        let err = ModelCatalog::new([info("dup"), info("dup")])
            .expect_err("a catalog with duplicate ids must be rejected");
        assert_eq!(
            err.to_string(),
            "duplicate model identity in catalog: gateway/dup"
        );
        assert!(ModelCatalog::new([info("a"), info("b")]).is_ok());
    }

    #[test]
    fn each_model_role_name_deserializes_to_its_variant() {
        let cases = [
            ("default", ModelRole::Default),
            ("strong", ModelRole::Strong),
            ("small", ModelRole::Small),
            ("fast", ModelRole::Fast),
            ("creative", ModelRole::Creative),
        ];
        for (name, expected) in cases {
            let role: ModelRole = serde_json::from_str(&format!("\"{name}\""))
                .expect("a model role name deserializes");
            assert_eq!(role, expected, "model_role name {name}");
        }
    }

    #[test]
    fn model_role_all_lists_the_five_roles_in_order_and_round_trips_through_as_str() {
        assert_eq!(
            ModelRole::ALL,
            [
                ModelRole::Default,
                ModelRole::Strong,
                ModelRole::Small,
                ModelRole::Fast,
                ModelRole::Creative,
            ]
        );
        for role in ModelRole::ALL {
            let back: ModelRole = serde_json::from_str(&format!("\"{}\"", role.as_str()))
                .expect("a model_role as_str text deserializes");
            assert_eq!(back, role);
        }
    }

    #[test]
    fn an_unknown_model_role_name_fails_and_the_error_names_all_five_roles() {
        let err = serde_json::from_str::<ModelRole>("\"reviewer\"")
            .expect_err("an unknown model_role name must be rejected")
            .to_string();
        for name in ["default", "strong", "small", "fast", "creative"] {
            assert!(err.contains(name), "model_role error {err:?} omits {name}");
        }
    }

    #[test]
    fn a_model_role_works_as_a_btree_map_key_ordered_like_all() {
        let map: BTreeMap<ModelRole, usize> = ModelRole::ALL
            .iter()
            .rev()
            .enumerate()
            .map(|(index, role)| (*role, index))
            .collect();
        let keys: Vec<ModelRole> = map.keys().copied().collect();
        assert_eq!(keys, ModelRole::ALL, "model_role keys follow the ALL order");
    }

    #[test]
    fn large_model_catalog_constructs_and_catches_trailing_duplicate() {
        let count = 25_000_usize;
        let ctx = NonZeroU32::new(4096).expect("non-zero");
        let models: Vec<ModelInfo> = (0..count)
            .map(|i| {
                ModelInfo::new(
                    ModelId::gateway(format!("model-{i:06}")).expect("valid id"),
                    "d",
                    ctx,
                    ThinkingMode::Never,
                )
            })
            .collect();
        let catalog = ModelCatalog::new(models.clone()).expect("distinct models build catalog");
        assert_eq!(catalog.models().len(), count);

        let mut dup = models;
        dup.push(ModelInfo::new(
            ModelId::gateway("model-000000").expect("valid id"),
            "d",
            ctx,
            ThinkingMode::Never,
        ));
        let err = ModelCatalog::new(dup).expect_err("duplicate must fail");
        assert!(err.to_string().contains("gateway/model-000000"), "{err}");
    }
}
