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
//!   `__mode` field, and every attached metatable continues refusing `__gc` and
//!   `__mode` writes while attached so finalizers and weak tables stay out of
//!   the sandbox. When an attached metatable also has its own author metatable,
//!   newly added non-guard fields propagate live and `setmetatable` refreshes
//!   reassigned or cleared fields, matching `_G`'s guard.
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

/// Marker stored in VM app data once `install` has populated `STATE_REGISTRY`
/// so bare-VM callers skip interning `STATE_REGISTRY` in Lua's string table.
struct GuardsInstalled;

/// Installs the `_G` guard and the `setmetatable`, `getmetatable`, and
/// pre-hardening `rawset` replacements on a fresh VM.
pub(crate) fn install(lua: &Lua) -> Result<()> {
    let globals = lua.globals();
    let state = lua.create_table().map_err(error::make_lua_error)?;
    let weak_keys = lua.create_table().map_err(error::make_lua_error)?;
    weak_keys
        .raw_set("__mode", "k")
        .map_err(error::make_lua_error)?;
    state
        .raw_set("weak_keys", weak_keys.clone())
        .map_err(error::make_lua_error)?;
    for slot in ["counts", "pinned", "authors", "mguards", "dependents"] {
        let map = lua.create_table().map_err(error::make_lua_error)?;
        map.set_metatable(Some(weak_keys.clone()))
            .map_err(error::make_lua_error)?;
        state.raw_set(slot, map).map_err(error::make_lua_error)?;
    }
    lua.set_named_registry_value(STATE_REGISTRY, &state)
        .map_err(error::make_lua_error)?;
    lua.set_app_data(GuardsInstalled);

    let refuse_args = refusal(lua, ARGS_ASSIGNMENT_REFUSAL)?;
    let refuse_item = refusal(lua, ITEM_ASSIGNMENT_REFUSAL)?;
    let refuse_prose = refusal(lua, crate::prose::ASSIGNMENT_REFUSAL)?;
    let refuse_context = refusal(lua, crate::messages::ASSIGNMENT_REFUSAL)?;
    let argument_error = crate::stdlib::argument_error(lua).map_err(error::make_lua_error)?;
    let ud_type_name = lua
        .create_function(|_, v: Value| Ok(crate::prelude::native::userdata_type_name(&v)))
        .map_err(error::make_lua_error)?;
    let change_fn = lua
        .create_function(|lua, (target, metatable): (Table, Option<Table>)| {
            change_metatable(lua, &target, metatable)
        })
        .map_err(error::make_lua_error)?;
    let current_fn = lua
        .create_function(|lua, target: Table| current_metatable(lua, &target))
        .map_err(error::make_lua_error)?;
    let (guard, replace_metatable, read_metatable, guarded_rawset, array_newindex): (
        Table,
        Function,
        Function,
        Function,
        Function,
    ) = GLOBALS_PROGRAM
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
            change_fn,
            current_fn,
        ))
        .map_err(error::make_lua_error)?;
    lua.array_metatable()
        .raw_set("__newindex", array_newindex)
        .map_err(error::make_lua_error)?;
    globals
        .raw_set("setmetatable", replace_metatable)
        .map_err(error::make_lua_error)?;
    globals
        .raw_set("getmetatable", read_metatable)
        .map_err(error::make_lua_error)?;
    globals
        .raw_set("rawset", guarded_rawset)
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

/// Whether `function` is a metatable guard's `__index` or `__newindex`.
///
/// # Errors
/// Returns the `mlua` error of a read of the guard that fails.
pub(crate) fn is_guard(lua: &Lua, function: &Function) -> mlua::Result<bool> {
    if let Some(guard) = lua.globals().metatable() {
        for event in ["__index", "__newindex"] {
            if matches!(guard.raw_get::<Value>(event)?, Value::Function(ref f) if f == function) {
                return Ok(true);
            }
        }
    }
    if let Value::Table(state) = lua.named_registry_value::<Value>(STATE_REGISTRY)? {
        for slot in ["mguard_index", "mguard_newindex"] {
            if matches!(state.raw_get::<Value>(slot)?, Value::Function(ref f) if f == function) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether `metatable` is the shared guard attached to a plain metatable
/// whose own author metatable is `nil`.
pub(crate) fn is_plain_metatable_guard(lua: &Lua, metatable: &Table) -> mlua::Result<bool> {
    let Value::Table(state) = lua.named_registry_value::<Value>(STATE_REGISTRY)? else {
        return Ok(false);
    };
    Ok(matches!(
        state.raw_get::<Value>("plain_guard")?,
        Value::Table(ref plain) if plain == metatable
    ))
}

/// Permanently guards an Engine-created metatable `metatable` against later
/// `__gc` or `__mode` writes when exposed through `getmetatable`.
pub(crate) fn pin_engine_metatable(lua: &Lua, metatable: &Table) -> mlua::Result<()> {
    if lua.app_data_ref::<GuardsInstalled>().is_none() {
        return Ok(());
    }
    let Value::Table(state) = lua.named_registry_value::<Value>(STATE_REGISTRY)? else {
        return Ok(());
    };
    let pinned: Table = state.raw_get("pinned")?;
    let counts: Table = state.raw_get("counts")?;
    pinned.raw_set(metatable, true)?;
    counts.raw_set(metatable, 1_i64)?;
    ensure_attached_guard(lua, &state, metatable)
}

/// Returns the shared `plain_guard` table when `install` has run on `lua`.
pub(crate) fn plain_guard_table(lua: &Lua) -> mlua::Result<Option<Table>> {
    if lua.app_data_ref::<GuardsInstalled>().is_none() {
        return Ok(None);
    }
    let Value::Table(state) = lua.named_registry_value::<Value>(STATE_REGISTRY)? else {
        return Ok(None);
    };
    state.raw_get("plain_guard")
}

/// Returns `target`'s effective metatable (resolving `_G`'s `author` slot and
/// any attached-metatable guard).
pub(crate) fn current_metatable(lua: &Lua, target: &Table) -> mlua::Result<Option<Table>> {
    let Value::Table(state) = lua.named_registry_value::<Value>(STATE_REGISTRY)? else {
        return Ok(target.metatable());
    };
    current_metatable_in(lua, &state, target)
}

fn current_metatable_in(lua: &Lua, state: &Table, target: &Table) -> mlua::Result<Option<Table>> {
    if *target == lua.globals() {
        return state.raw_get("author");
    }
    let Some(real) = target.metatable() else {
        return Ok(None);
    };
    let plain_guard: Table = state.raw_get("plain_guard")?;
    if real == plain_guard {
        return Ok(None);
    }
    let mguards: Table = state.raw_get("mguards")?;
    if matches!(mguards.raw_get::<Option<Table>>(target)?, Some(mg) if mg == real) {
        let authors: Table = state.raw_get("authors")?;
        return authors.raw_get(target);
    }
    Ok(Some(real))
}

/// Applies `new_mt` to `target`, returning `Some(refusal)` when `target`'s
/// current metatable is protected and keeping attached-metatable guards in
/// sync.
pub(crate) fn change_metatable(
    lua: &Lua,
    target: &Table,
    new_mt: Option<Table>,
) -> mlua::Result<Option<&'static str>> {
    let Value::Table(state) = lua.named_registry_value::<Value>(STATE_REGISTRY)? else {
        if let Some(existing) = target.metatable()
            && existing.raw_get::<Value>("__metatable")? != Value::Nil
        {
            return Ok(Some("cannot change a protected metatable"));
        }
        target.set_metatable(new_mt)?;
        return Ok(None);
    };
    let old_mt = current_metatable_in(lua, &state, target)?;
    if let Some(existing) = &old_mt
        && existing.raw_get::<Value>("__metatable")? != Value::Nil
    {
        return Ok(Some("cannot change a protected metatable"));
    }
    let counts: Table = state.raw_get("counts")?;
    let pinned: Table = state.raw_get("pinned")?;
    if old_mt != new_mt {
        if let Some(old) = &old_mt
            && !pinned.raw_get::<Option<bool>>(old)?.unwrap_or(false)
        {
            let current = counts.raw_get::<Option<i64>>(old)?.unwrap_or(0);
            if current <= 1 {
                counts.raw_set(old, Value::Nil)?;
                if old != target {
                    release_attached_guard(lua, &state, old)?;
                }
            } else {
                counts.raw_set(old, current - 1)?;
            }
        }
        if let Some(new) = &new_mt
            && !pinned.raw_get::<Option<bool>>(new)?.unwrap_or(false)
        {
            let current = counts.raw_get::<Option<i64>>(new)?.unwrap_or(0);
            counts.raw_set(new, current.saturating_add(1))?;
            if current == 0 && new != target {
                ensure_attached_guard(lua, &state, new)?;
            }
        }
    }
    apply_own_metatable(lua, &state, &counts, target, new_mt)?;
    Ok(None)
}

fn ensure_attached_guard(lua: &Lua, state: &Table, mt: &Table) -> mlua::Result<()> {
    if *mt == lua.globals() {
        return Ok(());
    }
    match mt.metatable() {
        None => {
            let plain_guard: Table = state.raw_get("plain_guard")?;
            mt.set_metatable(Some(plain_guard))
        }
        Some(real) => {
            if real == lua.array_metatable() || crate::proxy::is_engine_view(lua, mt)? {
                return Ok(());
            }
            let mguard = build_mguard(lua, state, &real)?;
            let authors: Table = state.raw_get("authors")?;
            let mguards: Table = state.raw_get("mguards")?;
            authors.raw_set(mt, &real)?;
            mguards.raw_set(mt, &mguard)?;
            mt.set_metatable(Some(mguard))
        }
    }
}

fn release_attached_guard(lua: &Lua, state: &Table, old: &Table) -> mlua::Result<()> {
    if *old == lua.globals() {
        return Ok(());
    }
    let Some(real) = old.metatable() else {
        return Ok(());
    };
    let plain_guard: Table = state.raw_get("plain_guard")?;
    if real == plain_guard {
        return old.set_metatable(None);
    }
    let mguards: Table = state.raw_get("mguards")?;
    if matches!(mguards.raw_get::<Option<Table>>(old)?, Some(mg) if mg == real) {
        let authors: Table = state.raw_get("authors")?;
        let restored: Option<Table> = authors.raw_get(old)?;
        unregister_dependent(state, old)?;
        old.set_metatable(restored)?;
    }
    Ok(())
}

fn apply_own_metatable(
    lua: &Lua,
    state: &Table,
    counts: &Table,
    target: &Table,
    new_mt: Option<Table>,
) -> mlua::Result<()> {
    if *target == lua.globals() {
        if let Some(guard) = lua.globals().metatable() {
            forward_fields(state, &guard, new_mt.as_ref())?;
        }
        return state.raw_set("author", new_mt);
    }
    if counts.raw_get::<Value>(target)? == Value::Nil {
        unregister_dependent(state, target)?;
        return target.set_metatable(new_mt);
    }
    match new_mt {
        None => {
            unregister_dependent(state, target)?;
            let plain_guard: Table = state.raw_get("plain_guard")?;
            target.set_metatable(Some(plain_guard))
        }
        Some(author) => {
            let authors: Table = state.raw_get("authors")?;
            let mguards: Table = state.raw_get("mguards")?;
            if let (Some(existing_author), Some(existing_mg)) = (
                authors.raw_get::<Option<Table>>(target)?,
                mguards.raw_get::<Option<Table>>(target)?,
            ) && existing_author == author
            {
                return forward_fields(state, &existing_mg, Some(&author));
            }
            unregister_dependent(state, target)?;
            let mguard = build_mguard(lua, state, &author)?;
            authors.raw_set(target, &author)?;
            mguards.raw_set(target, &mguard)?;
            target.set_metatable(Some(mguard))
        }
    }
}

fn build_mguard(lua: &Lua, state: &Table, author: &Table) -> mlua::Result<Table> {
    let mguard = lua.create_table()?;
    let index: Function = state.raw_get("mguard_index")?;
    let newindex: Function = state.raw_get("mguard_newindex")?;
    mguard.raw_set("__index", index)?;
    mguard.raw_set("__newindex", newindex)?;
    forward_fields(state, &mguard, Some(author))?;
    register_dependent(lua, state, author, &mguard)?;
    Ok(mguard)
}

fn register_dependent(
    lua: &Lua,
    state: &Table,
    author: &Table,
    mguard: &Table,
) -> mlua::Result<()> {
    let dependents: Table = state.raw_get("dependents")?;
    let set = if let Some(existing) = dependents.raw_get::<Option<Table>>(author)? {
        existing
    } else {
        let fresh = lua.create_table()?;
        let weak_keys: Table = state.raw_get("weak_keys")?;
        fresh.set_metatable(Some(weak_keys))?;
        dependents.raw_set(author, &fresh)?;
        fresh
    };
    set.raw_set(mguard, true)
}

fn unregister_dependent(state: &Table, target: &Table) -> mlua::Result<()> {
    let authors: Table = state.raw_get("authors")?;
    let mguards: Table = state.raw_get("mguards")?;
    if let (Some(old_author), Some(old_mg)) = (
        authors.raw_get::<Option<Table>>(target)?,
        mguards.raw_get::<Option<Table>>(target)?,
    ) {
        let dependents: Table = state.raw_get("dependents")?;
        if let Some(set) = dependents.raw_get::<Option<Table>>(&old_author)? {
            set.raw_set(&old_mg, Value::Nil)?;
        }
    }
    authors.raw_set(target, Value::Nil)?;
    mguards.raw_set(target, Value::Nil)
}

fn forward_fields(state: &Table, guard: &Table, author: Option<&Table>) -> mlua::Result<()> {
    let forward: Function = state.raw_get("forward_fields")?;
    forward.call((guard, author))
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
