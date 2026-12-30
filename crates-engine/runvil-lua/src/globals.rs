//! Protects a section VM's `_G` table behind a single guard metatable and
//! publishes the authoritative list of reserved global names.
//!
//! Reach for this module's public items ([`RESERVED_NAMES`], [`Reserved`], and
//! [`reserved_name`]) when checking whether a Pack prelude global may be
//! installed or when verifying the globals a section VM holds after setup.
//! Inside `runvil-lua`, reach for the crate-internal helpers here to attach the
//! `_G` guard, populate the Engine-owned slots (`args`, `item`, `prose`, and
//! `context`), build the sealed `sys` table, and install `log` and
//! `untrusted`. Pick `crate::proxy` to
//! wrap an ordinary read-only table, `crate::hardening` to strip unsafe base
//! globals and bind global functions, `crate::prose` to manage per-block prose
//! rendering, and `crate::messages` for the section's conversation list type.
//!
//! ## What the guard does automatically
//!
//! Once installed, the guard metatable (implemented in `__impl_globals.lua` and
//! compiled without debug info) is the sole metatable on `_G` and carries
//! `__metatable = "_G is guarded"`. Its four Engine-owned globals (`args`,
//! `item`, `prose`, and `context`) live in a registry-backed slot table
//! alongside `author` (the author's `_G` metatable), never as raw keys on `_G`,
//! so no author metatable ever sees them:
//!
//! - `args` returns the read-only table installed by [`install_args`] /
//!   [`set_args`] (or `nil` before injection). Writes always raise
//!   [`ARGS_ASSIGNMENT_REFUSAL`].
//! - `item` returns the read-only value installed by [`install_item`] (or `nil`
//!   when no spawned task item is seeded). Writes always raise
//!   [`ITEM_ASSIGNMENT_REFUSAL`].
//! - `prose` invokes the render function stored by [`replace_prose`] on each
//!   read (or returns `nil` when the slot is `nil`). Writes always raise
//!   `crate::prose::ASSIGNMENT_REFUSAL`.
//! - `context` returns the section's list installed by [`set_messages`] (or
//!   `nil` before injection). Writes always raise
//!   `crate::messages::ASSIGNMENT_REFUSAL`.
//!
//! Every other global read or write checks the author metatable's raw `__index`
//! or `__newindex` live on each access (tail-calling it when it is a function
//! so error levels and yields match a native metamethod). When absent, reads
//! return `nil` and writes `rawset` directly on `_G`.
//!
//! The replacement `setmetatable` and `getmetatable` globals treat `_G`
//! (compared by raw identity) specially:
//!
//! - `setmetatable(_G, mt)` stores `mt` in the `author` slot, replaces all
//!   non-guard fields copied onto the guard (every key except `__index`,
//!   `__newindex`, and `__metatable`), and refuses the change when the existing
//!   author metatable has a non-nil raw `__metatable` field. Passing `nil`
//!   clears the author metatable and strips its forwarded fields.
//! - `getmetatable(_G)` returns `nil`, the author metatable's raw `__metatable`
//!   field if non-nil, or the author metatable itself - never the guard.
//! - On every target, `setmetatable` refuses a metatable with a raw `__gc` or
//!   `__mode` field so finalizers and weak tables stay out of the sandbox.
//! - For values other than `_G`, `getmetatable` returns a Pack userdata
//!   instance's protected type name when present before delegating to the base
//!   `getmetatable`. Other behavior and argument errors match the base
//!   functions.
//!
//! Because the sandbox omits `debug`, `rawset`, and code loading, author code
//! has no path to the guard or to raw `args`, `item`, `prose`, or `context`
//! globals.
//!
//! ## Caller responsibilities
//!
//! Inside `runvil-lua`, call [`install`] during VM construction before
//! hardening strips the base functions `__impl_globals.lua` captures and before
//! other chunks capture `setmetatable` or `getmetatable`. Populate `args`,
//! `item` (when seeding a spawned task chain), `prose` (per block), and
//! `context` through the installers here; writes to those four globals are
//! refused even while their slots are still `nil`. Note that [`seal_sys`]
//! returns a sealed proxy table for the caller to install as `sys`, rather than
//! mutating `_G` itself.
//!
//! For the reserved-name contract, keep [`RESERVED_NAMES`] in lockstep with
//! section setup: any global added or removed before Pack preludes install must
//! be updated there so the Engine's bidirectional section setup tests pass and
//! [`crate::install_preludes`] continues reporting the right reserved kind (and
//! refusing unset globals such as `item` and `prose`).

use std::fmt;
use std::sync::{Arc, LazyLock, Mutex};

use mlua::{AnyUserData, Function, Lua, LuaSerdeExt, MultiValue, Table, Value};
use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::untrusted::GuardNonce;
use runvil_types::Error;
use serde_json::Value as Json;

use crate::error::{self, Result};
use crate::hardening::set_global_function;
use crate::program::LuaProgram;
use crate::proxy::{key_text, read_only_proxy};

/// The refusal an assignment of the `args` global raises.
pub(crate) const ARGS_ASSIGNMENT_REFUSAL: &str =
    "args is read-only: assign to `var` or a section global instead";

/// The label `getmetatable` returns for `args` and each table inside it.
const ARGS_LABEL: &str = "args is read-only";

/// The refusal an assignment of the `item` global raises.
pub(crate) const ITEM_ASSIGNMENT_REFUSAL: &str =
    "item is read-only: assign to `var` or a section global instead";

/// The label `getmetatable` returns for a table `item` and each table
/// inside it.
const ITEM_LABEL: &str = "item is read-only";

/// A render snapshots the current object without holding a lock across
/// Lua callbacks. A model change can then update the live view independently.
pub(crate) type LiveSys = Arc<Mutex<Arc<Json>>>;

/// The failure of a poisoned live `sys` slot.
pub(crate) const SYS_LIVE_POISONED: &str = "sys live slot was poisoned";

/// The guard chunk's name.
const GLOBALS_CHUNK_NAME: &str = "@crates-engine/runvil-lua/src/__impl_globals.lua";

/// The guard source.
const GLOBALS_SOURCE: &str = include_str!("__impl_globals.lua");

/// The registry key of the slot table the guard chunk reads: `args`,
/// `item`, `prose`, `context`, and `author`.
const STATE_REGISTRY: &str = "runvil.globals.state";

/// The guard program, with no debug info, so a failure Lua raises in the
/// guard names no variable of the chunk.
static GLOBALS_PROGRAM: LazyLock<Result<LuaProgram>> =
    LazyLock::new(|| LuaProgram::compile_internal_stripped(GLOBALS_SOURCE, GLOBALS_CHUNK_NAME));

/// Installs the `_G` guard and the `setmetatable` and `getmetatable`
/// replacements on a fresh VM.
pub(crate) fn install(lua: &Lua) -> Result<()> {
    let globals = lua.globals();
    let state = lua.create_table().map_err(error::make_lua_error)?;
    let refuse_args = refusal(lua, ARGS_ASSIGNMENT_REFUSAL)?;
    let refuse_item = refusal(lua, ITEM_ASSIGNMENT_REFUSAL)?;
    let refuse_prose = refusal(lua, crate::prose::ASSIGNMENT_REFUSAL)?;
    let refuse_context = refusal(lua, crate::messages::ASSIGNMENT_REFUSAL)?;
    let argument_error = crate::stdlib::argument_error(lua).map_err(error::make_lua_error)?;
    let ud_type_name = lua
        .create_function(|_, v: Value| Ok(crate::prelude::native::userdata_type_name(&v)))
        .map_err(error::make_lua_error)?;
    let (guard, replace_metatable, read_metatable): (Table, Function, Function) = GLOBALS_PROGRAM
        .as_ref()
        .map_err(Error::clone)?
        .load(lua)?
        .call((
            &globals,
            &state,
            refuse_args,
            refuse_item,
            refuse_prose,
            refuse_context,
            argument_error,
            ud_type_name,
        ))
        .map_err(error::make_lua_error)?;
    lua.set_named_registry_value(STATE_REGISTRY, state)
        .map_err(error::make_lua_error)?;
    globals
        .raw_set("setmetatable", replace_metatable)
        .map_err(error::make_lua_error)?;
    globals
        .raw_set("getmetatable", read_metatable)
        .map_err(error::make_lua_error)?;
    globals
        .set_metatable(Some(guard))
        .map_err(error::make_lua_error)
}

/// Installs `args`, the chain's arguments, on the `_G` guard.
pub(crate) fn install_args(lua: &Lua, args: &Json) -> Result<()> {
    if !args.is_object() {
        return Err(error::make_internal_error(format!(
            "args must be a JSON object, got {}",
            lua.to_value(args)
                .map_err(error::make_lua_error)?
                .type_name()
        )));
    }
    let value = read_only_json_value(lua, args, "args", ARGS_LABEL)?;
    set_args(lua, value)
}

/// Installs `item`, a spawned task chain's item seed, on the `_G` guard.
pub(crate) fn install_item(lua: &Lua, item: &Json) -> Result<()> {
    let value = read_only_json_value(lua, item, "item", ITEM_LABEL)?;
    set_item(lua, value)
}

/// Builds the read-only Lua form of a JSON value under `name` (`args` or
/// `item`).
fn read_only_json_value(
    lua: &Lua,
    value: &Json,
    name: &'static str,
    label: &'static str,
) -> Result<Value> {
    let wrap = |data: Table| -> Result<Value> {
        read_only_proxy(
            lua,
            Value::Table(data),
            move |key| {
                let quote = if key.is_string() { "'" } else { "" };
                format!(
                    "{name} is read-only: cannot set field {quote}{}{quote}",
                    key_text(key)
                )
            },
            label,
        )
        .map(Value::Table)
        .map_err(error::make_lua_error)
    };
    match value {
        Json::Array(values) => {
            let data = lua
                .create_table_with_capacity(values.len(), 0)
                .map_err(error::make_lua_error)?;
            data.set_metatable(Some(lua.array_metatable()))
                .map_err(error::make_lua_error)?;
            for (index, value) in values.iter().enumerate() {
                data.raw_set(index + 1, read_only_json_value(lua, value, name, label)?)
                    .map_err(error::make_lua_error)?;
            }
            wrap(data)
        }
        Json::Object(values) => {
            let data = lua
                .create_table_with_capacity(0, values.len())
                .map_err(error::make_lua_error)?;
            for (key, value) in values {
                data.raw_set(key.as_str(), read_only_json_value(lua, value, name, label)?)
                    .map_err(error::make_lua_error)?;
            }
            wrap(data)
        }
        scalar => lua.to_value(scalar).map_err(error::make_lua_error),
    }
}

/// Checks that `sys` is a JSON object, failing with an `Internal` error
/// otherwise.
pub(crate) fn check_sys_object(sys: &Json) -> Result<()> {
    match sys {
        Json::Object(_) => Ok(()),
        other => Err(error::make_internal_error(format!(
            "sys must be a table, got {other}"
        ))),
    }
}

/// Builds a sealed Lua `sys` table backed directly by `sys_live`.
pub(crate) fn seal_sys(lua: &Lua, sys_live: &LiveSys) -> Result<Table> {
    {
        let guard = sys_live
            .lock()
            .map_err(|_| error::make_internal_error(SYS_LIVE_POISONED))?;
        check_sys_object(&guard)?;
    }

    let live = Arc::clone(sys_live);
    let index = lua
        .create_function(move |lua, (_table, key): (Value, Value)| {
            let Value::String(name) = key else {
                return Err(mlua::Error::runtime(
                    "sys fields must be accessed by string key".to_owned(),
                ));
            };
            let guard = live.lock().map_err(|_| {
                mlua::Error::external(error::make_internal_error(SYS_LIVE_POISONED))
            })?;
            let Some(map) = guard.as_object() else {
                return Err(mlua::Error::external(error::make_internal_error(format!(
                    "sys must be a table, got {}",
                    *guard
                ))));
            };
            let entry = match name.to_str() {
                Ok(field) => map.get(&*field),
                Err(_) => None,
            };
            match entry {
                None => Err(mlua::Error::runtime(format!(
                    "unknown sys field '{}'",
                    name.to_string_lossy()
                ))),
                Some(Json::Null) => Ok(Value::Nil),
                Some(value) => lua.to_value(value),
            }
        })
        .map_err(error::make_lua_error)?;

    read_only_proxy(
        lua,
        Value::Function(index),
        |key| format!("sys is read-only; cannot set '{}'", key_text(key)),
        "sys is sealed",
    )
    .map_err(error::make_lua_error)
}

/// Installs `log`. The closure shares the frame label across chunks.
pub(crate) fn install_log(lua: &Lua, emitter: &Emitter, section: Arc<str>) -> Result<()> {
    let emitter = emitter.clone();
    let log = lua
        .create_function(move |_, arguments: MultiValue| {
            if arguments.len() != 1 {
                return Err(mlua::Error::external("log expects exactly one argument"));
            }
            let Some(Value::String(message)) = arguments.into_iter().next() else {
                return Err(mlua::Error::external("log message must be a UTF-8 string"));
            };
            let message = message
                .to_str()
                .map_err(|_| mlua::Error::external("log message must be a UTF-8 string"))?;
            emitter.lua(&section, &message);
            Ok(())
        })
        .map_err(error::make_lua_error)?;
    set_global_function(lua, "log", &log).map_err(error::make_lua_error)
}

/// Installs `untrusted(s)`. Every wrap the VM performs shares one owned
/// clone of the run's nonce, a string that is not UTF-8 is refused in the
/// Engine's words, and a value that is neither a string nor a number
/// fails with the argument error that mlua gives a `String` parameter.
pub(crate) fn install_untrusted(lua: &Lua, nonce: &GuardNonce) -> Result<()> {
    let nonce = nonce.clone();
    let untrusted = lua
        .create_function(move |lua, text: Value| {
            Ok(nonce.wrap(&error::text_argument(lua, text, "untrusted text")?))
        })
        .map_err(error::make_lua_error)?;
    set_global_function(lua, "untrusted", &untrusted).map_err(error::make_lua_error)
}

/// Whether `function` is the guard's `__index` or its `__newindex`.
///
/// # Errors
/// Returns the `mlua` error of a read of the guard that fails.
pub(crate) fn is_guard(lua: &Lua, function: &Function) -> mlua::Result<bool> {
    let Some(guard) = lua.globals().metatable() else {
        return Ok(false);
    };
    for event in ["__index", "__newindex"] {
        if matches!(guard.raw_get::<Value>(event)?, Value::Function(ref f) if f == function) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Puts `value`, the read-only table of the chain's arguments, in the
/// `args` slot, which every later read of the global returns. Every
/// assignment of the global raises the read-only refusal, with or without
/// a value in the slot.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the guard's slot table is missing or cannot
/// be written.
pub(crate) fn set_args(lua: &Lua, value: Value) -> Result<()> {
    state(lua)?
        .raw_set("args", value)
        .map_err(error::make_lua_error)
}

/// Puts `value`, the read-only form of a spawned task chain's item, in the
/// `item` slot, which every later read of the global returns. Every
/// assignment of the global raises the read-only refusal, with or without
/// a value in the slot.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the guard's slot table is missing or cannot
/// be written.
fn set_item(lua: &Lua, value: Value) -> Result<()> {
    state(lua)?
        .raw_set("item", value)
        .map_err(error::make_lua_error)
}

/// Puts `render` in the `prose` slot, nil leaving `prose` reading nil, and
/// returns the render it replaced, nil before the first install.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the guard's slot table is missing or cannot
/// be read or written.
pub(crate) fn replace_prose(lua: &Lua, render: Value) -> Result<Value> {
    let state = state(lua)?;
    let replaced = state.raw_get("prose").map_err(error::make_lua_error)?;
    state
        .raw_set("prose", render)
        .map_err(error::make_lua_error)?;
    Ok(replaced)
}

/// Puts `list`, the section's [`crate::MessageList`] userdata, in the
/// `context` slot, which every later read of the global returns.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the guard's slot table is missing or cannot
/// be written.
pub(crate) fn set_messages(lua: &Lua, list: AnyUserData) -> Result<()> {
    state(lua)?
        .raw_set("context", list)
        .map_err(error::make_lua_error)
}

/// The section's list, as the `context` slot holds it.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the guard's slot table is missing or cannot
/// be read, and an `Internal` failure if no list is installed.
pub(crate) fn messages(lua: &Lua) -> Result<AnyUserData> {
    match state(lua)?
        .raw_get::<Value>("context")
        .map_err(error::make_lua_error)?
    {
        Value::UserData(list) => Ok(list),
        _ => Err(error::make_internal_error(
            "the section's context is not installed",
        )),
    }
}

/// The guard's slot table.
fn state(lua: &Lua) -> Result<Table> {
    lua.named_registry_value(STATE_REGISTRY)
        .map_err(error::make_lua_error)
}

/// An Engine function that raises `message` as a runtime error.
fn refusal(lua: &Lua, message: &'static str) -> Result<Function> {
    lua.create_function(move |_, ()| -> mlua::Result<()> { Err(mlua::Error::runtime(message)) })
        .map_err(error::make_lua_error)
}

/// Why a name is reserved in a section VM's global namespace.
///
/// Returned by [`reserved_name`] and paired with each entry in
/// [`RESERVED_NAMES`] so callers checking a candidate Pack prelude global or
/// auditing section setup can distinguish Engine-installed globals, kept Lua
/// standard-library globals, and Lua keywords. Its [`Display`](fmt::Display)
/// implementation formats each variant as a short noun phrase suitable for
/// error messages: `"an Engine global"`, `"a Lua standard-library global"`, or
/// `"a Lua keyword"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reserved {
    /// A global installed by the Engine during section setup - either on every
    /// section VM (such as `args`, `sys`, `store`, or `tools`) or conditionally
    /// when bound (such as `item` in a spawned task chain or `prose` during a
    /// block).
    EngineGlobal,
    /// A Lua standard-library global that the hardened sandbox keeps (such as
    /// `_G`, `pairs`, `string`, or `utf8`).
    LuaGlobal,
    /// A Lua 5.5 keyword that cannot be used as a global name.
    ///
    /// Includes `global`, which the vendored Lua 5.5 build parses as a
    /// contextual keyword under `LUA_COMPAT_GLOBAL` rather than a hard
    /// reserved word; Runvil reserves it all the same.
    LuaKeyword,
}

impl fmt::Display for Reserved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Reserved::EngineGlobal => "an Engine global",
            Reserved::LuaGlobal => "a Lua standard-library global",
            Reserved::LuaKeyword => "a Lua keyword",
        })
    }
}

/// Every name reserved in a section VM's global namespace, paired with its
/// [`Reserved`] kind.
///
/// Covers all globals a section VM holds once section setup finishes and before
/// any Pack prelude installs (including conditionally bound globals like `item`
/// and `prose`), plus the Lua 5.5 keywords (including `global`, which the
/// vendored build treats as a contextual keyword under `LUA_COMPAT_GLOBAL`).
/// Entries are unique and sorted alphabetically within each [`Reserved`] kind.
///
/// Reach for `RESERVED_NAMES` when you need to iterate or diff the full set;
/// call [`reserved_name`] instead when checking a single candidate name.
/// [`crate::install_preludes`] refuses any Pack prelude global listed here. If
/// section setup adds or removes a global, update this array in the same
/// change: the Engine's section setup tests compare it against a fully bound
/// VM's globals in both directions.
pub const RESERVED_NAMES: [(&str, Reserved); 61] = [
    ("args", Reserved::EngineGlobal),
    ("call", Reserved::EngineGlobal),
    ("context", Reserved::EngineGlobal),
    ("execute", Reserved::EngineGlobal),
    ("item", Reserved::EngineGlobal),
    ("json", Reserved::EngineGlobal),
    ("jump", Reserved::EngineGlobal),
    ("log", Reserved::EngineGlobal),
    ("markdown", Reserved::EngineGlobal),
    ("models", Reserved::EngineGlobal),
    ("prompt", Reserved::EngineGlobal),
    ("prose", Reserved::EngineGlobal),
    ("require", Reserved::EngineGlobal),
    ("store", Reserved::EngineGlobal),
    ("sys", Reserved::EngineGlobal),
    ("tasks", Reserved::EngineGlobal),
    ("tools", Reserved::EngineGlobal),
    ("untrusted", Reserved::EngineGlobal),
    ("var", Reserved::EngineGlobal),
    ("_G", Reserved::LuaGlobal),
    ("_VERSION", Reserved::LuaGlobal),
    ("assert", Reserved::LuaGlobal),
    ("error", Reserved::LuaGlobal),
    ("getmetatable", Reserved::LuaGlobal),
    ("ipairs", Reserved::LuaGlobal),
    ("math", Reserved::LuaGlobal),
    ("next", Reserved::LuaGlobal),
    ("pairs", Reserved::LuaGlobal),
    ("pcall", Reserved::LuaGlobal),
    ("select", Reserved::LuaGlobal),
    ("setmetatable", Reserved::LuaGlobal),
    ("string", Reserved::LuaGlobal),
    ("table", Reserved::LuaGlobal),
    ("tonumber", Reserved::LuaGlobal),
    ("tostring", Reserved::LuaGlobal),
    ("type", Reserved::LuaGlobal),
    ("utf8", Reserved::LuaGlobal),
    ("xpcall", Reserved::LuaGlobal),
    ("and", Reserved::LuaKeyword),
    ("break", Reserved::LuaKeyword),
    ("do", Reserved::LuaKeyword),
    ("else", Reserved::LuaKeyword),
    ("elseif", Reserved::LuaKeyword),
    ("end", Reserved::LuaKeyword),
    ("false", Reserved::LuaKeyword),
    ("for", Reserved::LuaKeyword),
    ("function", Reserved::LuaKeyword),
    // The vendored Lua 5.5 builds with `LUA_COMPAT_GLOBAL`, so its lexer
    // reads `global` as a contextual keyword rather than a reserved word;
    // the language reserves it all the same.
    ("global", Reserved::LuaKeyword),
    ("goto", Reserved::LuaKeyword),
    ("if", Reserved::LuaKeyword),
    ("in", Reserved::LuaKeyword),
    ("local", Reserved::LuaKeyword),
    ("nil", Reserved::LuaKeyword),
    ("not", Reserved::LuaKeyword),
    ("or", Reserved::LuaKeyword),
    ("repeat", Reserved::LuaKeyword),
    ("return", Reserved::LuaKeyword),
    ("then", Reserved::LuaKeyword),
    ("true", Reserved::LuaKeyword),
    ("until", Reserved::LuaKeyword),
    ("while", Reserved::LuaKeyword),
];

/// Returns why `name` is reserved in a section VM's global namespace, or
/// `None` if [`RESERVED_NAMES`] does not reserve it.
///
/// The match is exact and case-sensitive, following Lua identifier rules (for
/// example, `"store"` returns `Some(Reserved::EngineGlobal)`, while `"Store"`
/// and `"stores"` return `None`). Reach for `reserved_name` when checking a
/// single candidate Pack prelude global; iterate [`RESERVED_NAMES`] when you
/// need the full set.
///
/// This lookup consults only the static [`RESERVED_NAMES`] table and does not
/// inspect a live VM, so callers installing multiple Pack preludes must also
/// check for collisions with globals already installed by another prelude or
/// present in `_G`.
#[must_use]
pub fn reserved_name(name: &str) -> Option<Reserved> {
    RESERVED_NAMES
        .iter()
        .find(|(reserved, _)| *reserved == name)
        .map(|(_, kind)| *kind)
}

#[cfg(test)]
#[path = "globals-tests.rs"]
mod tests;
