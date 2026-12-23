//! The Lua `models` Engine global: `use` / `get` / `current`.
//!
//! Each prompt of a run builds its own [`ModelSet`], holding all five roles
//! or, when the caller supplied no model, none, and the table selects among
//! them by role name; a role read from the empty set fails saying so. `models.use`
//! takes a role name or a model handle and stores the binding it selects,
//! with its optional sampling options applied, as the section's current
//! model. `models.get` inspects a role without selecting it, and
//! `models.current` returns the handle for the current model. A handle has
//! no methods, so the `models` namespace functions, which take it as their
//! leading argument, are the one way to run a model. The suspending
//! `models.infer`, `models.loop`, and `models.compact` are coroutine shims
//! added to this table afterward, because yield cannot cross the Rust
//! callback boundary.
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use mlua::{Lua, MultiValue, Table, UserData, UserDataFields, Value};
use runvil_engine_types::models::{ModelCatalog, ModelInfo, ModelKind, ModelRole, ThinkingMode};
use runvil_types::{ModelBinding, ModelInvocation, ModelSet, Temperature};

use crate::error::{self, Result};
use crate::order::FirstRefusal;

/// One model handle over a frozen `ModelBinding`, the inspectable value
/// `models.use`, `models.get`, and `models.current` return: it exposes the
/// binding's fields to Lua and nothing else. Its getters return raw
/// Lua numbers where the binding keeps validated types (`NonZeroU32`,
/// `Temperature`).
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
            lua.create_string(this.binding.id().name())
        });
        fields.add_field_method_get("description", |lua, this| {
            lua.create_string(this.binding.description())
        });
        fields.add_field_method_get("context", |_, this| {
            Ok(this.binding.context().map(NonZeroU32::get))
        });
        fields.add_field_method_get("max_output", |_, this| {
            Ok(this.binding.max_output().map(NonZeroU32::get))
        });
        fields.add_field_method_get("provider", |lua, this| {
            this.binding
                .provider()
                .map(|p| lua.create_string(p))
                .transpose()
        });
        fields.add_field_method_get("kind", |lua, this| {
            let info = this.binding.render_info();
            info.kind
                .map(|kind| lua.create_string(kind.as_str()))
                .transpose()
        });
        fields.add_field_method_get("images", |_, this| Ok(this.binding.render_info().images));
        fields.add_field_method_get("voices", |lua, this| {
            let info = this.binding.render_info();
            let out = lua.create_table_with_capacity(info.voices.len(), 0)?;
            for (idx, voice) in info.voices.iter().enumerate() {
                out.raw_set(idx + 1, lua.create_string(voice)?)?;
            }
            Ok(out)
        });
        fields.add_field_method_get("thinking", |_, this| Ok(this.binding.invocation().thinking));
        fields.add_field_method_get("temperature", |_, this| {
            Ok(this.binding.invocation().temperature.map(Temperature::get))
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
fn role_binding(set: &ModelSet, function: &str, label: &str) -> mlua::Result<ModelBinding> {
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

/// A `models.use` option rejection stating required versus actual.
fn invalid_option(option: &str, required: &str, actual: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::external(format!(
        "models.use option {option} must be {required}, got {actual}"
    ))
}

/// Builds a catalog model handle from one [`ModelInfo`] entry.
fn catalog_binding(info: &ModelInfo) -> ModelBinding {
    let thinking = match info.thinking() {
        Some(ThinkingMode::Always) => Some(true),
        Some(ThinkingMode::Never | ThinkingMode::Switchable) | None => None,
    };
    let alias = format!("{}/{}", info.id().server(), info.id().name());
    let mut binding = ModelBinding::new(
        alias,
        info.description(),
        info.id().clone(),
        ModelInvocation::new().with_thinking(thinking),
        info.context(),
    )
    .with_max_output(info.max_output())
    .with_catalog_info(info.clone());
    if let Some(provider) = info.provider() {
        binding = binding.with_provider(provider.to_owned());
    }
    binding
}

/// Parses an optional `models.available([kind])` filter argument.
fn parse_kind_filter(
    lua: &Lua,
    filter: Value,
    rest: &MultiValue,
) -> mlua::Result<Option<ModelKind>> {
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
            ModelKind::ALL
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

/// Installs the `models` table the module doc describes into one section VM;
/// every section installs it through this one path.
pub(crate) fn install_models(
    lua: &Lua,
    globals: &Table,
    set: &Arc<ModelSet>,
    catalog: &Arc<ModelCatalog>,
    selection: &Arc<Mutex<Option<ModelBinding>>>,
    sys_live: &Arc<Mutex<serde_json::Value>>,
) -> Result<()> {
    let models = lua.create_table().map_err(error::make_lua_error)?;

    let frozen = Arc::clone(set);
    let current = Arc::clone(selection);
    let sys_live = Arc::clone(sys_live);
    let use_fn = lua
        .create_function(
            move |lua,
                  (target, options, rest): (Value, Value, MultiValue)|
                  -> mlua::Result<LuaModelHandle> {
                let binding = match &target {
                    Value::String(text) => {
                        let label = text.to_string_lossy();
                        role_binding(&frozen, "models.use", &label)?
                    }
                    Value::UserData(userdata) if userdata.is::<LuaModelHandle>() => {
                        userdata.borrow::<LuaModelHandle>()?.binding().clone()
                    }
                    other => {
                        return Err(mlua::Error::external(format!(
                            "models.use takes a model role name or a model handle, got {}",
                            lua_type_name(other)
                        )));
                    }
                };
                if !rest.is_empty() {
                    return Err(mlua::Error::external(format!(
                        "models.use takes at most 2 arguments, got {}",
                        rest.len() + 2
                    )));
                }
                let mut temperature = None;
                let mut max_tokens = None;
                match options {
                    Value::Nil => {}
                    Value::Table(table) => {
                        let data = match crate::proxy::unseal(lua, &table)? {
                            crate::proxy::Unsealed::Data(data) => data,
                            crate::proxy::Unsealed::Unreadable(label) => {
                                return Err(mlua::Error::external(format!(
                                    "models.use options cannot be read ({label})"
                                )));
                            }
                        };
                        let mut refused = FirstRefusal::default();
                        for pair in data.pairs::<Value, Value>() {
                            let (key, value) = pair?;
                            let step = (|| -> mlua::Result<()> {
                                let Value::String(name) = &key else {
                                    return Err(mlua::Error::external(format!(
                                        "models.use option names must be strings, got {}",
                                        key.type_name()
                                    )));
                                };
                                match name.to_str().ok().as_deref() {
                                    Some("temperature") => {
                                        let number = match &value {
                                            Value::Number(number) => *number,
                                            Value::Integer(number) => {
                                                #[expect(
                                                    clippy::cast_precision_loss,
                                                    reason = "any magnitude that loses precision fails the [0.0, 2.0] check"
                                                )]
                                                let cast = *number as f64;
                                                cast
                                            }
                                            other => {
                                                return Err(invalid_option(
                                                    "temperature",
                                                    "a number",
                                                    other.type_name(),
                                                ));
                                            }
                                        };
                                        // lint-allow(flattened-error): invalid temperature range message for Lua caller
                                        temperature = Some(Temperature::new(number).map_err(
                                            |error| {
                                                if number.is_finite() {
                                                    mlua::Error::external(format!(
                                                        "models.use option {error}"
                                                    ))
                                                } else {
                                                    invalid_option("temperature", "finite", number)
                                                }
                                            },
                                        )?);
                                    }
                                    Some("max_tokens") => {
                                        let count = crate::order::whole_i64(&value)
                                            .and_then(|n| u32::try_from(n).ok())
                                            .and_then(NonZeroU32::new);
                                        max_tokens = Some(count.ok_or_else(|| {
                                            let actual = match &value {
                                                Value::Integer(number) => number.to_string(),
                                                Value::Number(number) => number.to_string(),
                                                other => other.type_name().to_owned(),
                                            };
                                            invalid_option(
                                                "max_tokens",
                                                "an integer in [1, 4294967295]",
                                                actual,
                                            )
                                        })?);
                                    }
                                    _ => {
                                        let other = name.to_string_lossy();
                                        return Err(mlua::Error::external(format!(
                                            "models.use option {other:?} is unknown: expected temperature or max_tokens"
                                        )));
                                    }
                                }
                                Ok(())
                            })();
                            if let Err(error) = step {
                                refused.refuse(&key, error);
                            }
                        }
                        refused.into_result()?;
                    }
                    other => {
                        return Err(mlua::Error::external(format!(
                            "models.use options must be a table, got {}",
                            other.type_name()
                        )));
                    }
                }
                let mut invocation = binding.invocation().clone();
                invocation.temperature = temperature.or(invocation.temperature);
                invocation.max_tokens = max_tokens.or(invocation.max_tokens);
                let binding = binding.with_invocation(invocation);
                *current.lock().map_err(|_| selection_poisoned())? = Some(binding.clone());
                let mut live = sys_live.lock().map_err(|_| {
                    mlua::Error::external(error::make_internal_error(
                        crate::globals::SYS_LIVE_POISONED,
                    ))
                })?;
                if let Some(slot) = live.as_object_mut().and_then(|map| map.get_mut("model")) {
                    *slot = serde_json::Value::String(binding.id().name().to_owned());
                }
                Ok(LuaModelHandle::from_binding(binding))
            },
        )
        .map_err(error::make_lua_error)?;
    models.set("use", use_fn).map_err(error::make_lua_error)?;

    let frozen = Arc::clone(set);
    let get_fn = lua
        .create_function(move |lua, label: Value| -> mlua::Result<LuaModelHandle> {
            let label = error::text_argument(lua, label, "models.get label")?;
            Ok(LuaModelHandle::from_binding(role_binding(
                &frozen,
                "models.get",
                &label,
            )?))
        })
        .map_err(error::make_lua_error)?;
    models.set("get", get_fn).map_err(error::make_lua_error)?;

    let current = Arc::clone(selection);
    let current_fn = lua
        .create_function(move |_, ()| -> mlua::Result<LuaModelHandle> {
            let binding = current.lock().map_err(|_| selection_poisoned())?.clone();
            binding
                .map(LuaModelHandle::from_binding)
                .ok_or_else(|| mlua::Error::external("the caller supplied no model"))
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
                let entries = catalog.models();
                let out = lua.create_table_with_capacity(entries.len(), 0)?;
                let mut idx = 1usize;
                for info in entries {
                    if wanted.is_some_and(|expected| info.kind != Some(expected)) {
                        continue;
                    }
                    let handle = LuaModelHandle::from_binding(catalog_binding(info));
                    out.raw_set(idx, handle)?;
                    idx += 1;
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
