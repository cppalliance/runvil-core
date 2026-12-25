//! Pure selection against one deployment. A catalog describes semantics,
//! never the transport's spelling of a setting.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{
    ContextKind, ControlSupport, Error, ErrorFact, InferenceOptions, ModelId, ModelInfo, Thinking,
    ThinkingMode, ThinkingOn, with_fact,
};

#[cfg(test)]
#[path = "resolution-tests.rs"]
mod tests;

/// A choice among active reasoning levels. `"highest"` and `"lowest"` select
/// the last and first advertised levels. Every other name, including `"max"`
/// and `"minimal"`, is literal and case-sensitive. Off is [`Thinking::Disabled`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effort {
    /// First active level.
    Lowest,
    /// Last active level.
    Highest,
    /// An active level. Serialization rejects relative selectors, off values,
    /// empty names, whitespace and control characters.
    Exact(String),
}

impl Effort {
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

impl From<String> for Effort {
    fn from(value: String) -> Self {
        match value.as_str() {
            "lowest" => Self::Lowest,
            "highest" => Self::Highest,
            _ => Self::Exact(value),
        }
    }
}

impl From<&str> for Effort {
    fn from(value: &str) -> Self {
        value.to_owned().into()
    }
}

impl Serialize for Effort {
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

impl<'de> Deserialize<'de> for Effort {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

pub(crate) fn setting_error(id: &ModelId, reason: &'static str, text: impl fmt::Display) -> Error {
    Error::setup(reason, format!("{}/{}: {text}", id.server(), id.name()))
}

impl ModelInfo {
    /// Description and voice-list edits do not change a chat deployment.
    pub(crate) fn same_route(&self, other: &Self) -> bool {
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
            && self.images == other.images
            && self.parallel_tool_calls == other.parallel_tool_calls
    }

    fn reject(&self, reason: &'static str, text: impl fmt::Display) -> Error {
        setting_error(self.id(), reason, text)
    }

    fn select_effort(&self, choice: &Effort, requested_level: bool) -> Result<Effort, Error> {
        let levels = self.effort_levels();
        let level = match choice {
            Effort::Lowest => levels.first(),
            Effort::Highest => levels.last(),
            Effort::Exact(name) => levels.iter().find(|level| *level == name),
        };
        if let Some(level) = level {
            if !is_active_effort_name(level) {
                return Err(
                    self.reject("invalid_value", "catalog effort must name an active level")
                );
            }
            return Ok(Effort::Exact(level.clone()));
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
            Some(ThinkingMode::Never) if enabled => Err(self.reject(
                if required == Some(true) {
                    "requirement_conflict"
                } else {
                    "unsupported_setting"
                },
                "thinking cannot be enabled",
            )),
            Some(ThinkingMode::Always) if !enabled => Err(self.reject(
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
        let explicit = options.thinking.map(|mode| mode != Thinking::Disabled);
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
            options.thinking = Some(Thinking::Disabled);
            return Ok(());
        }
        if options.thinking == Some(Thinking::Adaptive) {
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
                ThinkingOn::DefaultEffort if !effort => {
                    let name = self.default_effort().ok_or_else(|| {
                        self.reject(
                            "unknown_capability",
                            "thinking requires a known active default effort",
                        )
                    })?;
                    options.effort = Some(Effort::Exact(name.to_owned()));
                }
                ThinkingOn::Budget(tokens) => options.thinking_budget = Some(tokens),
                ThinkingOn::Enabled | ThinkingOn::DefaultEffort => {}
            }
        }
        options.thinking = Some(
            if self.adaptive_thinking && options.thinking_budget.is_none() {
                Thinking::Adaptive
            } else {
                Thinking::Enabled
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
            if self.controls.context_kind == ContextKind::Shared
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
        support: ControlSupport,
    ) -> Result<(), Error> {
        match support {
            ControlSupport::Unsupported => {
                Err(self.reject("unsupported_setting", format_args!("{name} unavailable")))
            }
            ControlSupport::WithoutThinking => {
                let off = match options.thinking {
                    Some(mode) => mode == Thinking::Disabled,
                    None => match self.thinking {
                        Some(ThinkingMode::Never) => true,
                        Some(ThinkingMode::Switchable) => {
                            self.controls.default_thinking == Some(false)
                        }
                        Some(ThinkingMode::Always) | None => false,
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
            ControlSupport::Unknown | ControlSupport::Supported => Ok(()),
        }
    }
}

/// Whether a name can denote a literal active level, independent of deployment support.
#[must_use]
pub fn is_active_effort_name(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "highest" | "lowest" | "off" | "none")
        && !name.chars().any(|ch| ch.is_control() || ch.is_whitespace())
}

pub(crate) fn validate_tools(
    info: &ModelInfo,
    options: &InferenceOptions,
    has_tools: bool,
) -> Result<(), Error> {
    if has_tools {
        info.check_control(options, "tools", info.controls.tools)?;
    }
    Ok(())
}

pub(crate) fn resolve(
    info: &ModelInfo,
    mut options: InferenceOptions,
    required: Option<bool>,
    has_tools: bool,
) -> Result<InferenceOptions, Error> {
    if let Some(Effort::Exact(level)) = &options.effort
        && !is_active_effort_name(level)
    {
        return Err(info.reject(
            "invalid_value",
            "effort must name an active level, lowest or highest; use thinking to switch off",
        ));
    }
    // Turning thinking on can supply a catalog default, not a caller preference.
    let requested_level = matches!(options.effort, Some(Effort::Exact(_)));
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
    validate_tools(info, &options, has_tools)?;
    Ok(options)
}
