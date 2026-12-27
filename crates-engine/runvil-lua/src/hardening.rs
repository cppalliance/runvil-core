//! Sandbox hardening for section VMs: the `_G` guard, global removal, the
//! standard-library replacements, and the cancellation hook.

use std::sync::{Arc, OnceLock};

use mlua::{Function, HookTriggers, Lua, Table, Thread, Value, VmState};
use runvil_engine_types::cancel::CancelHandle;

use crate::error::{self, Result};

/// How many instructions between hook firings.
const HOOK_INTERVAL: u32 = 10_000;

/// The registry field of the libraries that Lua has loaded:
/// `LUA_LOADED_TABLE` in `lauxlib.h`.
const LOADED: &str = "_LOADED";

/// The field of [`LOADED`] that holds the globals: `LUA_GNAME` in
/// `lauxlib.h`.
const GLOBALS: &str = "_G";

/// Removes code-loading, direct output, and reflection globals the base library
/// provides. The `io`, `os`, `package`, and `debug` libraries are never
/// loaded; the coroutine library loads only while the shim chunk installs,
/// and its global is stripped again.
///
/// First installs the `_G` guard with its `setmetatable` and
/// `getmetatable` replacements ([`crate::globals`]), then the `pairs` and
/// `next` that walk in a fixed order ([`crate::iteration`]).
///
/// Then replaces the standard-library functions whose result no run input
/// fixes, and wraps `table.concat` ([`crate::stdlib`]), so every chunk the
/// VM loads later captures the replacements. The first of them is the
/// chunk of the error metatable ([`crate::error_value`]), which is built
/// here, last, and not at the VM's first failure, when a block can have
/// put a function of its own in place of a global.
///
/// Before that chunk, the libraries that Lua names a stock function by
/// are copied out of the reach of a block, as [`keep_stock_names`] tells.
pub(crate) fn harden(lua: &Lua) -> Result<()> {
    // The guard captures the raw functions removed below, and every later
    // chunk, the standard-library replacements included, must capture the
    // guard's replacements rather than the base functions.
    crate::globals::install(lua)?;
    // The iterator of `pairs` captures `rawget`, which is removed below,
    // and so does the chunk of the replacements.
    crate::iteration::install_deterministic_iteration(lua)?;
    crate::stdlib::install(lua)?;
    let globals = lua.globals();
    for name in [
        "load",
        "loadstring",
        "dofile",
        "loadfile",
        "collectgarbage",
        "require",
        "getfenv",
        "setfenv",
        "rawget",
        "rawset",
        "rawequal",
        "rawlen",
        "print",
        "warn",
    ] {
        globals
            .set(name, Value::Nil)
            .map_err(error::make_lua_error)?;
    }
    keep_stock_names(lua).map_err(error::make_lua_error)?;
    crate::error_value::install_metatable(lua).map_err(error::make_lua_error)
}

/// Makes `function`, a function of the Engine's, the global `name`, and
/// gives it that name where Lua looks for the name of a function that no
/// Lua code names, as [`keep_stock_names`] tells. The Engine installs
/// its global functions after the VM is hardened, so the copy of the
/// globals has none of them until this writes it there. No block
/// reaches that copy, so a traceback names the function `name` whatever
/// a block does with the global.
///
/// # Errors
/// Returns the `mlua` error of a read of the registry or of a write to
/// the copy or to the globals.
pub(crate) fn set_global_function(lua: &Lua, name: &str, function: &Function) -> mlua::Result<()> {
    let copies = lua.named_registry_value::<Table>(LOADED)?;
    copies.raw_get::<Table>(GLOBALS)?.raw_set(name, function)?;
    lua.globals().raw_set(name, function)
}

/// A VM's shared cancellation-hook state.
///
/// The hook polls the run's cancel flag every [`HOOK_INTERVAL`]
/// instructions, so a long-running or infinite loop is legal and only the
/// flag aborts it. The flag is the run's synchronous [`CancelHandle`],
/// installed once by the executor through [`set_cancel`](Self::set_cancel);
/// a VM no executor claimed (a test fixture) is never canceled.
///
/// Instruction hooks are per-coroutine in PUC Lua: the hook installed on the
/// main state at construction never fires inside a resumed coroutine, so
/// every block coroutine receives the same hook (over the same flag) via
/// [`install_on_thread`](Self::install_on_thread), keeping every chunk the
/// VM runs cancellable.
#[derive(Debug, Default, Clone)]
pub(crate) struct CancelHook {
    /// The run's cancel flag, set once; the hook polls it on every firing.
    cancel: Arc<OnceLock<CancelHandle>>,
}

impl CancelHook {
    /// Installs the cancellation hook on a block coroutine.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the VM rejects the hook callback.
    pub(crate) fn install_on_thread(&self, thread: &Thread) -> Result<()> {
        thread
            .set_hook(
                HookTriggers::new().every_nth_instruction(HOOK_INTERVAL),
                cancel_poll(Arc::clone(&self.cancel)),
            )
            .map_err(error::make_lua_error)
    }

    /// Installs the run's cancel flag. The first install wins: a VM serves
    /// one run, so a second handle is a caller error and is ignored rather
    /// than swapping the flag under a running hook.
    pub(crate) fn set_cancel(&self, cancel: CancelHandle) {
        let _ = self.cancel.set(cancel);
    }

    /// Returns whether the installed cancel flag is set, `false` when no
    /// executor installed one.
    pub(crate) fn is_canceled(&self) -> bool {
        canceled(&self.cancel)
    }
}

/// Puts a copy of each library, the globals among them, in the place of
/// the libraries that Lua names a function by.
///
/// The argument error of a stock function names the function. Where the
/// call gives it no name, as a call from C or from an Engine chunk does,
/// Lua looks for the function in the libraries of the registry's
/// `_LOADED` table and takes the first name that holds it
/// (`pushglobalfuncname` in `lauxlib.c`). It walks them in the order of
/// their hash, which differs from one VM to the next, and a block writes
/// the libraries: after `up = string.upper` the failure would name the
/// function `up` in one run and `string.upper` in the next. No block
/// reaches the copies, and each holds a stock function under its stock
/// name alone, so the walk finds that name in every run.
///
/// A traceback names the frame of such a call by the same walk. The
/// copies hold what the globals and the libraries hold when the VM is
/// hardened, and each global function that the Engine installs later,
/// which [`set_global_function`] adds. A function that a block or a
/// Pack prelude makes a global has no name there: a traceback gives a
/// Lua function by the line that defines it, and a C function as `?`.
fn keep_stock_names(lua: &Lua) -> mlua::Result<()> {
    let libraries = lua.named_registry_value::<Table>(LOADED)?;
    let copies = lua.create_table()?;
    for library in libraries.pairs::<Value, Value>() {
        let (name, library) = library?;
        let copy = match library {
            Value::Table(library) => {
                let copy = lua.create_table()?;
                for field in library.pairs::<Value, Value>() {
                    let (key, value) = field?;
                    copy.raw_set(key, value)?;
                }
                Value::Table(copy)
            }
            other => other,
        };
        copies.raw_set(name, copy)?;
    }
    lua.set_named_registry_value(LOADED, copies)
}

/// Returns whether `cancel` holds a set flag, the hook's poll of one
/// `OnceLock` read and a handful of atomic loads.
fn canceled(cancel: &OnceLock<CancelHandle>) -> bool {
    cancel.get().is_some_and(CancelHandle::is_canceled)
}

/// Builds the every-Nth-instruction hook body shared by the main state and
/// every block coroutine: the cancellation poll.
fn cancel_poll(
    cancel: Arc<OnceLock<CancelHandle>>,
) -> impl Fn(&Lua, &mlua::debug::Debug<'_>) -> mlua::Result<VmState> {
    move |_lua, _debug| {
        if canceled(&cancel) {
            return Err(mlua::Error::RuntimeError(
                "lua execution canceled".to_string(),
            ));
        }
        Ok(VmState::Continue)
    }
}

/// Installs the every-Nth-instruction hook that keeps a block cancellable.
///
/// The hook covers the main state only; coroutines need
/// [`CancelHook::install_on_thread`] with the returned hook.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the VM rejects the hook callback.
pub(crate) fn install_cancel_hook(lua: &Lua) -> Result<CancelHook> {
    let hook = CancelHook::default();
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(HOOK_INTERVAL),
        cancel_poll(Arc::clone(&hook.cancel)),
    )
    .map_err(error::make_lua_error)?;
    // Native callbacks poll this same slot, even when the executor installs
    // the first handle after VM construction. The hook holds no Lua reference.
    lua.set_app_data(hook.clone());
    Ok(hook)
}
