//! The coroutine-protocol shim layer: per-VM Lua yield wrappers for the
//! suspending Engine calls.
//!
//! Yield cannot cross the C boundary, so `models.infer`, `call`,
//! `execute`, `tools.call`, the `tasks` namespace, and `tasks.fanout` are
//! Lua shims (source in the `__impl_*.lua` files beside this one) that
//! `coroutine.yield` a request table. The driver validates the yield into a
//! `Request`, dispatches it, and resumes the coroutine with an `(ok, result)`
//! envelope rendered from a `Result` over an `Answer`: a success renders the
//! answer, and a failure, a refused argument included, renders the error's
//! table. Coroutine driving itself
//! (`Thread::create`/`resume`) is pure Rust in the scheduler. Every shim
//! yields through one wrapper, which first records the author's line as the
//! VM's call line. Each chunk compiles through
//! [`LuaProgram::compile_internal`], whose doc states the embed, `@`-name,
//! and compile-once rules.
//!
//! An adhoc tool call is a two-yield handshake inside the calling block
//! coroutine. The `tools.call` shim yields `tool_call`; for an adhoc tool
//! the driver resumes it with the handler instead of a result. The shim
//! calls the handler under a yield-safe `pcall` with `jump` refused, so
//! the handler's own suspending calls are ordinary yields of the same
//! coroutine, then yields `adhoc_tool_done` with the outcome for the
//! driver to report, and finally returns the text or raises.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use mlua::{Function, Lua, LuaSerdeExt, StdLib, Table, Value};
use runvil_types::{Error, ModelBinding};

use crate::error::{self, Result, TRACEBACK_HEADING, make_lua_error as map_lua};
use crate::error_value::{lua_error_table, normalized, retained_error};
use crate::hardening::{CancelHook, set_global_function};
use crate::models::{LuaModelHandle, selection_poisoned};
use crate::models_loop::LoopGeneration;
use crate::program::LuaProgram;
use crate::var::var_snapshot;

/// The shim chunk's name.
const SHIM_CHUNK_NAME: &str = "@crates-engine/runvil-lua/src/__impl_coro.lua";

/// The shim chunk's source.
const SHIM_SOURCE: &str = include_str!("__impl_coro.lua");

/// The `tasks` namespace chunk's name.
const TASKS_CHUNK_NAME: &str = "@crates-engine/runvil-lua/src/__impl_tasks.lua";

/// The `tasks` namespace source, in a chunk of its own beside the shim
/// chunk, and running over the shim chunk's failure helpers. Its header
/// lists what it defines.
const TASKS_SOURCE: &str = include_str!("__impl_tasks.lua");

/// The `fanout` chunk's name.
const FANOUT_CHUNK_NAME: &str = "@crates-engine/runvil-lua/src/__impl_fanout.lua";

/// The `fanout` shim source: Lua over the task protocol (`spawn`,
/// `join_any`, `cancel`), in a chunk of its own beside the shim chunk. It
/// runs over the shim chunk's failure helpers plus
/// the collection enumerator and the item renderer; the scheduler's
/// admission limit, not a captured cap, bounds how many arms run at once.
const FANOUT_SOURCE: &str = include_str!("__impl_fanout.lua");

/// The name of the chunk that builds the shims' recording `yield`.
const YIELD_CHUNK_NAME: &str = "@crates-engine/runvil-lua/src/coro.rs";

/// The source of the shims' recording `yield`, over the `record` capture
/// and the coroutine library's own `yield`.
const YIELD_SOURCE: &str =
    "local record, raw_yield = ...\nreturn function(...) record() return raw_yield(...) end";

/// The registry key for the shim's model-issued `tool_call` form, which
/// test builds stash for `install_model_tool_call_shim` to install as
/// `tools.call_as_model`, so a fixture section can drive the driver's
/// `call_id` path.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const MODEL_TOOL_CALL_REGISTRY: &str = "runvil.impl_coro.model_tool_call";

/// The registry key for the shim's block guard, stashed by the shim
/// install so [`block_guard`] can wrap every block coroutine the VM starts.
const GUARD_REGISTRY: &str = "runvil.impl_coro.guard";

/// The registry key of the last value a guarded block raised, written by
/// the guard's `stash_failure` capture from the message handler at the
/// raise point and taken by [`take_failure`] when the failure reaches the
/// Engine.
const FAILURE_REGISTRY: &str = "runvil.impl_coro.failure";

/// The registry key of the traceback recorded beside the stashed failure:
/// the coroutine's stack at the raise point, before the guard's `xpcall`
/// unwinds the block's frames. The guard's re-raise happens after that
/// unwinding, so the traceback mlua appends to the re-raised error shows
/// only the guard's own frame; this one holds the author's.
const FAILURE_TRACEBACK_REGISTRY: &str = "runvil.impl_coro.failure_traceback";

/// The shim program.
static SHIM_PROGRAM: LazyLock<Result<LuaProgram>> =
    LazyLock::new(|| LuaProgram::compile_internal(SHIM_SOURCE, SHIM_CHUNK_NAME));

/// The `tasks` namespace program, loaded after the shim chunk.
static TASKS_PROGRAM: LazyLock<Result<LuaProgram>> =
    LazyLock::new(|| LuaProgram::compile_internal(TASKS_SOURCE, TASKS_CHUNK_NAME));

/// The `fanout` program, loaded after the shim chunk.
static FANOUT_PROGRAM: LazyLock<Result<LuaProgram>> =
    LazyLock::new(|| LuaProgram::compile_internal(FANOUT_SOURCE, FANOUT_CHUNK_NAME));

/// What the guard stashed for the last failure of a guarded block.
#[derive(Debug, Default)]
pub(crate) struct StashedFailure {
    /// The raised value read back as the universal error it stands for
    /// when it is a structured error table built on this VM.
    pub(crate) raised: Option<Error>,
    /// The raised value itself when it was a table, which identifies the
    /// raise of one particular table.
    table: Option<Table>,
    /// The coroutine's traceback at the raise point, `stack traceback:`
    /// heading included, when the handler recorded one.
    traceback: Option<String>,
}

impl StashedFailure {
    /// Whether the block raised `table` itself, not merely a table with
    /// the same contents.
    pub(crate) fn raised_table_is(&self, table: &Table) -> bool {
        self.table
            .as_ref()
            .is_some_and(|raised| raised.to_pointer() == table.to_pointer())
    }

    /// Restores the raise as the line mapper should read it onto a
    /// Lua-raised failure.
    ///
    /// mlua appends the coroutine's traceback to a runtime error when the
    /// coroutine dies, but the guard's re-raise is what kills it, so that
    /// traceback shows the guard's frame and nothing of the block's. When
    /// this stash recorded the real one, the appended tail is replaced with
    /// it, so the line mapper sees the author's frames. A raised error
    /// table renders as its prose, so the text before the tail becomes the
    /// message of the error the table stands for. A Rust callback's
    /// wrapped failure has its own traceback and is left untouched.
    pub(crate) fn restore_traceback<'e>(
        &self,
        error: &'e mlua::Error,
    ) -> std::borrow::Cow<'e, mlua::Error> {
        let mlua::Error::RuntimeError(message) = error else {
            return std::borrow::Cow::Borrowed(error);
        };
        if self.traceback.is_none() && self.raised.is_none() {
            return std::borrow::Cow::Borrowed(error);
        }
        let (head, tail) = message
            .rfind(TRACEBACK_HEADING)
            .map_or((message.as_str(), ""), |at| message.split_at(at));
        let head = self
            .raised
            .as_ref()
            .map_or(head, |raised| raised.message.as_str());
        let restored = match &self.traceback {
            Some(traceback) => format!("{head}\n{traceback}"),
            None => format!("{head}{tail}"),
        };
        std::borrow::Cow::Owned(mlua::Error::RuntimeError(restored))
    }
}

/// Installs the yield shims on a VM whose Engine globals already exist.
///
/// The coroutine standard library loads for the shim's `yield` capture (a
/// test VM that never installs the shims keeps exactly
/// `STRING | TABLE | MATH | UTF8`); the `coroutine` global is stripped again
/// before returning, so author code cannot yield directly and a hand-rolled
/// yield fails the driver's strict validation. All three chunks receive the
/// [`recording_yield`] over it, so every yield records its call line. The
/// `models` and `tools` tables are passed to the shim chunk as arguments, so
/// the chunk reads neither as a global; the chunk shims `models.infer` and
/// installs `tools.call`, and the `call` and `execute` shims come back for the
/// Engine to install as globals. So does the chunk's `store` table, whose eight
/// functions each yield one store request: it is installed as the `store`
/// global here, ahead of the Pack preludes, so no store function ever runs
/// outside a block coroutine. The `tasks` namespace is a second chunk, run
/// over the same `yield` and `var_snapshot` captures plus the shim chunk's
/// returned failure helpers, and installed as the `tasks` global; `fanout`
/// is a third, run over the same captures plus the collection enumerator
/// and the item renderer, and installed on the `tasks` table as
/// `tasks.fanout`. The `models.loop` and `models.compact` shims are
/// installed on the `models` table.
/// `selection`, the chain's current model, is what the `fanout` chunk's
/// `get_selection` and `set_selection` captures read and write.
/// `max_tool_iterations`, the run's resolved round cap, and
/// `loop_running`, the VM's flag that refuses a loop started
/// while one runs, go to [`loop_begin`](crate::models_loop::loop_begin),
/// which runs the loop's rules behind the shim's trampoline, and the flag
/// also goes to [`compact_begin`](crate::models_loop::compact_begin).
///
/// Three further captures give the chunk the structured error shape:
/// `error_value(kind, fields)` builds the `{ kind, message, ... }` table
/// every failure takes on its way to author code, `stash_failure` lets
/// the block guard record a raised value for [`take_failure`] before mlua
/// stringifies it, and `normalize_failure` rewrites a Rust callback's
/// raised failure into the same table. The chunk's `pcall` and `xpcall`
/// replacements, which run every caught value through that capture, are
/// installed over the base library's globals here, so an Engine function that
/// fails directly from Rust reaches author code in the one shape. The next
/// two captures, `enter_adhoc_handler` and `leave_adhoc_handler`, count up
/// and down on `adhoc_handler_depth`, the counter the VM's `jump` reads, so
/// `jump` refuses while an adhoc tool's handler runs, whatever reference
/// the handler calls it through. Then `cancel_requested` reads the
/// cancel flag of `cancel_hook`, so the chunk's protected calls
/// raise a failure caught under cancellation again instead of returning
/// it, and the hook's abort always reaches the block guard. Next,
/// `is_model_handle` reports whether a value is a model handle, so the
/// `infer` and `loop` entries read a leading handle before any yield, and
/// the next
/// two, `loop_begin` and `compact_begin`, start each loop and compaction
/// call for the trampoline. The last two,
/// [`mistyped`](crate::stdlib::mistyped) and
/// [`argument_error`](crate::stdlib::argument_error), name the type of an
/// argument that `xpcall` refuses and give the text that `pcall` and
/// `xpcall` refuse an argument with.
///
/// # Errors
/// Returns a `LuaRuntime` failure if the coroutine library, the shim chunk, or any
/// install step fails.
pub(crate) fn install_shims(
    lua: &Lua,
    max_tool_iterations: usize,
    selection: &Arc<Mutex<Option<ModelBinding>>>,
    adhoc_handler_depth: &Arc<AtomicU32>,
    loop_running: &Arc<AtomicBool>,
    loop_generation: &Arc<LoopGeneration>,
    cancel_hook: &CancelHook,
) -> Result<()> {
    lua.load_std_libs(StdLib::COROUTINE).map_err(map_lua)?;
    let globals = lua.globals();
    let coroutine: Table = globals.raw_get("coroutine").map_err(map_lua)?;
    let yield_fn = recording_yield(lua, coroutine.raw_get("yield").map_err(map_lua)?)?;
    let var_snapshot = lua
        .create_function(|lua, ()| var_snapshot(lua).map_err(mlua::Error::external))
        .map_err(map_lua)?;
    let models: Table = globals.raw_get("models").map_err(map_lua)?;
    let tools: Table = globals.raw_get("tools").map_err(map_lua)?;
    let error_value = lua
        .create_function(|lua, message: mlua::LuaString| {
            lua_error_table(lua, &message.to_string_lossy())
        })
        .map_err(map_lua)?;
    let stash_failure = lua
        .create_function(|lua, failure: Value| {
            let traceback = lua.traceback(None, 2)?;
            lua.set_named_registry_value(FAILURE_TRACEBACK_REGISTRY, traceback)?;
            lua.set_named_registry_value(FAILURE_REGISTRY, failure)
        })
        .map_err(map_lua)?;
    let normalize_failure = lua.create_function(normalized).map_err(map_lua)?;
    let entered = Arc::clone(adhoc_handler_depth);
    let enter_adhoc_handler = lua
        .create_function(move |_, ()| {
            entered.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
        .map_err(map_lua)?;
    let left = Arc::clone(adhoc_handler_depth);
    let leave_adhoc_handler = lua
        .create_function(move |_, ()| {
            left.fetch_sub(1, Ordering::Relaxed);
            Ok(())
        })
        .map_err(map_lua)?;
    let hook = cancel_hook.clone();
    let cancel_requested = lua
        .create_function(move |_, ()| Ok(hook.is_canceled()))
        .map_err(map_lua)?;
    let is_model_handle = lua
        .create_function(|_, value: Value| Ok(crate::models::is_handle(&value)))
        .map_err(map_lua)?;
    let loop_begin = crate::models_loop::loop_begin(
        lua,
        max_tool_iterations,
        selection,
        loop_running,
        loop_generation,
        cancel_hook,
    )?;
    let compact_begin = crate::models_loop::compact_begin(lua, selection, loop_running)?;
    let mistyped = crate::stdlib::mistyped(lua).map_err(map_lua)?;
    let argument_error = crate::stdlib::argument_error(lua).map_err(map_lua)?;
    let program = SHIM_PROGRAM.as_ref().map_err(Clone::clone)?;
    let shims: Table = program
        .load(lua)?
        .call((
            &yield_fn,
            &var_snapshot,
            &models,
            tools,
            error_value,
            stash_failure,
            normalize_failure,
            enter_adhoc_handler,
            leave_adhoc_handler,
            cancel_requested,
            &is_model_handle,
            loop_begin,
            compact_begin,
            mistyped,
            argument_error,
        ))
        .map_err(map_lua)?;
    let guard: Function = shims.raw_get("guard").map_err(map_lua)?;
    lua.set_named_registry_value(GUARD_REGISTRY, guard)
        .map_err(map_lua)?;
    for name in ["pcall", "xpcall", "call", "execute"] {
        let shim: Function = shims.raw_get(name).map_err(map_lua)?;
        set_global_function(lua, name, &shim).map_err(map_lua)?;
    }
    let helpers: Table = shims.raw_get("helpers").map_err(map_lua)?;
    let new_array = lua
        .create_function(|lua, ()| {
            let table = lua.create_table()?;
            table.set_metatable(Some(lua.array_metatable()))?;
            Ok(table)
        })
        .map_err(map_lua)?;
    let (tasks, spawn_from): (Table, Function) = TASKS_PROGRAM
        .as_ref()
        .map_err(Clone::clone)?
        .load(lua)?
        .call((&yield_fn, &var_snapshot, &helpers, new_array))
        .map_err(map_lua)?;
    globals.raw_set("tasks", &tasks).map_err(map_lua)?;

    let collection_members = lua
        .create_function(|lua, collection: Value| {
            match crate::collection::collection_members(lua, &collection) {
                Ok(members) => Ok((Value::Table(members), Value::Nil)),
                Err(error) => Ok((
                    Value::Nil,
                    Value::String(lua.create_string(error.to_string())?),
                )),
            }
        })
        .map_err(map_lua)?;
    let render_item = lua
        .create_function(|lua, item: Value| {
            crate::collection::render_item_value(lua, item).map_err(mlua::Error::external)
        })
        .map_err(map_lua)?;
    let read_selection = Arc::clone(selection);
    let get_selection = lua
        .create_function(move |lua, ()| -> mlua::Result<Value> {
            let held = read_selection
                .lock()
                .map_err(|_| selection_poisoned())?
                .clone();
            match held {
                Some(binding) => lua
                    .create_userdata(LuaModelHandle::from_binding(binding))
                    .map(Value::UserData),
                None => Ok(Value::Nil),
            }
        })
        .map_err(map_lua)?;
    let write_selection = Arc::clone(selection);
    let set_selection = lua
        .create_function(move |_, value: Value| -> mlua::Result<()> {
            let binding = match &value {
                Value::Nil => None,
                Value::UserData(userdata) if userdata.is::<LuaModelHandle>() => {
                    Some(userdata.borrow::<LuaModelHandle>()?.binding().clone())
                }
                other => {
                    return Err(mlua::Error::external(format!(
                        "set_selection takes a model handle or nil, got {}",
                        crate::models::lua_type_name(other)
                    )));
                }
            };
            *write_selection.lock().map_err(|_| selection_poisoned())? = binding;
            Ok(())
        })
        .map_err(map_lua)?;
    let register_view = lua
        .create_function(|lua, (proxy, fields): (Table, Table)| {
            crate::proxy::register_view(lua, &proxy, Value::Table(fields))
        })
        .map_err(map_lua)?;
    let (fanout, fanout_from): (Function, Function) = FANOUT_PROGRAM
        .as_ref()
        .map_err(Clone::clone)?
        .load(lua)?
        .call((
            yield_fn,
            var_snapshot,
            helpers,
            collection_members,
            render_item,
            get_selection,
            set_selection,
            is_model_handle,
            register_view,
        ))
        .map_err(map_lua)?;
    tasks.raw_set("fanout", fanout).map_err(map_lua)?;
    // What `require` makes a library's own `call` and `tasks` with.
    let call_from: Function = shims.raw_get("call_from").map_err(map_lua)?;
    crate::require::register_shims(lua, call_from, spawn_from, fanout_from, &tasks)
        .map_err(map_lua)?;
    #[cfg(any(test, feature = "test-support"))]
    {
        let model_tool_call: Function = shims.raw_get("model_tool_call").map_err(map_lua)?;
        lua.set_named_registry_value(MODEL_TOOL_CALL_REGISTRY, model_tool_call)
            .map_err(map_lua)?;
    }
    let store: Table = shims.raw_get("store").map_err(map_lua)?;
    globals.raw_set("store", store).map_err(map_lua)?;
    for name in ["loop", "compact"] {
        let entry: Function = shims.raw_get(name).map_err(map_lua)?;
        models.raw_set(name, entry).map_err(map_lua)?;
    }
    globals.raw_set("coroutine", Value::Nil).map_err(map_lua)?;
    Ok(())
}

/// Builds the `yield` every shim chunk receives: a Lua function that
/// records the author's line as the VM's call line, the line of the
/// innermost author frame or `None`, and then yields through `raw_yield`.
/// A Rust callback cannot yield, so only the recording runs in Rust.
fn recording_yield(lua: &Lua, raw_yield: Function) -> Result<Function> {
    let record = lua
        .create_function(|lua, ()| {
            error::set_call_line(lua, error::author_line(lua));
            Ok(())
        })
        .map_err(map_lua)?;
    lua.load(YIELD_SOURCE)
        .set_name(YIELD_CHUNK_NAME)
        .call((record, raw_yield))
        .map_err(map_lua)
}

/// Returns the shim's block guard for a VM whose shim install already ran.
pub(crate) fn block_guard(lua: &Lua) -> Result<Function> {
    lua.named_registry_value(GUARD_REGISTRY).map_err(map_lua)
}

/// Takes what the guard stashed for the last failure of a guarded block.
pub(crate) fn take_failure(lua: &Lua) -> Result<StashedFailure> {
    let failure: Value = lua
        .named_registry_value(FAILURE_REGISTRY)
        .map_err(map_lua)?;
    let traceback: Value = lua
        .named_registry_value(FAILURE_TRACEBACK_REGISTRY)
        .map_err(map_lua)?;
    if traceback.is_nil() {
        return Ok(StashedFailure::default());
    }
    lua.set_named_registry_value(FAILURE_REGISTRY, Value::Nil)
        .map_err(map_lua)?;
    lua.set_named_registry_value(FAILURE_TRACEBACK_REGISTRY, Value::Nil)
        .map_err(map_lua)?;
    let traceback = match traceback {
        Value::String(text) => Some(text.to_string_lossy()),
        _ => None,
    };
    let raised = retained_error(lua, &failure).map_err(map_lua)?;
    let table = match failure {
        Value::Table(table) => Some(table),
        _ => None,
    };
    Ok(StashedFailure {
        raised,
        table,
        traceback,
    })
}

#[cfg(test)]
mod tests {
    //! Tests that the shim chunk names stay pointed at the shim files, that
    //! the one shim install puts `models.loop` and `models.compact` on
    //! `models`, and that the functions of the shim chunks call no global
    //! that a block replaced.

    use super::{
        FANOUT_CHUNK_NAME, FANOUT_SOURCE, SHIM_CHUNK_NAME, SHIM_SOURCE, TASKS_CHUNK_NAME,
        TASKS_SOURCE, YIELD_CHUNK_NAME,
    };
    use crate::test_vm::{TestVm, block};
    use crate::tests::{assert_chunk_name_resolves, assert_engine_chunk_name};
    use crate::{CoroStep, LuaBlockResult};

    #[test]
    fn the_shim_chunk_name_resolves_to_the_shim_file() {
        assert_chunk_name_resolves("SHIM_CHUNK_NAME", SHIM_CHUNK_NAME, SHIM_SOURCE);
    }

    #[test]
    fn the_tasks_chunk_name_resolves_to_the_tasks_file() {
        assert_chunk_name_resolves("TASKS_CHUNK_NAME", TASKS_CHUNK_NAME, TASKS_SOURCE);
    }

    #[test]
    fn the_fanout_chunk_name_resolves_to_the_fanout_file() {
        assert_chunk_name_resolves("FANOUT_CHUNK_NAME", FANOUT_CHUNK_NAME, FANOUT_SOURCE);
    }

    #[test]
    fn join_reuses_the_wait_list_with_padded_and_duplicate_members() -> mlua::Result<()> {
        let lua = mlua::Lua::new();
        let install = lua.load(TASKS_SOURCE).into_function()?;
        lua.load(
            r#"
            local install = ...
            local rounds = { "0.1,00.2,0.3", "0.1,0.3", "0.3" }
            local wins = { "0.2", "0.1", "0.3" }
            local live, round = nil, 0
            local function exchange(request)
              assert(request.op == "join_any")
              round = round + 1
              live = live or request.tasks
              assert(table.concat(request.tasks, ",") == rounds[round])
              assert(rawequal(live, request.tasks), "rebuilt the remaining array")
              return true, wins[round], true, round
            end
            local tasks = install(exchange, nil, {}, function() return {} end)
            table.remove = function() error("rebound remove") end
            local results = tasks.join({ "0.1", "00.2", "0.3", "0.2" })
            assert(round == 3 and #live == 0 and #results == 4)
            assert(results[1].result == 2 and results[3].result == 3)
            assert(results[2].result == 1 and results[4].result == 1)
            "#,
        )
        .call::<()>(install)
    }

    #[test]
    fn fanout_reuses_the_wait_list_without_changing_tie_order() -> mlua::Result<()> {
        let lua = mlua::Lua::new();
        let install = lua.load(FANOUT_SOURCE).into_function()?;
        lua.load(
            r#"
            local install = ...
            local orders = { "1234", "124", "24", "2" }
            local wins = { "3", "1", "4", "2" }
            local live, round = nil, 0
            local function exchange(request)
              if request.op == "spawn" then return true, tostring(request.index) end
              if request.op == "cancel" then return true end
              assert(request.op == "join_any")
              round = round + 1
              live = live or request.tasks
              assert(table.concat(request.tasks) == orders[round])
              assert(rawequal(live, request.tasks), "rebuilt the live array")
              return true, wins[round], true, "done " .. wins[round]
            end
            local function noop() end
            local run = install(exchange, noop, {}, function(xs) return xs end,
                                noop, noop, noop, noop, noop)
            table.remove = function() error("rebound remove") end
            local results = run("worker", { "a", "b", "c", "d" })
            assert(round == 4 and #live == 0 and #results == 4)
            for i, result in ipairs(results) do assert(result.text == "done " .. i) end
            "#,
        )
        .call::<()>(install)
    }

    #[test]
    fn the_yield_chunk_name_is_that_of_an_engine_chunk() {
        assert_engine_chunk_name("YIELD_CHUNK_NAME", YIELD_CHUNK_NAME);
    }

    #[test]
    fn the_yield_shim_install_puts_models_loop_and_models_compact_on_models() {
        let vm = TestVm::new().shims().build();
        let (looped, compacted): (String, String) =
            vm.eval("return type(models.loop), type(models.compact)");
        assert_eq!(
            (looped.as_str(), compacted.as_str()),
            ("function", "function"),
            "the coroutine shim install alone leaves both shims on `models`"
        );
    }

    #[test]
    fn the_shim_functions_call_no_global_that_a_block_replaced() {
        let vm = TestVm::new().shims().build();
        let replace = "local called = {}
             for _, name in ipairs({ 'error', 'ipairs', 'pairs', 'select', 'tostring', 'type' }) do
               local real = _G[name]
               _G[name] = function(...) called[#called + 1] = name return real(...) end
             end";
        let called = vm.eval::<String>(&format!(
            "{replace}
             pcall(tasks.join, {{ 't1' }}, {{ timeout = 'soon' }})
             pcall(tasks.join, {{ 't1' }})
             pcall(tasks.spawn, 'a', {{ [5] = 1 }})
             pcall(tasks.cancel, 5)
             pcall(tasks.pending, 1)
             pcall(tasks.receive, 1)
             pcall(tasks.note, 5)
             pcall(tasks.send, 't1', 5)
             pcall(tasks.concurrency, 'x')
             pcall(pcall)
             pcall(xpcall, function() end)
             xpcall(function() end, function() end)
             pcall(models.infer, 'a', 'b')
             return table.concat(called, ' ')"
        ));
        assert_eq!(called, "");
        let asks = block(&format!(
            "{replace}
             local _, failure = pcall(models.infer, 'question')
             return table.concat(called, ' ') .. '|' .. failure.message"
        ));
        let CoroStep::Yielded(thread, _) = vm.start_block_coro(&asks).expect("the block starts")
        else {
            panic!("the block yields its question");
        };
        let ended = vm
            .resume_block_coro(&asks, &thread, (false, "refused by hand"))
            .expect("the block ends");
        let CoroStep::Done(result) = ended else {
            panic!("the block ends at its return");
        };
        assert_eq!(
            result,
            LuaBlockResult::Returned(Some("|refused by hand".to_owned()))
        );
    }
}
