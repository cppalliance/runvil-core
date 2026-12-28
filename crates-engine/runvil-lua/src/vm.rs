//! The per-section Lua VM: its construction, Engine injection, global and
//! shim installation, block coroutines, and state reads.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use mlua::thread::ThreadStatus;
use mlua::{Function, Lua, LuaOptions, MultiValue, StdLib, Table, Thread, Value};
use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::event_lifecycle;
use runvil_engine_types::model_checks::ModelChecks;
use runvil_engine_types::untrusted::GuardNonce;
use runvil_types::{
    Error, ErrorCode, ModelBinding, ModelBindings, ModelCatalog, PackId, ToolDescriptor, ToolId,
    place,
};
use serde_json::Value as Json;

use crate::bindings::{
    AdhocTools, OFFERS_POISONED, OfferMode, OfferTarget, OfferedTool, Offers, ToolBinding,
    ToolCallCounts, ToolSet,
};
use crate::coro::{StashedFailure, block_guard, install_shims, take_failure};
use crate::error::{self, Result, authored_at, prompt_file, set_call_line};
use crate::globals::{
    LiveSys, SYS_LIVE_POISONED, install_args, install_item, install_log, install_untrusted,
    seal_sys,
};
use crate::hardening::{CancelHook, harden, install_cancel_hook, set_global_function};
use crate::messages::{MessageList, install_messages};
use crate::models::{SELECTION_POISONED, install_models};
use crate::models_loop::LoopGeneration;
use crate::packs::{ADHOC_ID, is_adhoc};
use crate::program::{LuaProgram, ran_off_marker};
use crate::prose::ProseState;
use crate::protocol::{Answer, Request, Retained, YieldParse, render_envelope};
use crate::section::{
    Library, LibraryKey, LuaBlockResult, SectionRead, block_result, resolve_section_target,
};
use crate::tools::{install_tool_call_counts as install_tool_call_counts_impl, install_tools};
use crate::var::{guarded_var, var_to_json};
use crate::walk_budget::{DEFAULT_LUA_MEMORY_BYTES, HeapCeiling};

/// How many Lua values a new VM holds at once and then lets go of.
const HELD_AT_ONCE: usize = 64;

/// A `jump` the running chunk recorded: the target's section path, and the
/// prompt line of the author's `jump` call.
type Jump = (String, Option<NonZeroU32>);

/// The failure of a poisoned jump slot.
const JUMP_SLOT_POISONED: &str = "jump slot poisoned";

/// A section VM's stage before Engine injection: construction and the
/// run's limits.
#[derive(Debug)]
pub struct Uninjected;

/// A section VM's stage once Engine injection ran, holding the live `sys`
/// mirror injection builds from the sealed `sys`, and the selection that
/// holds the chain's current model.
#[derive(Debug)]
pub struct Injected {
    /// Live sealed `sys` JSON, mirrored for prose snapshots.
    sys_live: LiveSys,
    /// The current model: what `models.use` stored, starting on the chain's
    /// starting value.
    selection: Arc<Mutex<Option<ModelBinding>>>,
}

/// A refused Engine injection: the error, beside the uninjected VM it was
/// refused on, which the caller tears down at its own boundary.
#[derive(Debug)]
pub struct InjectFailure {
    vm: Box<SectionVm<Uninjected>>,
    error: Box<Error>,
}

impl InjectFailure {
    /// Why the injection failed.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn error(&self) -> &Error {
        &self.error
    }

    /// Tears the refused VM down under `section` and returns why the
    /// injection failed.
    #[must_use]
    pub fn teardown(self, emitter: &Emitter, section: &str) -> Error {
        self.vm.teardown(emitter, section);
        *self.error
    }
}

/// One step of a Lua block running on a coroutine.
#[derive(Debug)]
pub enum CoroStep {
    /// The coroutine suspended on a shim yield; the yielded values are
    /// the request table.
    Yielded(Thread, MultiValue),
    /// The coroutine ended without failing: the block ran off its end,
    /// executed a `return`, or jumped. A recorded jump wins over the
    /// chunk's own error.
    Done(LuaBlockResult),
}

/// One hardened, isolated Lua VM for a section's complete lifecycle.
#[derive(Debug)]
pub struct SectionVm<S = Injected> {
    lua: Lua,
    pub(crate) tool_set: Arc<ToolSet>,
    pub(crate) bound_models: Arc<ModelBindings>,
    pub(crate) model_catalog: Arc<ModelCatalog>,
    offers: Offers,
    jump_slot: Arc<Mutex<Option<Jump>>>,
    adhoc_handler_depth: Arc<AtomicU32>,
    loop_running: Arc<AtomicBool>,
    loop_generation: Arc<LoopGeneration>,
    library_load_depth: Arc<AtomicU32>,
    library_programs: Arc<Mutex<Vec<LuaProgram>>>,
    block_programs: Mutex<Vec<LuaProgram>>,
    adhoc_tools: AdhocTools,
    cancel_hook: CancelHook,
    messages: MessageList,
    state: S,
}

impl SectionVm<Uninjected> {
    /// Creates a hardened section VM.
    pub(crate) fn new(nonce: &GuardNonce, emitter: &Emitter, section: &str) -> Result<Self> {
        let lua = Lua::new_with(
            StdLib::STRING | StdLib::TABLE | StdLib::MATH | StdLib::UTF8,
            LuaOptions::default(),
        )
        .map_err(error::make_lua_error)?;
        #[cfg(any(test, feature = "test-support"))]
        crate::test_support::count_live_vm(&lua);
        lua.set_memory_limit(DEFAULT_LUA_MEMORY_BYTES)
            .map_err(error::make_lua_error)?;
        lua.set_app_data(HeapCeiling(DEFAULT_LUA_MEMORY_BYTES));
        let _held: [_; HELD_AT_ONCE] = std::array::from_fn(|_| lua.globals());
        let loop_running = Arc::new(AtomicBool::new(false));
        let messages = MessageList::new(Arc::clone(&loop_running));
        let mut vm = Self {
            lua,
            tool_set: Arc::new(ToolSet::default()),
            bound_models: Arc::new(ModelBindings::default()),
            model_catalog: Arc::new(ModelCatalog::empty()),
            offers: Offers::default(),
            jump_slot: Arc::new(Mutex::new(None)),
            adhoc_handler_depth: Arc::new(AtomicU32::new(0)),
            loop_running,
            loop_generation: Arc::new(LoopGeneration::default()),
            library_load_depth: Arc::new(AtomicU32::new(0)),
            library_programs: Arc::new(Mutex::new(Vec::new())),
            block_programs: Mutex::new(Vec::new()),
            adhoc_tools: AdhocTools::default(),
            cancel_hook: CancelHook::default(),
            messages,
            state: Uninjected,
        };
        if let Err(error) = harden(&vm.lua).and_then(|()| install_untrusted(&vm.lua, nonce)) {
            vm.teardown(emitter, section);
            return Err(error);
        }
        match install_cancel_hook(&vm.lua) {
            Ok(hook) => vm.cancel_hook = hook,
            Err(error) => {
                vm.teardown(emitter, section);
                return Err(error);
            }
        }
        Ok(vm)
    }

    /// Creates a section VM sharing the tool set and the model set of the
    /// prompt the chain runs.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the VM cannot be built or hardened.
    pub fn new_for_section(
        nonce: &GuardNonce,
        tools: &Arc<ToolSet>,
        models: &Arc<ModelBindings>,
        emitter: &Emitter,
        section: &str,
    ) -> Result<Self> {
        let mut vm = Self::new(nonce, emitter, section)?;
        vm.tool_set = Arc::clone(tools);
        vm.bound_models = Arc::clone(models);
        Ok(vm)
    }

    /// Attaches the caller's model catalog so `models.available` can list it.
    #[must_use]
    pub fn with_catalog(mut self, catalog: &Arc<ModelCatalog>) -> Self {
        self.model_catalog = Arc::clone(catalog);
        self
    }

    /// Shares the task's ordered model checks with selection and compaction.
    pub fn set_model_checks(&self, checks: ModelChecks) {
        self.lua.set_app_data(checks);
    }

    /// Records `file`, the name of the prompt this VM's chain runs, as the
    /// file its Lua failures are placed in; a VM given none places them
    /// in `prompt`.
    pub fn set_prompt_file(&self, file: &str) {
        crate::error::set_prompt_file(&self.lua, file);
    }

    /// Applies the run's Lua resource limits to this VM.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the underlying VM rejects the memory
    /// limit.
    pub fn apply_lua_limits(&self, memory_bytes: usize) -> Result<()> {
        self.lua
            .set_memory_limit(memory_bytes)
            .map_err(error::make_lua_error)?;
        self.lua.set_app_data(HeapCeiling(memory_bytes));
        Ok(())
    }

    /// Seeds this VM's `math.random` generator with `seed`, the two
    /// integers `math.randomseed` takes.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the VM rejects the seed.
    pub fn seed_random(&self, [n1, n2]: [i64; 2]) -> Result<()> {
        self.lua
            .globals()
            .get::<Table>("math")
            .and_then(|math| math.get::<Function>("randomseed"))
            .and_then(|randomseed| randomseed.call::<()>((n1, n2)))
            .map_err(error::make_lua_error)
    }

    /// Moves `sys` into the live metadata slot, installs Engine values and
    /// seeds `var` from an earlier VM. Both outcomes consume `sys`.
    ///
    /// # Errors
    /// Returns the [`InjectFailure`] holding the bridging failure if Engine
    /// values cannot be bridged, or holding an `Internal` failure if `args`,
    /// `sys`, or the `var` seed is not a JSON object.
    pub fn inject_values(
        self,
        args: &Json,
        sys: Json,
        initial_var: Option<&Json>,
        selection: &Arc<Mutex<Option<ModelBinding>>>,
    ) -> std::result::Result<SectionVm, InjectFailure> {
        let sys_live = Arc::new(Mutex::new(Arc::new(sys)));
        let installed = (|| -> Result<()> {
            let globals = self.lua.globals();
            install_args(&self.lua, args)?;
            let sys_table = seal_sys(&self.lua, &sys_live)?;
            globals
                .raw_set("sys", sys_table)
                .map_err(error::make_lua_error)?;
            let var = guarded_var(&self.lua, initial_var)?;
            globals.raw_set("var", var).map_err(error::make_lua_error)?;
            install_tools(
                &self.lua,
                &globals,
                &self.tool_set,
                &self.offers,
                &self.adhoc_tools,
                &self.messages,
            )?;
            install_models(
                &self.lua,
                &globals,
                &self.bound_models,
                &self.model_catalog,
                selection,
                &sys_live,
            )?;
            install_messages(&self.lua, &self.messages)
        })();
        if let Err(error) = installed {
            return Err(InjectFailure {
                vm: Box::new(self),
                error: Box::new(error),
            });
        }
        let SectionVm {
            lua,
            tool_set,
            bound_models,
            model_catalog,
            offers,
            jump_slot,
            adhoc_handler_depth,
            loop_running,
            loop_generation,
            library_load_depth,
            library_programs,
            block_programs,
            adhoc_tools,
            cancel_hook,
            messages,
            state: Uninjected,
        } = self;
        Ok(SectionVm {
            lua,
            tool_set,
            bound_models,
            model_catalog,
            offers,
            jump_slot,
            adhoc_handler_depth,
            loop_running,
            loop_generation,
            library_load_depth,
            library_programs,
            block_programs,
            adhoc_tools,
            cancel_hook,
            messages,
            state: Injected {
                sys_live,
                selection: Arc::clone(selection),
            },
        })
    }

    /// Borrows the inner Lua state before injection, for the test that
    /// shows construction already installs `untrusted`.
    #[cfg(test)]
    pub(crate) fn uninjected_lua(&self) -> &Lua {
        &self.lua
    }
}

impl<S> SectionVm<S> {
    /// Installs the run's cancel flag on this VM's instruction hook: every
    /// block coroutine the VM starts polls it, and a set flag aborts the
    /// running chunk as a `Canceled` failure. A VM without one is never
    /// canceled. The first install wins.
    pub fn set_cancel(&self, cancel: runvil_engine_types::cancel::CancelHandle) {
        self.cancel_hook.set_cancel(cancel);
    }

    /// The section's offers: what `tools.offer` and `tools.offer_dynamic`
    /// recorded.
    #[cfg(test)]
    pub(crate) fn offers(&self) -> &Offers {
        &self.offers
    }

    /// The adhoc tools `tools.adhoc` defined on this VM.
    #[must_use]
    pub fn adhoc_tools(&self) -> &AdhocTools {
        &self.adhoc_tools
    }

    /// The section's one conversation, which the `messages` global holds
    /// from Engine injection until the VM drops.
    #[must_use]
    pub fn messages(&self) -> &MessageList {
        &self.messages
    }

    /// Destroys this section VM at an explicit observed lifecycle boundary.
    ///
    /// The emitter is borrowed only for this synchronous call.
    pub fn teardown(self, emitter: &Emitter, section: &str) {
        emitter.report(section, event_lifecycle::LUA_TEARDOWN_STARTED);
        drop(self);
        emitter.report(section, event_lifecycle::LUA_TEARDOWN_SUCCEEDED);
    }
}

impl SectionVm {
    /// Borrows the inner Lua state, for the section setup's installer of
    /// the Pack preludes and the driver's yield parsing and answer
    /// rendering.
    #[must_use]
    pub fn lua(&self) -> &Lua {
        &self.lua
    }

    /// The prompt line of the author's call the running block last yielded
    /// on, which holds while the block is suspended on that yield: `None`
    /// before the block's first yield, or when that yield found no author
    /// frame running.
    #[must_use]
    pub fn call_line(&self) -> Option<NonZeroU32> {
        crate::error::call_line(&self.lua)
    }

    /// Installs `log`, `json`, and `markdown` as persistent globals for the
    /// section's whole lifecycle.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the globals cannot be installed.
    pub fn install_engine_globals(
        &self,
        emitter: &Emitter,
        section: impl Into<Arc<str>>,
    ) -> Result<()> {
        install_log(&self.lua, emitter, section.into())?;
        crate::json::install(&self.lua)?;
        crate::markdown::install(&self.lua)
    }

    /// Installs `call`, `jump`, and the `prompt` reads (`prompt.section`
    /// and `prompt.section_or`) as persistent globals for the section's
    /// whole lifecycle.
    #[cfg(test)]
    pub(crate) fn install_test_control_globals<E, R>(&self, call_callback: E, read: R) -> Result<()>
    where
        E: Fn(Value, Value, Json) -> std::result::Result<String, Error> + Send + 'static,
        R: Fn(String, Option<LibraryKey>) -> std::result::Result<SectionRead, Error>
            + Send
            + Sync
            + 'static,
    {
        let globals = self.lua.globals();
        let call_fn = self
            .lua
            .create_function(move |lua, (target, args): (Value, Value)| {
                let var = var_to_json(lua).map_err(mlua::Error::external)?;
                call_callback(target, args, var).map_err(mlua::Error::external)
            })
            .map_err(error::make_lua_error)?;
        set_global_function(&self.lua, "call", &call_fn).map_err(error::make_lua_error)?;
        self.install_jump_global()?;
        crate::markdown::install_prompt_reads(&self.lua, &globals, read)
    }

    /// Installs the control surface: `jump` and the `prompt` reads as Rust
    /// callbacks (none suspends).
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if any global cannot be installed.
    pub fn install_control_globals<R, E>(&self, read: R) -> Result<()>
    where
        R: Fn(String, Option<LibraryKey>) -> std::result::Result<SectionRead, E>
            + Send
            + Sync
            + 'static,
        E: std::error::Error + Send + Sync + 'static,
    {
        self.install_jump_global()?;
        crate::markdown::install_prompt_reads(&self.lua, &self.lua.globals(), read)
    }

    /// Installs the coroutine yield shims.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the shim install fails.
    pub fn install_coro_shims(&mut self, max_tool_iterations: usize) -> Result<()> {
        install_shims(
            &self.lua,
            max_tool_iterations,
            &self.state.selection,
            &self.adhoc_handler_depth,
            &self.loop_running,
            &self.loop_generation,
            &self.cancel_hook,
        )
    }

    /// Returns the active `models.loop` call's generation when a loop is
    /// currently running on this VM, or `None` outside `models.loop`.
    #[must_use]
    pub fn active_loop_generation(&self) -> Option<u64> {
        self.loop_generation.active_generation()
    }

    /// Installs Runvil's `require` as a persistent global.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the loader cannot install.
    pub fn install_require<R, L, E, P>(
        &self,
        resolver: R,
        loader: L,
        render: P,
        emitter: &Emitter,
        section: impl Into<Arc<str>>,
    ) -> Result<()>
    where
        R: Fn(String) -> std::result::Result<(LibraryKey, String), E> + Send + Sync + 'static,
        L: Fn(&LibraryKey) -> std::result::Result<Library, E> + Send + Sync + 'static,
        E: std::error::Error + Send + Sync + 'static,
        P: Fn(&str, Option<NonZeroU32>, ProseState<'_>) -> mlua::Result<String>
            + Send
            + Sync
            + 'static,
    {
        crate::require::install(
            &self.lua,
            resolver,
            loader,
            render,
            emitter,
            section.into(),
            &self.library_load_depth,
            &self.state.sys_live,
            &self.library_programs,
        )
    }

    fn install_jump_global(&self) -> Result<()> {
        let jump_slot = Arc::clone(&self.jump_slot);
        let adhoc_handler_depth = Arc::clone(&self.adhoc_handler_depth);
        let library_load_depth = Arc::clone(&self.library_load_depth);
        let jump_fn = self
            .lua
            .create_function(move |lua, target: Value| -> mlua::Result<()> {
                if adhoc_handler_depth.load(Ordering::Relaxed) > 0 {
                    return Err(mlua::Error::external(
                        "jump is unavailable inside an adhoc tool handler: return a value from \
                         the handler and call jump from the block after the tool call returns",
                    ));
                }
                if library_load_depth.load(Ordering::Relaxed) > 0 {
                    return Err(mlua::Error::external(
                        "jump is unavailable while a library loads: return a value from the \
                         library and call jump from the section after require returns",
                    ));
                }
                let path = resolve_section_target(target)?;
                let line = error::author_line(lua);
                let mut slot = jump_slot.lock().map_err(|_| {
                    mlua::Error::external(error::make_internal_error(JUMP_SLOT_POISONED))
                })?;
                *slot = Some((path, line));
                Err(mlua::Error::external("jump transfer"))
            })
            .map_err(error::make_lua_error)?;
        set_global_function(&self.lua, "jump", &jump_fn).map_err(error::make_lua_error)
    }

    /// Returns the task's ordered model checks installed on this VM.
    #[must_use]
    pub fn model_checks(&self) -> ModelChecks {
        crate::models::model_checks(&self.lua)
    }

    /// Publishes the selected model on the first tool call. An unresolved
    /// role reads as Lua nil. Earlier prose snapshots keep their values.
    ///
    /// # Errors
    /// Returns an `Internal` failure if the live slot is poisoned.
    pub fn install_sys_model(&self, model: Option<&str>) -> Result<()> {
        let mut live = self
            .state
            .sys_live
            .lock()
            .map_err(|_| error::make_internal_error(SYS_LIVE_POISONED))?;
        Arc::make_mut(&mut live)["model"] = Json::from(model);
        Ok(())
    }

    /// Installs the pending Markdown buffer as this VM's fresh read-only
    /// lazy `prose` global, replacing any previous pair's render.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the read cannot be built or the `_G` guard
    /// cannot record it.
    pub fn install_lazy_prose<F>(&self, render: F) -> Result<()>
    where
        F: Fn(ProseState<'_>) -> mlua::Result<String> + Send + Sync + 'static,
    {
        crate::prose::swap(&self.lua, &self.state.sys_live, render).map(drop)
    }

    /// Takes any recorded jump: its target and the prompt line of the
    /// `jump` call, propagating a poisoned jump-slot lock.
    pub(crate) fn take_jump(&self) -> Result<Option<Jump>> {
        let mut slot = self
            .jump_slot
            .lock()
            .map_err(|_| error::make_internal_error(JUMP_SLOT_POISONED))?;
        Ok(slot.take())
    }

    /// Starts one Lua block as a coroutine on this VM and resumes it to its
    /// first yield or its end.
    ///
    /// # Errors
    /// Returns an `Internal` failure if the jump slot is poisoned, or a
    /// `LuaRuntime` failure if the program cannot load, the shim install
    /// never ran on this VM, or the thread cannot be created or hooked; a
    /// block failure returns the mapped runtime error.
    pub fn start_block_coro(&self, program: &LuaProgram) -> Result<CoroStep> {
        error::catch_lua_panic(|| {
            let _ = self.take_jump()?;
            set_call_line(&self.lua, None);
            {
                let mut started = self.block_programs.lock().map_err(|_| {
                    error::make_internal_error("started section block programs were poisoned")
                })?;
                if !started
                    .iter()
                    .any(|existing| existing.source_line() == program.source_line())
                {
                    started.push(program.clone());
                }
            }
            let function = program.load(&self.lua)?;
            let guard = block_guard(&self.lua)?;
            let thread = self
                .lua
                .create_thread(guard)
                .map_err(error::make_lua_error)?;
            self.cancel_hook.install_on_thread(&thread)?;
            let result = thread.resume::<MultiValue>((function, ran_off_marker()));
            match self.step_block_coro(program, thread, result)? {
                Ok(step) => Ok(step),
                Err(error) => {
                    let stashed = take_failure(&self.lua)?;
                    let mapped =
                        self.map_chunk_failure(program, &stashed.restore_traceback(&error));
                    Err(kept_failure(stashed, mapped))
                }
            }
        })
    }

    /// Resumes a suspended block coroutine with the driver's answer values.
    ///
    /// # Errors
    /// Same contract as [`start_block_coro`](Self::start_block_coro).
    #[cfg(any(test, feature = "test-support"))]
    pub fn resume_block_coro(
        &self,
        program: &LuaProgram,
        thread: &Thread,
        args: impl mlua::IntoLuaMulti,
    ) -> Result<CoroStep> {
        error::catch_lua_panic(|| {
            let result = thread.resume::<MultiValue>(args);
            match self.step_block_coro(program, thread.clone(), result)? {
                Ok(step) => Ok(step),
                Err(error) => {
                    let stashed = take_failure(&self.lua)?;
                    let mapped =
                        self.map_chunk_failure(program, &stashed.restore_traceback(&error));
                    Err(kept_failure(stashed, mapped))
                }
            }
        })
    }

    /// Validates a suspended block coroutine's yielded values into the
    /// boundary outcome.
    #[must_use]
    pub fn request_from_yield(&self, values: &MultiValue) -> YieldParse {
        Request::from_yield(&self.lua, values.iter().next().unwrap_or(&Value::Nil))
    }

    /// Resumes a suspended block coroutine with the driver's answer.
    ///
    /// # Errors
    /// Same contract as [`start_block_coro`](Self::start_block_coro), plus
    /// a `LuaRuntime` failure if the envelope cannot be rendered on this VM.
    pub fn resume_block_coro_answer(
        &self,
        program: &LuaProgram,
        thread: &Thread,
        answer: std::result::Result<Answer, Error>,
    ) -> Result<CoroStep> {
        error::catch_lua_panic(|| {
            let (envelope, retained) =
                render_envelope(&self.lua, answer).map_err(error::make_lua_error)?;
            let result = thread.resume::<MultiValue>(envelope);
            match self.step_block_coro(program, thread.clone(), result)? {
                Ok(step) => Ok(step),
                Err(error) => Err(self.answered_block_failure(program, &error, retained)),
            }
        })
    }

    fn step_block_coro(
        &self,
        program: &LuaProgram,
        thread: Thread,
        result: mlua::Result<MultiValue>,
    ) -> Result<std::result::Result<CoroStep, mlua::Error>> {
        match result {
            Ok(values) if thread.status() == ThreadStatus::Resumable => {
                Ok(Ok(CoroStep::Yielded(thread, values)))
            }
            result => {
                if let Some((path, line)) = self.take_jump()? {
                    return Ok(Ok(CoroStep::Done(LuaBlockResult::Jump(path, line))));
                }
                match result {
                    Ok(returned) => match block_result(returned) {
                        Ok(done) => Ok(Ok(CoroStep::Done(done))),
                        Err(error) => Err(authored_at(
                            error,
                            &prompt_file(&self.lua),
                            Some(program.source_line()),
                            None,
                        )),
                    },
                    Err(error) => Ok(Err(error)),
                }
            }
        }
    }

    fn answered_block_failure(
        &self,
        program: &LuaProgram,
        error: &mlua::Error,
        retained: Option<Retained>,
    ) -> Error {
        let stashed = match take_failure(&self.lua) {
            Ok(stashed) => stashed,
            Err(failure) => return failure,
        };
        let mapped = self.map_chunk_failure(program, &stashed.restore_traceback(error));
        if !is_fatal(&mapped)
            && let Some(retained) = retained
            && stashed.raised_table_is(&retained.table)
        {
            return placed_like(retained.error, &mapped);
        }
        kept_failure(stashed, mapped)
    }

    /// Maps one chunk's Lua failure to its typed outcome.
    pub(crate) fn map_chunk_failure(&self, program: &LuaProgram, error: &mlua::Error) -> Error {
        if self.cancel_hook.is_canceled() {
            return Error::canceled();
        }
        let Ok(blocks) = self.block_programs.lock() else {
            return error::make_internal_error("started section block programs were poisoned");
        };
        let Ok(libraries) = self.library_programs.lock() else {
            return error::make_internal_error("require's loaded library programs were poisoned");
        };
        program.map_runtime_error_among(error, &[&blocks, &libraries], &prompt_file(&self.lua))
    }

    /// Returns the current `var` table as JSON, read from the hidden data
    /// table behind the guarded proxy.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the author reassigned the `var`
    /// global, or if `var` cannot be represented as JSON.
    pub fn var(&self) -> Result<Json> {
        var_to_json(&self.lua)
    }

    /// Installs `item`, a spawned task chain's item seed, on the `_G` guard
    /// as a read-only JSON view (or scalar Lua value).
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure if the value cannot convert or the
    /// guard slot cannot be set.
    pub fn install_item(&self, item: &Json) -> Result<()> {
        install_item(&self.lua, item)
    }

    /// Installs `tools.stats`, the read-only Lua view of a fresh
    /// [`ToolCallCounts`] seeded with `ids`.
    ///
    /// # Errors
    /// Returns a `LuaRuntime` failure when installing `tools.stats` fails.
    pub fn install_tool_call_counts<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a ToolId>,
    ) -> Result<ToolCallCounts> {
        install_tool_call_counts_impl(&self.lua, &self.tool_set, &self.adhoc_tools, ids)
    }

    /// Returns the binding the section's frozen sets hold under
    /// `wire_name`, with the set that holds it, or `None` when the section
    /// has not frozen its sets or neither set holds that name.
    #[must_use]
    pub fn rendered_target(&self, wire_name: &str) -> Option<(ToolBinding, OfferMode)> {
        self.messages.rendered_target(wire_name)
    }

    /// Returns the section's current model.
    ///
    /// # Errors
    /// Returns an `Internal` failure if the selection's mutex is poisoned.
    pub fn current_model(&self) -> Result<Option<ModelBinding>> {
        self.state
            .selection
            .lock()
            .map(|selection| selection.clone())
            .map_err(|_| error::make_internal_error(SELECTION_POISONED))
    }

    /// Reads the tools the section's static offers name without mutating the
    /// offers.
    ///
    /// # Errors
    /// Returns an `Internal` failure if the offers' mutex or the adhoc
    /// tools are poisoned, or an offered id names no tool.
    pub fn current_static_set(&self) -> Result<Vec<OfferedTool>> {
        let mut tools: Vec<OfferedTool> = Vec::new();
        for tool in self.expanded(OfferMode::Static)? {
            if !tools.iter().any(|held| held.id() == tool.id()) {
                tools.push(tool);
            }
        }
        Ok(tools)
    }

    /// Reads the tools the section's dynamic offers name without mutating
    /// the offers.
    ///
    /// # Errors
    /// Returns an `Internal` failure if the offers' mutex or the adhoc
    /// tools are poisoned, or an offered id names no tool.
    pub fn current_dynamic_set(&self, static_tools: &[OfferedTool]) -> Result<Vec<OfferedTool>> {
        let mut tools: Vec<OfferedTool> = Vec::new();
        for tool in self.expanded(OfferMode::Dynamic)? {
            let held = static_tools
                .iter()
                .chain(&tools)
                .any(|held| held.id() == tool.id());
            if !held {
                tools.push(tool);
            }
        }
        Ok(tools)
    }

    /// Reads the catalog Packs the section's offers name without mutating
    /// the offers: each Pack once, in the order the section first
    /// offered one of its tools, into either set, without cloning `ToolDescriptor`
    /// schemas or `AdhocTools` bindings.
    ///
    /// # Errors
    /// Returns an `Internal` failure if the offers' mutex or the adhoc
    /// tools are poisoned, or an offered id names no tool.
    pub fn current_catalog_packs(&self) -> Result<Vec<PackId>> {
        let offers = self
            .offers
            .lock()
            .map_err(|_| error::make_internal_error(OFFERS_POISONED))?;
        let mut packs: Vec<PackId> = Vec::new();
        for (target, _) in offers.iter() {
            match target {
                OfferTarget::Tool(id) => {
                    if ADHOC_ID.contains(id) {
                        if !self.adhoc_tools.contains_id(id)? {
                            return Err(error::make_internal_error(format!(
                                "offered tool {id} names no tool"
                            )));
                        }
                    } else {
                        if self.tool_set.catalog().get(id).is_none() {
                            return Err(error::make_internal_error(format!(
                                "offered tool {id} names no tool"
                            )));
                        }
                        if !packs.iter().any(|pack| pack.contains(id)) {
                            packs.push(id.pack());
                        }
                    }
                }
                OfferTarget::Pack(pack) if is_adhoc(pack) => {
                    self.adhoc_tools.check_live()?;
                }
                OfferTarget::Pack(pack) => {
                    if self
                        .tool_set
                        .catalog()
                        .tools()
                        .iter()
                        .any(|(id, _)| pack.contains(id))
                        && !packs.contains(pack)
                    {
                        packs.push(pack.clone());
                    }
                }
            }
        }
        Ok(packs)
    }

    /// Every tool offered in this mode, in call order, with repeats.
    fn expanded(&self, mode: OfferMode) -> Result<Vec<OfferedTool>> {
        let offers = self
            .offers
            .lock()
            .map_err(|_| error::make_internal_error(OFFERS_POISONED))?;
        let mut tools = Vec::with_capacity(offers.len());
        let held = offers.iter().filter(|(_, offer_mode)| *offer_mode == mode);
        for (target, _) in held {
            match target {
                OfferTarget::Tool(id) => {
                    let tool = if ADHOC_ID.contains(id) {
                        self.adhoc_tools.by_id(id)?.map(OfferedTool::Adhoc)
                    } else {
                        self.tool_set
                            .catalog()
                            .get(id)
                            .map(|info| OfferedTool::Catalog(id.clone(), Arc::clone(info)))
                    };
                    tools.push(tool.ok_or_else(|| {
                        error::make_internal_error(format!("offered tool {id} names no tool"))
                    })?);
                }
                OfferTarget::Pack(pack) if is_adhoc(pack) => {
                    tools.extend(
                        self.adhoc_tools
                            .bindings()?
                            .into_iter()
                            .map(OfferedTool::Adhoc),
                    );
                }
                OfferTarget::Pack(pack) => {
                    let mut entries: Vec<&(ToolId, Arc<ToolDescriptor>)> = self
                        .tool_set
                        .catalog()
                        .tools()
                        .iter()
                        .filter(|(id, _)| pack.contains(id))
                        .collect();
                    entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
                    tools.extend(
                        entries
                            .into_iter()
                            .map(|(id, info)| OfferedTool::Catalog(id.clone(), Arc::clone(info))),
                    );
                }
            }
        }
        Ok(tools)
    }
}

/// Whether `mapped` is a cancellation or an exhausted Engine quota.
fn is_fatal(mapped: &Error) -> bool {
    matches!(mapped.code, ErrorCode::Canceled | ErrorCode::LuaQuota)
}

/// The failure a block keeps, given what the guard `stashed` and the
/// failure `mapped` to its prompt line.
fn kept_failure(stashed: StashedFailure, mapped: Error) -> Error {
    if is_fatal(&mapped) {
        return mapped;
    }
    match stashed.raised {
        Some(raised)
            if raised.code != ErrorCode::LuaRuntime
                || (raised.at.is_some() && raised.at != mapped.at) =>
        {
            placed_like(raised, &mapped)
        }
        _ => mapped,
    }
}

/// `error` placed on the prompt line `mapped` was located on, when the
/// mapping found one.
fn placed_like(error: Error, mapped: &Error) -> Error {
    match &mapped.at {
        Some(at) if mapped.code != ErrorCode::Internal => {
            place(error, &at.file, Some(at.start_line))
        }
        _ => error,
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the VM's own locks as Lua callbacks take them: a poisoned
    //! lock raises the internal failure, which no author `pcall` mistakes for
    //! a Lua error.

    use std::sync::{Arc, Mutex};

    use crate::test_vm::{TestVm, offer_set};

    #[test]
    fn injection_keeps_the_supplied_section_id_buffer() {
        let sys = serde_json::json!({"id": "0.1234567890.42", "taskid": "0.7"});
        let before = sys["id"].as_str().expect("entry id").as_ptr();
        let vm = super::SectionVm::new(
            &crate::test_vm::test_nonce(),
            &crate::tests::recording::null_emitter(),
            "Draft",
        )
        .expect("section VM")
        .inject_values(
            &serde_json::json!({}),
            sys,
            None,
            &Arc::new(Mutex::new(None)),
        )
        .expect("inject sys");
        let live = vm.state.sys_live.lock().expect("live sys");
        assert_eq!(live["id"].as_str().expect("entry id").as_ptr(), before);
        assert_eq!(live["taskid"], "0.7");
    }

    #[test]
    fn first_model_install_keeps_the_unique_sys_id_buffer() {
        let sys = serde_json::json!({"id": "0.1234567890.42", "section_name": "Draft"});
        let vm = TestVm::new().sys(&sys).build();
        let before = {
            let live = vm.state.sys_live.lock().expect("live sys");
            assert_eq!(Arc::strong_count(&live), 1);
            live["id"].as_str().expect("entry id").as_ptr()
        };
        vm.install_sys_model(Some("worker")).expect("first model");
        let live = vm.state.sys_live.lock().expect("live sys");
        assert_eq!(live["model"], "worker");
        assert_eq!(live["id"].as_str().expect("entry id").as_ptr(), before);
    }

    #[test]
    fn first_model_install_exposes_nil_for_an_unresolved_role_and_preserves_a_snapshot() {
        let sys = serde_json::json!({"id": "0.7", "index": 3});
        let vm = TestVm::new().sys(&sys).build();
        let snapshot = Arc::clone(&vm.state.sys_live.lock().expect("live sys"));
        assert!(vm.eval::<bool>("return not pcall(function() return sys.model end)"));
        vm.install_sys_model(None).expect("unresolved role");
        assert!(vm.eval::<bool>("return sys.model == nil and sys.id == '0.7' and sys.index == 3"));
        assert_eq!(*snapshot, sys);
    }

    /// Poisons `lock` by panicking on another thread while holding it.
    fn poison<T: Send + 'static>(lock: &Arc<Mutex<T>>) {
        let held = Arc::clone(lock);
        let _ = std::thread::spawn(move || {
            let _guard = held.lock().expect("unpoisoned");
            panic!("poison the lock");
        })
        .join();
    }

    #[test]
    fn a_poisoned_jump_slot_raises_the_internal_failure_inside_lua() {
        let vm = TestVm::new().shims().build();
        poison(&vm.jump_slot);
        let kind: String = vm.eval(
            "local ok, err = pcall(jump, '../Next')\n\
         assert(not ok, 'jump must raise')\n\
         return tostring(err.kind)",
        );
        assert_eq!(kind, "internal");
    }

    #[test]
    fn a_poisoned_offers_lock_raises_the_internal_failure_inside_lua() {
        let vm = TestVm::new().tools(offer_set()).shims().build();
        poison(vm.offers());
        let kind: String = vm.eval(
            "local ok, err = pcall(tools.offer, 'web/search')\n\
         assert(not ok, 'the offer must raise')\n\
         return tostring(err.kind)",
        );
        assert_eq!(kind, "internal");
    }
}
