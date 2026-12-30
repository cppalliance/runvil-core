//! Provides the read-only, lazily rendered `prose` global for a section VM's
//! Lua blocks and `require`-loaded library blocks.
//!
//! Reach for this module's public exports ([`ProseState`] and [`GlobalLookup`],
//! re-exported at the crate root) when writing the render callback passed to
//! [`SectionVm::install_lazy_prose`](crate::SectionVm::install_lazy_prose) or
//! when resolving bare-global `{{ name }}` and `{{ name.key }}` paths during
//! template substitution. Inside `runvil-lua`, reach for [`swap`] and
//! [`restore`] to give a `require`-loaded library block its own `prose` global
//! for the duration of the load. Pick [`crate::globals`] for the `_G` guard
//! itself, `args`, `item`, `context`, or the sealed `sys` table; pick
//! [`crate::var`] for the writable `var` proxy and JSON read-back; and pick
//! [`crate::data`] when converting an arbitrary Lua value to deterministic JSON
//! outside a `prose` global lookup.
//!
//! ## What happens automatically
//!
//! - The `_G` guard ([`crate::globals`]) stores `prose` in a private registry
//!   slot rather than on `_G`, so reads invoke the installed render and writes
//!   always raise [`ASSIGNMENT_REFUSAL`] before any author metatable on `_G`
//!   sees the key. Before the first install, `prose` reads `nil` and still
//!   refuses writes.
//! - On the first runtime read of a block's `prose`, the read closure
//!   snapshots `var` via [`crate::var::var_to_json`], locks the shared live
//!   `sys` slot only long enough to clone its `Arc<Json>` handle (so author
//!   code triggered by bare-global lookups can read `sys` without deadlocking;
//!   `sys` is sealed read-only to Lua and updated only from Rust via
//!   [`SectionVm::install_sys_model`](crate::SectionVm::install_sys_model),
//!   which uses copy-on-write so this snapshot stays unchanged), and invokes
//!   the render callback with a [`ProseState`] whose `globals` closure walks
//!   the live VM.
//! - Once both the render callback and Lua string creation succeed, the
//!   rendered string is memoized: later reads in the same block return a Lua
//!   string copy of that cached text without calling the render callback or
//!   reading `var`, `sys`, or `globals` again.
//! - If a failure propagates out of the render callback, if
//!   `lua.create_string` fails, if `var` was reassigned, if the live `sys`
//!   lock is poisoned, or if an `__index` metamethod reads `prose` re-entrantly
//!   (blocked because the read closure is created with `create_function_mut`),
//!   the memo stays empty so the next read takes fresh snapshots and tries
//!   again. A callback that swallows a `state.globals` error and returns
//!   `Ok(...)` still caches its output. Direct `{{ prose }}` inside a
//!   template fails as recursive.
//! - Each install replaces only the guard's `prose` slot, so a later block
//!   evaluates fresh while any rendered string that author code already kept in
//!   a local or `var` stays untouched.
//!
//! ## What callers do
//!
//! - Before each Lua block coroutine starts, call
//!   [`SectionVm::install_lazy_prose`](crate::SectionVm::install_lazy_prose)
//!   with the pending Markdown buffer's render callback.
//! - Inside the render callback, call `state.globals` for bare-global paths and
//!   map [`GlobalLookup::MissingGlobal`], [`GlobalLookup::MissingKey`], and
//!   returned errors to template diagnostics.
//! - Inside `runvil-lua`, pair every [`swap`] for a `require`-loaded library
//!   block with a [`restore`] so the caller block recovers its original read
//!   function and memo.

use std::fmt;
use std::sync::Arc;

use mlua::{Lua, Value};
use serde_json::Value as Json;

use crate::data::data_of;
use crate::error::{self, Result, make_lua_runtime_error};
use crate::globals::{LiveSys, SYS_LIVE_POISONED};
use crate::var::var_to_json;

/// The refusal an assignment of the `prose` global raises.
pub(crate) const ASSIGNMENT_REFUSAL: &str =
    "prose is read-only: assign to `var` or a section global instead";

/// Outcome of resolving a bare-global dotted path (`{{ name }}` or
/// `{{ name.key }}`) in a section VM during a `prose` render.
///
/// Returned by [`ProseState::globals`] so template substitution can tell an
/// unset global apart from a missing dotted key (or scalar hop) and report a
/// matching diagnostic instead of collapsing both into one error.
#[derive(Debug, Clone, PartialEq)]
pub enum GlobalLookup {
    /// The path slice was empty or the leading global name read as `nil` in
    /// `_G`.
    MissingGlobal,
    /// The leading global existed, but a subsequent key read as `nil` or tried
    /// to step through a non-table value other than a function, userdata, or
    /// thread (such as a string, number, boolean, or light userdata).
    MissingKey,
    /// The resolved leaf value converted to deterministic JSON.
    Found(Json),
}

/// Section state supplied to a lazy `prose` render callback on its first
/// runtime read.
///
/// One instance bundles the snapshotted `var` and `sys` JSON together with a
/// live bare-global lookup closure so the callback passed to
/// [`SectionVm::install_lazy_prose`](crate::SectionVm::install_lazy_prose) can
/// substitute `{{ }}` placeholders without locking VM state itself or
/// reimplementing Lua path traversal.
///
/// Its [`fmt::Debug`] implementation prints `var` and `sys` and omits `globals`
/// with `finish_non_exhaustive`.
pub struct ProseState<'a> {
    /// Owned JSON snapshot of the section's `var` table, read at the start of
    /// the first `prose` read.
    ///
    /// Mutations made by author `__index` code invoked during [`Self::globals`]
    /// lookups leave this snapshot unchanged for the current render.
    pub var: Json,
    /// Borrowed JSON snapshot of the live `sys` object, cloned while briefly
    /// holding the shared `sys` lock, which is released before the render
    /// callback runs.
    ///
    /// Reflects any prior
    /// [`SectionVm::install_sys_model`](crate::SectionVm::install_sys_model)
    /// update made before this first read. Because the lock is released before
    /// the callback runs, author code invoked during [`Self::globals`] lookups
    /// can read `sys` without deadlocking. `sys` is sealed read-only to Lua and
    /// updated only from Rust via `SectionVm::install_sys_model`, which uses
    /// copy-on-write so this snapshot stays unchanged.
    pub sys: &'a Json,
    /// Borrowed closure that resolves a bare-global dotted path (`&["name"]` or
    /// `&["name", "key"]`) against the live section VM and converts only the
    /// leaf to deterministic JSON.
    ///
    /// Pass the path segments in order and map [`GlobalLookup::MissingGlobal`],
    /// [`GlobalLookup::MissingKey`], and `Err` outcomes to template errors.
    /// Table hops use ordinary Lua indexing, so author `__index` metamethods
    /// run live.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the first segment is `"prose"`
    /// (recursive `{{ prose }}`), if any intermediate or final value is a
    /// function, userdata, or thread, if the global or a table lookup raises in
    /// Lua, or if converting the leaf to deterministic JSON fails (for example,
    /// a sparse list gap, recursive table, non-UTF-8 string, depth or size
    /// limit exceeded, or non-JSON value or key).
    pub globals: &'a dyn Fn(&[&str]) -> Result<GlobalLookup>,
}

impl fmt::Debug for ProseState<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProseState")
            .field("var", &self.var)
            .field("sys", &self.sys)
            .finish_non_exhaustive()
    }
}

/// Installs a fresh lazy `prose` over `render` and returns the read it
/// replaced for [`restore`].
pub(crate) fn swap<F>(lua: &Lua, sys_live: &LiveSys, render: F) -> Result<Value>
where
    F: Fn(ProseState<'_>) -> mlua::Result<String> + Send + Sync + 'static,
{
    // A mutable callback rejects indirect recursion through a lookup
    // metamethod and leaves the memo available for a later retry.
    let mut memo = None::<String>;
    let sys_live = Arc::clone(sys_live);
    let read = lua
        .create_function_mut(move |lua, ()| {
            if let Some(rendered) = memo.as_ref() {
                return lua.create_string(rendered);
            }
            let var = var_to_json(lua).map_err(mlua::Error::external)?;
            // The lookups below can run author code that reads or changes sys.
            let sys = {
                let live = sys_live.lock().map_err(|_| {
                    mlua::Error::external(error::make_internal_error(SYS_LIVE_POISONED))
                })?;
                Arc::clone(&live)
            };
            let globals_lookup = |segments: &[&str]| -> Result<GlobalLookup> {
                let Some((&root, tail)) = segments.split_first() else {
                    return Ok(GlobalLookup::MissingGlobal);
                };
                if root == "prose" {
                    return Err(make_lua_runtime_error(
                        "recursive {{ prose }}: prose cannot reference itself".to_owned(),
                    ));
                }
                let mut current: Value = lua.globals().get(root).map_err(error::make_lua_error)?;
                if current.is_nil() {
                    return Ok(GlobalLookup::MissingGlobal);
                }
                for (hop_index, &key) in tail.iter().enumerate() {
                    match current {
                        Value::Table(table) => {
                            current = table.get::<Value>(key).map_err(error::make_lua_error)?;
                            if current.is_nil() {
                                return Ok(GlobalLookup::MissingKey);
                            }
                        }
                        Value::Function(_) | Value::UserData(_) | Value::Thread(_) => {
                            let prefix = segments[..=hop_index].join(".");
                            return Err(make_lua_runtime_error(format!(
                                "global `{prefix}` is a {}; bare globals in prose must be JSON data",
                                current.type_name()
                            )));
                        }
                        _ => return Ok(GlobalLookup::MissingKey),
                    }
                }
                match current {
                    Value::Function(_) | Value::UserData(_) | Value::Thread(_) => {
                        let full = segments.join(".");
                        Err(make_lua_runtime_error(format!(
                            "global `{full}` is a {}; bare globals in prose must be JSON data",
                            current.type_name()
                        )))
                    }
                    other => Ok(GlobalLookup::Found(
                        data_of(lua, other).map_err(error::make_lua_error)?,
                    )),
                }
            };
            let rendered = render(ProseState {
                var,
                sys: &sys,
                globals: &globals_lookup,
            })?;
            let lua_string = lua.create_string(&rendered)?;
            memo = Some(rendered);
            Ok(lua_string)
        })
        .map_err(error::make_lua_error)?;
    crate::globals::replace_prose(lua, Value::Function(read))
}

/// Puts back the read [`swap`] replaced.
pub(crate) fn restore(lua: &Lua, saved: Value) -> Result<()> {
    crate::globals::replace_prose(lua, saved).map(drop)
}

#[cfg(test)]
mod tests {
    use crate::test_vm::TestVm;

    #[test]
    fn a_recursive_lookup_fails_without_poisoning_a_later_read() {
        let vm = TestVm::new().build();
        vm.install_lazy_prose(|state| {
            let lookup = (state.globals)(&["t", "field"]).map_err(mlua::Error::external)?;
            let super::GlobalLookup::Found(serde_json::Value::String(value)) = lookup else {
                return Err(mlua::Error::runtime("expected text"));
            };
            Ok(value)
        })
        .expect("install a lazy render");
        let result = vm.eval::<(bool, String, String)>(
            "t = setmetatable({}, {__index = function() return prose end})
            local ok = pcall(function() return prose end)
            t.field = 'retry'
            local value = prose
            t.field = 'changed'
            return ok, value, prose",
        );
        assert_eq!(result, (false, "retry".into(), "retry".into()));
    }

    #[test]
    fn a_global_with_a_gap_in_a_list_is_refused_for_the_missing_item() {
        let vm = TestVm::new().build();
        vm.install_lazy_prose(|state| {
            Ok(match (state.globals)(&["rows"]) {
                Err(error) => error.message,
                Ok(found) => format!("rows was not refused: {found:?}"),
            })
        })
        .expect("the prose guard installs");
        let prose = vm.eval::<String>("rows = { [1] = 'a', [3] = 'c' }\nreturn prose");
        assert_eq!(prose, "deserialize error: value is missing list item [2]");
    }
}
