//! Owns one prompt section's isolated, hardened, deterministic Lua VM from
//! construction through injection, global and shim installation, block
//! coroutine execution, state reads, and explicit teardown.
//!
//! Reach for [`SectionVm`] (alongside its [`Uninjected`] and [`Injected`]
//! typestates, [`InjectFailure`], and [`CoroStep`]) when driving a section's
//! Lua blocks from an executor or VM test. Pick `crate::LuaProgram` to compile
//! chunks without creating a VM, `crate::protocol` for the typed yield/resume
//! contract, `crate::globals` for the `_G` guard and [`crate::RESERVED_NAMES`],
//! `crate::prose` for lazy `prose` rendering state, and the scheduler outside
//! `runvil-lua` for run state, tool dispatch, and store I/O.
//!
//! ## Lifecycle: Automatic Behavior vs Caller Duties
//!
//! - **Automatic:** [`SectionVm::new_for_section`] loads only `string`,
//!   `table`, `math`, and `utf8`, sets the 64 MiB default heap limit
//!   (`DEFAULT_LUA_MEMORY_BYTES`), hardens the sandbox (stripping unsafe base
//!   globals, installing the `_G` guard, deterministic iteration, stdlib
//!   replacements, and the error metatable), installs `untrusted`, and attaches
//!   an every-10,000-instruction cancel hook on the main state.
//!   [`SectionVm::start_block_coro`] attaches that same cancel hook to each
//!   block coroutine, converts Rust panics into `ErrorCode::Internal`, and maps
//!   chunk failures onto prompt lines.
//! - **Caller duties:** Build a `SectionVm<Uninjected>`, apply optional setup
//!   ([`SectionVm::set_prompt_file`], [`SectionVm::apply_lua_limits`],
//!   [`SectionVm::seed_random`], and [`SectionVm::set_cancel`]), then call
//!   [`SectionVm::inject_values`] to reach `SectionVm<Injected>`. Next install
//!   [`SectionVm::install_engine_globals`],
//!   [`SectionVm::install_control_globals`],
//!   [`SectionVm::install_coro_shims`], Pack preludes
//!   (`crate::install_preludes`, if used), and [`SectionVm::install_require`]
//!   (after control globals and shims so library environments inherit `prompt`,
//!   `call`, and `tasks`). Call [`SectionVm::install_lazy_prose`] before each
//!   block that renders `prose`, drive blocks with
//!   [`SectionVm::start_block_coro`], [`SectionVm::request_from_yield`], and
//!   [`SectionVm::resume_block_coro_answer`], and finish with
//!   [`SectionVm::teardown`] (or [`InjectFailure::teardown`] if injection
//!   fails).

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use mlua::thread::ThreadStatus;
use mlua::{Function, Lua, LuaOptions, MultiValue, StdLib, Table, Thread, Value};
use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::event_lifecycle;
use runvil_engine_types::untrusted::GuardNonce;
use runvil_types::{Error, ErrorCode, ModelBinding, PackId, ToolDescriptor, ToolId, place};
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
use crate::models::{ModelReads, SELECTION_POISONED, install_models};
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

/// Typestate marker for a [`SectionVm`] between construction and
/// [`SectionVm::inject_values`].
///
/// While in this stage, the caller configures the prompt file name, heap
/// limits, RNG seed, and cancellation. Methods that
/// install Engine globals or run block coroutines require
/// `SectionVm<`[`Injected`]`>` instead so missing injection is caught at
/// compile time.
#[derive(Debug)]
pub struct Uninjected;

/// Typestate marker for a [`SectionVm`] after [`SectionVm::inject_values`]
/// succeeds.
///
/// Holds the shared live `sys` JSON slot (updated copy-on-write by
/// [`SectionVm::install_sys_model`] and, once `"model"` exists, by `models.use`,
/// and snapshotted by lazy `prose` reads) and the chain's shared current-model
/// selection slot (read by [`SectionVm::current_model`] and updated by
/// `models.use` and `tasks.fanout`). This is the default type parameter of
/// [`SectionVm`].
#[derive(Debug)]
pub struct Injected {
    /// Live sealed `sys` JSON, updated by [`SectionVm::install_sys_model`] and
    /// `models.use` (once `"model"` exists), and mirrored for prose snapshots.
    sys_live: LiveSys,
    /// The current model: what `models.use` or `tasks.fanout` stored, starting
    /// on the chain's starting value.
    selection: Arc<Mutex<Option<ModelBinding>>>,
}

/// Refused [`SectionVm::inject_values`] outcome bundling the uninjected VM
/// with the error that stopped injection.
///
/// Unlike [`SectionVm::new_for_section`], which tears the VM down before
/// returning an error, injection returns this wrapper so the caller chooses
/// when to emit teardown events via [`InjectFailure::teardown`] and recover the
/// underlying [`Error`].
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

    /// Destroys the refused uninjected VM under `section` and returns the
    /// [`Error`] that caused [`SectionVm::inject_values`] to fail.
    ///
    /// Emits `event_lifecycle::LUA_TEARDOWN_STARTED`, drops the VM while
    /// borrowing `emitter` only for this synchronous call, and then emits
    /// `event_lifecycle::LUA_TEARDOWN_SUCCEEDED`.
    #[must_use]
    pub fn teardown(self, emitter: &Emitter, section: &str) -> Error {
        self.vm.teardown(emitter, section);
        *self.error
    }
}

/// Outcome of starting or resuming a section block coroutine.
///
/// Returned by [`SectionVm::start_block_coro`],
/// [`SectionVm::resume_block_coro_answer`], and (in tests or with
/// `test-support`) `SectionVm::resume_block_coro`. Branch on `Yielded` to
/// validate and dispatch a suspending request, or on `Done` when the block
/// exited with a [`LuaBlockResult`] (normal exit or recorded `jump`).
#[derive(Debug)]
pub enum CoroStep {
    /// The coroutine suspended on a yield before finishing.
    ///
    /// Pass the returned [`Thread`] back into the next resume call, and
    /// validate the raw [`MultiValue`] with [`SectionVm::request_from_yield`]
    /// before mutating any scheduler state.
    Yielded(Thread, MultiValue),
    /// The coroutine exited with a [`LuaBlockResult`]: it ran off its end,
    /// executed a top-level `return`, or recorded a `jump`.
    ///
    /// A recorded `jump` takes precedence over both the thread's return value
    /// and any chunk error because `jump` unwinds by raising `"jump transfer"`.
    Done(LuaBlockResult),
}

/// One hardened, isolated, deterministic Lua VM for a single prompt section's
/// lifecycle.
///
/// Parameterized by its injection stage: [`Uninjected`] after
/// [`SectionVm::new_for_section`], transitioning to [`Injected`] (the default)
/// on [`SectionVm::inject_values`]. One instance owns the underlying [`Lua`]
/// state together with the section's shared tool set, tool offers,
/// adhoc tool registry, conversation [`MessageList`],
/// cancel hook, jump slot, and started block/library programs (retained for
/// traceback line mapping).
///
/// Reach for [`SectionVm::new_for_section`] to build a VM for execution; pick
/// `crate::LuaProgram` when compiling chunks without running them. Prefer
/// [`SectionVm::teardown`] over dropping directly so teardown lifecycle events
/// are emitted.
#[derive(Debug)]
pub struct SectionVm<S = Injected> {
    lua: Lua,
    pub(crate) tool_set: Arc<ToolSet>,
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
        lua.set_app_data(ModelReads::default());
        let _held: [_; HELD_AT_ONCE] = std::array::from_fn(|_| lua.globals());
        let loop_running = Arc::new(AtomicBool::new(false));
        let messages = MessageList::new(Arc::clone(&loop_running));
        let mut vm = Self {
            lua,
            tool_set: Arc::new(ToolSet::default()),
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

    /// Creates a hardened, uninjected section VM sharing the prompt's `tools`.
    ///
    /// Automatically loads only `string`, `table`, `math`, and `utf8`, sets the
    /// 64 MiB default heap limit (`DEFAULT_LUA_MEMORY_BYTES`), strips unsafe base
    /// globals, installs the `_G` guard, deterministic iteration, stdlib
    /// replacements, the error metatable, and `untrusted` bound to `nonce`, and
    /// attaches the every-10,000-instruction cancellation hook on the main
    /// state. On failure after the VM is allocated (during hardening,
    /// `untrusted` install, or cancel-hook install), the VM is torn down
    /// automatically under `section` through `emitter` before returning the
    /// error.
    ///
    /// # Errors
    /// Returns an `ErrorCode::LuaRuntime` failure if the Lua state cannot be
    /// created, memory-limited, hardened, given `untrusted`, or hooked for
    /// cancellation.
    pub fn new_for_section(
        nonce: &GuardNonce,
        tools: &Arc<ToolSet>,
        emitter: &Emitter,
        section: &str,
    ) -> Result<Self> {
        let mut vm = Self::new(nonce, emitter, section)?;
        vm.tool_set = Arc::clone(tools);
        Ok(vm)
    }

    /// Records `file` as the prompt file name where this VM's Lua failures are
    /// placed.
    ///
    /// A VM never passed a file name places failures in `"prompt"`.
    pub fn set_prompt_file(&self, file: &str) {
        crate::error::set_prompt_file(&self.lua, file);
    }

    /// Sets the VM's Lua heap limit to `memory_bytes` and updates the stored
    /// `HeapCeiling` so `WalkBudget` conversions scale with the same ceiling.
    ///
    /// Replaces the 64 MiB default installed at construction. If the underlying
    /// VM rejects the limit, the stored `HeapCeiling` stays unchanged.
    ///
    /// # Errors
    /// Returns an `ErrorCode::LuaRuntime` failure if the underlying Lua state
    /// rejects `memory_bytes`.
    pub fn apply_lua_limits(&self, memory_bytes: usize) -> Result<()> {
        self.lua
            .set_memory_limit(memory_bytes)
            .map_err(error::make_lua_error)?;
        self.lua.set_app_data(HeapCeiling(memory_bytes));
        Ok(())
    }

    /// Seeds this VM's deterministic `math.random` generator with `[n1, n2]`,
    /// the two integers accepted by the replaced `math.randomseed`.
    ///
    /// Identical seeds produce identical random sequences across runs.
    ///
    /// # Errors
    /// Returns an `ErrorCode::LuaRuntime` failure if looking up or calling
    /// `math.randomseed` fails.
    pub fn seed_random(&self, [n1, n2]: [i64; 2]) -> Result<()> {
        self.lua
            .globals()
            .get::<Table>("math")
            .and_then(|math| math.get::<Function>("randomseed"))
            .and_then(|randomseed| randomseed.call::<()>((n1, n2)))
            .map_err(error::make_lua_error)
    }

    /// Installs `args`, `sys`, `var` (optionally seeded from `initial_var`),
    /// `tools`, `models`, and `context`, transitioning this VM from
    /// `SectionVm<`[`Uninjected`]`>` to `SectionVm<`[`Injected`]`>`.
    ///
    /// Consumes both `self` and `sys`, moving `sys` into the shared live slot
    /// backing both the sealed `sys` table and `prose` snapshots. Clones the
    /// `selection` mutex handle so `models.use`, coroutine shims, and
    /// [`SectionVm::current_model`] observe the same current model. On failure,
    /// returns [`InjectFailure`] containing both the uninjected VM and the
    /// error; call [`InjectFailure::teardown`] to destroy the refused VM under
    /// observed lifecycle events and recover the error.
    ///
    /// # Errors
    /// Returns an [`InjectFailure`] holding an `ErrorCode::Internal` failure if
    /// `args`, `sys`, or `initial_var` (when `Some`) is not a JSON object, or
    /// an `ErrorCode::LuaRuntime` failure if bridging or installing any Engine
    /// value or global fails.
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
            install_models(&self.lua, &globals)?;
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
    /// Installs the run's cancel handle on this VM's instruction hook.
    ///
    /// Available before or after injection. Every chunk and every block
    /// coroutine started by this VM polls the handle every 10,000 instructions,
    /// aborting execution as `ErrorCode::Canceled` once set. The first install
    /// wins and later calls are ignored; a VM without a handle is never
    /// canceled.
    pub fn set_cancel(&self, cancel: runvil_engine_types::cancel::CancelHandle) {
        self.cancel_hook.set_cancel(cancel);
    }

    /// The section's offers: what `tools.offer` and `tools.offer_dynamic`
    /// recorded.
    #[cfg(test)]
    pub(crate) fn offers(&self) -> &Offers {
        &self.offers
    }

    /// Returns the registry of adhoc tools defined via `tools.adhoc` on this
    /// VM.
    #[must_use]
    pub fn adhoc_tools(&self) -> &AdhocTools {
        &self.adhoc_tools
    }

    /// Returns the section's shared conversation list, exposed in Lua as the
    /// non-reassignable `context` global (mutable only through
    /// `context:system`, `context:user`, and `context:assistant`) from
    /// [`SectionVm::inject_values`] until the VM drops.
    ///
    /// Clones of the returned [`MessageList`] share the same conversation
    /// records, last-send tracking, and attached frozen tool sets.
    #[must_use]
    pub fn messages(&self) -> &MessageList {
        &self.messages
    }

    /// Destroys this section VM at an explicit, observed lifecycle boundary.
    ///
    /// Emits `event_lifecycle::LUA_TEARDOWN_STARTED`, drops `self` to release
    /// the underlying Lua state and its references, and then emits
    /// `event_lifecycle::LUA_TEARDOWN_SUCCEEDED`. `emitter` is borrowed only
    /// for this synchronous call.
    pub fn teardown(self, emitter: &Emitter, section: &str) {
        emitter.report(section, event_lifecycle::LUA_TEARDOWN_STARTED);
        drop(self);
        emitter.report(section, event_lifecycle::LUA_TEARDOWN_SUCCEEDED);
    }
}

impl SectionVm {
    /// Borrows the inner [`Lua`] state for section-setup installers (such as
    /// `crate::install_preludes`) and yield/answer helpers.
    ///
    /// Prefer [`SectionVm`]'s typed methods when driving block coroutines,
    /// reading `var`, or inspecting offers and models.
    #[must_use]
    pub fn lua(&self) -> &Lua {
        &self.lua
    }

    /// Returns the prompt line of the innermost author frame at the running
    /// block's latest yield.
    ///
    /// Holds while the block is suspended on that yield. Returns `None` before
    /// the block's first yield, after [`SectionVm::start_block_coro`] resets it
    /// for a new block, or when the yield found no author frame on the Lua
    /// stack.
    #[must_use]
    pub fn call_line(&self) -> Option<NonZeroU32> {
        crate::error::call_line(&self.lua)
    }

    /// Installs `log`, `json`, and `markdown` as persistent globals for the
    /// section's lifetime.
    ///
    /// `log` forwards UTF-8 messages to clones of `emitter` tagged with
    /// `section`. Call [`SectionVm::install_control_globals`],
    /// [`SectionVm::install_coro_shims`], and [`SectionVm::install_require`]
    /// separately to complete section setup.
    ///
    /// # Errors
    /// Returns an `ErrorCode::LuaRuntime` failure if installing `log`, `json`,
    /// or `markdown` fails.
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

    /// Installs the non-suspending control globals: `jump` and the `prompt`
    /// read table (`prompt.section` and `prompt.section_or`) backed by `read`.
    ///
    /// `jump` records the target section path and author prompt line, then
    /// unwinds by raising `"jump transfer"`, which coroutine stepping converts
    /// into `CoroStep::Done(LuaBlockResult::Jump(..))`. It refuses calls made
    /// inside an adhoc tool handler or while a `require` library is loading.
    /// Call this before [`SectionVm::install_require`] so library environments
    /// inherit a `prompt` table rooted at the loaded library.
    ///
    /// # Errors
    /// Returns an `ErrorCode::LuaRuntime` failure if installing `jump` or the
    /// `prompt` reads fails.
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

    /// Installs the coroutine yield shims, the block coroutine guard, and the
    /// normalizing, cancellation-propagating `pcall` and `xpcall` replacements,
    /// capping each `models.loop` call at `max_tool_iterations` rounds.
    ///
    /// Briefly loads Lua's `coroutine` standard library to capture `yield` and
    /// strips the `coroutine` global again before returning. Installs
    /// `models.infer`, `models.loop`, `tools.call`, `call`, `execute`, `store`,
    /// `tasks`, and `tasks.fanout`. Call after [`SectionVm::inject_values`]
    /// (enforced by the [`Injected`] typestate), and before Pack preludes
    /// (`crate::install_preludes`) and [`SectionVm::install_require`] so
    /// `store` is present and library environments inherit `call` and `tasks`.
    ///
    /// # Errors
    /// Returns an `ErrorCode::LuaRuntime` failure if loading `coroutine`,
    /// compiling or running a shim chunk, or installing any global fails.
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

    /// Returns the active `models.loop` call's monotonic generation while a
    /// loop is running on this VM, or `None` outside `models.loop`.
    ///
    /// The generation increments on each new `models.loop` entry so per-loop
    /// retry state can distinguish consecutive loops.
    #[must_use]
    pub fn active_loop_generation(&self) -> Option<u64> {
        self.loop_generation.active_generation()
    }

    /// Installs Runvil's section-only `require` global backed by `resolver`,
    /// `loader`, and `render`.
    ///
    /// Loads library sections inside the calling block's coroutine so their
    /// suspending calls yield normally, reports load boundaries through clones
    /// of `emitter` under `section`, keeps loaded library `LuaProgram` values
    /// on the VM for error line mapping, and swaps each library block's `prose`
    /// render in and out via `render`. Lua's standard `package` library stays
    /// unloaded. Call after [`SectionVm::install_control_globals`],
    /// [`SectionVm::install_coro_shims`], and Pack preludes
    /// (`crate::install_preludes`) so library environments inherit `prompt`,
    /// `call`, and `tasks` and preludes run before `require`.
    ///
    /// # Errors
    /// Returns an `ErrorCode::LuaRuntime` failure if installing the `require`
    /// loader or its callbacks fails.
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

    /// Reserves the selection and live `sys` slots for a model change.
    ///
    /// Call the returned operation once to install the binding, or drop it to
    /// leave both slots unchanged. Do either before accessing either slot
    /// again, including through the chain's shared selection.
    ///
    /// # Errors
    /// Returns an `ErrorCode::Internal` failure if the selection or live `sys`
    /// lock is poisoned. Both slots keep their previous values.
    pub fn stage_current_model(&self, binding: ModelBinding) -> Result<impl FnOnce() + '_> {
        let model_name = binding.deployment().map(|id| id.name().to_owned());
        let mut selected = self
            .state
            .selection
            .lock()
            .map_err(|_| error::make_internal_error(SELECTION_POISONED))?;
        let mut live = self
            .state
            .sys_live
            .lock()
            .map_err(|_| error::make_internal_error(SYS_LIVE_POISONED))?;
        Ok(move || {
            *selected = Some(binding);
            crate::models::set_live_model(&mut live, model_name.as_deref());
        })
    }

    /// Installs a selection and updates `sys.model` if already visible.
    ///
    /// # Errors
    /// Returns an `ErrorCode::Internal` failure without changing either slot
    /// if the selection or live `sys` lock is poisoned.
    pub fn set_current_model(&self, binding: ModelBinding) -> Result<()> {
        self.stage_current_model(binding)?();
        Ok(())
    }

    /// Makes the next model change fail after acquiring the selection lock.
    #[cfg(feature = "test-support")]
    pub fn poison_live_sys_for_test(&self) {
        poison(&self.state.sys_live);
    }

    /// Publishes `model` into the live `sys` slot under `"model"` on the first
    /// tool call.
    ///
    /// Updates the slot with copy-on-write (`Arc::make_mut`), so earlier
    /// `Arc<Json>` snapshots (including one held by an in-progress `prose`
    /// render) keep their previous values. Passing `None` stores JSON `null`,
    /// which reads as Lua `nil` (whereas before this call, `"model"` is absent
    /// and reading `sys.model` raises an unknown-field error). Once `"model"`
    /// exists, subsequent `models.use` calls also update the live field.
    ///
    /// # Errors
    /// Returns an `ErrorCode::Internal` failure if the live `sys` mutex is
    /// poisoned.
    pub fn install_sys_model(&self, model: Option<&str>) -> Result<()> {
        let mut live = self
            .state
            .sys_live
            .lock()
            .map_err(|_| error::make_internal_error(SYS_LIVE_POISONED))?;
        Arc::make_mut(&mut live)["model"] = Json::from(model);
        Ok(())
    }

    /// Replaces the `_G` guard's `prose` slot with a fresh read-only lazy
    /// render backed by `render`, discarding any previous block's cached text.
    ///
    /// The new render evaluates on its first runtime read using snapshotted
    /// `var` and `sys` plus a live `globals` lookup closure, then memoizes its
    /// output for the rest of the block. See `crate::prose` for recursion and
    /// retry rules.
    ///
    /// # Errors
    /// Returns an `ErrorCode::LuaRuntime` failure if constructing the read
    /// closure or updating the `_G` guard slot fails.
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

    /// Starts `program` on a fresh guarded coroutine with this VM's cancel hook
    /// attached and resumes it until its first yield or exit.
    ///
    /// Automatically clears any leftover `jump`, resets
    /// [`SectionVm::call_line`] to `None`, records `program` in the started
    /// block list (deduplicated by `source_line`) for traceback mapping, and
    /// runs inside panic catching so Rust panics become `ErrorCode::Internal`.
    /// When the thread finishes or errors, a recorded `jump` wins over any
    /// return value or chunk error and yields
    /// `CoroStep::Done(LuaBlockResult::Jump(..))`; otherwise a valid return or
    /// fall-off yields `CoroStep::Done`. On a chunk failure, restores the
    /// guard's stashed traceback, maps across started blocks and
    /// `require`-loaded libraries, and keeps fatal codes
    /// (`ErrorCode::Canceled`, `ErrorCode::LuaQuota`) or distinct stashed typed
    /// errors placed at the mapped prompt line (left untouched by `placed_like`
    /// when `mapped.at` is `None` or `mapped.code == ErrorCode::Internal`).
    ///
    /// # Errors
    /// Returns an `ErrorCode::Internal` failure if the jump slot,
    /// started-block list mutex, or loaded-library list mutex
    /// (`library_programs`) is poisoned or execution panics in Rust; an
    /// `ErrorCode::LuaRuntime` failure if `program` cannot load,
    /// [`SectionVm::install_coro_shims`] never ran on this VM, the thread
    /// cannot be created or hooked, or the block returns an unsupported
    /// non-scalar value (placed at `program.source_line()`); or the mapped
    /// chunk error (including `ErrorCode::Canceled` when canceled).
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

    /// Resumes a suspended block coroutine `thread` with raw Lua `args`
    /// instead of a typed [`Answer`] envelope.
    ///
    /// Intended for tests and `test-support` fixtures; production callers
    /// should use [`SectionVm::resume_block_coro_answer`] so typed errors are
    /// rendered and retained when re-raised uncaught. Unlike
    /// [`SectionVm::start_block_coro`], this does not clear the jump slot,
    /// reset [`SectionVm::call_line`], or append `program` to the started-block
    /// list.
    ///
    /// # Errors
    /// Returns an `ErrorCode::Internal` failure if the jump slot or
    /// loaded-library list mutex (`library_programs`) is poisoned or execution
    /// panics in Rust, an `ErrorCode::LuaRuntime` failure if the
    /// block returns an unsupported non-scalar value (placed at
    /// `program.source_line()`), or the mapped chunk failure through the same
    /// traceback-restore path as [`SectionVm::start_block_coro`] (without
    /// retained-error matching).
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

    /// Validates the first value of a [`CoroStep::Yielded`] payload into a
    /// typed [`YieldParse`].
    ///
    /// An empty `values` list validates as `Value::Nil` (a malformed yield).
    /// Branch on [`YieldParse`] without mutating scheduler state on
    /// `YieldParse::Malformed`; pass `YieldParse::Refused` errors back through
    /// [`SectionVm::resume_block_coro_answer`] so the shim raises at the
    /// author's call site.
    #[must_use]
    pub fn request_from_yield(&self, values: &MultiValue) -> YieldParse {
        Request::from_yield(&self.lua, values.iter().next().unwrap_or(&Value::Nil))
    }

    /// Renders `answer` into the `(ok, ...)` Lua resume envelope and resumes a
    /// suspended block coroutine `thread` until its next yield or exit.
    ///
    /// Unlike `SectionVm::resume_block_coro` (available in tests and
    /// `test-support`), this retains any typed [`Error`] attached to an `Err`
    /// answer or failed `join_any` delivery: if the block raises that exact
    /// error table uncaught and the mapped failure is not fatal
    /// (`ErrorCode::Canceled` or `ErrorCode::LuaQuota`), the original typed
    /// error is returned placed at the mapped prompt line (left untouched by
    /// `placed_like` when `mapped.at` is `None` or
    /// `mapped.code == ErrorCode::Internal`). Does not clear the jump slot or
    /// reset [`SectionVm::call_line`] before resuming.
    ///
    /// # Errors
    /// Returns an `ErrorCode::Internal` failure if the jump slot or
    /// loaded-library list mutex (`library_programs`) is poisoned or execution
    /// panics in Rust; an `ErrorCode::LuaRuntime` failure if the
    /// envelope cannot be rendered on this VM or the block returns an
    /// unsupported non-scalar value (placed at `program.source_line()`); or the
    /// mapped or retained chunk error otherwise.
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

    /// Reads the section's current `var` table back as deterministic JSON from
    /// the hidden data table behind the guarded `var` proxy.
    ///
    /// # Errors
    /// Returns an `ErrorCode::LuaRuntime` failure if the author reassigned the
    /// `var` global or if `var`'s contents cannot be serialized as JSON.
    pub fn var(&self) -> Result<Json> {
        var_to_json(&self.lua)
    }

    /// Installs `item`, a spawned task chain's item seed, on the `_G` guard as
    /// a read-only JSON view (tables become read-only proxies; scalars convert
    /// directly).
    ///
    /// # Errors
    /// Returns an `ErrorCode::LuaRuntime` failure if `item` cannot convert to a
    /// Lua value or the `_G` guard slot cannot be updated.
    pub fn install_item(&self, item: &Json) -> Result<()> {
        install_item(&self.lua, item)
    }

    /// Installs `tools.stats` as a read-only Lua view backed by a fresh
    /// [`ToolCallCounts`] seeded with `ids`, stores the counts in VM app data,
    /// and returns the handle so the scheduler can increment it on tool calls.
    ///
    /// # Errors
    /// Returns an `ErrorCode::LuaRuntime` failure if reading the `tools`
    /// global, building the stats proxy, or assigning `tools.stats` fails.
    pub fn install_tool_call_counts<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a ToolId>,
    ) -> Result<ToolCallCounts> {
        install_tool_call_counts_impl(&self.lua, &self.tool_set, &self.adhoc_tools, ids)
    }

    /// Returns the [`ToolBinding`] and [`OfferMode`] held under `wire_name` in
    /// the section's frozen tool sets, or `None` when sets have not yet been
    /// frozen on [`SectionVm::messages`] or neither set holds `wire_name`.
    #[must_use]
    pub fn rendered_target(&self, wire_name: &str) -> Option<(ToolBinding, OfferMode)> {
        self.messages.rendered_target(wire_name)
    }

    /// Returns a clone of the chain's currently selected [`ModelBinding`].
    ///
    /// Reflects the last `models.use` update, starting from the value in the
    /// `selection` mutex passed to [`SectionVm::inject_values`].
    ///
    /// # Errors
    /// Returns an `ErrorCode::Internal` failure if the selection mutex is
    /// poisoned.
    pub fn current_model(&self) -> Result<Option<ModelBinding>> {
        self.state
            .selection
            .lock()
            .map(|selection| selection.clone())
            .map_err(|_| error::make_internal_error(SELECTION_POISONED))
    }

    /// Checks a rebound model against the capabilities Lua read for its
    /// target in this section. Reads survive selection changes and checks.
    ///
    /// # Errors
    /// Returns [`ErrorCode::RequirementsUnmet`] with reason `capability_changed`
    /// if a read disagrees with the rebound binding, or [`ErrorCode::Internal`]
    /// if the section's observations are unavailable.
    pub fn check_model_reads(&self, binding: &ModelBinding) -> Result<()> {
        ModelReads::check(&self.lua, binding)
    }

    /// Expands the section's `OfferMode::Static` offers without mutating them,
    /// returning each offered tool once in call order.
    ///
    /// Catalog Pack offers expand in [`ToolId`] sort order. Use
    /// [`SectionVm::current_catalog_packs`] instead when you only need the
    /// referenced catalog Pack ids without cloning tool descriptors or adhoc
    /// bindings.
    ///
    /// # Errors
    /// Returns an `ErrorCode::Internal` failure if the offers mutex or
    /// `adhoc_tools` is poisoned, or if any Static offer's id names no catalog
    /// or adhoc tool.
    pub fn current_static_set(&self) -> Result<Vec<OfferedTool>> {
        let mut tools: Vec<OfferedTool> = Vec::new();
        for tool in self.expanded(OfferMode::Static)? {
            if !tools.iter().any(|held| held.id() == tool.id()) {
                tools.push(tool);
            }
        }
        Ok(tools)
    }

    /// Expands the section's `OfferMode::Dynamic` offers without mutating them,
    /// omitting any tool already present in `static_tools` or earlier in the
    /// dynamic result.
    ///
    /// Catalog Pack offers expand in [`ToolId`] sort order. Pass the slice
    /// returned by [`SectionVm::current_static_set`] so Static Set tools never
    /// duplicate into the Dynamic Set.
    ///
    /// # Errors
    /// Returns an `ErrorCode::Internal` failure if the offers mutex or
    /// `adhoc_tools` is poisoned, or if any Dynamic offer's id names no catalog
    /// or adhoc tool.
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

    /// Returns each catalog [`PackId`] named by the section's Static or Dynamic
    /// offers once, in first-offered order, without mutating offers or cloning
    /// [`ToolDescriptor`] schemas or [`AdhocTools`] bindings.
    ///
    /// Validates that every offered catalog tool id exists in the catalog,
    /// every offered adhoc tool id exists in `adhoc_tools`, and every adhoc
    /// Pack offer passes `check_live`. Adhoc Packs and catalog Packs with zero
    /// catalog tools are excluded from the returned vector. Prefer this over
    /// [`SectionVm::current_static_set`] and
    /// [`SectionVm::current_dynamic_set`] when only Pack membership is needed.
    ///
    /// # Errors
    /// Returns an `ErrorCode::Internal` failure if the offers mutex or
    /// `adhoc_tools` is poisoned, or if any offered id names no tool.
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

/// Poisons `lock` by panicking on another thread while holding it.
#[cfg(any(test, feature = "test-support"))]
fn poison<T: Send + 'static>(lock: &Arc<Mutex<T>>) {
    let held = Arc::clone(lock);
    let _ = std::thread::spawn(move || {
        let _guard = held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        panic!("poison the lock");
    })
    .join();
}

#[cfg(test)]
mod tests {
    //! Tests for the VM's own locks as Lua callbacks take them: a poisoned
    //! lock raises the internal failure, which no author `pcall` mistakes for
    //! a Lua error.

    use std::sync::{Arc, Mutex};

    use super::poison;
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
