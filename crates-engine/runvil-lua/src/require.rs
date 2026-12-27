//! Runvil's `require`: a section VM's loader for library sections.
//!
//! `require '/path'` asks the caller's resolver for a [`Library`],
//! loads its compiled blocks with the library's environment
//! ([`build_env`]), and runs them
//! in order inside the calling block's coroutine, so a library block's
//! suspending calls are ordinary yields of that block. A block that runs
//! off its end lets the next one run, and the first block that executes a
//! `return` ends the load with its value, or with `true` for nil or no
//! value. The loader is Lua
//! (`__impl_require.lua`), because a Rust function cannot call one that
//! yields; the Rust helpers here resolve a library, load its blocks, track
//! which library is loading, step the depth counter `jump` reads, report
//! each load's boundaries, swap each block's own `prose` in and the
//! caller's back out, and keep every loaded block's program on the VM for
//! error mapping.
//!
//! The standard package library stays unloaded: `require` reaches
//! sections only, through the resolver, never files or native modules.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use mlua::{Function, Lua, Table, Value};
use runvil_engine_types::emitter::{Emitter, LibraryLoad};
use runvil_types::Error;
use serde_json::Value as Json;

use crate::error::{self, Result};
use crate::error_value::lua_error_table;
use crate::hardening::set_global_function;
use crate::program::{LuaProgram, ran_off_marker};
use crate::prose::ProseState;
use crate::section::{Library, LibraryKey};

/// The loader chunk's name.
const REQUIRE_CHUNK_NAME: &str = "@crates-engine/runvil-lua/src/__impl_require.lua";

/// The loader source.
const REQUIRE_SOURCE: &str = include_str!("__impl_require.lua");

/// The loader program.
static REQUIRE_PROGRAM: LazyLock<Result<LuaProgram>> =
    LazyLock::new(|| LuaProgram::compile_internal(REQUIRE_SOURCE, REQUIRE_CHUNK_NAME));

/// The registry key of what makes a library's `call` and `tasks`.
const SHIMS_REGISTRY: &str = "runvil.library_env.shims";

/// The registry key of the function that makes a library's `prompt` table
/// from the library's identity.
const PROMPT_REGISTRY: &str = "runvil.library_env.prompt";

/// Keeps what makes a library's `call` and `tasks`.
pub(crate) fn register_shims(
    lua: &Lua,
    call_from: Function,
    spawn_from: Function,
    fanout_from: Function,
    tasks: &Table,
) -> mlua::Result<()> {
    let shims = lua.create_table()?;
    shims.raw_set("call_from", call_from)?;
    shims.raw_set("spawn_from", spawn_from)?;
    shims.raw_set("fanout_from", fanout_from)?;
    shims.raw_set("tasks", tasks)?;
    lua.set_named_registry_value(SHIMS_REGISTRY, shims)
}

/// Keeps `prompt_from`, which takes a library's identity and returns the
/// `prompt` table whose reads start at that library.
pub(crate) fn register_prompt(lua: &Lua, prompt_from: Function) -> mlua::Result<()> {
    lua.set_named_registry_value(PROMPT_REGISTRY, prompt_from)
}

/// Builds the environment the blocks of the library under `key` load with.
pub(crate) fn build_env(lua: &Lua, key: &LibraryKey) -> mlua::Result<Table> {
    let identity = key.identity();
    let env = lua.create_table()?;
    if let Value::Table(shims) = lua.named_registry_value::<Value>(SHIMS_REGISTRY)? {
        let make = |name: &str| -> mlua::Result<Function> {
            shims.raw_get::<Function>(name)?.call(identity)
        };
        env.raw_set("call", make("call_from")?)?;
        let shared = shims.raw_get::<Table>("tasks")?;
        let tasks = lua.create_table()?;
        for pair in shared.pairs::<Value, Value>() {
            let (name, value) = pair?;
            tasks.raw_set(name, value)?;
        }
        tasks.raw_set("spawn", make("spawn_from")?)?;
        tasks.raw_set("fanout", make("fanout_from")?)?;
        env.raw_set("tasks", tasks)?;
    }
    if let Value::Function(prompt_from) = lua.named_registry_value::<Value>(PROMPT_REGISTRY)? {
        env.raw_set("prompt", prompt_from.call::<Table>(identity)?)?;
    }
    let globals = lua.globals();
    let meta = lua.create_table()?;
    meta.raw_set("__index", &globals)?;
    meta.raw_set("__newindex", &globals)?;
    meta.raw_set("__metatable", "a library's environment is guarded")?;
    env.set_metatable(Some(meta))?;
    Ok(env)
}

/// Materialize all three return tables before the loader commits a depth
/// change. Returning Rust vectors would defer fallible conversion until
/// after the callback returned, outside its failure handling.
fn prepare(lua: &Lua, library: &mut Library) -> mlua::Result<(Table, Table, Table)> {
    let env = build_env(lua, &library.key)
        .map_err(error::make_lua_error)
        .map_err(mlua::Error::external)?;
    let len = library.blocks.len();
    let blocks = lua.create_table_with_capacity(len, 0)?;
    let templates = lua.create_table_with_capacity(len, 0)?;
    let lines = lua.create_table_with_capacity(len, 0)?;
    for (index, block) in library.blocks.iter_mut().enumerate() {
        let function = block
            .program
            .load_in(lua, env.clone())
            .map_err(mlua::Error::external)?;
        blocks.raw_set(index + 1, function)?;
        templates.raw_set(index + 1, std::mem::take(&mut block.prose))?;
        lines.raw_set(index + 1, block.line.map(NonZeroU32::get))?;
    }
    Ok((blocks, templates, lines))
}

/// Installs `require` as a global over `resolver` and `loader`, rendering each
/// library block's `prose` template through `render` with the prompt line it
/// starts on, reporting each first load through a clone of `emitter` under
/// `section`.
pub(crate) fn install<R, L, E, P>(
    lua: &Lua,
    resolver: R,
    loader: L,
    render: P,
    emitter: &Emitter,
    section: &str,
    depth: &Arc<AtomicU32>,
    sys_live: &Arc<Mutex<Json>>,
    programs: &Arc<Mutex<Vec<LuaProgram>>>,
) -> Result<()>
where
    R: Fn(String) -> std::result::Result<(LibraryKey, String), E> + Send + Sync + 'static,
    L: Fn(&LibraryKey) -> std::result::Result<Library, E> + Send + Sync + 'static,
    E: std::error::Error + Send + Sync + 'static,
    P: Fn(&str, Option<NonZeroU32>, ProseState<'_>) -> mlua::Result<String> + Send + Sync + 'static,
{
    let loading = Arc::<Mutex<Vec<String>>>::default();
    let resolve = lua
        .create_function(move |_, path: Value| {
            let path = match path {
                Value::String(path) => error::utf8_text(&path, "require path")?.to_owned(),
                other => {
                    return Err(mlua::Error::external(format!(
                        "require takes a section path such as '/helpers', got {}",
                        other.type_name()
                    )));
                }
            };
            let (key, library_path) = resolver(path).map_err(mlua::Error::external)?;
            Ok((key.into_identity(), library_path))
        })
        .map_err(error::make_lua_error)?;

    let begin_loading = Arc::clone(&loading);
    let begin_depth = Arc::clone(depth);
    let begin_programs = Arc::clone(programs);
    let begin_emitter = emitter.clone();
    let begin_section = section.to_owned();
    let begin_load = lua
        .create_function(move |lua, (identity, entry): (String, Table)| {
            let key = LibraryKey::new(identity);
            let mut library = loader(&key).map_err(mlua::Error::external)?;
            begin_emitter.library_load(&begin_section, &library.path, LibraryLoad::Started);
            let ready = prepare(lua, &mut library).and_then(|tables| {
                let programs = lock(&begin_programs, "loaded library programs")?;
                let loading = lock(&begin_loading, "library-load state")?;
                // The entry is already guarded. Arm it before returning
                // to Lua, including for a hook firing at the next line.
                entry.raw_set("begun", true)?;
                Ok((tables, programs, loading))
            });
            let (tables, mut programs, mut loading) = match ready {
                Ok(ready) => ready,
                Err(error) => {
                    begin_emitter.library_load(&begin_section, &library.path, LibraryLoad::Failed);
                    return Err(error);
                }
            };
            for block in library.blocks {
                if !programs.contains(&block.program) {
                    programs.push(block.program);
                }
            }
            loading.push(library.path);
            begin_depth.fetch_add(1, Ordering::Relaxed);
            Ok(tables)
        })
        .map_err(error::make_lua_error)?;

    let end_loading = Arc::clone(&loading);
    let end_depth = Arc::clone(depth);
    let end_emitter = emitter.clone();
    let end_section = section.to_owned();
    let end_load = lua
        .create_function(move |_, finished: bool| {
            let Some(path) = lock(&end_loading, "library-load state")?.pop() else {
                return Err(mlua::Error::external(error::make_internal_error(
                    "require ended a library load that never began",
                )));
            };
            end_depth.fetch_sub(1, Ordering::Relaxed);
            let phase = if finished {
                LibraryLoad::Succeeded
            } else {
                LibraryLoad::Failed
            };
            end_emitter.library_load(&end_section, &path, phase);
            Ok(())
        })
        .map_err(error::make_lua_error)?;

    let render = Arc::new(render);
    let sys_live = Arc::clone(sys_live);
    let swap_prose = lua
        .create_function(move |lua, (template, line): (String, Option<u32>)| {
            let render = Arc::clone(&render);
            let line = line.and_then(NonZeroU32::new);
            crate::prose::swap(lua, &sys_live, move |state| render(&template, line, state))
                .map_err(mlua::Error::external)
        })
        .map_err(error::make_lua_error)?;
    let restore_prose = lua
        .create_function(|lua, saved: Value| {
            crate::prose::restore(lua, saved).map_err(mlua::Error::external)
        })
        .map_err(error::make_lua_error)?;

    let error_value = lua
        .create_function(|lua, message: mlua::LuaString| {
            lua_error_table(lua, &message.to_string_lossy())
        })
        .map_err(error::make_lua_error)?;
    let require: Function = REQUIRE_PROGRAM
        .as_ref()
        .map_err(Error::clone)?
        .load(lua)?
        .call((
            resolve,
            begin_load,
            end_load,
            swap_prose,
            restore_prose,
            error_value,
            ran_off_marker(),
        ))
        .map_err(error::make_lua_error)?;
    set_global_function(lua, "require", &require).map_err(error::make_lua_error)
}

/// Locks one of `require`'s shared slots, `what`, mapping a poisoned lock
/// to an internal error.
fn lock<'a, T>(slot: &'a Mutex<T>, what: &str) -> mlua::Result<MutexGuard<'a, T>> {
    slot.lock().map_err(|_| {
        mlua::Error::external(error::make_internal_error(format!(
            "require's {what} was poisoned"
        )))
    })
}

#[cfg(test)]
mod tests {
    //! The loader chunk's name: a live path to the file it embeds.

    use super::{REQUIRE_CHUNK_NAME, REQUIRE_SOURCE};
    use crate::tests::assert_chunk_name_resolves;

    #[test]
    fn the_require_chunk_name_resolves_to_the_loader_file() {
        assert_chunk_name_resolves("REQUIRE_CHUNK_NAME", REQUIRE_CHUNK_NAME, REQUIRE_SOURCE);
    }
}
