//! HTTP limits, transport errors and provider model metadata.

use std::num::NonZeroU32;
use std::time::Duration;

use runvil_types::{
    Error, ErrorCode, ModelDescriptor, ModelWorkload, SamplingTemperature, ThinkingActivation,
    ThinkingSupport, escape_controls,
};
use serde::Deserialize;
use tokio::time::error::Elapsed;

/// Default longest wait for the next receive.
pub(crate) const DEFAULT_RECEIVE_TIMEOUT: Duration = Duration::from_secs(120);
/// Default response-body ceiling.
pub(crate) const DEFAULT_MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum escaped characters kept from a non-success response body.
pub(crate) const MAX_ERROR_BODY_CHARS: usize = 2000;

/// Wire shape of one entry from an OpenAI-compatible `GET /v1/models`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ModelsListEntry {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) kind: Option<ModelWorkload>,
    #[serde(default)]
    pub(crate) description: String,
    #[serde(default)]
    pub(crate) context: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_thinking_support")]
    pub(crate) thinking: Option<ThinkingSupport>,
    #[serde(default)]
    pub(crate) provider: Option<String>,
    #[serde(default)]
    pub(crate) max_output: Option<u32>,
    #[serde(default)]
    pub(crate) default_temperature: Option<f64>,
    #[serde(default)]
    pub(crate) images: Option<bool>,
    #[serde(default)]
    pub(crate) parallel_tool_calls: Option<bool>,
    #[serde(default, alias = "reasoning_effort_levels")]
    pub(crate) effort_levels: Option<Vec<String>>,
    #[serde(default, alias = "default_reasoning_effort")]
    pub(crate) default_effort: Option<String>,
    #[serde(default)]
    pub(crate) adaptive_thinking: Option<bool>,
    #[serde(default)]
    pub(crate) voices: Vec<String>,
    #[serde(default)]
    controls: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Decodes `thinking` leniently so an unrecognized mode string maps to `None`
/// instead of failing the entire `/models` catalog response.
fn deserialize_thinking_support<'de, D>(
    deserializer: D,
) -> Result<Option<ThinkingSupport>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum WireThinkingSupport {
        Never,
        Always,
        Switchable,
        #[serde(other)]
        Unknown,
    }

    Ok(
        match Option::<WireThinkingSupport>::deserialize(deserializer)? {
            Some(WireThinkingSupport::Never) => Some(ThinkingSupport::Never),
            Some(WireThinkingSupport::Always) => Some(ThinkingSupport::Always),
            Some(WireThinkingSupport::Switchable) => Some(ThinkingSupport::Switchable),
            Some(WireThinkingSupport::Unknown) | None => None,
        },
    )
}

/// A send or read that failed: `Timeout` when `error` was a timeout and
/// `Transport` otherwise, with `error` appended to the message as its cause.
#[expect(
    clippy::needless_pass_by_value,
    reason = "a `map_err` adapter takes the error by value"
)]
pub(crate) fn from_reqwest(error: reqwest::Error) -> Error {
    let code = if error.is_timeout() {
        ErrorCode::Timeout
    } else {
        ErrorCode::Transport
    };
    Error::phrased(code).with_cause(&error)
}

/// A receive deadline that elapsed: a `Timeout` with the elapsed error
/// appended to the message as its cause.
#[expect(
    clippy::needless_pass_by_value,
    reason = "a `map_err` adapter takes the error by value"
)]
pub(crate) fn from_elapsed(error: Elapsed) -> Error {
    Error::phrased(ErrorCode::Timeout).with_cause(&error)
}

/// Builds a `MalformedResponse` failure with `specific` in both message and
/// prose, and appends bounded, control-escaped provider `detail` to the
/// message after `: ` so provider text never reaches the model.
pub(crate) fn malformed_detail(specific: &str, detail: &str) -> Error {
    Error::malformed(specific).with_detail(&escape_controls(detail, MAX_ERROR_BODY_CHARS))
}

/// Applies the optional catalog metadata fields from `entry` onto `info`,
/// rejecting a zero `max_output` or an out-of-range `default_temperature`.
pub(crate) fn apply_entry_metadata(
    mut info: ModelDescriptor,
    entry: ModelsListEntry,
) -> Result<ModelDescriptor, Error> {
    let max_output = match entry.max_output {
        None => None,
        Some(raw) => Some(NonZeroU32::new(raw).ok_or_else(|| {
            malformed_detail("a model declares a zero-token max_output", info.id().name())
        })?),
    };
    let default_temperature = match entry.default_temperature {
        None => None,
        Some(raw) => Some(SamplingTemperature::new(raw).map_err(|_| {
            malformed_detail(
                "a model declares an invalid default_temperature",
                info.id().name(),
            )
        })?),
    };
    info.kind = entry.kind.or(info.kind);
    info.thinking = entry.thinking.or(info.thinking);
    info.max_output = max_output.or(info.max_output);
    info.default_temperature = default_temperature.or(info.default_temperature);
    info.input.image = entry.images.or(info.input.image);
    info.parallel_tool_calls = entry
        .parallel_tool_calls
        .unwrap_or(info.parallel_tool_calls);
    if let Some(levels) = entry.effort_levels {
        info.effort_levels = levels;
        if info.effort_levels.is_empty() {
            info.default_effort = None;
        }
    }
    info.adaptive_thinking = entry.adaptive_thinking.unwrap_or(info.adaptive_thinking);
    if !entry.voices.is_empty() {
        info.voices = entry.voices;
    }
    if let Some(mut controls) = entry.controls {
        // Unknown joint support in a sparse listing cannot clear catalog evidence.
        if controls
            .get("tools_with_image_input")
            .is_some_and(serde_json::Value::is_null)
        {
            controls.remove("tools_with_image_input");
        }
        // Preserve pinned fields when a deployment advertises only one limit.
        let mut merged = serde_json::to_value(&info.controls)
            .map_err(|err| Error::invalid_request("invalid model controls").with_cause(&err))?;
        if let Some(fields) = merged.as_object_mut() {
            fields.extend(controls);
        }
        info.controls = serde_json::from_value(merged)
            .map_err(|_| malformed_detail("a model declares invalid controls", info.id().name()))?;
    }
    if let Some(provider) = entry.provider {
        info = info.with_provider(provider);
    }
    if let Some(default_effort) = entry.default_effort {
        info = info.with_default_effort(default_effort);
    }
    normalize_levels(&mut info);
    Ok(info)
}

/// Off is a mode, not the lowest active effort. Retain the declared order
/// for provider-specific level names with no portable ordering.
pub(crate) fn normalize_levels(info: &mut ModelDescriptor) {
    if info.thinking == Some(ThinkingSupport::Never) {
        info.adaptive_thinking = false;
        info.controls.budget_range = None;
        info.controls.budget_below_max_tokens = false;
        info.controls.effort_with_budget = false;
        info.controls.thinking_on = ThinkingActivation::Enabled;
        info.controls.default_thinking = None;
        if !info.controls.effort_when_off {
            info.effort_levels.clear();
            info.default_effort = None;
        }
    }
    let levels = &mut info.effort_levels;
    levels.retain(|name| !matches!(name.as_str(), "" | "none" | "off" | "lowest" | "highest"));
    let order = ["minimal", "low", "medium", "high", "xhigh", "max"];
    if levels.iter().all(|name| order.contains(&name.as_str())) {
        levels.sort_by_key(|name| order.iter().position(|key| key == name));
    }
    levels.dedup();
    if let Some(name) = &info.default_effort {
        if matches!(name.as_str(), "none" | "off") {
            info.controls.default_thinking = Some(false);
            info.default_effort = None;
        } else if !levels.contains(name) {
            info.default_effort = None;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
