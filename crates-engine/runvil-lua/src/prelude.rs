//! Pack preludes: the native prelude opener and/or Lua source each Pack
//! the prompt declares contributes, installed into every section VM before
//! `require`.
//!
//! A prelude runs once per VM in an environment table of its own. That
//! table's metatable `__index` is a lookup table of the base
//! functions that survive hardening, the `string`, `table`, `math`, and `utf8`
//! libraries, `tools`, `store`, `untrusted`, `json`, and a view of `var` that is
//! read-only at every depth, each read from `_G` when the prelude installs. Reading them then means
//! `pcall` and `xpcall` are the coroutine shim's normalized versions, and
//! `tools.call` and the `store` functions are its yield shims, which
//! suspend only inside a block. So a prelude's own code calls neither
//! while it installs, and a function it defines calls them when a block
//! calls that function. Every other global, another prelude's included, reads
//! as nil. Functions the prelude defines keep this environment when author
//! code calls them later.
//!
//! When a Pack has a native prelude, it runs first on the environment
//! table through [`native::LuaHost`]. When the Pack also has Lua source,
//! that chunk runs second in the same environment with `...` set to the
//! Pack's id.
//!
//! The environment has no `__newindex`, so every global the prelude assigns
//! lands in the environment table itself, and once both return, that
//! table's own entries are the prelude's globals. Each one is
//! checked for a collision, a table is sealed at its top level the way
//! `sys` is, and each is raw-set into `_G`.

pub(crate) mod native;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use mlua::chunk::ChunkMode;
use mlua::{Lua, Table, Value};
use runvil_engine_types::error::ErrorCode;
use runvil_engine_types::packs::{PackId, Prelude, detail as pack_detail};

use self::native::{LuaHost, LuaValue};
use crate::error::{self, Error, Result, TRACEBACK_HEADING, make_lua_runtime_error, raised_text};
use crate::order::FirstRefusal;
use crate::proxy::{key_text, read_only_proxy};

type OpenFn =
    dyn Fn(&mut LuaHost<'_>, LuaValue, &PackId) -> std::result::Result<(), String> + Send + Sync;

/// A Pack's native prelude opener, invoked once per section VM of a prompt
/// that declares the Pack under `uses:`.
#[derive(Clone)]
pub struct NativePrelude(Arc<OpenFn>);

impl fmt::Debug for NativePrelude {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("NativePrelude").finish_non_exhaustive()
    }
}

/// Wraps the loader's callback without exposing Lua types on the opener.
#[must_use]
pub fn native_prelude<F>(open: F) -> NativePrelude
where
    F: Fn(&mut LuaHost<'_>, LuaValue, &PackId) -> std::result::Result<(), String>
        + Send
        + Sync
        + 'static,
{
    NativePrelude(Arc::new(open))
}

/// Erase only at the boundary with the Lua-independent Engine types.
#[must_use]
pub fn attach_native(prelude: Prelude, native: NativePrelude) -> Prelude {
    pack_detail::with_native(prelude, Arc::new(native))
}

/// The `_G` names a prelude's environment reads, as bound when it installs.
const VISIBLE_GLOBALS: [&str; 21] = [
    "assert",
    "error",
    "getmetatable",
    "ipairs",
    "next",
    "pairs",
    "pcall",
    "select",
    "setmetatable",
    "tonumber",
    "tostring",
    "type",
    "xpcall",
    "string",
    "table",
    "math",
    "utf8",
    "tools",
    "store",
    "untrusted",
    "json",
];

/// Installs the run's Pack preludes, in order, into a section VM.
///
/// # Errors
/// Returns a `LuaRuntime` failure naming the Pack when a prelude fails to
/// load or when a global it defines collides with a reserved name, a name
/// already bound in `_G`, or an earlier prelude's global.
pub fn install_preludes(lua: &Lua, preludes: &[Prelude]) -> Result<()> {
    error::catch_lua_panic(|| {
        let globals = lua.globals();
        let mut installed: BTreeMap<String, &PackId> = BTreeMap::new();
        for prelude in preludes {
            let pack = prelude.pack();
            let lookup = lua.create_table().map_err(error::make_lua_error)?;
            for name in VISIBLE_GLOBALS {
                let value: Value = globals.raw_get(name).map_err(error::make_lua_error)?;
                lookup.raw_set(name, value).map_err(error::make_lua_error)?;
            }
            if let Some(view) = crate::var::read_only_var(lua)? {
                lookup.raw_set("var", view).map_err(error::make_lua_error)?;
            }
            let metatable = lua.create_table().map_err(error::make_lua_error)?;
            metatable
                .raw_set("__index", lookup)
                .map_err(error::make_lua_error)?;
            let env = lua.create_table().map_err(error::make_lua_error)?;
            env.set_metatable(Some(metatable))
                .map_err(error::make_lua_error)?;

            let native = pack_detail::native(prelude);
            if let Some(erased) = native {
                let opener = erased.downcast_ref::<NativePrelude>().ok_or_else(|| {
                    Error::from_text(
                        ErrorCode::Internal,
                        format!("Pack `{pack}`: invalid native opener"),
                    )
                })?;
                LuaHost::run_open(lua, &env, |cx, env_val| (opener.0)(cx, env_val, pack))
                    .map_err(|err| make_native_failure_error(pack, err))?;
            }

            if !prelude.source().is_empty() || native.is_none() {
                lua.load(prelude.source())
                    .set_name(format!("@pack:{pack}"))
                    .set_mode(ChunkMode::Text)
                    .set_environment(env.clone())
                    .call::<()>(pack.to_string())
                    .map_err(|error| {
                        let rendered = match &error {
                            mlua::Error::RuntimeError(message) => raised_text(message).into_owned(),
                            other => error::lua_text(other),
                        };
                        let (head, traceback) = match rendered.split_once(TRACEBACK_HEADING) {
                            Some((head, traceback)) => (head, Some(traceback)),
                            None => (rendered.as_str(), None),
                        };
                        let mut message = format!(
                            "Pack `{pack}`: its prelude failed to load: {head}. A prelude only \
                             defines functions; it must not call tools or the store while loading."
                        );
                        if let Some(traceback) = traceback {
                            message.push_str(TRACEBACK_HEADING);
                            message.push_str(traceback);
                        }
                        make_lua_runtime_error(message)
                    })?;
            }
            let defined = defined_globals(pack, &env)?;
            for name in &defined {
                let collides_with = if let Some(owner) = installed.get(name.as_str()) {
                    Some(format!("which Pack `{owner}`'s prelude already defines"))
                } else if let Some(kind) = crate::reserved_name(name) {
                    Some(format!("which is reserved as {kind}"))
                } else if !matches!(
                    globals
                        .raw_get::<Value>(name.as_str())
                        .map_err(error::make_lua_error)?,
                    Value::Nil
                ) {
                    Some("which is already an Engine global".to_owned())
                } else {
                    None
                };
                if let Some(collides_with) = collides_with {
                    return Err(make_lua_runtime_error(format!(
                        "Pack `{pack}`: its prelude defines the global `{name}`, {collides_with}"
                    )));
                }
            }
            for name in defined {
                let value = match env
                    .raw_get::<Value>(name.as_str())
                    .map_err(error::make_lua_error)?
                {
                    Value::Table(table) => {
                        let refusal =
                            format!("{name} is read-only: Pack `{pack}` defines it; cannot set");
                        let sealed = read_only_proxy(
                            lua,
                            Value::Table(table),
                            move |key| format!("{refusal} '{}'", key_text(key)),
                            &format!("{name} is sealed"),
                        )
                        .map_err(error::make_lua_error)?;
                        Value::Table(sealed)
                    }
                    other => other,
                };
                globals
                    .raw_set(name.as_str(), value)
                    .map_err(error::make_lua_error)?;
                installed.insert(name, pack);
            }
        }
        Ok(())
    })
}

/// Reads the names of the prelude's globals off its environment table's own
/// entries, sorted so the checks and the install run in a fixed order.
fn defined_globals(pack: &PackId, env: &Table) -> Result<BTreeSet<String>> {
    let mut defined = BTreeSet::new();
    let mut refused = FirstRefusal::default();
    for pair in env.pairs::<Value, Value>() {
        let (key, _) = pair.map_err(error::make_lua_error)?;
        if let Value::String(name) = &key
            && let Ok(name) = name.to_str()
        {
            defined.insert(name.to_string());
            continue;
        }
        refused.refuse(
            &key,
            match &key {
                Value::String(_) => "a string key that is not valid UTF-8".to_owned(),
                other => format!("a key of type {}", other.type_name()),
            },
        );
    }
    // lint-allow(flattened-error): FirstRefusal::into_result returns a String key description
    refused.into_result().map_err(|key| {
        make_lua_runtime_error(format!(
            "Pack `{pack}`: its prelude defines a global under {key}; a global's \
             name must be a UTF-8 string"
        ))
    })?;
    Ok(defined)
}

fn make_native_failure_error(pack: &PackId, error: Error) -> Error {
    if matches!(
        error.code,
        ErrorCode::Canceled | ErrorCode::LuaQuota | ErrorCode::Internal
    ) {
        return error;
    }
    make_lua_runtime_error(format!(
        "Pack `{pack}`: its native prelude failed: {}",
        error.message
    ))
}

#[cfg(test)]
#[path = "prelude-tests.rs"]
mod tests;
