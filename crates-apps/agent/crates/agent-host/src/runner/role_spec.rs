//! Caller-supplied role assignments and per-member invocation defaults.

use std::fmt;
use std::num::NonZeroU32;

use runvil_types::{ModelBindingOptions, SamplingTemperature, ThinkingEffort};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Assigns one selector or an ordered list to a role, preserving empty lists.
pub type RoleAssignment = runvil_types::RoleAssignment<RoleBindingSpec>;

pub(super) fn members(assignment: &RoleAssignment) -> &[RoleBindingSpec] {
    match assignment {
        RoleAssignment::Scalar(spec) => std::slice::from_ref(spec),
        RoleAssignment::List(specs) => specs,
    }
}

pub(super) fn indexed(
    mut error: runvil_types::Error,
    role: &runvil_types::ModelRole,
    i: usize,
) -> runvil_types::Error {
    error.message = format!("{role}[{}]: {}", i + 1, error.message);
    error
}

/// One caller-supplied scalar role binding in `runvil.toml` `[models]`, MCP
/// `roles`, or CLI `--role`: a required `<endpoint>/<model>` selector paired
/// with optional per-binding invocation defaults.
///
/// Serializes as a plain string when [`Self::options`] is empty and as a closed
/// JSON/TOML object (`{"model": "...", ...}`) omitting `None` fields when any
/// option is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleBindingSpec {
    model: String,
    options: ModelBindingOptions,
}

impl RoleBindingSpec {
    /// Builds and validates a [`RoleBindingSpec`] from a trimmed selector and
    /// [`ModelBindingOptions`].
    ///
    /// # Errors
    /// Rejects blank `model` selectors and internally inconsistent options
    /// (such as `thinking = false` combined with `thinking_budget`).
    pub fn new(model: impl Into<String>, options: ModelBindingOptions) -> Result<Self, String> {
        let model = model.into();
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return Err("model must be a nonblank endpoint/model string.".into());
        }
        options
            .validate_pending(None)
            .map_err(|error| error.message)?;
        Ok(Self {
            model: trimmed.to_owned(),
            options,
        })
    }

    /// Builds a plain `<endpoint>/<model>` binding with no invocation defaults.
    #[must_use]
    pub fn model_only(model: impl Into<String>) -> Self {
        Self {
            model: model.into().trim().to_owned(),
            options: ModelBindingOptions::new(),
        }
    }

    /// Returns the `<endpoint>/<model>` selector string.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns the caller-supplied per-binding invocation defaults.
    #[must_use]
    pub fn options(&self) -> &ModelBindingOptions {
        &self.options
    }

    /// Returns `true` when [`Self::model`] is empty or whitespace.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.model.trim().is_empty()
    }
}

impl From<String> for RoleBindingSpec {
    fn from(model: String) -> Self {
        Self::model_only(model)
    }
}

impl From<&str> for RoleBindingSpec {
    fn from(model: &str) -> Self {
        Self::model_only(model)
    }
}

impl PartialEq<str> for RoleBindingSpec {
    fn eq(&self, other: &str) -> bool {
        self.options.is_empty() && self.model == other
    }
}

impl PartialEq<&str> for RoleBindingSpec {
    fn eq(&self, other: &&str) -> bool {
        self.options.is_empty() && self.model == *other
    }
}

impl Serialize for RoleBindingSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct WireOut<'a> {
            model: &'a str,
            #[serde(flatten)]
            options: &'a ModelBindingOptions,
        }

        if self.options.is_empty() {
            serializer.serialize_str(&self.model)
        } else {
            WireOut {
                model: &self.model,
                options: &self.options,
            }
            .serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for RoleBindingSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireIn {
            model: String,
            #[serde(default)]
            temperature: Option<SamplingTemperature>,
            #[serde(default)]
            max_tokens: Option<NonZeroU32>,
            #[serde(default)]
            thinking: Option<bool>,
            #[serde(default)]
            effort: Option<ThinkingEffort>,
            #[serde(default)]
            thinking_budget: Option<NonZeroU32>,
        }

        struct RoleSpecVisitor;

        impl<'de> Visitor<'de> for RoleSpecVisitor {
            type Value = RoleBindingSpec;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a nonblank endpoint/model string or a { model, effort, thinking, thinking_budget, temperature, max_tokens } object",
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                RoleBindingSpec::new(value, ModelBindingOptions::new()).map_err(E::custom)
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                RoleBindingSpec::new(value, ModelBindingOptions::new()).map_err(E::custom)
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let raw = WireIn::deserialize(de::value::MapAccessDeserializer::new(map))?;
                let options = ModelBindingOptions {
                    temperature: raw.temperature,
                    max_tokens: raw.max_tokens,
                    thinking: raw.thinking,
                    effort: raw.effort,
                    thinking_budget: raw.thinking_budget,
                };
                RoleBindingSpec::new(raw.model, options).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_any(RoleSpecVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_plain_strings_and_objects_across_json_and_toml() {
        #[derive(Deserialize)]
        struct Doc {
            models: std::collections::BTreeMap<String, RoleBindingSpec>,
        }

        let plain: RoleBindingSpec = serde_json::from_value(serde_json::json!(" openai/gpt-5.4 "))
            .expect("plain string parses");
        assert_eq!(plain.model(), "openai/gpt-5.4");
        assert!(plain.options().is_empty());
        assert_eq!(plain, "openai/gpt-5.4");
        assert_eq!(
            serde_json::to_value(&plain).expect("plain serializes"),
            serde_json::json!("openai/gpt-5.4")
        );

        let obj: RoleBindingSpec = serde_json::from_value(serde_json::json!({
            "model": "gemini/gemini-helium",
            "effort": "high",
            "temperature": 0,
            "max_tokens": 8192
        }))
        .expect("object parses");
        assert_eq!(obj.model(), "gemini/gemini-helium");
        assert_eq!(obj.options().effort, Some(ThinkingEffort::from("high")));
        assert_eq!(
            obj.options().temperature,
            Some(SamplingTemperature::new(0.0).expect("valid"))
        );
        assert_eq!(obj.options().max_tokens, NonZeroU32::new(8192));
        assert_ne!(obj, "gemini/gemini-helium");
        assert_eq!(
            serde_json::to_value(&obj).expect("object serializes"),
            serde_json::json!({
                "model": "gemini/gemini-helium",
                "temperature": 0.0,
                "max_tokens": 8192,
                "effort": "high"
            })
        );

        // Object with only `model` normalizes to plain string on serialize.
        let model_only_obj: RoleBindingSpec =
            serde_json::from_value(serde_json::json!({"model": "anthropic/claude-opus-4-6"}))
                .expect("model-only object parses");
        assert_eq!(model_only_obj, "anthropic/claude-opus-4-6");
        assert_eq!(
            serde_json::to_value(&model_only_obj).expect("serializes"),
            serde_json::json!("anthropic/claude-opus-4-6")
        );

        // TOML integer `temperature = 0` and closed-field validation work identically.
        let doc: Doc = toml::from_str(
            r#"
[models]
writer = "openai-responses/gpt-6.3-astra"
judge = { model = "gemini/gemini-helium", thinking = true, temperature = 0, max_tokens = 4096 }
"#,
        )
        .expect("toml parses");
        assert_eq!(doc.models["writer"], "openai-responses/gpt-6.3-astra");
        assert_eq!(doc.models["judge"].model(), "gemini/gemini-helium");
        assert_eq!(doc.models["judge"].options().thinking, Some(true));
        assert_eq!(
            doc.models["judge"].options().temperature,
            Some(SamplingTemperature::new(0.0).expect("valid"))
        );

        for bad in [
            serde_json::json!("   "),
            serde_json::json!({"model": "  "}),
            serde_json::json!({"effort": "high"}),
            serde_json::json!({"model": "a/b", "unknown": 1}),
            serde_json::json!({"model": "a/b", "effort": "off"}),
            serde_json::json!({"model": "a/b", "thinking": false, "thinking_budget": 1024}),
            serde_json::json!({"model": "a/b", "temperature": 3}),
            serde_json::json!(42),
        ] {
            assert!(
                serde_json::from_value::<RoleBindingSpec>(bad.clone()).is_err(),
                "expected {bad} to fail"
            );
        }
    }
}
