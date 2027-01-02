//! Steps a parsed prompt through the Engine's deterministic [`Run`] state
//! machine without performing model rounds, tool calls, file operations, or
//! timers.
//!
//! Reach for `runvil-runtime` inside the Engine (or when maintaining its bench
//! driver under `test-support`) to execute a parsed prompt's sections, chains,
//! stores, and effect protocol. Pick `runvil-engine` when calling from outside
//! the Engine: `runvil-engine` re-exports this crate's public items alongside
//! `runvil-prompt`, `runvil-engine-types`, and related entry points. Pick
//! `runvil-prompt` when you only need to parse, validate, or inspect prompt
//! files without running them, and pick `runvil-lua` when you only need to
//! compile or step a single section's Lua VM without chains, stores, or effect
//! emission.
//!
//! A run walks the prompt's top-level sections top to bottom, starting with
//! the preamble when present, and yields each outside action as an [`Effect`]
//! (model rounds, Pack renders, Pack tool calls, file operations, and timers).
//! File operations cover both Lua `store` calls and file requests that an open
//! tool call reports with [`Run::request_file`]. Tool-call file requests emit
//! no event; their effect and answer are their whole report.
//!
//! ## What Happens Automatically vs. What the Caller Does
//!
//! - **Automatic:** [`Run::step`] checks prompt versions, arguments, and
//!   startup requirements on the first step, creates each prompt's isolated
//!   store (one at run start and one per `execute` call), derives `Access`
//!   views for Lua store operations at [`Effect::Vfs`] dispatch and for tool
//!   calls at [`Effect::ToolCall`] dispatch (reused on their file requests)
//!   under the calling chain's access, schedules chains and fanouts, and
//!   returns newly issued effects and boundary events.
//! - **Caller:** Track each issuance by [`EffectId`] and pass unanswered
//!   live work through [`Run::prepare_live`]. Perform each
//!   [`LiveWork::Vfs`] operation using only its supplied `Access` view without
//!   widening or retaining its scope, and answer every effect once through
//!   [`Run::resume`] in any order. Answer withdrawn or skipped work with
//!   [`EffectAnswer::Dropped`]. Answering a non-withdrawn effect with
//!   `Dropped` has three cases: `VfsAsker::Tool` returns `Ok(())` and leaves
//!   the tool call open without raising `ErrorCode::Canceled`; `Timer` stops
//!   the task with `Stop::Canceled` and only wakes the owner with
//!   `ErrorCode::Canceled` if the task was still live and the cancel handle is
//!   clear; other awaited effects resume their chain with
//!   `ErrorCode::Canceled` (which Lua `pcall` can catch while the cancel
//!   handle stays clear). Queue main-chain inbox messages with
//!   [`Run::deliver`], and report open tool-call file requests with
//!   [`Run::request_file`]. The Harness installs Packs, assembles each run's
//!   catalog and roster, and performs the yielded effects in production.
//!
//! ## Ordinary Path
//!
//! Build [`RunParams`] with a seed and start timestamp, construct a [`Run`]
//! from an `Arc<Prompt>`, a JSON argument string, and those params, then loop
//! on [`Run::step`] until it returns [`Step::Done`]:
//!
//! ```text
//! loop:
//!   match run.step():
//!     Step::Pending { effects, events, withdrawn, waiting_for_input }:
//!       record events
//!       for id in withdrawn: drop or abort work and call resume(id, EffectAnswer::Dropped)
//!       for issued in effects where issued.id() not in withdrawn:
//!         (id, provenance, work) = run.prepare_live(issued)?.into_parts()
//!         answer = work's local answer or the result of performing work
//!         record answer under provenance and call run.resume(id, answer)
//!       if waiting_for_input: call deliver(next_message) or cancel
//!     Step::Done { result, events, unread }:
//!       record events
//!       return result (and any unread messages)
//! ```
//!
//! On failure, [`Step::Done`] carries `Err(error)`. Cancellation through
//! [`RunParams::with_cancel`] ends with `ErrorCode::Canceled` once every
//! outstanding effect is answered, including effects marked `survives_stop`.
//! Wrong answer variants, `Vfs` / [`VfsReceipt`] mismatches, unknown ids, and
//! duplicate answers end the run with `ErrorCode::Internal`. Calling
//! [`Run::step`] again after [`Step::Done`] returns [`Step::Done`] with
//! `ErrorCode::Internal`; [`Run::resume`] and [`Run::request_file`] become
//! no-ops, and [`Run::deliver`] ignores new messages after [`Step::Done`].
//!
//! ## Invariants
//!
//! - Only this executor creates run stores (one at run start and one per
//!   `execute` call) and derives `Access` views for Lua store operations at
//!   [`Effect::Vfs`] dispatch and for tool calls at [`Effect::ToolCall`]
//!   dispatch (reused on their file requests) under the calling chain's
//!   access. The caller uses only the supplied view for that operation and
//!   must neither widen nor retain its scope.
//! - Engine crates never depend on `tokio`, `tokio-util`, `async-trait`,
//!   `reqwest`, `getrandom`, or `fastrand`, directly or transitively, in
//!   normal, build, or dev dependencies. `Cargo.toml` currently depends on
//!   `runvil-context`, `runvil-types`, `runvil-tools`, `runvil-lua`,
//!   `runvil-markdown`, `runvil-prompt`, `runvil-engine-types`, `runvil-vfs`,
//!   `regex`, `serde` (with `rc`), `serde_json`, `mlua`, and `tracing`.
//!   `cargo test -p build-xtask` enforces this dependency guard and the
//!   product-boundary check (plus Engine clippy, `test-support` leak, facade
//!   shape, and `doc(hidden)` checks).
//! - The `test-support` feature exists solely for `benches/models_loop.rs`; no
//!   other crate enables it.
//! - A run ends with `Ok` holding its final text or `Err` holding the error
//!   that ended it, never one with a caller code in the 8xx family; a cancel
//!   is the error whose code is `ErrorCode::Canceled`.

mod error;
mod execute;
mod schema;
mod section_path;
mod subst;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use crate::error::Result;

// The crate root is the one path to this crate's items; the
// `execute` module stays private and every item that remains public inside it
// is re-exported here, so the `runvil-engine` facade names
// `runvil_runtime::X`, not a module path.
pub use crate::execute::{
    Effect, EffectAnswer, EffectId, IssuedEffect, LiveWork, PackToolSets, PreparedEffect, Run,
    RunLimits, RunParams, Step, ToolCallRequest, VfsAsker, VfsReceipt, VfsRequest,
};
