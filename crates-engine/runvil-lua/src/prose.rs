//! The read-only lazy `prose` global machinery.
//!
//! Before each Lua coroutine starts, the executor installs the pending
//! Markdown buffer as a fresh lazy `prose` template through
//! [`SectionVm::install_lazy_prose`](crate::SectionVm::install_lazy_prose).
//! The global stays unresolved until its first runtime read, which
//! snapshots the section state (the section's `var` table, the live
//! `sys`, and the bare globals), renders every `{{ }}` substitution once
//! through the Engine's callback, and memoizes the first successful render
//! for later reads. A failed render leaves the memo empty, so the next read
//! renders again.
//! Assigning to `prose` raises, and `{{ prose }}` inside the template is
//! rejected as recursive.
//!
//! The guard is the `_G` guard ([`crate::globals`]): it serves `prose`
//! through the current install's render and refuses every write, before
//! any metatable author code set on `_G` sees the key. Before the first
//! install, `prose` reads nil and still refuses writes. Each install
//! replaces the previous render, so a later fence's buffer evaluates fresh
//! while an already rendered string the author kept in a local or `var`
//! survives untouched. A library block `require` runs reads its own
//! `prose` between a [`swap`] and a [`restore`], which hands the caller's
//! read back with its memo.

use std::fmt;
use std::sync::{Arc, Mutex};

use mlua::{Lua, Value};
use serde_json::Value as Json;

use crate::data::data_of;
use crate::error::{self, Result, make_lua_runtime_error};
use crate::globals::SYS_LIVE_POISONED;
use crate::var::var_to_json;

/// The refusal an assignment of the `prose` global raises.
pub(crate) const ASSIGNMENT_REFUSAL: &str =
    "prose is read-only: assign to `var` or a section global instead";

/// The outcome of looking up a bare-global dotted path in a section VM.
#[derive(Debug, Clone, PartialEq)]
pub enum GlobalLookup {
    /// The leading global name is unset (`nil`).
    MissingGlobal,
    /// The leading global exists, but a dotted key along the path is absent or
    /// steps through a non-table scalar.
    MissingKey,
    /// The resolved leaf converted to JSON data.
    Found(Json),
}

/// The section state a `prose` render snapshots at the first read.
pub struct ProseState<'a> {
    /// The section's `var` table read back at the first read.
    pub var: Json,
    /// The live `sys` JSON borrowed at the first read.
    pub sys: &'a Json,
    /// The bare-global path lookup for `{{ name }}` / `{{ name.key }}`
    /// resolution.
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
pub(crate) fn swap<F>(lua: &Lua, sys_live: &Arc<Mutex<Json>>, render: F) -> Result<Value>
where
    F: Fn(ProseState<'_>) -> mlua::Result<String> + Send + Sync + 'static,
{
    let memo = Mutex::new(None::<String>);
    let sys_live = Arc::clone(sys_live);
    let read = lua
        .create_function(move |lua, ()| {
            {
                let guard = memo.lock().map_err(|_| {
                    mlua::Error::external(error::make_internal_error("prose memo slot was poisoned"))
                })?;
                if let Some(rendered) = guard.as_ref() {
                    return lua.create_string(rendered);
                }
            }
            let var = var_to_json(lua).map_err(mlua::Error::external)?;
            let sys = sys_live.lock().map_err(|_| {
                mlua::Error::external(error::make_internal_error(SYS_LIVE_POISONED))
            })?;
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
            drop(sys);
            let lua_string = lua.create_string(&rendered)?;
            let mut guard = memo.lock().map_err(|_| {
                mlua::Error::external(error::make_internal_error("prose memo slot was poisoned"))
            })?;
            *guard = Some(rendered);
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
