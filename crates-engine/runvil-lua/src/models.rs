//! The Lua `models` Engine global and immutable [`LuaModelHandle`] userdata.
//!
//! `models.available`, `models.get`, `models.use`, `models.current`,
//! `models.infer`, and `models.loop` are installed as coroutine shims by
//! `__impl_coro.lua` so every model observation or inference round yields an
//! effect through the scheduler. Each returned [`LuaModelHandle`] holds a
//! frozen [`ModelBinding`] snapshot; reading its properties is a pure local
//! read with no external observation.

use std::num::NonZeroU32;
use std::sync::Arc;

use mlua::{Lua, Table, UserData, UserDataFields, Value};
use runvil_types::{
    ContextWindowLayout, Error, ModelBinding, ModelBindingOptions, ModelDescriptor, ModelRole,
    ModelWorkload, SamplingTemperature, ThinkingRequest, ThinkingSupport,
};

use crate::error::{self, Result, make_lua_runtime_error};
use crate::order::{FirstRefusal, whole_i64};
use crate::protocol::ModelSelectTarget;
use crate::proxy::{Unsealed, read_only_proxy, unseal};

/// One model handle over a frozen `ModelBinding`, the inspectable value
/// `models.use`, `models.get`, `models.current`, and `models.available`
/// return: it exposes the binding's fields to Lua and nothing else. Its
/// getters return raw Lua numbers where the binding keeps validated types
/// (`NonZeroU32`, `SamplingTemperature`).
#[derive(Debug, Clone)]
pub(crate) struct LuaModelHandle {
    binding: ModelBinding,
}

impl LuaModelHandle {
    /// Builds a handle that holds the frozen `binding`.
    #[must_use]
    pub(crate) fn from_binding(binding: ModelBinding) -> Self {
        Self { binding }
    }

    /// Returns the frozen binding this handle holds.
    #[must_use]
    pub(crate) fn binding(&self) -> &ModelBinding {
        &self.binding
    }
}

impl UserData for LuaModelHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("name", |lua, this| lua.create_string(this.binding.alias()));
        fields.add_field_method_get("label", |lua, this| lua.create_string(this.binding.alias()));
        fields.add_field_method_get("model_id", |lua, this| {
            this.binding
                .deployment()
                .map(|id| lua.create_string(id.name()))
                .transpose()
        });
        fields.add_field_method_get("description", |lua, this| {
            this.binding
                .deployment()
                .map(|_| lua.create_string(this.binding.description()))
                .transpose()
        });
        fields.add_field_method_get("context", |_, this| {
            Ok(this.binding.context().map(NonZeroU32::get))
        });
        fields.add_field_method_get("context_kind", |lua, this| {
            let info = this.binding.render_info();
            info.context()
                .map(|_| {
                    lua.create_string(match info.controls.context_kind {
                        ContextWindowLayout::Shared => "shared",
                        ContextWindowLayout::Independent => "independent",
                    })
                })
                .transpose()
        });
        fields.add_field_method_get("max_output", |_, this| {
            Ok(this.binding.max_output().map(NonZeroU32::get))
        });
        fields.add_field_method_get("provider", |lua, this| {
            this.binding
                .provider()
                .map(|provider| lua.create_string(provider))
                .transpose()
        });
        fields.add_field_method_get("kind", |lua, this| {
            this.binding
                .render_info()
                .kind
                .map(|kind| lua.create_string(kind.as_str()))
                .transpose()
        });
        fields.add_field_method_get("images", |_, this| Ok(this.binding.render_info().images()));
        fields.add_field_method_get("voices", |lua, this| {
            let voices = this.binding.render_info().voices;
            let out = lua.create_table_with_capacity(voices.len(), 0)?;
            for (idx, voice) in voices.into_iter().enumerate() {
                out.raw_set(idx + 1, lua.create_string(voice)?)?;
            }
            Ok(out)
        });
        fields.add_field_method_get("thinking_mode", |lua, this| {
            this.binding
                .render_info()
                .thinking()
                .map(|mode| {
                    lua.create_string(match mode {
                        ThinkingSupport::Always => "always",
                        ThinkingSupport::Never => "never",
                        ThinkingSupport::Switchable => "switchable",
                    })
                })
                .transpose()
        });
        fields.add_field_method_get("effort_levels", |lua, this| {
            let info = this.binding.render_info();
            if info.thinking().is_none() && info.effort_levels.is_empty() {
                return Ok(None);
            }
            let levels = lua.create_sequence_from(info.effort_levels)?;
            read_only_proxy(
                lua,
                Value::Table(levels),
                |_| "effort_levels is read-only".into(),
                "effort_levels",
            )
            .map(Some)
        });
        fields.add_field_method_get("default_effort", |_, this| {
            Ok(this.binding.render_info().default_effort)
        });
        fields.add_field_method_get("budget_range", |lua, this| {
            let Some(range) = this.binding.render_info().controls.budget_range else {
                return Ok(None);
            };
            let bounds = lua.create_table_with_capacity(0, 2)?;
            bounds.raw_set("min", range.start().get())?;
            bounds.raw_set("max", range.end().get())?;
            read_only_proxy(
                lua,
                Value::Table(bounds),
                |_| "budget_range is read-only".into(),
                "budget_range",
            )
            .map(Some)
        });
        fields.add_field_method_get("thinking", |_, this| {
            let effective = if this.binding.deployment().is_none() {
                this.binding.invocation().into()
            } else {
                this.binding
                    .effective_options(false)
                    .map_err(mlua::Error::external)?
            };
            Ok(effective
                .thinking
                .map(|mode| mode != ThinkingRequest::Disabled)
                .or(this.binding.required_thinking()))
        });
        fields.add_field_method_get("effort", |lua, this| {
            let effective = if this.binding.deployment().is_none() {
                this.binding.invocation().into()
            } else {
                this.binding
                    .effective_options(false)
                    .map_err(mlua::Error::external)?
            };
            effective
                .effort
                .map(|level| lua.create_string(level.as_str()))
                .transpose()
        });
        fields.add_field_method_get("thinking_budget", |_, this| {
            let effective = if this.binding.deployment().is_none() {
                this.binding.invocation().into()
            } else {
                this.binding
                    .effective_options(false)
                    .map_err(mlua::Error::external)?
            };
            Ok(effective.thinking_budget.map(NonZeroU32::get))
        });
        fields.add_field_method_get("temperature", |_, this| {
            Ok(this
                .binding
                .invocation()
                .temperature
                .map(SamplingTemperature::get))
        });
        fields.add_field_method_get("max_tokens", |_, this| {
            Ok(this.binding.invocation().max_tokens.map(NonZeroU32::get))
        });
    }
}

/// Whether `value` is a model handle.
pub(crate) fn is_handle(value: &Value) -> bool {
    matches!(value, Value::UserData(userdata) if userdata.is::<LuaModelHandle>())
}

/// The failure of a poisoned model selection lock.
pub(crate) const SELECTION_POISONED: &str = "model selection lock was poisoned";

/// The error a selection read or write inside a Lua callback raises when
/// its lock is poisoned.
#[track_caller]
pub(crate) fn selection_poisoned() -> mlua::Error {
    mlua::Error::external(error::make_internal_error(SELECTION_POISONED))
}

/// The type name the `models.use` target and `set_selection` refusals give
/// `value`: mlua's type name, except that an integer is a `number`, so
/// `json.null` reads `lightuserdata`.
pub(crate) fn lua_type_name(value: &Value) -> &'static str {
    match value {
        Value::Integer(_) | Value::Number(_) => "number",
        other => other.type_name(),
    }
}

/// The five role names as a sentence tail.
const ROLE_LIST: &str = "default, strong, small, fast or creative";

fn invalid_value_error(message: String) -> Error {
    Error::setup("invalid_value", message)
}

fn token_count(name: &str, value: &Value) -> std::result::Result<NonZeroU32, String> {
    whole_i64(value)
        .and_then(|n| u32::try_from(n).ok())
        .and_then(NonZeroU32::new)
        .ok_or_else(|| {
            let actual = match value {
                Value::Integer(number) => number.to_string(),
                Value::Number(number) => number.to_string(),
                other => other.type_name().to_owned(),
            };
            format!("{name} must be an integer in [1, 4294967295], got {actual}")
        })
}

fn temperature(value: &Value) -> std::result::Result<SamplingTemperature, String> {
    let number = match value {
        Value::Number(number) => *number,
        Value::Integer(number) => {
            #[expect(
                clippy::cast_precision_loss,
                reason = "magnitudes losing precision fail the range check"
            )]
            let cast = *number as f64;
            cast
        }
        other => {
            return Err(format!(
                "temperature must be a number, got {}",
                other.type_name()
            ));
        }
    };
    if !number.is_finite() {
        return Err(format!("temperature must be finite, got {number}"));
    }
    SamplingTemperature::new(number).map_err(|error| error.message)
}

#[derive(Default)]
struct Options {
    changes: ModelBindingOptions,
    reset_thinking: bool,
}

impl Options {
    fn read(&mut self, key: &Value, value: &Value) -> std::result::Result<(), String> {
        let Value::String(name) = key else {
            return Err(format!("names must be strings, got {}", key.type_name()));
        };
        match name.to_str().ok().as_deref() {
            Some("temperature") => self.changes.temperature = Some(temperature(value)?),
            Some("max_tokens") => self.changes.max_tokens = Some(token_count("max_tokens", value)?),
            Some("thinking_budget") => {
                self.changes.thinking_budget = Some(token_count("thinking_budget", value)?);
            }
            Some("thinking") => match value {
                Value::Boolean(on) => self.changes.thinking = Some(*on),
                Value::String(text) if text.as_bytes().as_ref() == b"default" => {
                    self.reset_thinking = true;
                }
                _ => return Err("thinking must be true, false or \"default\"".into()),
            },
            Some("effort") => {
                let Value::String(level) = value else {
                    return Err(format!(
                        "effort must be a string, got {}",
                        value.type_name()
                    ));
                };
                let level = level
                    .to_str()
                    .map_err(|_| "effort must be a valid UTF-8 string")?;
                self.changes.effort = Some(level.as_ref().into());
            }
            _ => {
                return Err(format!(
                    "{:?} is unknown: expected temperature, max_tokens, thinking, effort or thinking_budget",
                    name.to_string_lossy()
                ));
            }
        }
        Ok(())
    }
}

/// Validates Lua `models.get` / `models.use` arguments at the yield boundary.
pub(crate) fn parse_select_args(
    lua: &Lua,
    function: &str,
    target: Value,
    options: Value,
    argc: usize,
) -> std::result::Result<(ModelSelectTarget, ModelBindingOptions, bool), Error> {
    let parsed_target = match target {
        Value::String(text) => {
            let label = text.to_str().map_err(|_| {
                invalid_value_error(format!("{function} label must be a valid UTF-8 string"))
            })?;
            let Some(role) = ModelRole::ALL
                .into_iter()
                .find(|role| role.as_str() == &*label)
            else {
                return Err(make_lua_runtime_error(format!(
                    "{function} label {:?} is not a model role: expected {ROLE_LIST}",
                    &*label
                )));
            };
            ModelSelectTarget::Role(role)
        }
        Value::UserData(data) if data.is::<LuaModelHandle>() => {
            let binding = data
                .borrow::<LuaModelHandle>()
                .map_err(error::make_lua_error)?
                .binding()
                .clone();
            ModelSelectTarget::Handle(Box::new(binding))
        }
        other => {
            return Err(invalid_value_error(format!(
                "{function} takes a model role name or a model handle, got {}",
                lua_type_name(&other)
            )));
        }
    };
    if argc > 2 {
        return Err(invalid_value_error(format!(
            "{function} takes at most 2 arguments, got {argc}"
        )));
    }
    let mut parsed = Options::default();
    match options {
        Value::Nil => {}
        Value::Table(table) => {
            let data = match unseal(lua, &table).map_err(error::make_lua_error)? {
                Unsealed::Data(data) => data,
                Unsealed::Unreadable(label) => {
                    return Err(invalid_value_error(format!(
                        "{function} options cannot be read ({label})"
                    )));
                }
            };
            let mut refused = FirstRefusal::default();
            for pair in data.pairs::<Value, Value>() {
                let (key, value) = pair.map_err(error::make_lua_error)?;
                if let Err(message) = parsed.read(&key, &value) {
                    refused.refuse(key, message);
                }
            }
            if let Err(message) = refused.into_result() {
                return Err(invalid_value_error(format!("{function} option {message}")));
            }
        }
        other => {
            return Err(invalid_value_error(format!(
                "{function} options must be a table, got {}",
                other.type_name()
            )));
        }
    }
    Ok((parsed_target, parsed.changes, parsed.reset_thinking))
}

/// Builds a catalog model handle binding from one [`ModelDescriptor`] entry.
pub(crate) fn catalog_binding(info: &ModelDescriptor) -> ModelBinding {
    let alias = format!("{}/{}", info.id().server(), info.id().name());
    ModelBinding::new(
        alias,
        info.description(),
        info.id().clone(),
        ModelBindingOptions::new(),
        info.context(),
    )
    .with_catalog_info(info.clone())
}

/// Validates Lua `models.available([kind])` arguments at the yield boundary.
pub(crate) fn parse_kind_filter(
    lua: &Lua,
    filter: Value,
    argc: usize,
) -> std::result::Result<Option<ModelWorkload>, Error> {
    if argc > 1 {
        return Err(make_lua_runtime_error(format!(
            "models.available takes at most 1 argument, got {argc}"
        )));
    }
    match filter {
        Value::Nil => Ok(None),
        other => {
            let name = error::text_argument(lua, other, "models.available kind")
                .map_err(error::make_lua_error)?;
            ModelWorkload::ALL
                .into_iter()
                .find(|kind| kind.as_str() == name)
                .map(Some)
                .ok_or_else(|| {
                    make_lua_runtime_error(format!(
                        "models.available kind {name:?} is unknown: expected chat, embedding, classifier, speech, transcription, image or video"
                    ))
                })
        }
    }
}

/// A first prose read may still hold a snapshot. Keep sharing it until
/// an existing field actually changes, even when reselecting a model.
pub(crate) fn set_live_model(live: &mut Arc<serde_json::Value>, model: Option<&str>) {
    let Some(current) = live.get("model") else {
        return;
    };
    let unchanged = match model {
        Some(name) => current == name,
        None => current.is_null(),
    };
    if !unchanged {
        Arc::make_mut(live)["model"] = serde_json::Value::from(model);
    }
}

/// Installs the `models` namespace table into one section VM. Its functions
/// are populated by `install_coro_shims` (`__impl_coro.lua`).
pub(crate) fn install_models(lua: &Lua, globals: &Table) -> Result<()> {
    let models = lua.create_table().map_err(error::make_lua_error)?;
    globals
        .raw_set("models", models)
        .map_err(error::make_lua_error)
}

#[cfg(test)]
#[path = "models-tests.rs"]
mod tests;
