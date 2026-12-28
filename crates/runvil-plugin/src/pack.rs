//! Runtime Pack instances and loaded descriptors.
use std::fmt;
use std::sync::Arc;

use runvil_types::{BoxFuture, Error, PackId, ToolCallOrigin, ToolDescriptor, ToolOutput};

use crate::{NativePrelude, RenderContext, ToolContext};

/// A completed historical call. The observer may rebuild private state only.
/// The recorder has accepted the answer. It cannot be replaced by this call.
#[derive(Debug, Clone, Copy)]
pub struct ReplayCall<'a> {
    /// Canonical catalog identity, independent of a model-facing alias.
    pub tool: &'a runvil_types::ToolId,
    /// The arguments that matched the recorded request.
    pub args: &'a serde_json::Value,
    /// The original script or model caller and section entry.
    pub origin: &'a ToolCallOrigin,
    /// Model that requested the call, absent for a script.
    pub model: Option<&'a runvil_types::ModelDescriptor>,
    /// Saved output or failure. A dropped call has no result.
    pub result: Option<&'a Result<ToolOutput, Error>>,
}

/// One run's instance of a Pack: the tools it offers and the calls it
/// performs.
///
/// Each run makes its own instance. The run's effects share it behind an `Arc`, so
/// an implementation is `Send + Sync`. Cleanup, such as closing what the
/// instance opened for its run, goes in the implementation's `Drop`, which
/// runs when the run ends. There is no shutdown hook.
///
/// [`ready`](Pack::ready), [`call`](Pack::call), and
/// [`render`](Pack::render) each return a [`BoxFuture`], so the Harness
/// can hold Packs as `dyn Pack`. An implementation wraps its body in
/// `Box::pin(async move { ... })`.
pub trait Pack: Send + Sync {
    /// Returns the tools the Pack offers now.
    ///
    /// The Harness reads the list once, when the run takes its snapshot
    /// after it awaits [`ready`](Pack::ready), so a Pack whose tools
    /// change returns its current list, and a Pack still coming up
    /// returns what it has so far. Each tool id starts with its Pack id, as in `web/fetch`.
    /// The Harness drops malformed ids, ids outside that Pack and repeats
    /// of an earlier valid id. Dispatch nested tools by full identity:
    /// `web/cache/read` and `web/page/read` share their last segment.
    /// A tool whose calls change files sets `changes_files` in its info,
    /// so the calls of one model reply run it alone, in the order the
    /// model listed them.
    /// - `tools` must not panic. The Harness catches the panic at the
    ///   run's snapshot, logs it, and treats the Pack as unavailable to
    ///   that run.
    fn tools(&self) -> Vec<ToolDescriptor>;

    /// Public details needed to restore this catalog without discovery.
    fn catalog_metadata(&self) -> serde_json::Value {
        serde_json::Value::Null
    }

    /// Resolves once the Pack's tool list is complete, or with the
    /// reason it can't serve now.
    ///
    /// The Harness awaits the `ready` of each of a run's instances
    /// together before the run reads [`tools`](Pack::tools). A Pack whose
    /// `ready` fails is unavailable to that run, with the error's message
    /// as the reason. The default resolves `Ok(())` at once, for a Pack
    /// whose tools are known at creation.
    ///
    /// # Invariants
    ///
    /// - `ready` resolves `Ok` once [`tools`](Pack::tools) is complete,
    ///   or `Err` with a reason a model can read when the Pack can't serve
    ///   now.
    /// - `ready` resolves within a bound the Pack owns. The Pack's own
    ///   task enforces that bound, and `ready` uses no runtime timer,
    ///   because it may be polled outside any particular runtime.
    /// - `ready` is cancellation-safe: a cancel drops it unresolved. After
    ///   its first resolution it answers at once unless the Pack's state
    ///   has changed.
    /// - `ready` must not panic. The Harness catches the panic at the
    ///   run's snapshot, logs it, and treats the Pack as unavailable to
    ///   that run.
    ///
    /// # Errors
    /// Returns an [`Error`], whose prose is safe to show the model, when the
    /// Pack can't offer its tools now, such as when the backend it connects
    /// to refuses it or is down.
    fn ready(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }

    /// Restores private state for a catalog tool that opts into replay.
    /// This runs synchronously before resume. Admit bounded local work only.
    ///
    /// # Errors
    /// Refusal stops reconstruction. Opting in requires an implementation.
    fn observe_replay(&self, call: ReplayCall<'_>) -> Result<(), Error> {
        Err(Error::from_text(
            runvil_types::ErrorCode::ToolOther,
            format!("tool {} opted into replay without an observer", call.tool),
        ))
    }

    /// Performs one tool call.
    ///
    /// `cx` names the called tool and lends the call's files and its
    /// origin. The Plugin receives the resources read at the start of
    /// this call. `args` is the JSON the model or the script passed.
    ///
    /// # Invariants
    ///
    /// - `call` must not block while polled. The Harness polls every
    ///   effect of a run on the same task, so blocking or CPU-heavy work
    ///   goes to the Host's runtime, without the files. A call awaits
    ///   each operation it asks for through [`ToolContext::files`], and
    ///   the Harness performs it between two polls of the call.
    /// - `call` must not panic. If it does, the Harness answers its effect
    ///   with a fixed `Internal` error and logs the panic payload separately.
    /// - Choose trust for the caller. [`ToolOutput::untrusted`] opts
    ///   into wrapping attacker-influenced data. For example, MCP marks
    ///   server results untrusted for a model and trusted for a script.
    /// - `call` is cancellation-aware. The Harness drops the returned
    ///   future on a stop, when the run ends (a cancel included), and when
    ///   the task that made the call ends early: it is canceled, its owner
    ///   ends, or an ancestor is aborted. Only a stop spares a call whose
    ///   tool's info sets `survives_stop`. After a stop or a task's
    ///   early end, the run goes on.
    /// - `call` must not wait for another call of the same run to finish.
    ///   The Harness runs a bounded number of a run's tool calls at once
    ///   and holds the rest, so a call that waits on one held behind it can
    ///   stall the run until a stop or a cancel.
    ///
    /// # Errors
    /// Returns an [`Error`] with a tool code when the call rejects the
    /// arguments, its backend refuses, or its transport fails. Use
    /// [`Error::from_text`] for text safe to show the model.
    fn call<'a>(
        &'a self,
        cx: ToolContext<'a>,
        args: serde_json::Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>>;

    /// Returns the tools the model sees, given the tools a section offered
    /// from this Pack in one set.
    ///
    /// A section offers tools in two sets: statically, into the tool list
    /// every round of the section sends, or dynamically. `cx` names the
    /// section entry and the model of its first round, and `offered` holds
    /// the tools the section offered from this Pack in one set. A render
    /// may rename or re-describe an offered tool, drop it, and add model-only
    /// tools under its own Pack id. Every catalog tool it returns is one
    /// the section offered in that set. It keeps its catalog flags, such
    /// as `survives_stop`, whatever the render sets, and it keeps the
    /// parameters it was offered with, so one catalog name always means one
    /// parameter schema: a tool with other parameters is a model-only tool
    /// under a name of its own. A model-only tool takes the flags the
    /// render gives it. It receives the same inputs for either set, and a
    /// set the Pack was not offered into is not rendered. The default
    /// returns `offered` unchanged.
    ///
    /// # Errors
    /// Returns an [`Error`], whose prose is safe to show the model, when the
    /// Pack cannot render for this model. The Harness logs it, and the round
    /// that asked for the render ends as canceled, as it does when the
    /// render panics or is dropped.
    ///
    /// # Invariants
    ///
    /// - `render` runs in the effect loop with [`call`](Pack::call)'s
    ///   rules: it must not block while polled, it must not panic, and it
    ///   is cancellation-aware.
    fn render<'a>(
        &'a self,
        _cx: RenderContext<'a>,
        offered: Vec<ToolDescriptor>,
    ) -> BoxFuture<'a, Result<Vec<ToolDescriptor>, Error>> {
        Box::pin(async move { Ok(offered) })
    }

    /// Returns this Pack instance's native prelude opener, when the Pack
    /// defines a native prelude (`RV_PACK_OPEN`). The default returns
    /// `None`. The Harness collects the opener once during preparation.
    /// Each section VM of a declaring prompt invokes it before Lua source.
    fn native_prelude(&self) -> Option<NativePrelude> {
        None
    }
}

/// Pack metadata shared by a load and its readers.
/// Cloning a descriptor keeps the text readable after the Plugin unloads.
#[derive(Clone)]
pub struct PackDescriptor {
    /// Fully qualified `vendor/name`, with the Pack id after the slash.
    pub fqn: Arc<str>,
    /// Optional Lua source for prompts that declare this Pack.
    pub prelude: Option<Arc<str>>,
    /// One line for the Pack listing.
    pub description: Arc<str>,
    /// Nonempty Pack notes take precedence over notes returned by the Plugin.
    pub help: Option<Arc<str>>,
}

impl PackDescriptor {
    /// Returns the Pack id when both segments of `vendor/name` are valid.
    /// Registration separately checks reserved ids and conflicts.
    #[must_use]
    pub fn pack_id(&self) -> Option<PackId> {
        let (vendor, name) = self.fqn.split_once('/')?;
        PackId::parse(vendor).ok()?;
        PackId::parse(name).ok()
    }
}

impl fmt::Debug for PackDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackDescriptor")
            .field("fqn", &self.fqn)
            .field("description", &self.description)
            .field("prelude", &self.prelude.is_some())
            .field("help", &self.help.is_some())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::PackDescriptor;

    #[test]
    fn descriptor_checks_both_segments_independently_of_registration() {
        let mut descriptor = PackDescriptor {
            fqn: "acme.corp/search".into(),
            description: "".into(),
            prelude: None,
            help: None,
        };
        assert_eq!(descriptor.pack_id().unwrap().as_str(), "search");
        for invalid in ["search", "/search", "Bad/search", "acme/", "a/b/c"] {
            descriptor.fqn = invalid.into();
            assert_eq!(descriptor.pack_id(), None);
        }
    }
}
