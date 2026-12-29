//! `runvil-plugin-sdk` - write a Plugin in safe Rust. Implement [`Plugin`]
//! for the type that holds the Plugin's state and [`Pack`] for each Pack
//! it offers, then give the Harness the Plugin's entry point: a library
//! Plugin exports it with [`export_plugin!`], and a Host that links the
//! Plugin in hands [`entry::<P>`](entry) to the Harness directly.
//!
//! ```text
//! use runvil_plugin_sdk::{
//!     BoxFuture, Pack, PackInfo, Plugin, Refusal, ToolCall, ToolError, ToolInfo, ToolOutput,
//!     export_plugin,
//! };
//!
//! #[derive(Debug)]
//! pub struct Hello;
//!
//! impl Plugin for Hello {
//!     const NAME: &'static str = "hello";
//!     const VERSION: &'static str = env!("CARGO_PKG_VERSION");
//!     const PACKS: &'static [PackInfo] = &[PackInfo::new("acme/hello")];
//!
//!     fn load(_resources: &str) -> Result<Hello, Refusal> {
//!         Ok(Hello)
//!     }
//!
//!     fn new_pack(&self, _pack: &str, _resources: &str) -> Result<Box<dyn Pack>, Refusal> {
//!         Ok(Box::new(Greeter))
//!     }
//!
//!     fn tools(&self, _pack: &str) -> Vec<ToolInfo> {
//!         greeting_tools()
//!     }
//! }
//!
//! fn greeting_tools() -> Vec<ToolInfo> {
//!     vec![ToolInfo::new(
//!         "greet",
//!         "Returns a greeting.",
//!         serde_json::json!({"type": "object", "properties": {}}),
//!     )]
//! }
//!
//! struct Greeter;
//!
//! impl Pack for Greeter {
//!     fn tools(&self) -> Vec<ToolInfo> {
//!         greeting_tools()
//!     }
//!
//!     fn call<'a>(&'a self, _call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
//!         Box::pin(async { Ok(ToolOutput::trusted("Hello.")) })
//!     }
//! }
//!
//! export_plugin!(Hello);
//! ```
//!
//! The entry point speaks the C contract in [`sys`] and keeps its rules
//! for the Plugin: it checks the Host's version, describes the Plugin
//! exactly once, inserts its Packs, frees every instance and every call's
//! state on the path the contract names, and never lets a panic unwind
//! into the Host.
//!
//! A tool call is the future [`Pack::call`] returns, and it waits as any
//! Rust future does. The entry point polls it once per step, with a
//! waker over the Host's waker for the call. A `Pending` parks the call,
//! and the Host sends the next step when something wakes the future: a
//! timer, a channel, or a task on a runtime the Plugin owns. A future
//! that returns `Pending` without arranging a wake, and without a file
//! request, parks for good. A long job awaits [`next_step`], which ends
//! the step and wakes the call for the next one.
//!
//! [`ToolCall::caller`], [`ToolCall::section`], [`ToolCall::entry`], and
//! [`ToolCall::model`] tell the tool who asked for the call and where:
//! whether a model round or a section's Lua script called it, the name
//! of that section and its entry (`sys.id`), and, for a model call, the
//! JSON text describing that round's model. [`ToolCall::resources`] lends
//! what the Host offers every Plugin, such
//! as the address and the key of a service: the JSON text of an object
//! keyed by resource name, as it was when the call started.
//!
//! A tool reaches the files of its run through its [`ToolCall`]. It
//! reads them with [`stat`](ToolCall::stat), [`list`](ToolCall::list),
//! [`read`](ToolCall::read), and [`read_range`](ToolCall::read_range),
//! and it changes them with [`write`](ToolCall::write),
//! [`append`](ToolCall::append), [`mkdir`](ToolCall::mkdir),
//! [`remove`](ToolCall::remove), [`rename`](ToolCall::rename), and
//! [`copy`](ToolCall::copy). Each method returns a [`FileFuture`].
//! Awaiting it hands the request to the Host and ends the step, and a
//! later step goes on with the answer. The run's policy applies to every
//! request, and one that fails resolves to a [`FileError`] that leaves
//! the call running. A tool that changes files says so with
//! [`ToolInfo::with_changes_files`], and the Host then runs each of its
//! calls by itself among the calls one reply of a model asks for.
//!
//! A Pack may shape what a model is shown with [`Pack::render`]. The Host
//! calls it when a section entry's first model round is about to
//! advertise its tools, with the section entry, the model as JSON text,
//! and the catalog tools the section offered from the Pack. The answer
//! lists the tools the model sees. A tool listed under the name of an
//! offered tool is that catalog tool: it may take another wire name,
//! description, or metadata, and its input schema stays equal to the
//! offered schema, so one catalog name always means one input schema. A
//! tool listed under a name that no tool of the instance's catalog has is
//! a model-facing tool, which only a model calls and which a Pack answers
//! by its own name. A catalog tool the section did not offer in this set
//! may not be listed. A Pack that does not override `render` shows the
//! offered tools as they are.
//!
//! The `test-support` feature adds `testing`, a fake Host for a Plugin
//! crate's own tests.
//!
//! ## Invariants
//!
//! - Depends on `runvil-plugin-sys`, `serde`, and `serde_json`, and
//!   re-exports `runvil-plugin-sys` as [`sys`].
//! - The crate's `unsafe` sits in [`entry`] and its child modules, the
//!   code [`export_plugin!`] expands to, and `testing`. A Plugin written
//!   against it needs none.
//! - What the Host lends in the answer to a file request is copied before
//!   the step polls the call's future, and the caller, the tool name, the
//!   arguments, the Host's resources, the section, the entry, and the
//!   model are copied on a call's first step, so nothing a Plugin holds
//!   points into the Host's memory.
//! - The Host's resources can hold a key. They sit in one private type
//!   whose `Debug` prints none of them, so no `Debug` of a [`ToolCall`]
//!   or of the fake Host's values does.
//! - A call's future is polled with a waker over the Host's waker for the
//!   call. The Host keeps that waker valid until the Plugin is unloaded,
//!   so a wake takes no lock here and may come late, from any thread.
//!   The SDK itself wakes a call in two places: in [`next_step`], and
//!   when the Host refuses a request, whose failure no answer would
//!   bring.
//! - A panic loading, attaching, starting a run, making a Pack or
//!   observing replay or answering help becomes a refusal. A panic in [`Pack::render`] refuses that
//!   render, a panic in a tool call ends that call as a failure, and a
//!   panic while something the Plugin owns drops stays inside the Plugin;
//!   none unwinds across the C boundary.
//! - The Plugin instance is made on the loading thread, may be dropped on
//!   any thread, and makes Pack instances on any thread, so [`Plugin`]
//!   requires `Send + Sync`. Calls of one Pack instance may run at the
//!   same time, so [`Pack`] requires them too.

#![expect(
    unsafe_code,
    reason = "the C entry point reads the contract's raw pointers"
)]

mod entry;
mod file;
mod lua;
mod names;
mod pack;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
mod tool;
mod tool_info;

pub use entry::entry;
pub use file::{DirEntry, FileError, FileErrorKind, FileFuture, FileType, Stat};
pub use lua::{LuaError, LuaKind, LuaPrelude, LuaValue, drop_userdata};
pub use pack::{BoxFuture, Pack, PackInfo, Preparation, RenderContext, ReplayCall, ReplayOutcome};
pub use runvil_plugin_sys as sys;
pub use tool::{
    Caller, NextStep, PermissionRequest, ToolCall, ToolError, ToolErrorKind, ToolOutput, next_step,
};
pub use tool_info::ToolInfo;

/// A loaded Plugin shared across Hosts and executions.
///
/// The application loads a Plugin once through [`Plugin::load`] and
/// unloads it by dropping the instance after all Hosts detach. Each
/// Host may run multiple prompts concurrently. Clone only the shared
/// data each child needs through [`Arc`](std::sync::Arc).
/// The drop may come on any thread, and it must stop every thread the
/// Plugin started and release everything the Plugin holds before it
/// returns: a library Plugin's library closes right after, and a thread
/// still running crashes the process. The waker of every tool call is
/// gone once the drop returns too, so nothing the Plugin leaves behind
/// may wake one.
pub trait Plugin: Send + Sync + Sized + 'static {
    /// The name the Plugin reports: 1 to 64 bytes of lowercase ASCII
    /// letters, digits, `-`, `_`, and `.`, such as `acme-url`. A name the
    /// Host would reject fails the build of [`entry::<Self>`](entry).
    const NAME: &'static str;

    /// The version the Plugin reports: 1 to 64 bytes with no control
    /// characters, such as `1.4.0`. A version the Host would reject fails
    /// the build of [`entry::<Self>`](entry).
    const VERSION: &'static str;

    /// The Packs the Plugin inserts as it loads, none unless it names
    /// some. Two Packs with one name, or a name or description the Host
    /// would reject, fail the build of [`entry::<Self>`](entry).
    const PACKS: &'static [PackInfo] = &[];

    /// Makes the instance, once, on the thread the Host loads the Plugin
    /// on, with the Host's startup resources as UTF-8 JSON object text
    /// (`"{}"` when empty). Copy only the entries needed by this Plugin.
    /// Never log `resources` or quote it in errors. What every run shares,
    /// such as a connection pool, belongs in it.
    ///
    /// # Errors
    /// Returns a [`Refusal`] to decline the load; the Host reports its
    /// reason and never unloads the Plugin.
    fn load(resources: &str) -> Result<Self, Refusal>;

    /// Attaches one Host with that Host's resources as UTF-8 JSON object
    /// text (`"{}"` when empty), including when this Plugin offers zero
    /// Packs. The default `Ok(None)` uses [`Plugin::new_pack`] directly.
    /// Return `Ok(Some(host))` to make Packs through [`PluginRun::new_pack`].
    /// Return promptly on any thread.
    ///
    /// # Errors
    /// A refusal makes the Plugin unavailable to this Host.
    fn attach_host(&self, resources: &str) -> Result<Option<Box<dyn PluginHost>>, Refusal> {
        let _ = resources;
        Ok(None)
    }

    /// Makes one run's instance of the Pack named `pack`, one of
    /// [`Plugin::PACKS`], with the operation's resources as UTF-8 JSON
    /// object text (`"{}"` when empty or restoring). The Host calls it
    /// while it prepares a run, on any thread, so it returns promptly: it
    /// does not block and does no I/O. Implement it for stateless
    /// attachments. The default refuses.
    ///
    /// # Errors
    /// Returns a [`Refusal`], whose reason a model can read, when the run
    /// goes without the Pack.
    fn new_pack(&self, pack: &str, resources: &str) -> Result<Box<dyn Pack>, Refusal> {
        let _ = resources;
        Err(Refusal::new(format!(
            "the Plugin {} makes no instance of the Pack {pack}",
            Self::NAME
        )))
    }

    /// Generic schemas for `pack` in model-independent help. The Host can
    /// ask before attaching, without making a Pack or rendering tools.
    /// Share static schema constructors with [`Pack::tools`]. Dynamic
    /// Packs can describe capabilities in [`PackInfo::help`] instead.
    fn tools(&self, pack: &str) -> Vec<ToolInfo> {
        let _ = pack;
        Vec::new()
    }

    /// Optional UTF-8 Markdown prompt-authoring notes for the tool named
    /// `tool` inside the Pack named `pack` (at most 131072 bytes, with
    /// headings starting at `#`).
    ///
    /// Called on the cold path by `RV_PACK_HELP` when a Host builds
    /// documentation for prompt authors, without making a Pack instance.
    /// Return `""` when the tool has no extra authoring notes beyond its
    /// [`ToolInfo`] description and schema.
    #[expect(
        clippy::unnecessary_literal_bound,
        reason = "implementations may borrow help text stored on self"
    )]
    fn tool_help(&self, pack: &str, tool: &str) -> &str {
        let _ = (pack, tool);
        ""
    }
}

/// One Host's attachment. Dropped after all its executions finish.
pub trait PluginHost: Send + Sync + 'static {
    /// Begins a distinct run for each execution that uses this Plugin,
    /// at the first eligible Pack, with the run's resources as UTF-8 JSON
    /// object text (`"{}"` when empty). Runs may overlap on the same Host.
    /// Return promptly on any thread.
    ///
    /// # Errors
    /// A refusal applies to all this Plugin's Packs in this execution.
    fn begin_run(&self, resources: &str) -> Result<Box<dyn PluginRun>, Refusal>;
}

/// State shared by this Plugin's Packs in one execution. Dropped after
/// all its Pack instances, including when every creation fails.
pub trait PluginRun: Send + Sync + 'static {
    /// Makes one instance of `pack` from [`Plugin::PACKS`] with the
    /// operation's resources as UTF-8 JSON object text (`"{}"` when empty
    /// or restoring). Return promptly on any thread, without blocking or
    /// doing I/O.
    ///
    /// # Errors
    /// A refusal skips this Pack in this execution.
    fn new_pack(&self, pack: &str, resources: &str) -> Result<Box<dyn Pack>, Refusal>;
}

/// The reason a Plugin declined an operation, for the Host to report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    reason: String,
}

impl Refusal {
    /// The contract's bound on a reason, in bytes.
    pub const MAX_REASON: usize = runvil_plugin_sys::RV_MAX_LINE;

    /// A refusal with `reason`, cut to [`Refusal::MAX_REASON`] bytes at a
    /// character boundary, because the Host rejects a longer reason as a
    /// misuse.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Refusal {
        let mut reason = reason.into();
        let kept = names::cut(&reason, Refusal::MAX_REASON).len();
        reason.truncate(kept);
        Refusal { reason }
    }

    /// The reason the Host reports.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// Exports the entry point of the Plugin type `$plugin` as
/// `runvil_plugin`, the one symbol the Harness resolves in a library
/// Plugin.
///
/// Use it once, at the root of a crate built as a `cdylib`. A Plugin that
/// is also linked into a Host puts it behind a Cargo feature of its own,
/// because two linked Plugins exporting `runvil_plugin` cannot share one
/// binary; the Host hands [`entry::<P>`](entry) to the Harness instead.
#[macro_export]
macro_rules! export_plugin {
    ($plugin:ty) => {
        /// The entry point the Harness resolves in this library Plugin.
        ///
        /// # Safety
        /// `call` must follow the C contract in `runvil_plugin.h`.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn runvil_plugin(
            call: *mut $crate::sys::RvCall,
        ) -> $crate::sys::RvStatus {
            // SAFETY: the caller follows the C contract, which is all
            // `entry` requires.
            unsafe { $crate::entry::<$plugin>(call) }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::Refusal;

    #[test]
    fn a_short_reason_is_kept_whole() {
        assert_eq!(
            Refusal::new("no key configured").reason(),
            "no key configured"
        );
    }

    #[test]
    fn a_long_reason_is_cut_at_a_character_boundary() {
        // 'é' is two bytes, so byte 1024 falls inside one.
        let reason = format!("a{}", "é".repeat(600));
        let refusal = Refusal::new(reason);
        assert_eq!(refusal.reason().len(), 1023);
        assert!(refusal.reason().ends_with('é'));
    }
}
