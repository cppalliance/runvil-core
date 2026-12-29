//! What a Plugin offers: the [`PackInfo`] that names each of its Packs,
//! and the [`Pack`] trait one run's instance of a Pack implements.

use std::future::Future;
use std::pin::Pin;

use crate::lua::{LuaError, LuaPrelude, LuaValue};
use crate::tool::{Caller, ToolCall, ToolError, ToolErrorKind, ToolOutput};
use crate::{Refusal, ToolInfo};

/// A boxed future that is `Send`, which [`Pack::call`] returns. An
/// implementation wraps its body in `Box::pin(async move { ... })`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One journaled tool answer. All fields borrow the Host's record for this call only.
/// A Pack receives no file access, live resources or reply channel on replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayCall<'a> {
    /// The Pack-local catalog name used in [`ToolCall::tool`].
    pub tool: &'a str,
    /// The original arguments as JSON.
    pub arguments: &'a str,
    /// Who requested the call.
    pub caller: Caller,
    /// Section that made the call.
    pub section: &'a str,
    /// Section entry, or empty if absent.
    pub entry: &'a str,
    /// The model JSON object, or empty if absent.
    pub model: &'a str,
    /// The answer that the Host will return unchanged.
    pub outcome: ReplayOutcome<'a>,
}

/// How the original tool call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayOutcome<'a> {
    /// The tool returned output.
    Success {
        /// Output before wrapping as untrusted data.
        text: &'a str,
        /// Whether the original output was trusted.
        trusted: bool,
    },
    /// The tool failed.
    Error {
        /// The original category of failure.
        kind: ToolErrorKind,
        /// The message the tool returned.
        message: &'a str,
    },
    /// The call ended without a result.
    Dropped,
}

/// How to prepare a dynamic execution catalog.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Preparation {
    /// At least one prompt declares this Pack. Await discovery.
    Required,
    /// Undeclared Pack. Use only tools already available.
    Extra,
    /// Reconstruct the recorded catalog without I/O.
    Restore {
        /// Pack-local, unstamped definitions.
        tools: Vec<ToolInfo>,
        /// Public information supplied by the original preparation.
        metadata: serde_json::Value,
    },
}

pub(crate) type Pending = BoxFuture<'static, Result<serde_json::Value, Refusal>>;

/// A Pack described as data, which a Plugin lists in
/// [`Plugin::PACKS`](crate::Plugin::PACKS).
///
/// ```text
/// const PACKS: &'static [PackInfo] =
///     &[PackInfo::new("acme/url").description("Fetch and search the web")];
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PackInfo {
    /// The Pack's name: a vendor and a Pack id joined by `/`, such as
    /// `acme/url`, each 1 to 64 bytes of lowercase ASCII letters, digits,
    /// `-`, `_`, and `.`. The Pack id prefixes the id of every tool the
    /// Pack offers, as in `url/fetch`.
    pub name: &'static str,
    /// One line saying what the Pack offers: at most 1024 bytes with no
    /// control characters. Empty unless set.
    pub description: &'static str,
    /// Optional Lua source run after [`Pack::open`] in the Pack's prelude
    /// environment, at most 65536 bytes. Empty unless set.
    pub lua_prelude: &'static str,
    /// Optional UTF-8 Markdown about capabilities and preludes, at most
    /// 131072 bytes (128 KiB), with headings starting at `#`. Describe
    /// capabilities independently of the model. At render time a Plugin
    /// may shorten tool descriptions for a smaller context window or adapt
    /// metadata to the model. Supply generic schemas separately through
    /// [`Plugin::tools`](crate::Plugin::tools).
    pub help: &'static str,
}

impl PackInfo {
    /// Names the Pack `name`, with an empty description, no Lua prelude,
    /// and empty help.
    #[must_use]
    pub const fn new(name: &'static str) -> PackInfo {
        PackInfo {
            name,
            description: "",
            lua_prelude: "",
            help: "",
        }
    }

    /// Sets the one line saying what the Pack offers.
    #[must_use]
    pub const fn description(self, description: &'static str) -> PackInfo {
        PackInfo {
            description,
            ..self
        }
    }

    /// Sets the Lua source run after [`Pack::open`] in each section VM of a
    /// prompt that declares the Pack.
    #[must_use]
    pub const fn lua_prelude(self, lua_prelude: &'static str) -> PackInfo {
        PackInfo {
            lua_prelude,
            ..self
        }
    }

    /// Sets the Pack's model-independent capability and prelude Markdown.
    /// Supply generic schemas through [`Plugin::tools`](crate::Plugin::tools).
    #[must_use]
    pub const fn help(self, help: &'static str) -> PackInfo {
        PackInfo { help, ..self }
    }
}

/// One run's instance of a Pack: the tools it offers and the calls it
/// performs.
///
/// The Host makes an instance for each run that holds the Pack, through
/// [`PluginRun::new_pack`](crate::PluginRun::new_pack) or
/// [`Plugin::new_pack`](crate::Plugin::new_pack), and drops it when the
/// run ends, after every call on it has ended. Cleanup goes in the
/// implementation's `Drop`. Calls of one instance may run at the same
/// time on different threads, so an implementation is `Send + Sync`.
pub trait Pack: Send + Sync + 'static {
    /// The tools this instance offers its run. The Host reads the list
    /// once, after [`Self::prepare`] completes or immediately for a static
    /// Pack. The list stays fixed for the run.
    fn tools(&self) -> Vec<ToolInfo>;

    /// Return a future when tools depend on discovery. `resources` holds
    /// the Host's JSON object snapshot captured at `RV_PACK_NEW` (`"{}"`
    /// when empty or restoring), reused across every `RV_PACK_PREPARE`
    /// poll. Copy anything kept past return; never log it. Publish the
    /// catalog before resolving with public, journal-safe metadata (null
    /// if unused). Dropping the future cancels only this wait. Static
    /// Packs return None.
    fn prepare(
        &self,
        _mode: Preparation,
        _resources: &str,
    ) -> Option<BoxFuture<'static, Result<serde_json::Value, Refusal>>> {
        None
    }

    /// Restore private state from a recorded answer for a catalog tool with
    /// [`ToolInfo::observe_replay`] set. The Host delivers one observation for
    /// each accepted answer on replay, in answer order, before live continuation.
    /// Validate and admit local work here. Return promptly without waiting for
    /// background work or reissuing the original tool call.
    ///
    /// # Errors
    /// Refuse when restoration would leave inconsistent state. The Host aborts
    /// reconstruction on refusal. By default an opted-in tool refuses replay.
    fn observe_replay(&self, _call: ReplayCall<'_>) -> Result<(), Refusal> {
        Err(Refusal::new(
            "the Pack declared observe_replay but has no observer",
        ))
    }

    /// Performs one call of the tool `call` names.
    ///
    /// The Host runs the returned future one step at a time: each step
    /// polls it once, and a `Pending` ends the step and parks the call.
    /// The Host sends the next step when the future's waker is woken, so
    /// the future may wait on a waker like any Rust future: on a timer, a
    /// channel, or a task on a runtime the Plugin owns, each of which
    /// wakes it from a thread of the Plugin. A future that returns
    /// `Pending` without arranging a wake, and without a file or permission request,
    /// parks for good.
    ///
    /// A step that works for long, or blocks, stalls its run, and the
    /// Host can abandon a call only between steps, which drops the
    /// future. So a long job awaits [`next_step`](crate::next_step) every
    /// so often, and a call that waits on something outside its run
    /// awaits it and blocks no step for it.
    ///
    /// The future may hand its waker to a thread of the Plugin, which may
    /// hold it past the call's end, because the Host keeps the waker
    /// valid until the Plugin is unloaded: a wake that comes late does
    /// nothing for the call. Dropping the Plugin instance stops every
    /// thread that holds one, as it stops every thread of the Plugin.
    ///
    /// The future reaches the run's files through the file methods of
    /// `call`. Awaiting one ends the step with a request to the Host, and
    /// the Host sends the next step when the answer is ready. An answer
    /// comes only with a step, so a file method is awaited inside the
    /// returned future. This function returns before that future is first
    /// polled, so it can make the future of a file method and cannot have
    /// its answer. A file future gets its answer only when a step polls
    /// it, so it does not work inside a set that polls a child only after
    /// that child's waker fired, such as `FuturesUnordered`.
    ///
    /// A panic in the future ends the call as a failure and never unwinds
    /// into the Host.
    ///
    /// # Errors
    /// Returns a [`ToolError`], whose message a model reads, when the call
    /// rejects its arguments or fails.
    fn call<'a>(&'a self, call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>>;

    /// Lists the tools a model is shown, given the tools a section
    /// offered from this Pack. The Host calls it when a section entry's
    /// first model round is about to advertise its tools, once for each of
    /// the entry's two sets of tools that holds a tool of this Pack, with
    /// the same [`RenderContext`] each time. What it lists stays fixed for
    /// that section entry. The default lists `offered` as it came.
    ///
    /// Describe capabilities independently of the model in [`PackInfo::help`].
    /// At render time a Plugin may shorten tool descriptions for a smaller
    /// context window or adapt metadata to the model. Render-only names
    /// are model-specific. A render requires an offered catalog tool,
    /// which may set [`ToolInfo::model_only_call`].
    ///
    /// `offered` holds the catalog tools of this Pack the section offered
    /// in this set, as [`Pack::tools`] listed them. The answer decides
    /// what the model sees:
    ///
    /// - A tool left out of the answer is not shown.
    /// - A tool listed under the `name` of an offered tool is that catalog
    ///   tool. It may take another `wire_name`, `description`, or metadata,
    ///   and its `input_schema` stays equal to the offered schema, so one
    ///   catalog name always means one input schema. Lua can call it by its
    ///   id, whatever the model is shown.
    /// - A tool listed under a name that no tool of this instance's catalog
    ///   has is a model-facing tool: only a model calls it, and no script
    ///   can name it. It is how a model is shown another `input_schema` than
    ///   the catalog's, under a name of its own, and [`Pack::call`] answers
    ///   its calls by that name. It takes the flags it is given, so a
    ///   model-facing tool that changes files says so with
    ///   [`ToolInfo::with_changes_files`].
    /// - A catalog tool the section did not offer in this set may not be
    ///   listed, under its own name or any other that the catalog has: the
    ///   Host fails the round that asked for the render.
    ///
    /// It returns promptly: it does not block and does no I/O. It may
    /// run on any thread and at the same time as calls of this instance.
    /// A panic in it ends the render as a refusal and never unwinds into
    /// the Host.
    ///
    /// # Errors
    /// Returns a [`Refusal`], whose reason a model can read, when the Pack
    /// cannot render for this model. The round that asked for the render
    /// then fails.
    fn render(
        &self,
        cx: &RenderContext<'_>,
        offered: Vec<ToolInfo>,
    ) -> Result<Vec<ToolInfo>, Refusal> {
        let _ = cx;
        Ok(offered)
    }

    /// Runs the Pack's native prelude in a section VM of a prompt that
    /// declares the Pack under `uses:`.
    ///
    /// Every field set on `env` (the Pack's prelude environment table)
    /// becomes a global in the section VM once this method and any
    /// [`PackInfo::lua_prelude`] finish. The default returns
    /// `RV_ERR_UNSUPPORTED`, which tells the Host the Pack has no native
    /// prelude.
    ///
    /// # Errors
    /// Returns a [`LuaError`] when a Lua operation fails or the prelude
    /// raises an error.
    fn open<'a>(
        &self,
        lua: &LuaPrelude<'a>,
        env: LuaValue<'a>,
        pack_id: &str,
    ) -> Result<(), LuaError> {
        let _ = (lua, env, pack_id);
        Err(LuaError::from_status(
            runvil_plugin_sys::RV_ERR_UNSUPPORTED,
            "",
        ))
    }
}

/// What a [`Pack`] learns about the section entry it renders for, in
/// [`Pack::render`].
///
/// A section entry is one execution of a section. The entry point builds
/// the context from what the Host lends for the call, and a Pack keeps
/// none of it past the call. A later version adds facts as new fields, so
/// a Pack reads the fields it names and matches no other way.
#[derive(Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenderContext<'a> {
    /// The section entry, the value a prompt's Lua reads as `sys.id`.
    pub entry: &'a str,
    /// JSON describing the first loop round's model: `server`, `name`,
    /// `description` and `thinking`, plus `context` (the window in tokens)
    /// and `provider` when known. `thinking` describes capability (`"always"`,
    /// `"switchable"` or `"never"`). The Harness also uses `"never"` for
    /// unknown support. The prompt selects effort and thinking budget
    /// separately. Ignore unfamiliar keys so the Host can add facts later.
    pub model: &'a str,
    resources: &'a str,
}

impl std::fmt::Debug for RenderContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderContext")
            .field("entry", &self.entry)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl<'a> RenderContext<'a> {
    /// A context for the section entry `entry` and the model `model`, with
    /// `"{}"` resources, for a Pack author who calls [`Pack::render`] in a
    /// test without a Host.
    #[must_use]
    pub fn new(entry: &'a str, model: &'a str) -> RenderContext<'a> {
        RenderContext {
            entry,
            model,
            resources: "{}",
        }
    }

    /// Sets the Host's JSON object resources lent for this render.
    #[must_use]
    pub fn with_resources(mut self, resources: &'a str) -> RenderContext<'a> {
        self.resources = resources;
        self
    }

    /// The Host's resources for this render as UTF-8 JSON object text.
    /// The text can hold secrets; never log it or quote it in errors.
    #[must_use]
    pub fn resources(&self) -> &'a str {
        self.resources
    }
}

/// One run's instance of a Pack as `call->pack_run` holds it: a thin
/// pointer to this is what crosses the C boundary.
pub(crate) struct PackRun {
    pub(crate) pack: Box<dyn Pack>,
    pub(crate) pending: Option<Pending>,
}
