//! Reasoning capabilities and requests.

use std::num::NonZeroU32;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Whether a model on this server can reason before answering.
///
/// The catalog reports `Always`, `Never`, or `Switchable`. Only `Switchable`
/// lets the caller choose either on or off for each request. The default for
/// that switch is a separate setting. If support is unknown, leave reasoning
/// settings unspecified: Runvil rejects an explicit choice, even off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ThinkingSupport {
    /// The backend always runs with thinking off.
    Never,
    /// The backend always runs with reasoning enabled.
    Always,
    /// The client may turn thinking on or off per request.
    Switchable,
}

/// How a server expects a request to turn reasoning on.
///
/// Set this rule in
/// [`ModelControls::thinking_on`](crate::ModelControls::thinking_on). Runvil
/// can use the switch alone, supply the model's default effort level, or supply
/// a budget in reasoning tokens. A requested level replaces the default level.
/// An explicit budget takes precedence over this rule. Explicit adaptive mode
/// lets the model choose its budget instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ThinkingActivation {
    /// Use the switch, preferring adaptive mode where available.
    #[default]
    Enabled,
    /// The route requires the advertised active default effort to enable thinking.
    DefaultEffort,
    /// The route requires this explicit native budget to enable thinking.
    Budget(NonZeroU32),
}

/// How you want the model to reason on one request.
///
/// Choose `Enabled` to use the model's settings, `Disabled` to turn reasoning
/// off, or `Adaptive` to let a supported model choose its own budget. Adaptive
/// mode conflicts with a manual budget. A [`ModelBinding`](crate::ModelBinding)
/// can require reasoning to be on or off when you create it. Otherwise, if
/// you omit this choice, an effort level or token budget requests reasoning.
/// Omit all three to use the server default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ThinkingRequest {
    /// Request reasoning using the model's configured budget.
    Enabled,
    /// Request a turn without reasoning.
    Disabled,
    /// Let the model choose its reasoning budget.
    Adaptive,
}

/// How much reasoning work to request by level rather than by token count.
///
/// `lowest` and `highest` select the first and last active levels the model
/// advertises. Other names, including `max`, must match an advertised level
/// exactly, including case. Even the lowest level can involve reasoning. To
/// turn reasoning off, use [`ThinkingRequest::Disabled`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThinkingEffort {
    /// First active level.
    Lowest,
    /// Last active level.
    Highest,
    /// An active level. Serialization rejects relative selectors, off values,
    /// empty names, whitespace and control characters.
    Exact(String),
}

impl ThinkingEffort {
    /// Returns the portable spelling, suitable for inspection or recording.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Lowest => "lowest",
            Self::Highest => "highest",
            Self::Exact(level) => level,
        }
    }
}

impl From<String> for ThinkingEffort {
    fn from(value: String) -> Self {
        match value.as_str() {
            "lowest" => Self::Lowest,
            "highest" => Self::Highest,
            _ => Self::Exact(value),
        }
    }
}

impl From<&str> for ThinkingEffort {
    fn from(value: &str) -> Self {
        value.to_owned().into()
    }
}

impl Serialize for ThinkingEffort {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Self::Exact(level) = self
            && !is_active_effort_name(level)
        {
            return Err(serde::ser::Error::custom(
                "exact effort must name an active level",
            ));
        }
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ThinkingEffort {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let effort = Self::from(String::deserialize(deserializer)?);
        if let Self::Exact(level) = &effort
            && !is_active_effort_name(level)
        {
            return Err(serde::de::Error::custom(
                "effort must name an active level, lowest or highest; use thinking to switch off",
            ));
        }
        Ok(effort)
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for ThinkingEffort {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("ThinkingEffort")
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 1,
            "description": "Ordered reasoning effort level: \"lowest\", \"highest\", or an exact active level name."
        })
    }
}

/// Whether a name can denote a literal active level, independent of deployment support.
#[must_use]
pub fn is_active_effort_name(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "highest" | "lowest" | "off" | "none")
        && !name.chars().any(|ch| ch.is_control() || ch.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thinking_mode_deserializes_from_its_lowercase_wire_form() {
        let mode: ThinkingSupport =
            serde_json::from_str("\"switchable\"").expect("a thinking mode deserializes");
        assert_eq!(mode, ThinkingSupport::Switchable);
    }
}
