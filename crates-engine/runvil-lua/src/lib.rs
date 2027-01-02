//! Executes a prompt section's Lua blocks inside a fresh, hardened,
//! deterministic `mlua` VM driven through coroutine yields.
//!
//! Reach for `runvil-lua` inside Engine crates when you need to compile a
//! section's Lua chunks (`LuaProgram`), configure and step a per-section VM
//! (`SectionVm`), validate coroutine yields into typed [`Request`] values,
//! apply tool dispatch answers (`prepare_dispatch`, `prepare_model_dispatch`),
//! install Pack preludes (`install_preludes`), or construct and classify
//! structured Engine errors (for example, [`error_kind`] and
//! [`error_fields`]), which the VM renders into Lua error tables when
//! answers resume. This crate does not parse prompt files, own
//! scheduler state, or perform catalog tool calls and store operations
//! directly: pick `runvil-prompt` to load and compile prompt files without
//! executing them, `runvil-runtime` for the run state machine that owns
//! chains, tasks, stores, and effect emission, and `runvil-engine` when
//! calling from outside the Engine.
//!
//! ## Ordinary Path
//!
//! The executor drives one [`SectionVm`] across a section's lifecycle,
//! advancing its typestate from `SectionVm<`[`Uninjected`]`>` to
//! `SectionVm<`[`Injected`]`>`:
//!
//! - **What happens automatically:** [`SectionVm::new_for_section`] builds an
//!   isolated VM with only the `string`, `table`, `math`, and `utf8` standard
//!   libraries, sets the default memory limit (`DEFAULT_LUA_MEMORY_BYTES`),
//!   removes unsafe base globals, installs the `_G` guard and `untrusted`
//!   global, replaces nondeterministic standard functions and hash-order
//!   iteration, builds the shared error metatable, and attaches an
//!   every-10,000-instruction cancel hook to the VM.
//!   [`SectionVm::start_block_coro`] then attaches that cancel hook to each
//!   block coroutine it starts.
//! - **What the caller does:** Attach optional configuration (prompt file
//!   name, memory limit, and cancel handle) and call
//!   [`SectionVm::seed_random`] with the run's seed (until then the VM uses a
//!   fixed initial seed). Pass the chain's current selection to
//!   [`SectionVm::inject_values`] to install `args`, `sys`, `var`, `tools`,
//!   `models`, and `context`; then call
//!   [`SectionVm::install_engine_globals`],
//!   [`SectionVm::install_control_globals`],
//!   [`SectionVm::install_coro_shims`] (which also replaces `pcall` and
//!   `xpcall` to normalize caught failures into structured error tables and
//!   re-raise cancellation aborts), [`install_preludes`] (before
//!   `require`), and [`SectionVm::install_require`]. Run each block with
//!   [`SectionVm::start_block_coro`]; for each [`CoroStep::Yielded`], validate
//!   the yield with [`SectionVm::request_from_yield`], perform the requested
//!   work, and resume with [`SectionVm::resume_block_coro_answer`]. Read
//!   [`SectionVm::var`] afterward for prose substitution, and finish with
//!   [`SectionVm::teardown`].
//! - **On failure:** A direct or malformed yield fails the block without
//!   mutating scheduler state. A refused [`SectionVm::inject_values`] returns
//!   an [`InjectFailure`] holding both the uninjected VM and the error; call
//!   [`InjectFailure::teardown`] to release the VM and recover the error. A
//!   failed `store` call raises a structured error table of kind `store`
//!   carrying its `reason` and fields, surfacing from the block coroutine as
//!   that store failure rather than as an untyped Lua runtime error.
//!
//! ## Sandbox and Globals
//!
//! Only `string`, `table`, `math`, and `utf8` are loaded; `io`, `os`,
//! `package`, and `debug` are never loaded, and `coroutine` loads only while
//! [`SectionVm::install_coro_shims`] runs and is stripped before returning.
//! Base globals `load`, `loadstring`, `dofile`, `loadfile`, `collectgarbage`,
//! `require`, `getfenv`, `setfenv`, `rawget`, `rawset`, `rawequal`, `rawlen`,
//! `print`, and `warn` are removed during hardening (Runvil installs its own
//! `require` later), and `setmetatable` refuses `__gc` and `__mode`.
//!
//! Standard functions whose output is not fixed by run inputs are replaced so
//! identical seeds repeat: `math.randomseed` seeds the VM's own generator,
//! `table.sort` uses a stable merge sort, and `tostring` and `string.format`
//! print tables, functions, threads, and userdata by name instead of address.
//! `table.concat` is wrapped so values with `__tostring` join like strings.
//! `pairs` and `next` are replaced to walk keys in a deterministic order:
//! they refuse tables holding table, function, userdata, or thread keys, and
//! `next` also refuses NaN as its resume key (alongside those same key
//! types).
//!
//! Once setup completes, author code sees these globals:
//!
//! - **State and metadata:** `args` (read-only chain arguments), `sys`
//!   (sealed runtime metadata), `var` (writable table read back as JSON for
//!   prose substitution), `item` (read-only spawned task item when seeded),
//!   `prose` (lazily rendered block text), `context` (fresh per-section
//!   conversation list), and `untrusted` (nonce-guarded wrapper).
//! - **Pure helpers and logging:** `log(message)` reports a UTF-8 string
//!   through the run's emitter as an `Event::Lua` checkpoint. `json` provides
//!   `json.decode`, `json.decode_lines`, `json.encode`, `json.encode_lines`,
//!   `json.null`, and `json.array`. `markdown` provides `markdown.parse`,
//!   `markdown.section`, `markdown.section_or`, `markdown.select`, and
//!   `markdown.render`.
//! - **Suspending Engine shims:** `store` exposes eight yielding functions
//!   over the prompt run's shared virtual files, independent of tool scoping,
//!   and never runs outside a block coroutine. `tasks` handles spawning,
//!   waiting, checking, noting, canceling, inbox reads, sends, `reply`,
//!   `concurrency`, and `tasks.fanout`. `call` and `execute` run a section or
//!   a prompt listed in frontmatter as an awaited chain. `jump` and `prompt` (`prompt.section`
//!   and `prompt.section_or`) handle section control flow and reads.
//! - **Tools and models:** `tools` provides `tools.get`, `tools.packs`,
//!   `tools.adhoc`, `tools.offer`, `tools.offer_dynamic`, `tools.call`, and
//!   `tools.stats` (naming tools and Packs by id or object). Offers freeze
//!   when the section's first `models.loop` round starts; later offers raise.
//!   `models.infer` freezes nothing. `models.loop` manages automatic
//!   compaction and returns the final reply or accepted stop result.
//! - **Block exits:** A top-level `return` ends the chain with its optional
//!   value (`LuaBlockResult::Returned`), running off the end lets the next
//!   block run (`LuaBlockResult::RanOff`), and `jump` transfers control
//!   (`LuaBlockResult::Jump`).
//!
//! Each Pack the prompt declares may contribute a prelude (a native opener
//! and/or Lua source) that runs once per VM via [`install_preludes`] before
//! `require` installs.
//!
//! ## Public Surface
//!
//! Most public items exist for `runvil-runtime`'s executor. From outside the
//! Engine, `runvil-engine` re-exports only [`RosterEntry`] (under
//! `runvil_engine::packs`); `crates-engine/runvil-engine/public-api.txt`
//! records the facade's full surface. The `test_support` module is compiled
//! only for unit tests or when the `test-support` feature is enabled, which
//! only companion crates' dev-dependencies and benches use.
//!
//! ## Invariants
//!
//! - `runvil-prompt` depends on this crate. Keep Lua helpers here and accept
//!   callbacks for prompt data to avoid a dependency cycle.
//! - The executor issues catalog tool calls as effects. Apply answers via
//!   `prepare_dispatch` for scripts or `prepare_model_dispatch` for models.
//!   Adhoc Lua handlers run inside the calling coroutine after scheduler
//!   routing, completing with an `adhoc_tool_done` yield.
//! - Workspace dependencies in `Cargo.toml` are `runvil-context`,
//!   `runvil-types`, `runvil-tools`, `runvil-prelude`, `runvil-markdown`,
//!   `runvil-engine-types`, and `runvil-vfs` (external: `mlua`, `serde` with
//!   `rc`, and `serde_json`; dev: `criterion` and `serde_json` with
//!   `raw_value`). `cargo test -p build-xtask` enforces the product and
//!   container boundaries.
//! - Scheduler state changes only through a typed [`Request`] yielded by an
//!   installed shim; a direct or malformed yield fails the block without
//!   changing scheduler state.
//! - Every Engine-call yield goes through the recording `yield` shared by the
//!   VM's shim chunks, which first sets the VM's call line to the author's
//!   line, or clears it when no author frame runs.
//! - Every universal error that crosses into a VM's Lua as an error table is
//!   placed through `authored_at`, except internal errors, which keep their
//!   Rust location. The table's `message`, returned by `tostring`, puts
//!   `file:line` before the error's prose when placed on a prompt line; that
//!   `file:line` appears in `message` only, never in the prose.

mod bindings;
mod collection;
#[cfg(test)]
mod compactors;
mod coro;
mod data;
mod dispatch;
mod error;
mod error_value;
mod globals;
mod hardening;
mod iteration;
mod json;
mod markdown;
mod messages;
mod models;
mod models_loop;
mod order;
mod packs;
mod prelude;
mod program;
#[cfg(test)]
mod projection;
mod prose;
mod protocol;
mod proxy;
mod require;
mod section;
mod stdlib;
mod tools;
mod var;
mod vm;
mod walk_budget;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
pub(crate) mod test_vm;
#[cfg(test)]
mod tests;

// The executor-facing surface: every item `runvil-runtime` names crosses here.
pub use crate::bindings::{
    AdhocTools, DiscoveryTool, OfferMode, OfferedTool, RenderedTools, RosterEntry, ToolBinding,
    ToolCallCounts, ToolOutputKind, ToolSet,
};
pub use crate::collection::{append_item, render_item};
pub use crate::dispatch::{ScriptReport, ToolDispatch, prepare_dispatch, prepare_model_dispatch};
pub use crate::error::{
    QuotaResource, make_context_exhausted_error, make_internal_at_error, make_internal_error,
    make_lua_quota_error, make_lua_runtime_error, make_task_canceled_error,
    make_task_consumed_error, make_task_not_found_error, make_task_not_owned_error,
    make_tool_loop_exhausted_error,
};
#[cfg(any(test, feature = "test-support"))]
pub use crate::error_value::store_error_value_fields;
pub use crate::error_value::{
    ErrorField, ErrorKind, error_fields, error_kind, make_store_error, make_store_failure_error,
    store_error_message, store_error_message_for_glob,
};
pub use crate::globals::{RESERVED_NAMES, Reserved, reserved_name};
pub use crate::messages::MessageList;
pub use crate::prelude::install_preludes;
pub use crate::prelude::native::{
    LuaHost, LuaIter, LuaKind, LuaMark, LuaStatus, LuaValue, MAX_LINE_BYTES, MAX_NAME_BYTES,
    MAX_USER_VALUES, MAX_VALUES, NativeCallback, PreludeFrame, PreludeOps, UserdataSpec,
};
pub use crate::program::LuaProgram;
pub use crate::prose::{GlobalLookup, ProseState};
pub use crate::protocol::{
    AdhocToolOutcome, Answer, Blocked, ChatOutcome, ChatResult, ModelCall, ModelSelectTarget,
    NonEmpty, Request, TaskDelivery, TaskPhase, TaskStatus, ToolCallOutcome, ToolCallRecord,
    YieldParse,
};
pub use crate::section::{
    Library, LibraryBlock, LibraryKey, LuaBlockResult, SectionRead, SectionText,
};
pub use crate::vm::{CoroStep, InjectFailure, Injected, SectionVm, Uninjected};
