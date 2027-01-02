//! Private execution module behind `runvil-runtime`'s crate-root re-exports:
//! section lifecycle walks, fall-through, coroutine scheduling, frozen tool
//! scopes, and the caller effect boundary.
//!
//! This module stays private; `lib.rs` re-exports its public types so callers
//! use `runvil_runtime::X` (and external callers reach them through
//! `runvil-engine`). Reach inside `execute` when changing how a run
//! initializes state, steps chains, merges tool sets, sets up section VMs, or
//! exchanges [`Effect`] and [`EffectAnswer`] values with the caller. For
//! prompt parsing and validation use `runvil-prompt`, for single-section Lua
//! execution primitives use `runvil-lua`, and inside this crate use `subst`,
//! `section_path`, `schema`, `error`, or `test_support` for those narrower
//! concerns.
//!
//! The public caller contract (the step loop, effects, events,
//! `waiting_for_input`, `request_file`, startup checks, and
//! `RequirementsUnmet`) is documented on the `runvil-engine` facade and its
//! role modules.
//!
//! ## Automatic Behavior vs. Caller Responsibilities
//!
//! - **Automatic:** `Scheduler` drives root and child chains, creates run
//!   stores, derives `Access` views for Lua store operations at
//!   [`Effect::Vfs`] dispatch and for tool calls at [`Effect::ToolCall`]
//!   dispatch (reused on their file requests), manages section VM
//!   construction and `Drop`-based teardown, and yields leaf operations as
//!   [`Effect`] values without awaiting, spawning, or sleeping.
//! - **Caller:** Drive [`Run`] through [`Run::step`], [`Run::resume`],
//!   [`Run::deliver`], and [`Run::request_file`], honor `withdrawn` lists,
//!   and use [`Run::prepare_live`] for outside work. Installing Packs
//!   and assembling each run's catalog and roster is the Harness's job.
//!
//! ## Module Layout
//!
//! - `context` - ambient run state: run-wide `SharedState`, per-prompt
//!   `PromptState`, fork-replaceable `ChainState`, `ChainStore`, model role
//!   fill, and the startup requirements check.
//! - `params` - [`RunParams`] (seed, start timestamp, cancel handle, limits,
//!   VFS handle, tool catalog, Pack roster, Pack preludes, model role map,
//!   model catalog, debug reporting flag, and optional deferred/decision hooks)
//!   and [`RunLimits`].
//! - `run` - caller boundary: [`Run`] (`step`, `resume`, `deliver`,
//!   `request_file`), [`Step`], [`IssuedEffect`], [`EffectId`],
//!   [`PackToolSets`], [`VfsAsker`], [`VfsReceipt`], [`Effect`] (with its JSON
//!   record), and [`EffectAnswer`] (with its JSON record).
//! - `scheduler` - single-threaded `Send` coroutine-protocol state machine
//!   (`admission`, `chain`, `chat`, `effects`, `inbox`, `tasks`, `tool_call`,
//!   plus test-only `test_hooks`) driving the root walk, call chains,
//!   executed prompts, fanout, inbox delivery, and the `chat` and `tool_call`
//!   rounds that `models.loop` yields over each section's `messages`.
//! - `scope` - merges and checks a section entry's frozen Static Set and
//!   Dynamic Set (plus adhoc tools and the two discovery tools beside a
//!   Dynamic Set), and builds the tool schemas advertised from the Static Set.
//! - `section_context` - per-section `SectionContext` frame constructed,
//!   stepped, and torn down via `Drop` for each section entry, including
//!   `setup_section_vm` (Engine injection through `require` install), open
//!   adhoc calls, tool-call counts, invalid-argument tracking, and
//!   task-scoped reporting handles.

pub(crate) mod context;
mod live;
mod params;
mod run;
pub(crate) mod scheduler;
pub(crate) mod scope;
pub(crate) mod section_context;

// Public API surface.
pub use live::{LiveWork, PreparedEffect};
pub use params::{RunLimits, RunParams};
pub use run::{
    Effect, EffectAnswer, EffectId, IssuedEffect, PackToolSets, Run, Step, ToolCallRequest,
    VfsAsker, VfsReceipt, VfsRequest,
};

#[cfg(test)]
mod tests;
