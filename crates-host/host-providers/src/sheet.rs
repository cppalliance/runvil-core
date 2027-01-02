//! Schema v3 `cloud-provider-models.json` loader and runtime profile lookup.
//!
//! Parses either raw UTF-8 JSON or gzip-compressed bytes with a strict
//! decompression ceiling, ignoring unknown additive fields so newer v3
//! sheets remain readable while gating strictly on `schema_version == 3`.
//! Runtime lookups read from a process-wide snapshot initialized lazily from
//! the pinned offline `.json.gz` bundled with this crate and replaceable only
//! by a strictly newer sheet via [`install_model_sheet`].

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::num::NonZeroU32;
use std::sync::{Arc, LazyLock, RwLock};

use flate2::read::GzDecoder;
use runvil_types::{
    ContextWindowLayout, Error, InputModalities, ModelControlSupport, ModelControls,
    ModelDeprecation, ModelDescriptor, ModelWorkload, OutputModalities, SamplingTemperature,
    ThinkingActivation, ThinkingSupport,
};
use serde::Deserialize;

use crate::{Dialect, provider_by_name};

const ACCEPTED_SCHEMA_VERSION: u32 = 3;
const MAX_DECOMPRESSED_BYTES: u64 = 16 * 1024 * 1024;
const EMBEDDED_SNAPSHOT_GZ: &[u8] = include_bytes!("../data/cloud-provider-models.json.gz");

#[expect(
    clippy::expect_used,
    reason = "embedded snapshot is verified by unit tests against the pinned release digest"
)]
static EMBEDDED_SHEET: LazyLock<Arc<ModelSheet>> = LazyLock::new(|| {
    Arc::new(
        ModelSheet::parse_gzip(EMBEDDED_SNAPSHOT_GZ)
            .expect("embedded cloud-provider-models.json.gz must be a valid schema v3 sheet"),
    )
});

static ACTIVE_SHEET: LazyLock<RwLock<Arc<ModelSheet>>> =
    LazyLock::new(|| RwLock::new(Arc::clone(&EMBEDDED_SHEET)));

/// Parsed schema v3 cloud provider model sheet holding model capabilities,
/// modalities, display titles, limits, controls, deprecations, and per-dialect
/// deltas for offline and live lookup.
#[derive(Debug, Clone)]
pub struct ModelSheet {
    generated_at: String,
    generated_at_key: TimestampKey,
    providers: HashMap<String, HashMap<String, ModelProfile>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct TimestampKey {
    epoch_secs: i64,
    nanos: u32,
}

#[derive(Debug, Clone)]
struct ModelProfile {
    kind: ModelWorkload,
    display_name: Option<String>,
    context: Option<NonZeroU32>,
    max_output: Option<NonZeroU32>,
    input: InputModalities,
    output: OutputModalities,
    tool_calling: Option<bool>,
    parallel_tool_calls: Option<bool>,
    voices: Vec<String>,
    default_temperature: Option<SamplingTemperature>,
    thinking_mode: Option<ThinkingSupport>,
    adaptive_thinking: Option<bool>,
    effort_levels: Vec<String>,
    default_effort: Option<String>,
    controls: Option<ModelControls>,
    dialects: BTreeMap<String, DialectDelta>,
    deprecation: Option<ModelDeprecation>,
}

#[derive(Debug, Clone)]
struct DialectDelta {
    context: Option<NonZeroU32>,
    max_output: Option<NonZeroU32>,
    thinking_mode: Option<ThinkingSupport>,
    effort_levels: Option<Vec<String>>,
    default_effort: Option<String>,
    controls: Option<ControlsDelta>,
}

#[derive(Debug, Clone)]
struct ControlsDelta {
    context_kind: Option<ContextWindowLayout>,
    max_input: Option<NonZeroU32>,
    default_max_tokens: Option<NonZeroU32>,
    default_thinking: Option<bool>,
    thinking_on: Option<ThinkingActivation>,
    budget_range: Option<std::ops::RangeInclusive<NonZeroU32>>,
    budget_below_max_tokens: Option<bool>,
    effort_with_budget: Option<bool>,
    effort_when_off: Option<bool>,
    temperature: Option<ModelControlSupport>,
    max_temperature: Option<SamplingTemperature>,
    tools: Option<ModelControlSupport>,
    tools_with_image_input: Option<bool>,
}

#[derive(Deserialize)]
struct RawSheet {
    schema_version: u32,
    generated_at: String,
    providers: BTreeMap<String, RawSlice>,
}

#[derive(Deserialize)]
struct RawSlice {
    #[serde(default)]
    models: Vec<RawEntry>,
}

#[derive(Deserialize)]
struct RawEntry {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    context_window: Option<u32>,
    #[serde(default)]
    max_output: Option<u32>,
    #[serde(default)]
    input: RawInputModalities,
    #[serde(default)]
    output: RawOutputModalities,
    #[serde(default)]
    tool_calling: Option<bool>,
    #[serde(default)]
    parallel_tool_calls: Option<bool>,
    #[serde(default)]
    voices: Vec<String>,
    #[serde(default)]
    default_temperature: Option<f64>,
    #[serde(default)]
    thinking: RawThinking,
    #[serde(default)]
    thinking_mode: Option<ThinkingSupport>,
    #[serde(default)]
    effort_levels: Vec<String>,
    #[serde(default)]
    default_effort: Option<String>,
    #[serde(default)]
    controls: Option<RawControls>,
    #[serde(default)]
    dialects: BTreeMap<String, RawDialectOverride>,
    #[serde(default)]
    deprecation: Option<RawDeprecation>,
}

#[derive(Default, Deserialize)]
struct RawInputModalities {
    #[serde(default)]
    text: Option<bool>,
    #[serde(default)]
    image: Option<bool>,
    #[serde(default)]
    audio: Option<bool>,
    #[serde(default)]
    video: Option<bool>,
    #[serde(default)]
    pdf: Option<bool>,
}

impl RawInputModalities {
    fn into_modalities(self) -> InputModalities {
        InputModalities {
            text: self.text,
            image: self.image,
            audio: self.audio,
            video: self.video,
            pdf: self.pdf,
        }
    }
}

#[derive(Default, Deserialize)]
struct RawOutputModalities {
    #[serde(default)]
    text: Option<bool>,
    #[serde(default)]
    image: Option<bool>,
    #[serde(default)]
    audio: Option<bool>,
    #[serde(default)]
    video: Option<bool>,
    #[serde(default)]
    embedding: Option<bool>,
    #[serde(default)]
    file: Option<bool>,
}

impl RawOutputModalities {
    fn into_modalities(self) -> OutputModalities {
        OutputModalities {
            text: self.text,
            image: self.image,
            audio: self.audio,
            video: self.video,
            embedding: self.embedding,
            file: self.file,
        }
    }
}

#[derive(Deserialize)]
struct RawDeprecation {
    status: String,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    replacement: Option<String>,
}

impl RawDeprecation {
    fn into_deprecation(self) -> ModelDeprecation {
        ModelDeprecation {
            status: self.status,
            date: self.date,
            replacement: self.replacement,
        }
    }
}

fn parse_workload(raw: Option<&str>) -> Option<ModelWorkload> {
    match raw {
        None => Some(ModelWorkload::Chat),
        Some(name) => ModelWorkload::ALL
            .into_iter()
            .find(|kind| kind.as_str() == name),
    }
}

#[derive(Default, Deserialize)]
struct RawThinking {
    #[serde(default)]
    adaptive: Option<bool>,
}

#[derive(Default, Deserialize)]
struct RawControls {
    #[serde(default)]
    context_kind: ContextWindowLayout,
    #[serde(default)]
    max_input: Option<u32>,
    #[serde(default)]
    default_max_tokens: Option<u32>,
    #[serde(default)]
    default_thinking: Option<bool>,
    #[serde(default)]
    thinking_on: ThinkingActivation,
    #[serde(default)]
    budget_range: Option<[u32; 2]>,
    #[serde(default)]
    budget_below_max_tokens: Option<bool>,
    #[serde(default)]
    effort_with_budget: Option<bool>,
    #[serde(default)]
    effort_when_off: Option<bool>,
    #[serde(default)]
    temperature: ModelControlSupport,
    #[serde(default)]
    max_temperature: Option<f64>,
    #[serde(default)]
    tools: ModelControlSupport,
    tools_with_image_input: Option<bool>,
}

#[derive(Default, Deserialize)]
struct RawDialectOverride {
    #[serde(default)]
    context_window: Option<u32>,
    #[serde(default)]
    max_output: Option<u32>,
    #[serde(default)]
    thinking_mode: Option<ThinkingSupport>,
    #[serde(default)]
    effort_levels: Option<Vec<String>>,
    #[serde(default)]
    default_effort: Option<String>,
    #[serde(default)]
    controls: Option<RawControlsOverride>,
}

#[derive(Default, Deserialize)]
struct RawControlsOverride {
    #[serde(default)]
    context_kind: Option<ContextWindowLayout>,
    #[serde(default)]
    max_input: Option<u32>,
    #[serde(default)]
    default_max_tokens: Option<u32>,
    #[serde(default)]
    default_thinking: Option<bool>,
    #[serde(default)]
    thinking_on: Option<ThinkingActivation>,
    #[serde(default)]
    budget_range: Option<[u32; 2]>,
    #[serde(default)]
    budget_below_max_tokens: Option<bool>,
    #[serde(default)]
    effort_with_budget: Option<bool>,
    #[serde(default)]
    effort_when_off: Option<bool>,
    #[serde(default)]
    temperature: Option<ModelControlSupport>,
    #[serde(default)]
    max_temperature: Option<f64>,
    #[serde(default)]
    tools: Option<ModelControlSupport>,
    tools_with_image_input: Option<bool>,
}

impl ModelSheet {
    /// Parses and validates a raw UTF-8 schema v3 `cloud-provider-models.json` payload.
    ///
    /// Unknown additive fields are ignored so future v3 releases remain
    /// compatible.
    ///
    /// # Errors
    /// Returns [`Error`] for invalid JSON, an unsupported `schema_version`, an
    /// invalid `generated_at` timestamp, invalid `budget_range`, zero control
    /// or dialect limits, or out-of-range sampling temperatures.
    pub fn parse(json: &str) -> Result<Self, Error> {
        let raw: RawSheet = serde_json::from_str(json)
            .map_err(|err| Error::malformed("invalid model sheet JSON").with_cause(&err))?;
        if raw.schema_version != ACCEPTED_SCHEMA_VERSION {
            return Err(Error::malformed(format!(
                "unsupported model sheet schema_version {} (expected {ACCEPTED_SCHEMA_VERSION})",
                raw.schema_version
            )));
        }
        let generated_at_key = parse_rfc3339_utc(&raw.generated_at).ok_or_else(|| {
            Error::malformed("model sheet `generated_at` is not a valid RFC 3339 timestamp")
        })?;
        let mut providers = HashMap::new();
        for (provider, slice) in raw.providers {
            let mut models = HashMap::new();
            for entry in slice.models {
                let Some(kind) = parse_workload(entry.kind.as_deref()) else {
                    continue;
                };
                let profile = convert_entry(&provider, kind, entry)?;
                if profile.has_facts() {
                    models.insert(profile.id, profile.profile);
                }
            }
            if !models.is_empty() {
                providers.insert(provider, models);
            }
        }
        Ok(Self {
            generated_at: raw.generated_at,
            generated_at_key,
            providers,
        })
    }

    /// Decodes a gzip-compressed schema v3 sheet with a 16 MiB decompressed
    /// size cap and validates it with [`Self::parse`].
    ///
    /// # Errors
    /// Returns [`Error`] if decompression fails, the decompressed payload
    /// exceeds 16 MiB or is not valid UTF-8, or sheet validation fails.
    pub fn parse_gzip(bytes: &[u8]) -> Result<Self, Error> {
        let decoder = GzDecoder::new(bytes);
        let mut limited = decoder.take(MAX_DECOMPRESSED_BYTES + 1);
        let mut decompressed = Vec::new();
        limited
            .read_to_end(&mut decompressed)
            .map_err(|err| Error::malformed("invalid gzip model sheet").with_cause(&err))?;
        if decompressed.len() as u64 > MAX_DECOMPRESSED_BYTES {
            return Err(Error::malformed(
                "decompressed model sheet exceeded the 16 MiB limit",
            ));
        }
        let text = std::str::from_utf8(&decompressed)
            .map_err(|err| Error::malformed("model sheet was not valid UTF-8").with_cause(&err))?;
        Self::parse(text)
    }

    /// Returns the pinned offline snapshot compiled into this crate.
    #[must_use]
    pub fn embedded() -> &'static ModelSheet {
        &EMBEDDED_SHEET
    }

    /// Returns the sheet's RFC 3339 `generated_at` timestamp string.
    #[must_use]
    pub fn generated_at(&self) -> &str {
        &self.generated_at
    }

    /// Returns whether `self` has a strictly newer `generated_at` timestamp than `other`.
    #[must_use]
    pub fn is_newer_than(&self, other: &ModelSheet) -> bool {
        self.generated_at_key > other.generated_at_key
    }

    /// Applies facts for an exact canonical provider slug, its built-in
    /// wire dialect (plus `openai-responses` for `openai`), and exact model ID
    /// when `info.kind` is unset or matches the sheet entry's workload kind.
    pub fn apply_to(&self, provider: &str, dialect: Dialect, info: &mut ModelDescriptor) {
        let Some(spec) = provider_by_name(provider) else {
            return;
        };
        if spec.name != provider {
            return;
        }
        let valid_dialect = dialect == spec.dialect
            || (provider == "openai" && dialect == Dialect::OpenAiResponses);
        if !valid_dialect {
            return;
        }
        let Some(profile) = self
            .providers
            .get(provider)
            .and_then(|models| models.get(info.id.name()))
        else {
            return;
        };
        if info.kind.is_some_and(|kind| kind != profile.kind) {
            return;
        }
        profile.apply(provider, dialect, info);
    }

    #[cfg(test)]
    pub(crate) fn provider_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.providers.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    #[cfg(test)]
    pub(crate) fn controlled_models(&self, provider: &str) -> Vec<(&str, bool)> {
        let Some(models) = self.providers.get(provider) else {
            return Vec::new();
        };
        let mut entries: Vec<(&str, bool)> = models
            .iter()
            .filter(|(_, p)| p.controls.is_some() || p.thinking_mode.is_some())
            .map(|(id, p)| (id.as_str(), p.adaptive_thinking.unwrap_or(false)))
            .collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        entries
    }

    #[cfg(test)]
    pub(crate) fn has_model(&self, provider: &str, model_id: &str) -> bool {
        self.providers
            .get(provider)
            .is_some_and(|models| models.contains_key(model_id))
    }
}

/// Returns the currently installed process-wide [`ModelSheet`].
pub(crate) fn active_sheet() -> Arc<ModelSheet> {
    ACTIVE_SHEET.read().map_or_else(
        |poisoned| Arc::clone(&poisoned.into_inner()),
        |g| Arc::clone(&g),
    )
}

/// Replaces the process-wide [`ModelSheet`] used by [`crate::apply_profile`]
/// when `sheet` is strictly newer than the currently active sheet.
///
/// Returns `true` if `sheet` was installed, or `false` if the active sheet
/// was already newer or equally recent.
#[must_use]
pub fn install_model_sheet(sheet: ModelSheet) -> bool {
    let mut guard = ACTIVE_SHEET
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !sheet.is_newer_than(&guard) {
        return false;
    }
    *guard = Arc::new(sheet);
    true
}

struct ConvertedEntry {
    id: String,
    profile: ModelProfile,
}

impl ConvertedEntry {
    fn has_facts(&self) -> bool {
        let p = &self.profile;
        p.kind != ModelWorkload::Chat
            || p.display_name.is_some()
            || p.context.is_some()
            || p.max_output.is_some()
            || !p.input.is_empty()
            || !p.output.is_empty()
            || p.tool_calling.is_some()
            || p.parallel_tool_calls.is_some()
            || !p.voices.is_empty()
            || p.default_temperature.is_some()
            || p.thinking_mode.is_some()
            || p.adaptive_thinking.is_some()
            || !p.effort_levels.is_empty()
            || p.default_effort.is_some()
            || p.controls.is_some()
            || !p.dialects.is_empty()
            || p.deprecation.is_some()
    }
}

fn merge_input(target: &mut InputModalities, source: InputModalities) {
    target.text = source.text.or(target.text);
    target.image = source.image.or(target.image);
    target.audio = source.audio.or(target.audio);
    target.video = source.video.or(target.video);
    target.pdf = source.pdf.or(target.pdf);
}

fn merge_output(target: &mut OutputModalities, source: OutputModalities) {
    target.text = source.text.or(target.text);
    target.image = source.image.or(target.image);
    target.audio = source.audio.or(target.audio);
    target.video = source.video.or(target.video);
    target.embedding = source.embedding.or(target.embedding);
    target.file = source.file.or(target.file);
}

impl ModelProfile {
    fn apply(&self, provider: &str, dialect: Dialect, info: &mut ModelDescriptor) {
        info.kind = Some(self.kind);
        info.provider = Some(provider.to_owned());
        if let Some(display_name) = &self.display_name {
            info.display_name = Some(display_name.clone());
        }
        if let Some(context) = self.context {
            info.context = Some(context);
        }
        if let Some(max_output) = self.max_output {
            info.max_output = Some(max_output);
        }
        merge_input(&mut info.input, self.input);
        merge_output(&mut info.output, self.output);
        if let Some(parallel) = self.parallel_tool_calls {
            info.parallel_tool_calls = parallel;
        }
        if !self.voices.is_empty() {
            info.voices.clone_from(&self.voices);
        }
        if let Some(temp) = self.default_temperature {
            info.default_temperature = Some(temp);
        }
        if let Some(mode) = self.thinking_mode {
            info.thinking = Some(mode);
        }
        if let Some(adaptive) = self.adaptive_thinking {
            info.adaptive_thinking = adaptive;
        }
        if !self.effort_levels.is_empty() {
            info.effort_levels.clone_from(&self.effort_levels);
        }
        if let Some(default_effort) = &self.default_effort {
            info.default_effort = Some(default_effort.clone());
        }
        if let Some(controls) = &self.controls {
            let verified = info.controls.verified_template_switch;
            info.controls.clone_from(controls);
            // Template switches must be verified on the target deployment, never from a sheet.
            info.controls.verified_template_switch = verified;
        }
        if info.controls.tools == ModelControlSupport::Unknown
            && let Some(tool_calling) = self.tool_calling
        {
            info.controls.tools = if tool_calling {
                ModelControlSupport::Supported
            } else {
                ModelControlSupport::Unsupported
            };
        }
        if let Some(delta) = self.dialects.get(dialect.as_str()) {
            delta.apply(info);
        }
        if let Some(deprecation) = &self.deprecation {
            info.deprecation = Some(Box::new(deprecation.clone()));
        }
    }
}

impl DialectDelta {
    fn apply(&self, info: &mut ModelDescriptor) {
        if let Some(context) = self.context {
            info.context = Some(context);
        }
        if let Some(max_output) = self.max_output {
            info.max_output = Some(max_output);
        }
        if let Some(mode) = self.thinking_mode {
            info.thinking = Some(mode);
        }
        if let Some(levels) = &self.effort_levels {
            info.effort_levels.clone_from(levels);
        }
        if let Some(default_effort) = &self.default_effort {
            info.default_effort = Some(default_effort.clone());
        }
        if let Some(delta) = &self.controls {
            delta.apply(&mut info.controls);
        }
    }
}

impl ControlsDelta {
    fn apply(&self, target: &mut ModelControls) {
        if let Some(context_kind) = self.context_kind {
            target.context_kind = context_kind;
        }
        if let Some(max_input) = self.max_input {
            target.max_input = Some(max_input);
        }
        if let Some(default_max_tokens) = self.default_max_tokens {
            target.default_max_tokens = Some(default_max_tokens);
        }
        if let Some(default_thinking) = self.default_thinking {
            target.default_thinking = Some(default_thinking);
        }
        if let Some(thinking_on) = self.thinking_on {
            target.thinking_on = thinking_on;
        }
        if let Some(budget_range) = &self.budget_range {
            target.budget_range = Some(budget_range.clone());
        }
        if let Some(v) = self.budget_below_max_tokens {
            target.budget_below_max_tokens = v;
        }
        if let Some(v) = self.effort_with_budget {
            target.effort_with_budget = v;
        }
        if let Some(v) = self.effort_when_off {
            target.effort_when_off = v;
        }
        if let Some(temperature) = self.temperature {
            target.temperature = temperature;
        }
        if let Some(max_temperature) = self.max_temperature {
            target.max_temperature = Some(max_temperature);
        }
        if let Some(tools) = self.tools {
            target.tools = tools;
        }
        if let Some(value) = self.tools_with_image_input {
            target.tools_with_image_input = Some(value);
        }
    }
}

fn convert_entry(
    provider: &str,
    kind: ModelWorkload,
    entry: RawEntry,
) -> Result<ConvertedEntry, Error> {
    let model = &entry.id;
    // Live upstream listings occasionally report 0 for unreported token limits
    // (for example Cohere image-embedding and transcription entries tagged chat).
    let context = entry.context_window.and_then(NonZeroU32::new);
    let max_output = entry.max_output.and_then(NonZeroU32::new);
    let default_temperature = entry
        .default_temperature
        .map(|v| parse_temp(provider, model, "default_temperature", v))
        .transpose()?;
    let controls = entry
        .controls
        .as_ref()
        .map(|c| convert_controls(provider, model, c))
        .transpose()?;
    let mut dialects = BTreeMap::new();
    for (slug, delta) in entry.dialects {
        dialects.insert(slug, convert_dialect(provider, model, delta)?);
    }
    let display_name = entry
        .display_name
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Ok(ConvertedEntry {
        id: entry.id,
        profile: ModelProfile {
            kind,
            display_name,
            context,
            max_output,
            input: entry.input.into_modalities(),
            output: entry.output.into_modalities(),
            tool_calling: entry.tool_calling,
            parallel_tool_calls: entry.parallel_tool_calls,
            voices: entry.voices,
            default_temperature,
            thinking_mode: entry.thinking_mode,
            adaptive_thinking: entry.thinking.adaptive,
            effort_levels: entry.effort_levels,
            default_effort: entry.default_effort,
            controls,
            dialects,
            deprecation: entry.deprecation.map(RawDeprecation::into_deprecation),
        },
    })
}

fn convert_controls(
    provider: &str,
    model: &str,
    raw: &RawControls,
) -> Result<ModelControls, Error> {
    Ok(ModelControls {
        context_kind: raw.context_kind,
        max_input: parse_nonzero(provider, model, "controls.max_input", raw.max_input)?,
        default_max_tokens: parse_nonzero(
            provider,
            model,
            "controls.default_max_tokens",
            raw.default_max_tokens,
        )?,
        default_thinking: raw.default_thinking,
        verified_template_switch: false,
        thinking_on: raw.thinking_on,
        budget_range: parse_budget_range(provider, model, raw.budget_range)?,
        budget_below_max_tokens: raw.budget_below_max_tokens.unwrap_or(false),
        effort_with_budget: raw.effort_with_budget.unwrap_or(false),
        effort_when_off: raw.effort_when_off.unwrap_or(false),
        temperature: raw.temperature,
        max_temperature: raw
            .max_temperature
            .map(|v| parse_temp(provider, model, "controls.max_temperature", v))
            .transpose()?,
        tools: raw.tools,
        tools_with_image_input: raw.tools_with_image_input,
    })
}

fn convert_dialect(
    provider: &str,
    model: &str,
    raw: RawDialectOverride,
) -> Result<DialectDelta, Error> {
    let controls = raw
        .controls
        .map(|c| {
            Ok::<_, Error>(ControlsDelta {
                context_kind: c.context_kind,
                max_input: parse_nonzero(
                    provider,
                    model,
                    "dialect.controls.max_input",
                    c.max_input,
                )?,
                default_max_tokens: parse_nonzero(
                    provider,
                    model,
                    "dialect.controls.default_max_tokens",
                    c.default_max_tokens,
                )?,
                default_thinking: c.default_thinking,
                thinking_on: c.thinking_on,
                budget_range: parse_budget_range(provider, model, c.budget_range)?,
                budget_below_max_tokens: c.budget_below_max_tokens,
                effort_with_budget: c.effort_with_budget,
                effort_when_off: c.effort_when_off,
                temperature: c.temperature,
                max_temperature: c
                    .max_temperature
                    .map(|v| parse_temp(provider, model, "dialect.controls.max_temperature", v))
                    .transpose()?,
                tools: c.tools,
                tools_with_image_input: c.tools_with_image_input,
            })
        })
        .transpose()?;
    Ok(DialectDelta {
        context: parse_nonzero(
            provider,
            model,
            "dialect.context_window",
            raw.context_window,
        )?,
        max_output: parse_nonzero(provider, model, "dialect.max_output", raw.max_output)?,
        thinking_mode: raw.thinking_mode,
        effort_levels: raw.effort_levels,
        default_effort: raw.default_effort,
        controls,
    })
}

fn parse_nonzero(
    provider: &str,
    model: &str,
    field: &str,
    raw: Option<u32>,
) -> Result<Option<NonZeroU32>, Error> {
    raw.map(|n| {
        NonZeroU32::new(n).ok_or_else(|| {
            Error::malformed(format!("{provider}/{model}: {field} must be positive"))
        })
    })
    .transpose()
}

fn parse_budget_range(
    provider: &str,
    model: &str,
    raw: Option<[u32; 2]>,
) -> Result<Option<std::ops::RangeInclusive<NonZeroU32>>, Error> {
    let Some([min, max]) = raw else {
        return Ok(None);
    };
    let (Some(lo), Some(hi)) = (NonZeroU32::new(min), NonZeroU32::new(max)) else {
        return Err(Error::malformed(format!(
            "{provider}/{model}: budget_range bounds must be positive"
        )));
    };
    if lo > hi {
        return Err(Error::malformed(format!(
            "{provider}/{model}: budget_range minimum {lo} exceeds maximum {hi}"
        )));
    }
    Ok(Some(lo..=hi))
}

fn parse_temp(
    provider: &str,
    model: &str,
    field: &str,
    raw: f64,
) -> Result<SamplingTemperature, Error> {
    SamplingTemperature::new(raw).map_err(|_| {
        Error::malformed(format!(
            "{provider}/{model}: {field} value {raw} is outside [0.0, 2.0]"
        ))
    })
}

// Parses an RFC 3339 timestamp with optional fractional seconds and UTC offset
// into a sortable UTC key without pulling in the `time` crate.
fn parse_rfc3339_utc(raw: &str) -> Option<TimestampKey> {
    let bytes = raw.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !matches!(bytes[10], b'T' | b't' | b' ') || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year = parse_ascii_u32(raw, 0, 4).map(i64::from)?;
    let month = parse_ascii_u32(raw, 5, 7)?;
    let day = parse_ascii_u32(raw, 8, 10)?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let hour = parse_ascii_u32(raw, 11, 13)?;
    let minute = parse_ascii_u32(raw, 14, 16)?;
    let second = parse_ascii_u32(raw, 17, 19)?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut rest = raw.get(19..)?;
    let mut nanos: u32 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if frac_len == 0 {
            return None;
        }
        let mut scale = 100_000_000_u32;
        for b in after_dot.as_bytes().iter().take(frac_len.min(9)) {
            nanos += u32::from(b - b'0') * scale;
            scale /= 10;
        }
        rest = after_dot.get(frac_len..)?;
    }
    let offset_secs: i64 = if matches!(rest, "Z" | "z") {
        0
    } else if rest.len() == 6 && rest.as_bytes()[3] == b':' {
        let sign = match rest.as_bytes()[0] {
            b'+' => 1_i64,
            b'-' => -1_i64,
            _ => return None,
        };
        let off_h = i64::from(parse_ascii_u32(rest, 1, 3)?);
        let off_m = i64::from(parse_ascii_u32(rest, 4, 6)?);
        if off_h > 23 || off_m > 59 {
            return None;
        }
        sign * (off_h * 3600 + off_m * 60)
    } else {
        return None;
    };
    let days = days_from_civil(year, month, day);
    let local_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?;
    Some(TimestampKey {
        epoch_secs: local_secs.checked_sub(offset_secs)?,
        nanos,
    })
}

fn parse_ascii_u32(raw: &str, start: usize, end: usize) -> Option<u32> {
    let slice = raw.get(start..end)?;
    if !slice.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    slice.parse().ok()
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

// Howard Hinnant's civil-from-days inverse, anchored at 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
