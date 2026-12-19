//! The guarded `var` proxy that sandboxed author code reads and writes.

#[cfg(test)]
use std::cell::Cell;
use std::sync::Arc;

use mlua::{Lua, LuaSerdeExt, Value};
use serde_json::Value as Json;

use crate::error::{self, Result, author_refusal, make_lua_runtime_error};
use crate::json::{NOT_UTF8, to_stored_json};
use crate::order::whole_i64;
use crate::proxy::{
    index_step, key_path, key_step, key_text, name_step, read_only_proxy, register_view, view_data,
    view_len,
};

/// The registry key holding the `var` proxy's hidden data table.
const VAR_DATA_REGISTRY: &str = "runvil.var_data";

/// The registry key holding the `var` proxy table itself, so read-back can
/// detect an author reassigning the global (`var = 5`), which would
/// otherwise silently strand the hidden data table.
const VAR_PROXY_REGISTRY: &str = "runvil.var_proxy";

/// The registry key holding the live read-only root view of `var` exposed to
/// Pack preludes, backed by the mirrored read-only data tables so `#`,
/// `pairs`, `next`, `table.concat`, and `json.encode` work live while every
/// depth stays read-only.
const VAR_RO_PROXY_REGISTRY: &str = "runvil.var_ro_proxy";

/// The step of the root `var` table, whose fields are all named.
const ROOT_STEP: &str = "var";

#[cfg(test)]
thread_local! {
    /// How many paths [`Place::path`] wrote on this thread. A write that
    /// is taken writes none, and a test holds it to that.
    pub(crate) static PATHS_BUILT: Cell<usize> = const { Cell::new(0) };
}

/// Why the table at `place`, whose data is `data`, cannot take a write
/// under `key`, or `None` when it can. `removes` says that the write
/// assigns nil.
///
/// A table of JSON data is an object, whose keys are strings, or a list,
/// whose keys are the indexes 1 to its length. The root is an object. A
/// write that would leave a table as neither is refused where it is
/// written, because the read-back of `var` would fail on the table, or
/// lose a part of it, long after the write:
///
/// - a key that is neither a string nor an integer
/// - a string key that is not UTF-8
/// - a named field in a list, and a list item in a table that holds named
///   fields
/// - an index below 1, or past the next item of the list
/// - the removal of an item that is not the last of its list
///
/// A nil under any other key removes what the key holds, or nothing.
fn write_refusal(
    lua: &Lua,
    place: &Place,
    key: &Value,
    removes: bool,
    data: &mlua::Table,
) -> Option<String> {
    let len = data.raw_len();
    let marked = data
        .metatable()
        .is_some_and(|metatable| metatable == lua.array_metatable());
    if let Value::String(name) = key {
        let is_list = marked || len > 0;
        if removes || (!is_list && name.to_str().is_ok()) {
            return None;
        }
        let path = place.path();
        let field = key_path(&path, key);
        return Some(if is_list {
            format!("{field} is a named field, and {path} is a list")
        } else {
            format!("{field} {NOT_UTF8}")
        });
    }
    let index = whole_i64(key).filter(|_| !place.is_root());
    let Some(index) = index else {
        let allowed = if place.is_root() {
            "a string"
        } else {
            "a string or a list index"
        };
        return (!removes).then(|| {
            let path = place.path();
            format!("a key of {path} must be {allowed}, got {}", key.type_name())
        });
    };
    let len = i64::try_from(len).unwrap_or(i64::MAX);
    if removes {
        return (1..len).contains(&index).then(|| {
            let path = place.path();
            format!(
                "{path}[{index}] is not the last item of the list, whose length is {len}; \
                 remove it with table.remove"
            )
        });
    }
    if index < 1 {
        let path = place.path();
        return Some(format!(
            "a list index of {path} must be 1 or more, got {index}"
        ));
    }
    if !marked && len == 0 && !data.is_empty() {
        let path = place.path();
        return Some(format!(
            "{path}[{index}] is a list item, and {path} holds named fields"
        ));
    }
    (index > len.saturating_add(1)).then(|| {
        let path = place.path();
        format!("{path}[{index}] is past the end of the list, whose length is {len}")
    })
}

/// A guarded representation of one JSON value: tables yield a writable proxy
/// beside its mirrored read-only proxy, while scalars hold a single Lua value
/// written to both backing tables without cloning.
enum Guarded {
    Scalar(Value),
    Pair(mlua::Table, mlua::Table),
}

/// `value` as a [`Guarded`] representation at `place`: for a list or an object,
/// a guarded writable table and its mirrored read-only view; for any scalar,
/// one Lua value shared by both slots. `place` is asked only for a table, so a
/// scalar keeps no place.
fn guarded_json_value(
    lua: &Lua,
    value: &Json,
    place: &dyn Fn() -> Arc<Place>,
) -> mlua::Result<Guarded> {
    match value {
        Json::Array(values) => {
            let place = place();
            let data = lua.create_table_with_capacity(values.len(), 0)?;
            let ro_data = lua.create_table_with_capacity(values.len(), 0)?;
            let marker = lua.array_metatable();
            data.set_metatable(Some(marker.clone()))?;
            ro_data.set_metatable(Some(marker))?;
            for (index, value) in values.iter().enumerate() {
                match guarded_json_value(lua, value, &|| place.under(index_step(index + 1)))? {
                    Guarded::Scalar(scalar) => {
                        data.raw_set(index + 1, &scalar)?;
                        ro_data.raw_set(index + 1, scalar)?;
                    }
                    Guarded::Pair(writable, readonly) => {
                        data.raw_set(index + 1, writable)?;
                        ro_data.raw_set(index + 1, readonly)?;
                    }
                }
            }
            let (proxy, ro_proxy) = guarded_table(lua, data, ro_data, place)?;
            Ok(Guarded::Pair(proxy, ro_proxy))
        }
        Json::Object(values) => {
            let place = place();
            let data = lua.create_table_with_capacity(0, values.len())?;
            let ro_data = lua.create_table_with_capacity(0, values.len())?;
            for (key, value) in values {
                match guarded_json_value(lua, value, &|| place.under(name_step(key.as_bytes())))? {
                    Guarded::Scalar(scalar) => {
                        data.raw_set(key.as_str(), &scalar)?;
                        ro_data.raw_set(key.as_str(), scalar)?;
                    }
                    Guarded::Pair(writable, readonly) => {
                        data.raw_set(key.as_str(), writable)?;
                        ro_data.raw_set(key.as_str(), readonly)?;
                    }
                }
            }
            let (proxy, ro_proxy) = guarded_table(lua, data, ro_data, place)?;
            Ok(Guarded::Pair(proxy, ro_proxy))
        }
        _ => Ok(Guarded::Scalar(lua.to_value(value)?)),
    }
}

/// The guarded table over `data` beside its mirrored read-only view over
/// `ro_data`, sitting at `place`: every validated write updates both tables
/// so Pack prelude views stay live while keeping every nested table read-only.
fn guarded_table(
    lua: &Lua,
    data: mlua::Table,
    ro_data: mlua::Table,
    place: Arc<Place>,
) -> mlua::Result<(mlua::Table, mlua::Table)> {
    let ro_place = Arc::clone(&place);
    let ro_proxy = read_only_proxy(
        lua,
        Value::Table(ro_data.clone()),
        move |key| {
            format!(
                "{} is read-only inside a Pack prelude; cannot set '{}'",
                ro_place.path(),
                key_text(key)
            )
        },
        "var is read-only",
    )?;
    let proxy = lua.create_table()?;
    register_view(lua, &proxy, Value::Table(data.clone()))?;
    let metatable = lua.create_table()?;
    metatable.set("__index", &data)?;
    metatable.set("__len", view_len(lua)?)?;

    let write_data = data;
    let write_ro_data = ro_data;
    let newindex = lua.create_function(
        move |lua, (_proxy, key, value): (Value, Value, Value)| -> mlua::Result<()> {
            // A whole float names the item its integer names.
            let key = whole_i64(&key).map_or(key, Value::Integer);
            let removes = value.is_nil();
            if let Some(refusal) = write_refusal(lua, &place, &key, removes, &write_data) {
                return Err(author_refusal(refusal));
            }
            // A nil removes the key, where the conversion would store a
            // null under it.
            if removes {
                write_data.raw_set(&key, Value::Nil)?;
                return write_ro_data.raw_set(key, Value::Nil);
            }
            let target = || key_path(&place.path(), &key);
            let json = to_stored_json(lua, &target, place.level + 1, &value)?;
            match guarded_json_value(lua, &json, &|| place.under(key_step(&key)))? {
                Guarded::Scalar(scalar) => {
                    write_data.raw_set(&key, &scalar)?;
                    write_ro_data.raw_set(key, scalar)
                }
                Guarded::Pair(rebuilt, ro_rebuilt) => {
                    write_data.raw_set(&key, rebuilt)?;
                    write_ro_data.raw_set(key, ro_rebuilt)
                }
            }
        },
    )?;
    metatable.set("__newindex", newindex)?;
    metatable.set("__metatable", "var is guarded")?;
    proxy.set_metatable(Some(metatable))?;
    Ok((proxy, ro_proxy))
}

/// Builds the guarded `var` global: an empty proxy table over a hidden data
/// table.
pub(crate) fn guarded_var(lua: &Lua, initial: Option<&Json>) -> Result<mlua::Table> {
    let empty;
    let initial = match initial {
        Some(obj @ Json::Object(_)) => obj,
        Some(other) => {
            return Err(error::make_internal_error(format!(
                "var must seed from a JSON object, got {}",
                lua.to_value(other)
                    .map_err(error::make_lua_error)?
                    .type_name()
            )));
        }
        None => {
            empty = Json::Object(serde_json::Map::new());
            &empty
        }
    };
    let Guarded::Pair(proxy, ro_proxy) =
        guarded_json_value(lua, initial, &Place::root).map_err(error::make_lua_error)?
    else {
        return Err(error::make_internal_error(
            "guarded var root was not a table",
        ));
    };
    let data = view_data(lua, &proxy).map_err(error::make_lua_error)?;
    lua.set_named_registry_value(VAR_DATA_REGISTRY, data)
        .map_err(error::make_lua_error)?;
    lua.set_named_registry_value(VAR_PROXY_REGISTRY, &proxy)
        .map_err(error::make_lua_error)?;
    lua.set_named_registry_value(VAR_RO_PROXY_REGISTRY, ro_proxy)
        .map_err(error::make_lua_error)?;
    Ok(proxy)
}

/// Returns the live read-only root view of `var` for Pack preludes, or `None`
/// if `guarded_var` has not been installed on this VM.
pub(crate) fn read_only_var(lua: &Lua) -> Result<Option<mlua::Table>> {
    match lua
        .named_registry_value::<Value>(VAR_RO_PROXY_REGISTRY)
        .map_err(error::make_lua_error)?
    {
        Value::Table(ro_proxy) => Ok(Some(ro_proxy)),
        _ => Ok(None),
    }
}

/// An opaque handle holding a shared `var` JSON snapshot across the
/// coroutine yield boundary so fanout arms share one `Arc<Value>` instead of
/// copying a Lua table and re-converting it per arm.
pub(crate) struct VarSnapshot(pub(crate) Arc<Json>);

impl mlua::UserData for VarSnapshot {}

/// Reads the hidden `var` data table back as an opaque shared JSON snapshot
/// for the shims' `var_snapshot` capture.
///
/// # Errors
/// Fails as [`var_to_json`] does.
pub(crate) fn var_snapshot(lua: &Lua) -> Result<VarSnapshot> {
    var_to_json(lua).map(|json| VarSnapshot(Arc::new(json)))
}

/// Reads the hidden `var` data table back as JSON.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the author reassigned the `var`
/// global or if the data cannot be represented as JSON.
pub(crate) fn var_to_json(lua: &Lua) -> Result<Json> {
    let proxy: mlua::Table = lua
        .named_registry_value(VAR_PROXY_REGISTRY)
        .map_err(error::make_lua_error)?;
    let current = lua
        .globals()
        .raw_get::<Value>("var")
        .map_err(error::make_lua_error)?;
    if current != Value::Table(proxy) {
        return Err(make_lua_runtime_error(
            "the `var` global was reassigned; write `var.<field>` instead".to_owned(),
        ));
    }
    let data: mlua::Table = lua
        .named_registry_value(VAR_DATA_REGISTRY)
        .map_err(error::make_lua_error)?;
    to_stored_json(lua, &|| ROOT_STEP.to_owned(), 1, &Value::Table(data))
        .map_err(error::make_lua_error)
}

/// The place of a guarded table in `var`: the step to it from the table
/// that holds it, and the place of that table. A table keeps its own
/// step and shares the places above it, so the places of `var` take
/// memory with the count of its tables and not with their depth. A Pack
/// prelude's read-only view of such a table keeps its place the same way.
pub(crate) struct Place {
    /// The place of the table that holds this one, `None` for the root.
    above: Option<Arc<Place>>,
    /// The step to the table: `var` for the root, and `.name` or `[index]`.
    step: String,
    /// The level of the table in the JSON form of `var`: 1 for the root,
    /// and 2 for a table that the root holds.
    level: usize,
}

impl Place {
    /// The place of the root `var` table.
    pub(crate) fn root() -> Arc<Self> {
        Arc::new(Self {
            above: None,
            step: ROOT_STEP.to_owned(),
            level: 1,
        })
    }

    /// The place of the table that `step` leads to from this one.
    pub(crate) fn under(self: &Arc<Self>, step: String) -> Arc<Self> {
        Arc::new(Self {
            above: Some(Arc::clone(self)),
            step,
            level: self.level + 1,
        })
    }

    /// The path of the table as a refusal shows it, from `var` down.
    pub(crate) fn path(&self) -> String {
        #[cfg(test)]
        PATHS_BUILT.with(|built| built.set(built.get() + 1));
        let mut steps = Vec::with_capacity(self.level);
        let mut place = Some(self);
        while let Some(current) = place {
            steps.push(current.step.as_str());
            place = current.above.as_deref();
        }
        steps.into_iter().rev().collect::<String>()
    }

    fn is_root(&self) -> bool {
        self.above.is_none()
    }
}
