//! `runvil-plugin` - runtime interfaces for Packs and tool calls.
//!
//! A Pack has a fully qualified name (FQN) such as `runvil/web`. Its
//! first segment is the vendor, and its Pack id is the second segment,
//! `web`, which prefixes its tools (`web/fetch`). A Plugin is an entry
//! point which installs zero or more Packs. Rust authors can use
//! `runvil_plugin_sdk` (here `sdk`) to declare a Pack and its cold catalog
//! in `sdk::Plugin`. Reuse the same tool declarations in `sdk::Pack::tools`
//! when the live catalog matches:
//!
//! ```text
//! const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/web")];
//!
//! fn tools(&self, _pack: &str) -> Vec<sdk::ToolInfo> {
//!     vec![sdk::ToolInfo::new("fetch", "Fetch a page", serde_json::json!({"type":"object"}))]
//! }
//! ```
//!
//! Help queries the loaded Plugin without creating a Pack. Link
//! `sdk::entry::<Example>` or export `runvil_plugin` from a dynamic library.
//! Both follow the C contract in `runvil-plugin-sys`. On final release,
//! the Plugin must stop its workers before returning from unload.
//! Each live tool call reads
//! the execution's resources at its start and keeps that JSON for all
//! its steps.
//! Every Host has two built-in Packs, which the Harness makes itself:
//! `runvil/subagents`, which reserves its id for the Engine's subagent
//! tools, and `runvil/user`, which a prompt that needs a human declares
//! and which the Harness makes unavailable to a run with no user.
//!
//! The Plugin set accepts the first descriptor for each Pack id and reserves
//! the built-in ids. Each [`PackDescriptor`] shares the name, description,
//! Lua source and help text independently of the load. Each execution opens
//! its own [`Pack`] instance. [`Pack::call`] performs one tool call with the
//! [`ToolContext`] the Harness lends it, and asks for each file operation
//! through the context's [`ToolFiles`], as a [`VfsOp`] that resolves with
//! its [`VfsOutcome`].
//! [`Pack::render`] returns the tools the model sees, given the tools a
//! section offered from the Pack and the [`RenderContext`] that names the
//! section entry and its model, or an error when the Pack cannot render
//! for that model, which ends the round that asked as canceled.
//!
//! The Engine sees tool descriptions, preludes, and ids. Import shared
//! values such as [`runvil_types::ToolDescriptor`] and [`runvil_types::Error`]
//! directly from `runvil_types`. This crate supplies the Plugin contract
//! and the filesystem types a Plugin uses.
//!
//! The `test-support` feature adds `testing::TestCall`, which lends a
//! [`ToolContext`] to a Plugin crate's own tests.
//!
//! ## Invariants
//!
//! - May depend on: `runvil-types`, `runvil-prelude`, and `runvil-vfs` among
//!   workspace crates. It declares no Lua VM, no Engine crate, no async runtime,
//!   no `async-trait`, and no HTTP client. `cargo test -p build-xtask`
//!   enforces the product and container boundaries.
//! - Only `[dev-dependencies]` enable `test-support`, which the
//!   `test-support` leak guard enforces.
//! - Each run opens its Packs through their owning Plugins. A creation
//!   refusal makes a Pack unavailable to that run alone.
//! - Every tool sits under its Pack id, as `web/fetch` sits under `web`.
//!   A tool that does not is dropped from every run's catalog.
//! - [`Pack::ready`] resolves `Ok` once [`Pack::tools`] is complete,
//!   or `Err` with a reason a model can read when the Pack can't serve
//!   now. The Harness awaits it before each run's snapshot, and a Pack
//!   whose `ready` fails is unavailable to that run. A Pack that
//!   recovers serves the runs that start after it does.
//! - [`Pack::ready`] resolves within a bound the Pack owns and
//!   enforces in its own task. It uses no runtime timer, because it may be
//!   polled outside any particular runtime.
//! - [`Pack::ready`] is cancellation-safe, and after its first
//!   resolution it answers at once unless the Pack's state has changed.
//! - [`Pack::ready`] must not panic. A panic is caught at the run's
//!   snapshot, the panic is logged, and the Pack is unavailable to that
//!   run rather than the panic unwinding through the run's setup.
//! - [`Pack::call`] must not block while polled. Every effect of a run
//!   is polled on the same task, so blocking or CPU-heavy work goes to the
//!   Host's runtime. A file operation is the exception: it is synchronous
//!   by design, and the run waits for it. The Harness performs each
//!   operation a call asks for through [`ToolContext::files`] with one
//!   blocking call, between two polls of the call.
//! - [`ToolContext::files`] is a call's one way to the run's files. The
//!   call asks for each file operation through it, so the run's record
//!   holds every file operation of a tool.
//! - A tool whose calls change files sets `changes_files` in its
//!   [`runvil_types::ToolDescriptor`]. The Engine then issues each of its calls alone, in the
//!   order the model listed them, so the changes of one model reply
//!   apply one at a time.
//! - [`Pack::tools`] must not panic. A panic is caught at the run's
//!   snapshot, the panic is logged, and the Pack is unavailable to that
//!   run rather than the panic unwinding through the run's setup.
//! - [`Pack::call`] must not panic. A panicking call's effect is
//!   answered with a fixed `Internal` error. Only the log receives the
//!   panic payload. A Plugin must never unwind across the C contract.
//! - [`Pack::call`] chooses trust per caller. [`runvil_types::ToolOutput::untrusted`]
//!   opts into wrapping attacker-influenced text. A script reads a
//!   `describes_tools` listing verbatim even when marked untrusted.
//! - [`Pack::call`] is cancellation-aware: its future may be dropped
//!   before it finishes, on the occasions its invariants list.
//! - [`Pack::render`] runs in the effect loop with the rules of
//!   [`Pack::call`]: it must not block while polled, it must not panic,
//!   and it is cancellation-aware.
//! - [`Pack::render`] takes and returns plain data. The C contract
//!   passes the section entry, model and offered tools to `RV_PACK_RENDER`.

mod builtin;
mod context;
mod pack;
#[cfg(feature = "test-support")]
pub mod testing;

pub use context::{Approval, PermissionRequest, RenderContext, ToolContext, ToolFiles};
pub use pack::{Pack, PackDescriptor, ReplayCall};

pub use runvil_prelude::NativePrelude;
pub use runvil_vfs::{Entry, FileType, PathReason, Stat, VfsError, VfsOp, VfsOutcome};

/// Pack identities reserved for the Harness.
pub mod detail {
    pub use crate::builtin::BuiltinPack;
}
