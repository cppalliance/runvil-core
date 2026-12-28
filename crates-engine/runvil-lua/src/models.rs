//! The Lua `models` Engine global: `use` / `get` / `current`.
//!
//! Each prompt of a run builds its own [`ModelBindings`]. Recorded runs
//! replay `models.available`, handle observations, and `sys.model` updates
//! through [`ModelChecks`], while new reads after the cutoff inspect the
//! caller's current deployments. `models.use`
//! and `models.get` derive a new binding from a role name or handle and
//! optional sampling and reasoning settings. Only `models.use` selects it.
//! `models.current` returns the handle for the current model. A handle has
//! no methods, so the `models` namespace functions, which take it as their
//! leading argument, are the one way to run a model. The suspending
//! `models.infer`, `models.loop`, and `models.compact` are coroutine shims
//! added to this table afterward, because yield cannot cross the Rust
//! callback boundary.
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use mlua::{Lua, MultiValue, Table, UserData, UserDataFields, Value};
use runvil_engine_types::model_checks::ModelChecks;
use runvil_types::{
    ContextWindowLayout, Error, ModelBinding, ModelBindingOptions, ModelBindings, ModelCatalog,
    ModelDescriptor, ModelRole, ModelWorkload, SamplingTemperature, ThinkingEffort,
    ThinkingRequest, ThinkingSupport,
};
use serde_json::json;

use crate::error::{self, Result};
use crate::order::{FirstRefusal, whole_i64};
use crate::proxy::{Unsealed, read_only_proxy, unseal};

/// One model handle over a frozen `ModelBinding`, the inspectable value
/// `models.use`, `models.get`, and `models.current` return: it exposes the
/// binding's fields to Lua and nothing else. Its getters return raw
/// Lua numbers where the binding keeps validated types (`NonZeroU32`,
/// `SamplingTemperature`).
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

fn observe_handle<T: serde::Serialize + serde::de::DeserializeOwned>(
    lua: &Lua,
    binding: &ModelBinding,
    field: &str,
    live: impl FnMut() -> Result<T>,
) -> mlua::Result<T> {
    let target = if ModelRole::ALL
        .iter()
        .any(|role| role.as_str() == binding.alias())
    {
        None
    } else {
        Some(binding.alias())
    };
    model_checks(lua)
        .decide(
            "models.handle",
            Some(binding),
            || Ok(json!({ "field": field, "target": target })),
            live,
        )
        .map_err(mlua::Error::external)
}

fn observe_sys_model(checks: &ModelChecks, binding: &ModelBinding) -> Result<Option<String>> {
    checks.decide(
        "sys.model",
        Some(binding),
        || Ok(serde_json::Value::Null),
        || Ok(binding.deployment().map(|id| id.name().to_owned())),
    )
}

impl UserData for LuaModelHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("name", |lua, this| lua.create_string(this.binding.alias()));
        fields.add_field_method_get("label", |lua, this| lua.create_string(this.binding.alias()));
        fields.add_field_method_get("model_id", |lua, this| {
            let value = observe_handle(lua, &this.binding, "model_id", || {
                Ok(this.binding.deployment().map(|id| id.name().to_owned()))
            })?;
            value.map(|s| lua.create_string(s)).transpose()
        });
        fields.add_field_method_get("description", |lua, this| {
            let value = observe_handle(lua, &this.binding, "description", || {
                Ok(this
                    .binding
                    .deployment()
                    .map(|_| this.binding.description().to_owned()))
            })?;
            value.map(|s| lua.create_string(s)).transpose()
        });
        fields.add_field_method_get("context", |lua, this| {
            observe_handle(lua, &this.binding, "context", || {
                Ok(this.binding.context().map(NonZeroU32::get))
            })
        });
        fields.add_field_method_get("context_kind", |lua, this| {
            observe_handle(lua, &this.binding, "context_kind", || {
                let info = this.binding.render_info();
                Ok(info.context().map(|_| {
                    match info.controls.context_kind {
                        ContextWindowLayout::Shared => "shared",
                        ContextWindowLayout::Independent => "independent",
                    }
                    .to_owned()
                }))
            })
            .and_then(|value| value.map(|s| lua.create_string(s)).transpose())
        });
        fields.add_field_method_get("max_output", |lua, this| {
            observe_handle(lua, &this.binding, "max_output", || {
                Ok(this.binding.max_output().map(NonZeroU32::get))
            })
        });
        fields.add_field_method_get("provider", |lua, this| {
            let value = observe_handle(lua, &this.binding, "provider", || {
                Ok(this.binding.provider().map(str::to_owned))
            })?;
            value.map(|s| lua.create_string(s)).transpose()
        });
        fields.add_field_method_get("kind", |lua, this| {
            let value = observe_handle(lua, &this.binding, "kind", || {
                let info = this.binding.render_info();
                Ok(info.kind.map(|kind| kind.as_str().to_owned()))
            })?;
            value.map(|s| lua.create_string(s)).transpose()
        });
        fields.add_field_method_get("images", |lua, this| {
            observe_handle(lua, &this.binding, "images", || {
                Ok(this.binding.render_info().images)
            })
        });
        fields.add_field_method_get("voices", |lua, this| {
            let voices = observe_handle(lua, &this.binding, "voices", || {
                Ok(this.binding.render_info().voices)
            })?;
            let out = lua.create_table_with_capacity(voices.len(), 0)?;
            for (idx, voice) in voices.into_iter().enumerate() {
                out.raw_set(idx + 1, lua.create_string(voice)?)?;
            }
            Ok(out)
        });
        fields.add_field_method_get("thinking_mode", |lua, this| {
            let value = observe_handle(lua, &this.binding, "thinking_mode", || {
                Ok(this.binding.render_info().thinking().map(|mode| {
                    match mode {
                        ThinkingSupport::Always => "always",
                        ThinkingSupport::Never => "never",
                        ThinkingSupport::Switchable => "switchable",
                    }
                    .to_owned()
                }))
            })?;
            value.map(|s| lua.create_string(s)).transpose()
        });
        fields.add_field_method_get("effort_levels", |lua, this| {
            let levels = observe_handle(lua, &this.binding, "effort_levels", || {
                let info = this.binding.render_info();
                if info.thinking().is_none() && info.effort_levels.is_empty() {
                    return Ok(None);
                }
                Ok(Some(info.effort_levels))
            })?;
            let Some(levels) = levels else {
                return Ok(None);
            };
            let levels = lua.create_sequence_from(levels)?;
            read_only_proxy(
                lua,
                Value::Table(levels),
                |_| "effort_levels is read-only".into(),
                "effort_levels",
            )
            .map(Some)
        });
        fields.add_field_method_get("default_effort", |lua, this| {
            observe_handle(lua, &this.binding, "default_effort", || {
                Ok(this.binding.render_info().default_effort)
            })
        });
        fields.add_field_method_get("budget_range", |lua, this| {
            let range = observe_handle(lua, &this.binding, "budget_range", || {
                Ok(this
                    .binding
                    .render_info()
                    .controls
                    .budget_range
                    .map(|range| (range.start().get(), range.end().get())))
            })?;
            let Some((min, max)) = range else {
                return Ok(None);
            };
            let bounds = lua.create_table_with_capacity(0, 2)?;
            bounds.raw_set("min", min)?;
            bounds.raw_set("max", max)?;
            read_only_proxy(
                lua,
                Value::Table(bounds),
                |_| "budget_range is read-only".into(),
                "budget_range",
            )
            .map(Some)
        });
        fields.add_field_method_get("thinking", |lua, this| {
            observe_handle(lua, &this.binding, "thinking", || {
                let effective = if this.binding.deployment().is_none() {
                    this.binding.invocation().into()
                } else {
                    this.binding.effective_options(false)?
                };
                Ok(effective
                    .thinking
                    .map(|mode| mode != ThinkingRequest::Disabled)
                    .or(this.binding.required_thinking()))
            })
        });
        fields.add_field_method_get("effort", |lua, this| {
            let value = observe_handle(lua, &this.binding, "effort", || {
                let effective = if this.binding.deployment().is_none() {
                    this.binding.invocation().into()
                } else {
                    this.binding.effective_options(false)?
                };
                Ok(effective.effort.map(|level| level.as_str().to_owned()))
            })?;
            value.map(|s| lua.create_string(s)).transpose()
        });
        fields.add_field_method_get("thinking_budget", |lua, this| {
            observe_handle(lua, &this.binding, "thinking_budget", || {
                let effective = if this.binding.deployment().is_none() {
                    this.binding.invocation().into()
                } else {
                    this.binding.effective_options(false)?
                };
                Ok(effective.thinking_budget.map(NonZeroU32::get))
            })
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

/// The binding that fills `role`, or the error saying the caller supplied
/// no model for it.
fn role_binding(set: &ModelBindings, function: &str, label: &str) -> mlua::Result<ModelBinding> {
    let Some(role) = ModelRole::ALL
        .into_iter()
        .find(|role| role.as_str() == label)
    else {
        return Err(mlua::Error::external(format!(
            "{function} label {label:?} is not a model role: expected {ROLE_LIST}"
        )));
    };
    set.binding(role.as_str()).cloned().ok_or_else(|| {
        mlua::Error::external(format!(
            "the caller supplied no model for the {} role",
            role.as_str()
        ))
    })
}

fn invalid_value(message: String) -> mlua::Error {
    mlua::Error::external(Error::setup("invalid_value", message))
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

pub(crate) fn model_checks(lua: &Lua) -> ModelChecks {
    lua.app_data_ref::<ModelChecks>()
        .map(|checks| checks.clone())
        .unwrap_or_default()
}

fn configure(
    lua: &Lua,
    function: &str,
    set: &ModelBindings,
    (target, options, rest): (Value, Value, MultiValue),
) -> mlua::Result<ModelBinding> {
    let binding = match target {
        Value::String(text) => {
            let label = text.to_str().map_err(|_| {
                invalid_value(format!("{function} label must be a valid UTF-8 string"))
            })?;
            role_binding(set, function, &label)?
        }
        Value::UserData(data) if data.is::<LuaModelHandle>() => {
            data.borrow::<LuaModelHandle>()?.binding().clone()
        }
        other => {
            return Err(invalid_value(format!(
                "{function} takes a model role name or a model handle, got {}",
                lua_type_name(&other)
            )));
        }
    };
    if !rest.is_empty() {
        return Err(invalid_value(format!(
            "{function} takes at most 2 arguments, got {}",
            rest.len() + 2
        )));
    }
    let mut parsed = Options::default();
    match options {
        Value::Nil => {}
        Value::Table(table) => {
            let data = match unseal(lua, &table)? {
                Unsealed::Data(data) => data,
                Unsealed::Unreadable(label) => {
                    return Err(invalid_value(format!(
                        "{function} options cannot be read ({label})"
                    )));
                }
            };
            let mut refused = FirstRefusal::default();
            for pair in data.pairs::<Value, Value>() {
                let (key, value) = pair?;
                if let Err(message) = parsed.read(&key, &value) {
                    refused.refuse(key, message);
                }
            }
            if let Err(message) = refused.into_result() {
                return Err(invalid_value(format!("{function} option {message}")));
            }
        }
        other => {
            return Err(invalid_value(format!(
                "{function} options must be a table, got {}",
                other.type_name()
            )));
        }
    }
    let checks = model_checks(lua);
    let changes = &parsed.changes;
    let invocation = checks
        .decide(
            function,
            Some(&binding),
            || {
                // Even a refused spelling must match, including values the
                // validated request serializer would reject.
                Ok(json!({
                    "reset_thinking": parsed.reset_thinking,
                    "temperature": changes.temperature,
                    "max_tokens": changes.max_tokens,
                    "thinking": changes.thinking,
                    "effort": changes.effort.as_ref().map(ThinkingEffort::as_str),
                    "thinking_budget": changes.thinking_budget,
                }))
            },
            || {
                if checks.missing(&binding) {
                    return Err(error::make_lua_runtime_error(format!(
                        "the caller supplied no model for the {} role",
                        binding.alias()
                    )));
                }
                let selected = binding.configure(changes.clone(), parsed.reset_thinking)?;
                Ok(selected.invocation().clone())
            },
        )
        .map_err(mlua::Error::external)?;
    Ok(binding.with_invocation(invocation))
}

/// Builds a catalog model handle from one [`ModelDescriptor`] entry.
fn catalog_binding(info: &ModelDescriptor) -> ModelBinding {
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

/// Parses an optional `models.available([kind])` filter argument.
fn parse_kind_filter(
    lua: &Lua,
    filter: Value,
    rest: &MultiValue,
) -> mlua::Result<Option<ModelWorkload>> {
    if !rest.is_empty() {
        return Err(mlua::Error::external(format!(
            "models.available takes at most 1 argument, got {}",
            rest.len() + 1
        )));
    }
    match filter {
        Value::Nil => Ok(None),
        other => {
            let name = error::text_argument(lua, other, "models.available kind")?;
            ModelWorkload::ALL
                .into_iter()
                .find(|kind| kind.as_str() == name)
                .map(Some)
                .ok_or_else(|| {
                    mlua::Error::external(format!(
                        "models.available kind {name:?} is unknown: expected chat, embedding, classifier, speech, transcription, image or video"
                    ))
                })
        }
    }
}

/// A first prose read may still hold a snapshot. Keep sharing it until
/// an existing field actually changes, even when reselecting a model.
fn set_live_model(live: &mut Arc<serde_json::Value>, model: Option<&str>) {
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

/// Installs the `models` table the module doc describes into one section VM;
/// every section installs it through this one path.
pub(crate) fn install_models(
    lua: &Lua,
    globals: &Table,
    set: &Arc<ModelBindings>,
    catalog: &Arc<ModelCatalog>,
    selection: &Arc<Mutex<Option<ModelBinding>>>,
    sys_live: &crate::globals::LiveSys,
) -> Result<()> {
    let models = lua.create_table().map_err(error::make_lua_error)?;

    let frozen = Arc::clone(set);
    let current = Arc::clone(selection);
    let sys_live = Arc::clone(sys_live);
    let use_fn = lua
        .create_function(move |lua, args| {
            let binding = configure(lua, "models.use", &frozen, args)?;
            let sys_has_model = sys_live
                .lock()
                .map_err(|_| {
                    mlua::Error::external(error::make_internal_error(
                        crate::globals::SYS_LIVE_POISONED,
                    ))
                })?
                .get("model")
                .is_some();
            let model_name = if sys_has_model {
                let checks = model_checks(lua);
                Some(observe_sys_model(&checks, &binding).map_err(mlua::Error::external)?)
            } else {
                None
            };
            let mut selected = current.lock().map_err(|_| selection_poisoned())?;
            let mut live = sys_live.lock().map_err(|_| {
                mlua::Error::external(error::make_internal_error(
                    crate::globals::SYS_LIVE_POISONED,
                ))
            })?;
            *selected = Some(binding.clone());
            if let Some(name) = model_name {
                set_live_model(&mut live, name.as_deref());
            }
            Ok(LuaModelHandle::from_binding(binding))
        })
        .map_err(error::make_lua_error)?;
    models.set("use", use_fn).map_err(error::make_lua_error)?;

    let frozen = Arc::clone(set);
    let get_fn = lua
        .create_function(move |lua, args| {
            configure(lua, "models.get", &frozen, args).map(LuaModelHandle::from_binding)
        })
        .map_err(error::make_lua_error)?;
    models.set("get", get_fn).map_err(error::make_lua_error)?;

    let current = Arc::clone(selection);
    let current_fn = lua
        .create_function(move |lua, ()| -> mlua::Result<LuaModelHandle> {
            let binding = current.lock().map_err(|_| selection_poisoned())?.clone();
            let binding =
                binding.ok_or_else(|| mlua::Error::external("the caller supplied no model"))?;
            let checks = model_checks(lua);
            checks
                .decide(
                    "models.current",
                    Some(&binding),
                    || Ok(serde_json::Value::Null),
                    || {
                        if checks.missing(&binding) {
                            return Err(error::make_lua_runtime_error(
                                "the caller supplied no model",
                            ));
                        }
                        Ok(())
                    },
                )
                .map_err(mlua::Error::external)?;
            Ok(LuaModelHandle::from_binding(binding))
        })
        .map_err(error::make_lua_error)?;
    models
        .set("current", current_fn)
        .map_err(error::make_lua_error)?;

    let catalog = Arc::clone(catalog);
    let available_fn = lua
        .create_function(
            move |lua, (kind, rest): (Value, MultiValue)| -> mlua::Result<Table> {
                let wanted = parse_kind_filter(lua, kind, &rest)?;
                let entries = model_checks(lua)
                    .decide(
                        "models.available",
                        None,
                        || Ok(json!({ "kind": wanted })),
                        || {
                            Ok(catalog
                                .models()
                                .iter()
                                .filter(|info| {
                                    wanted.is_none_or(|expected| info.kind == Some(expected))
                                })
                                .cloned()
                                .collect::<Vec<_>>())
                        },
                    )
                    .map_err(mlua::Error::external)?;
                let out = lua.create_table_with_capacity(entries.len(), 0)?;
                for (idx, info) in entries.iter().enumerate() {
                    let handle = LuaModelHandle::from_binding(catalog_binding(info));
                    out.raw_set(idx + 1, handle)?;
                }
                Ok(out)
            },
        )
        .map_err(error::make_lua_error)?;
    models
        .set("available", available_fn)
        .map_err(error::make_lua_error)?;

    globals
        .raw_set("models", models)
        .map_err(error::make_lua_error)
}
#[cfg(test)]
#[path = "models-tests.rs"]
mod tests;
