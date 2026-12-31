//! Installs Pack preludes into a section VM in an isolated environment and
//! publishes their defined globals into `_G` with top-level table sealing.
//!
//! Reach for [`install_preludes`] once during section VM setup to run every
//! Pack prelude the prompt declares - its optional native opener, its optional
//! Lua source, or both - so author code can call shared Pack helpers without
//! letting preludes read arbitrary globals, collide with reserved or existing
//! names, or expose mutable top-level tables. Pick [`crate::reserved_name`]
//! (or [`crate::RESERVED_NAMES`]) when you only need to check candidate names
//! without running prelude code, and [`crate::SectionVm::install_require`] to
//! load author Lua libraries on demand.
//!
//! ## Environment and Execution Order
//!
//! Each prelude runs once per VM inside its own fresh environment table. That
//! table's metatable `__index` points to a lookup table populated via raw
//! reads from `_G` at install time with these bindings:
//!
//! - The surviving base functions (`assert`, `error`, `getmetatable`,
//!   `ipairs`, `next`, `pairs`, `pcall`, `select`, `setmetatable`, `tonumber`,
//!   `tostring`, `type`, `xpcall`).
//! - The `string`, `table`, `math`, and `utf8` standard libraries.
//! - `tools`, `store`, `untrusted`, and `json`.
//! - A live read-only view of `var` (when `var` has been installed on the VM)
//!   that reflects section writes and refuses mutations at every depth.
//!
//! Every other global - including `args`, `sys`, `models`, `require`, and
//! globals defined by earlier preludes - reads as `nil`. Functions a prelude
//! defines capture this environment table, so they keep the same restricted
//! view when author code calls them later. Running [`install_preludes`] after
//! coroutine shims ensures `pcall` and `xpcall` are the normalized versions
//! and `tools.call` and `store` are yield shims that suspend only inside a
//! block coroutine. Calling too early treats them differently: `pcall`,
//! `xpcall`, and `store` are captured as global references at install time, so
//! preludes permanently see the unshimmed `pcall` and `xpcall` or `nil` for
//! `store`; `tools.call` reads as `nil` only while top-level prelude code
//! runs, because `VISIBLE_GLOBALS` captures the `tools` table reference and
//! `install_shims` mutates it in place. A prelude therefore runs its own
//! top-level code without calling tools or the store; functions it defines
//! call them later when a block invokes those functions.
//!
//! When a Pack provides a native prelude, it runs first on the environment
//! table through [`crate::LuaHost::run_open`]. When the Pack also provides
//! Lua source, that chunk runs second in the same environment as plain text
//! (named `@pack:<pack>`) with `...` set to the Pack's id string, so it can
//! read or extend what the native opener wrote into the environment.
//!
//! ## Exporting and Sealing Globals
//!
//! Because the environment table's metatable holds only `__index`, every
//! global assignment lands directly on the environment itself. After the
//! opener and Lua chunk both return, this module reads the environment's own
//! keys in sorted order, verifies every key is a valid UTF-8 string, checks
//! for collisions against earlier preludes, [`crate::reserved_name`], and any
//! non-`nil` entry already raw-bound in `_G`, and then raw-sets each value
//! into `_G`.
//!
//! Table globals are wrapped at the top level in a read-only proxy whose
//! metatable reports `<name> is sealed` and whose writes raise a read-only
//! error naming the global, Pack, and key. Nested tables inside a prelude
//! table remain unwrapped. Non-table globals (functions, scalars, and
//! userdata) are written into `_G` unchanged. Because sealed proxies register
//! their backing table with the Engine view registry, `#`, `pairs`, `next`,
//! and `json.encode` still read the underlying table.

pub(crate) mod native;

use std::collections::{BTreeMap, BTreeSet};

use mlua::chunk::ChunkMode;
use mlua::{Lua, Table, Value};
use runvil_engine_types::packs::{Prelude, native_opener};
use runvil_prelude::{PreludeFrame, open_native_prelude};
use runvil_types::{Error, ErrorCode, PackId};

use self::native::LuaHost;
use crate::error::{self, Result, TRACEBACK_HEADING, make_lua_runtime_error, raised_text};
use crate::order::FirstRefusal;
use crate::proxy::{key_text, read_only_proxy};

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

/// Runs each prelude in `preludes` in slice order inside its own restricted
/// environment on `lua`, checks its exported global names, and writes them
/// into `_G` with top-level table globals sealed read-only.
///
/// ## Caller Responsibilities and Ordering
///
/// Call this once per section VM after value injection (`var` and `tools`),
/// Engine globals (`json`) and control globals, and coroutine shims (`pcall`,
/// `xpcall`, `tools.call`, and `store`) are installed, and before installing
/// `require`. Each prelude captures the `_G` bindings listed in the module
/// docs when it installs:
///
/// - Calling before coroutine shims permanently captures the unshimmed `pcall`
///   and `xpcall` and captures `nil` for `store`, because their global
///   references are copied at install time. By contrast, `tools.call` is `nil`
///   only while top-level prelude code runs, because `VISIBLE_GLOBALS`
///   captures the `tools` table reference and `install_shims` mutates it in
///   place. Any other missing binding is captured as `nil`.
/// - When `var` is present on the VM, preludes automatically receive its live
///   read-only view; otherwise `var` reads as `nil`.
/// - Inside each entry, an optional native opener runs first through
///   [`crate::LuaHost::run_open`] and an optional Lua chunk runs second in
///   the same environment with `...` set to the Pack id string.
/// - Exported global names are validated and inserted in sorted order so
///   diagnostics and install order stay deterministic across VM hash seeds.
/// - A prelude that leaves its environment empty succeeds and leaves `_G`
///   unchanged.
///
/// ## Failure Semantics and Recovery
///
/// If an error occurs, earlier entries in `preludes` remain installed in `_G`,
/// and any native or Lua code that ran before the failure has already
/// executed. If a failure occurs while sealing or writing a prelude's own
/// globals into `_G`, a sorted prefix of that prelude's globals may already be
/// bound in `_G`. Treat the VM as partially initialized and tear it down
/// instead of retrying `install_preludes` on the same VM.
///
/// # Errors
///
/// - Returns [`ErrorCode::LuaRuntime`] naming the Pack when a Lua prelude
///   fails to compile (including binary bytecode chunks), raises, or attempts
///   to yield while loading (preserving any stack traceback and appending
///   guidance that preludes only define functions).
/// - Returns [`ErrorCode::Canceled`], [`ErrorCode::LuaQuota`], or
///   [`ErrorCode::Internal`] unchanged when a native prelude fails with one of
///   those codes; wraps any other native prelude failure as
///   [`ErrorCode::LuaRuntime`] naming the Pack.
/// - If the VM's cancel hook aborts a Lua prelude chunk, this function reports
///   it as [`ErrorCode::LuaRuntime`] without checking the cancel flag; callers
///   enforcing cancellation should inspect the cancel handle when handling the
///   failure.
/// - Returns [`ErrorCode::LuaRuntime`] naming the Pack when a prelude defines
///   a global under a non-string or invalid UTF-8 key (picking the first
///   offending key in deterministic order).
/// - Returns [`ErrorCode::LuaRuntime`] naming the Pack and conflicting owner
///   when a defined global collides with an earlier prelude's global, a name
///   flagged by [`crate::reserved_name`], or an already bound non-`nil` entry
///   in `_G`.
/// - Returns [`ErrorCode::LuaRuntime`] for `mlua` errors raised while creating
///   tables, building read-only proxies, or reading and writing `_G`.
/// - Returns [`ErrorCode::Internal`] if a Rust panic occurs anywhere during
///   installation.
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
            crate::globals::pin_engine_metatable(lua, &metatable).map_err(error::make_lua_error)?;
            let env = lua.create_table().map_err(error::make_lua_error)?;
            env.set_metatable(Some(metatable))
                .map_err(error::make_lua_error)?;

            if let Some(opener) = native_opener(prelude) {
                LuaHost::run_open(lua, &env, |cx, env_val| {
                    open_native_prelude(opener, &mut PreludeFrame::new(cx), env_val, pack)
                })
                .map_err(|err| make_native_failure_error(pack, err))?;
            }

            if prelude.has_lua() {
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
        refused.refuse(key, ());
    }
    if let Some(key) = refused.into_key() {
        let shown = match &key {
            Value::String(_) => "a string key that is not valid UTF-8".to_owned(),
            other => format!("a key of type {}", other.type_name()),
        };
        return Err(make_lua_runtime_error(format!(
            "Pack `{pack}`: its prelude defines a global under {shown}; a global's \
             name must be a UTF-8 string"
        )));
    }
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
