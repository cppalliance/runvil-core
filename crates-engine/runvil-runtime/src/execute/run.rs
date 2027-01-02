//! Exchanges effects, answers, messages, and events between a running prompt
//! and its caller.
//!
//! Reach for this module to drive one parsed prompt through [`Run`]'s loop of
//! [`Run::step`] and [`Run::resume`], deliver external messages with
//! [`Run::deliver`], report file requests from open tool calls with
//! [`Run::request_file`], and handle or record the effect vocabulary
//! ([`Step`], [`IssuedEffect`], [`EffectId`], [`Effect`], [`EffectAnswer`],
//! [`PackToolSets`], [`VfsAsker`], [`VfsReceipt`], [`ToolCallOrigin`],
//! [`InferenceRound`], and [`ToolCaller`](runvil_types::ToolCaller)). When
//! constructing the inputs passed to [`Run::new`], use
//! [`RunParams`] and [`RunLimits`](super::RunLimits) instead.
//! External callers import these re-exports from `runvil-engine` rather than
//! from this private module.
//!
//! ## Automatic vs. Caller Duties
//!
//! - **Automatic:** [`Run`] reports startup failures on the first
//!   [`Run::step`], steps all chains deterministically, creates isolated run
//!   stores, derives [`Access`] views for Lua `store` operations at
//!   [`Effect::Vfs`] dispatch and for tool calls at [`Effect::ToolCall`]
//!   dispatch (reused on their file requests), tracks outstanding effects, and
//!   emits lifecycle events.
//! - **Caller:** Drive [`Run::step`] until [`Step::Done`], record returned
//!   events and effects, use [`Run::prepare_live`] for live work, and answer
//!   every issued [`EffectId`] exactly once through [`Run::resume`] in any
//!   order. Drop or abort any effect listed in `withdrawn` of [`Step::Pending`]
//!   and still answer it with [`EffectAnswer::Dropped`]. Pass user messages via
//!   [`Run::deliver`] and open tool-call file requests via
//!   [`Run::request_file`]. In production, the Harness installs Packs,
//!   assembles catalogs and rosters, and executes the yielded effects.
//!
//! ## Ordinary Loop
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
//!       return result and unread
//! ```

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use runvil_context::{InferenceResponse, chat_has_tools};
use runvil_engine_types::event::Event;
use runvil_engine_types::ids::{ChainId, Provenance};
use runvil_models::ModelSnapshot;
use runvil_prompt::Prompt;
use runvil_types::{
    Error, InferenceRound, InferenceRoundId, ModelBinding, ModelDescriptor, PackId,
    SamplingTemperature, ToolCall, ToolCallOrigin, ToolDescriptor, ToolId, ToolOutput,
};
use runvil_vfs::{Access, Stat, VfsError, VfsOp, VfsOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::PreparedEffect;
use super::context::ChainState;
use super::params::RunParams;
use super::scheduler::Scheduler;

/// Outcome of one call to [`Run::step`]: the run either waits for further
/// work or has finished.
///
/// Handle both variants directly; the enum is intentionally closed (like
/// [`Effect`]) so adding a new outcome forces every caller loop to handle it
/// at compile time.
#[derive(Debug)]
pub enum Step {
    /// The run is still active and needs either effect answers or main-chain
    /// input to advance.
    Pending {
        /// Effects issued since the previous step, in issue order, each paired
        /// with the provenance of the task that requested it.
        ///
        /// Order is: inter-step effects issued by [`Run::request_file`] in call
        /// order, followed by effects issued during this [`Run::step`]
        /// (including any [`Effect::Chat`] queued from a prior
        /// [`Render`](Effect::Render) answer). An empty list means the run is
        /// waiting on effects from earlier steps, or (if `waiting_for_input` is
        /// true) on the next message from [`Run::deliver`]. Pass unanswered
        /// live entries to [`Run::prepare_live`] after processing `withdrawn`.
        /// Answer every entry exactly once via [`Run::resume`].
        effects: Vec<IssuedEffect>,
        /// Lifecycle and diagnostic events emitted since the previous step, in
        /// order, excluding events already returned by [`Run::deliver`]. Record
        /// these before handling `effects` and `withdrawn`.
        events: Vec<Event>,
        /// Unanswered effects whose waiting chain stopped waiting, sorted by
        /// [`EffectId`].
        ///
        /// The Engine discards answers to withdrawn effects, so you may skip
        /// unstarted work or abort in-flight work and answer each id with
        /// [`EffectAnswer::Dropped`]. Every withdrawn id still requires one
        /// [`Run::resume`] answer before [`Run::step`] can return
        /// [`Step::Done`]. During normal execution each withdrawn id appears
        /// once; on the step that decides the run's result, every unanswered
        /// effect (including earlier unanswered withdrawals) is listed here
        /// again so callers can drop all remaining work. An id may appear in
        /// both `effects` and `withdrawn` when the same step issues and then
        /// withdraws it.
        withdrawn: Vec<EffectId>,
        /// Whether the main chain is parked on its empty inbox. When true,
        /// only [`Run::deliver`] or canceling through the run's cancel handle
        /// can wake the main chain.
        waiting_for_input: bool,
    },
    /// The run has finished and every issued effect has been answered.
    ///
    /// The run's terminal event may arrive in this variant's `events`, in an
    /// earlier [`Step::Pending`] when effects were still outstanding as the
    /// run ended, or in `prior_events` from a [`Run::deliver`] call made after
    /// an answer ended the run. Calling [`Run::step`] again after `Done`
    /// returns another `Done` with
    /// [`ErrorCode::Internal`](runvil_types::ErrorCode::Internal).
    Done {
        /// Final outcome of the run.
        ///
        /// `Ok` holds the final output text (or, for a prompt that declines
        /// its task, its reason for declining). `Err` holds the error that
        /// ended the run: cancellation uses
        /// [`ErrorCode::Canceled`](runvil_types::ErrorCode::Canceled), and any
        /// other code indicates failure. Caller-family error codes (800 to
        /// 899) are remapped to
        /// [`ErrorCode::Internal`](runvil_types::ErrorCode::Internal) and
        /// never appear here.
        result: Result<String, Error>,
        /// Final events emitted since the previous step, in order, excluding
        /// events already returned by [`Run::deliver`].
        events: Vec<Event>,
        /// Messages queued for the main chain that remained unread when the
        /// run ended, oldest first.
        unread: Vec<String>,
    },
}

/// One request issued by [`Run::step`]. Record the original request before
/// consuming it with [`Run::prepare_live`]. A recorded answer or withdrawal
/// needs only the id and [`Run::resume`].
#[derive(Debug)]
#[non_exhaustive]
pub struct IssuedEffect {
    pub(crate) id: EffectId,
    pub(crate) provenance: Provenance,
    pub(crate) effect: Effect,
    // Effect numbers start over on each run. This identity stays local to
    // the issuing run, independent of its seed and recorded inputs.
    pub(super) issuer: Arc<()>,
}

impl IssuedEffect {
    /// Returns the run-scoped id for [`Run::resume`] or [`Run::request_file`].
    #[must_use]
    pub const fn id(&self) -> EffectId {
        self.id
    }

    /// Identifies the task and sequence that issued the request.
    #[must_use]
    pub const fn provenance(&self) -> &Provenance {
        &self.provenance
    }

    /// Borrows the request as issued, before any live catalog change.
    #[must_use]
    pub const fn effect(&self) -> &Effect {
        &self.effect
    }
}

/// Single-prompt execution state machine driven by exchanging effects,
/// answers, messages, and events with the caller.
///
/// Construct one run per execution with [`Run::new`], advance it with
/// [`Run::step`], prepare live work with [`Run::prepare_live`],
/// supply answers with [`Run::resume`], deliver main-chain
/// messages with [`Run::deliver`], report tool file requests with
/// [`Run::request_file`], and request cancellation through the handle supplied
/// to [`RunParams::with_cancel`](super::RunParams::with_cancel).
///
/// `Run` is `Send`, so a single caller may move it between threads between
/// calls, though only one call may run at a time. The parsed [`Prompt`] is
/// held in an `Arc` so you can parse once and start many independent runs.
pub struct Run {
    /// The scheduler that steps every chain of the run.
    scheduler: Box<Scheduler>,
}

impl fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run")
            .field("phase", &self.scheduler.phase_name())
            .field("cancel", self.scheduler.cancel_handle())
            .finish()
    }
}

impl Run {
    /// Creates a new run for `prompt` with JSON object string `args` and run
    /// configuration `params`.
    ///
    /// Pass `{}` when the prompt takes no arguments. Construction does not
    /// execute the prompt or emit events. The first [`Run::step`] reports
    /// startup failures (prompt version, arguments, model choices, Packs and
    /// model roles) before starting the root walk.
    #[must_use]
    pub fn new(prompt: Arc<Prompt>, args: &str, params: RunParams) -> Run {
        let (state, models) = ChainState::prepare(prompt, args, params);
        Self::from_state(state, models)
    }

    /// [`Run::new`], with `edit` applied to the assembled state before the
    /// run starts: how a test fills in state that the params cannot.
    #[cfg(test)]
    pub(crate) fn new_for_test(
        prompt: Arc<Prompt>,
        args: &str,
        params: RunParams,
        edit: impl FnOnce(ChainState) -> ChainState,
    ) -> Run {
        let (state, models) = ChainState::prepare(prompt, args, params);
        Self::from_state(edit(state), models)
    }

    /// Builds the run over its assembled state.
    #[must_use]
    fn from_state(state: ChainState, models: Option<ModelSnapshot>) -> Run {
        Run {
            scheduler: Box::new(Scheduler::new(state, models)),
        }
    }

    /// Advances the run until it waits on external work or finishes, returning
    /// newly issued effects, withdrawn ids, and buffered events.
    ///
    /// On the first call, this automatically checks startup requirements,
    /// emits the start event, and begins the root walk. On subsequent calls, it
    /// applies messages queued by [`Run::deliver`], polls the cancel handle,
    /// and steps every ready chain until no chain can advance without an
    /// answer or main-chain input.
    ///
    /// If the run ends (by returning, failing, or being canceled) while effects
    /// remain unanswered, `step` returns [`Step::Pending`] with every
    /// unanswered id listed in `withdrawn`, and waits to return [`Step::Done`]
    /// until you answer all of them. Calling `step` again after it has returned [`Step::Done`] returns
    /// another [`Step::Done`] carrying
    /// [`ErrorCode::Internal`](runvil_types::ErrorCode::Internal) and an empty
    /// `unread` list.
    pub fn step(&mut self) -> Step {
        self.scheduler.step()
    }

    /// End an undecided run with a fatal error from the caller outside Lua.
    /// Keep stepping and answer withdrawn effects with [`EffectAnswer::Dropped`]
    /// until [`Step::Done`] returns the result and unread messages.
    pub fn fail(&mut self, error: Error) {
        self.scheduler.end(Err(error));
    }

    /// Replaces the active catalog between steps, preserving issued effects.
    ///
    /// Apply recorded changes at their recorded points, even before the first
    /// step. Install today's changes only after replay verifies the recording
    /// and only if work remains. A replacement preserves any startup refusal
    /// from [`Run::new`]; start a new run to correct its inputs.
    ///
    /// Scalars follow their new assignments. A saved list member keeps its
    /// deployment and settings. Its one-based index records where it came
    /// from, even if the new list is shorter or in a different order.
    /// Success clears usage measurements and the inference refusal.
    ///
    /// # Errors
    /// Rejects finished runs, invalid assignments and incompatible active list
    /// members. A poisoned selection or live `sys` lock returns `ErrorCode::Internal`.
    /// Any error leaves the catalog, selections, live `sys.model` values,
    /// usage measurements and inference refusal unchanged. Correct invalid
    /// choices and retry before the next step.
    pub fn set_models(
        &mut self,
        catalog: runvil_types::ModelCatalog,
        selection: runvil_types::ModelSelection,
    ) -> Result<(), Error> {
        self.scheduler.set_models(catalog, selection)
    }

    /// Prepares one issued request for live execution against the active models.
    ///
    /// Call after matching recorded answers and applying all controls due
    /// before dispatch, even when the last catalog matches today's choices.
    /// Use the result before changing models again. A recorded answer takes
    /// precedence over preparation. Answer withdrawn work with [`EffectAnswer::Dropped`].
    ///
    /// A model refusal is [`LiveWork::Answer`](super::LiveWork::Answer). Deliver
    /// it just like a completed request, without calling outside services.
    /// Preparation leaves the answer due exactly once through [`Self::resume`].
    ///
    /// # Errors
    /// Returns `InvalidValue` for work from another run, an answered or
    /// withdrawn effect, or a mismatched continuation. The run is unchanged.
    /// Retain the id before calling so the issuing run can settle skipped work.
    ///
    /// # Examples
    /// ```text
    /// let (id, provenance, work) = run.prepare_live(issued)?.into_parts();
    /// let answer = perform(work);
    /// run.resume(id, answer);
    /// ```
    pub fn prepare_live(&self, issued: IssuedEffect) -> Result<PreparedEffect, Error> {
        self.scheduler.prepare_live(issued)
    }

    /// Sets a terminal error for inference attempted against an empty catalog.
    /// Pass `None` for ordinary catchable errors, including historical playback.
    pub fn set_inference_refusal(&mut self, reason: Option<Error>) {
        self.scheduler.inference_refusal = reason;
    }

    /// Returns whether the run's result has already been decided (`Ending` or
    /// `Done`), even if withdrawn effects are still awaiting `Dropped` answers.
    #[must_use]
    pub fn is_ended(&self) -> bool {
        self.scheduler.is_ended()
    }

    /// Returns whether the most recent [`Run::step`] ended the run because
    /// the cancel handle was set.
    ///
    /// Compare this with whether your loop already observed the cancel handle
    /// before calling [`Run::step`] to distinguish a mid-step cancellation
    /// from a between-step checkpoint.
    #[must_use]
    pub fn canceled_in_step(&self) -> bool {
        self.scheduler.canceled_in_step()
    }

    /// Delivers the answer for one issued effect so its waiting chain can
    /// resume on the next [`Run::step`].
    ///
    /// You may answer issued effects in any order, exactly once each. Match the
    /// answer variant to the issued [`Effect`]: for [`Effect::Vfs`], supply
    /// [`EffectAnswer::Vfs`] when `asker` is [`VfsAsker::Lua`] and
    /// [`EffectAnswer::VfsReceipt`] when `asker` is [`VfsAsker::Tool`]. For a
    /// [`Render`](Effect::Render) answer, `resume` merges the rendered tools
    /// and defers issuing the entry's first [`Effect::Chat`] to the start of
    /// the next [`Run::step`], after any [`Run::set_models`] update.
    ///
    /// Answering a withdrawn effect discards the answer silently. Answering a
    /// non-withdrawn awaited effect with [`EffectAnswer::Dropped`] leaves the
    /// run's cancel handle clear and varies by effect kind:
    ///
    /// - For [`Chat`](Effect::Chat), [`Render`](Effect::Render),
    ///   [`ToolCall`](Effect::ToolCall), and [`VfsAsker::Lua`] file effects,
    ///   it resumes the waiting chain with
    ///   [`ErrorCode::Canceled`](runvil_types::ErrorCode::Canceled), which Lua
    ///   `pcall` can catch.
    /// - For [`Timer`](Effect::Timer), it stops the timer task with
    ///   `Stop::Canceled` and, only if the timer was still live and the cancel
    ///   handle is clear, resumes the waiting owner with
    ///   [`ErrorCode::Canceled`](runvil_types::ErrorCode::Canceled) (catchable
    ///   by `pcall`; otherwise ends the run canceled), or clears
    ///   `Parked::Simple(Blocked::Queued)` and re-queues the owner if it is
    ///   between join rounds.
    /// - For [`VfsAsker::Tool`] file effects, it discards the answer and leaves
    ///   the parent tool call open.
    ///
    /// Passing a wrong variant, mismatching `Vfs` and `VfsReceipt`, naming an
    /// unknown id, or answering an id twice ends the run with
    /// [`ErrorCode::Internal`](runvil_types::ErrorCode::Internal) on the next
    /// [`Run::step`] (unless a result is already decided). After [`Step::Done`],
    /// `resume` is a no-op.
    pub fn resume(&mut self, id: EffectId, answer: EffectAnswer) {
        self.scheduler.resume(id, answer);
    }

    /// Queues an external message `text` for the main chain's inbox and returns
    /// `(prior_events, inbox_event)`.
    ///
    /// Record `prior_events` (events emitted by answers passed to
    /// [`Run::resume`] since the previous [`Run::step`]) before `inbox_event`
    /// when `inbox_event` is `Some`. The queued message takes effect on the
    /// next [`Run::step`]: it wakes the main chain if it is parked on its
    /// inbox, interrupts an active main-chain `models.loop` chat round (not
    /// `models.infer`), or waits in the inbox otherwise.
    ///
    /// If the run is already ending and stamps are exhausted or the event
    /// sequence is full, `inbox_event` is `None` and `text` is preserved in
    /// `unread` of [`Step::Done`]. If stamps run out while recording this message,
    /// the run ends with a stamp-limit error, `inbox_event` is `None`, and
    /// `text` is preserved in `unread`. If the run is ending with room to emit
    /// `inbox_event`, `inbox_event` is `Some` and `text` is still placed in
    /// `unread` at completion because no reader can wake. After [`Step::Done`],
    /// `deliver` returns `(Vec::new(), None)` and ignores `text`.
    pub fn deliver(&mut self, text: String) -> (Vec<Event>, Option<Event>) {
        self.scheduler.queue_message(text)
    }

    /// Requests a file operation `op` on behalf of the open
    /// [`Effect::ToolCall`] identified by `call`.
    ///
    /// On `Ok(Some(id))`, do not perform `op` until the next [`Run::step`]
    /// returns the corresponding [`Effect::Vfs`] (and skip performing it if
    /// that same step also lists `id` in `withdrawn`, still answering it with
    /// [`EffectAnswer::Dropped`]). Tool-call file requests emit no event;
    /// their [`Effect::Vfs`] and [`EffectAnswer::VfsReceipt`] are their whole
    /// report.
    ///
    /// Returns `Ok(None)` without issuing an effect when:
    ///
    /// - the run has already returned [`Step::Done`];
    /// - `call` was withdrawn;
    /// - event stamps ran out (which ends the run with a stamp-limit error on
    ///   the next [`Run::step`] unless a result is already decided); or
    /// - `call` is unknown, already answered, or not an [`Effect::ToolCall`]
    ///   (which ends the run with
    ///   [`ErrorCode::Internal`](runvil_types::ErrorCode::Internal) on the next
    ///   [`Run::step`] unless a result is already decided).
    ///
    /// # Errors
    /// Returns [`VfsError::PermissionDenied`] and issues no [`Effect::Vfs`]
    /// when a tool whose descriptor leaves `changes_files` false requests a
    /// mutating file operation.
    pub fn request_file(
        &mut self,
        call: EffectId,
        op: VfsOp,
    ) -> std::result::Result<Option<EffectId>, runvil_vfs::VfsError> {
        self.scheduler.request_file(call, op)
    }

    /// Whether the run's result is decided: it has reported its end
    /// event, or found at its first step that it cannot start. For the
    /// suites that pin when a run is decided apart from what its steps
    /// return.
    #[cfg(test)]
    pub(crate) fn decided_for_test(&self) -> bool {
        self.scheduler.decided()
    }

    /// The scheduler behind the run, for the suites that inspect its
    /// arena.
    #[cfg(test)]
    pub(crate) fn scheduler_for_test(&mut self) -> &mut Scheduler {
        &mut self.scheduler
    }

    /// The run's model-turn counter, for the suites that count turns.
    #[cfg(test)]
    pub(crate) fn turns_for_test(&self) -> u32 {
        self.scheduler.turns_for_test()
    }

    /// The run's store, for the suites that read what the run's `store`
    /// calls left in it. No production code hands the store out.
    #[cfg(test)]
    pub(crate) fn store_for_test(&self) -> runvil_vfs::Store {
        self.scheduler.store_for_test()
    }
}

/// Opaque identifier pairing one issued [`Effect`] with its [`EffectAnswer`]
/// within a single run.
///
/// The run allocates ids from a monotonic run-wide counter, so an effect
/// issued later in the same run compares greater than an earlier one. Ids are
/// only meaningful inside the run that issued them; another run may assign
/// different ids to equivalent effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EffectId(pub(crate) u64);

impl EffectId {
    /// Returns the raw numeric value of this id for use as a key in caller
    /// tables or logs.
    ///
    /// The value is unique and ordered by issue within the run that created
    /// it, and must not be reused across runs.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for EffectId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One catalog Pack's tools split into a section entry's Static Set and
/// Dynamic Set, preserving order within each set.
///
/// Used in [`Effect::Render`] and [`EffectAnswer::Render`] with `T` =
/// [`ToolDescriptor`], and in recorded forms with `T` = [`ToolId`]. A set that
/// the section did not offer the Pack into is empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PackToolSets<T> {
    /// Identifier of the Pack that owns the tools in both sets.
    pub pack: PackId,
    /// Tools for the Static Set, advertised directly in every model round of
    /// the section entry.
    pub static_set: Vec<T>,
    /// Tools for the Dynamic Set, discovered on demand by the model through
    /// the Engine's two discovery tools.
    pub dynamic_set: Vec<T>,
}

impl<T> PackToolSets<T> {
    /// Creates a `PackToolSets` pairing `pack` with its ordered `static_set`
    /// and `dynamic_set` tool lists.
    #[must_use]
    pub fn new(pack: PackId, static_set: Vec<T>, dynamic_set: Vec<T>) -> PackToolSets<T> {
        PackToolSets {
            pack,
            static_set,
            dynamic_set,
        }
    }
}

/// Identifies who requested an [`Effect::Vfs`] operation, which determines
/// both which files it operates on and which [`EffectAnswer`] variant it
/// expects.
///
/// Answer [`VfsAsker::Lua`] with [`EffectAnswer::Vfs`] and [`VfsAsker::Tool`]
/// with [`EffectAnswer::VfsReceipt`]. The enum is intentionally closed (like
/// [`Effect`]) so adding a new asker forces every caller `match` to handle it
/// at compile time instead of passing the wrong answer variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VfsAsker {
    /// A `store` call from the prompt's Lua, operating on that chain's
    /// isolated Engine-created store. Answer with [`EffectAnswer::Vfs`].
    Lua {
        /// Id of the chain whose store this operation targets: the root chain's
        /// id (0) for the initial store, or the child chain's id for a store
        /// created by `execute`. Two operations on the same path refer to the
        /// same file only when `store` matches.
        store: ChainId,
    },
    /// A file request reported via `Run::request_file` for an open tool
    /// call, operating on the caller-supplied filesystem. Answer with
    /// [`EffectAnswer::VfsReceipt`].
    Tool {
        /// [`EffectId`] of the open [`Effect::ToolCall`] that asked for this
        /// file operation.
        call: EffectId,
    },
}

/// Compact summary of a tool-call file operation's outcome recorded by the
/// Engine instead of copying read contents.
///
/// Pass the full [`VfsOutcome`] directly to the tool, and answer the
/// [`Effect::Vfs`] with a `VfsReceipt` (typically via [`VfsReceipt::of`]). The
/// tool's own result comes back separately as the answer to its
/// [`Effect::ToolCall`]. Marked `#[non_exhaustive]` so external `match`
/// expressions must include a wildcard arm.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum VfsReceipt {
    /// Operation succeeded with no return payload (`VfsOutcome::Unit`).
    Done,
    /// Operation returned this many bytes (`VfsOutcome::Text` or
    /// `VfsOutcome::Bytes`, covering `Read`, `ReadNumbered`, and `ReadRange`).
    Bytes(u64),
    /// Operation returned this many entries or paths (`VfsOutcome::Entries` or
    /// `VfsOutcome::Paths`, covering `List` and `Glob`).
    Count(u64),
    /// Existence result returned by `Exists` (`VfsOutcome::Bool`).
    Bool(bool),
    /// File or directory metadata returned by `Stat` (`VfsOutcome::Stat`).
    Stat(Stat),
}

impl VfsReceipt {
    /// Converts a full [`VfsOutcome`] into its compact [`VfsReceipt`],
    /// keeping metadata, booleans, and unit outcomes verbatim and replacing
    /// text, byte, entry, and path payloads with their lengths (saturating at
    /// `u64::MAX`).
    #[must_use]
    pub fn of(outcome: &VfsOutcome) -> VfsReceipt {
        let count = |len: usize| u64::try_from(len).unwrap_or(u64::MAX);
        match outcome {
            VfsOutcome::Text(text) => VfsReceipt::Bytes(count(text.len())),
            VfsOutcome::Bytes(bytes) => VfsReceipt::Bytes(count(bytes.len())),
            VfsOutcome::Paths(paths) => VfsReceipt::Count(count(paths.len())),
            VfsOutcome::Entries(entries) => VfsReceipt::Count(count(entries.len())),
            VfsOutcome::Bool(flag) => VfsReceipt::Bool(*flag),
            VfsOutcome::Stat(stat) => VfsReceipt::Stat(stat.clone()),
            VfsOutcome::Unit => VfsReceipt::Done,
        }
    }
}

/// One piece of external work the Engine asks the caller to perform outside
/// the state machine.
///
/// Answer every issued effect once through `Run::resume` using its matching
/// [`EffectAnswer`] variant (or [`EffectAnswer::Dropped`] when withdrawn or
/// abandoned). The enum is intentionally closed (no `#[non_exhaustive]`) so
/// adding a new effect kind breaks every caller `match` at compile time rather
/// than silently going unhandled.
#[derive(Debug)]
pub enum Effect {
    /// One model round as issued. For a live round, send the request the
    /// Engine prepares against the active catalog and answer with [`EffectAnswer::Chat`].
    ///
    /// A nested `models.infer` round sends a single user message with no tools
    /// and uses only the completed reply text.
    Chat {
        /// Model choice and settings when the section issued the round.
        binding: ModelBinding,
        /// Conversation projection to send, in wire order.
        messages: runvil_context::Projection,
        /// Previous round of the same section's message list that this request
        /// extends, paired with the count of shared leading messages. `None` on
        /// a section's first send and on nested `models.infer` rounds.
        after: Option<(InferenceRoundId, u64)>,
        /// Tools advertised to the model for this round (the entry's Static Set
        /// for a loop round, or empty for `models.infer`).
        tools: Vec<Arc<ToolDescriptor>>,
        /// Round identifier and origin. Forward live streaming deltas only when
        /// `round.origin` is
        /// [`InferenceRoundOrigin::Chat`](runvil_types::InferenceRoundOrigin::Chat).
        /// [`Effect::record`] keeps `round.id` and drops `round.origin`.
        round: InferenceRound,
        /// Snapshot of the section `entry` and its validated `static_set` and
        /// `dynamic_set` bindings (in binding order) for a loop round, or
        /// `None` for `models.infer`.
        ///
        /// Each binding holds its effective `ToolDescriptor`, `id`, model wire
        /// `alias`, optional `vendor`, `script_callable` flag, and `stop` flag
        /// (reflecting the binding's flag, which adhoc stop tools use) after
        /// shadowing, catalog flag restoration, and discovery tool insertion.
        /// Only `static_set` is sent to the model in `tools`;
        /// [`Effect::record`] omits this field and keeps only those wire names.
        frozen_tools: Option<Value>,
    },
    /// Request to render the catalog Packs offered by a section entry, issued
    /// once at the entry's first loop round before that round's request is
    /// built.
    ///
    /// Answer with [`EffectAnswer::Render`] on success, forward
    /// [`EffectAnswer::RenderRefused`] for a catchable capability conflict,
    /// [`EffectAnswer::RenderFailed`] when preparation or model binding failed
    /// before rendering (which ends the run without resuming Lua), or
    /// [`EffectAnswer::Dropped`] when a Pack declines the render (which
    /// resumes the chain with
    /// [`ErrorCode::Canceled`](runvil_types::ErrorCode::Canceled)).
    Render {
        /// Identifier of the section entry (exposed to its Lua as `sys.id` and
        /// named in the origin of the entry's tool calls).
        entry: String,
        /// Model binding when the section requested the render.
        binding: ModelBinding,
        /// Each offered catalog Pack once, ordered by its first offered tool,
        /// with the tools offered from it into each set.
        offered: Vec<PackToolSets<ToolDescriptor>>,
    },
    /// One call to a tool (a run catalog tool, an adhoc tool, or a model-only
    /// tool introduced by a section entry's render).
    ///
    /// Report any file operations the tool needs while open through
    /// `Run::request_file`, then answer with [`EffectAnswer::ToolCall`].
    ToolCall {
        /// Stable live identity of the tool being called.
        tool: ToolId,
        /// Wire name for a model-issued call, or tool id for a script call.
        alias: String,
        /// JSON arguments passed to the tool.
        args: Value,
        /// Caller origin naming the section, entry, whether script or model
        /// requested the call, and (for model calls) the model name.
        origin: ToolCallOrigin,
        /// Model descriptor of the round that requested the call, or `None` for
        /// a script call.
        model: Option<ModelDescriptor>,
        /// Whether a caller-driven cooperative stop lets this call finish in
        /// flight.
        ///
        /// Comes from the resolved binding: the run catalog's flag for catalog
        /// tools, or the render's flag for model-only tools. Canceling through
        /// the run's cancel handle (`CancelHandle::cancel`) tears down every
        /// chain and withdraws all outstanding effects regardless of this flag.
        survives_stop: bool,
    },
    /// One file operation to execute via [`Access::perform`] using only the
    /// supplied `access` view, without widening or retaining it.
    ///
    /// Check `asker` to tell both the target files and the required answer
    /// variant: answer [`VfsAsker::Lua`] with [`EffectAnswer::Vfs`] and
    /// [`VfsAsker::Tool`] with [`EffectAnswer::VfsReceipt`].
    Vfs {
        /// Identifies whether Lua `store` or an open tool call asked for `op`.
        asker: VfsAsker,
        /// Scoped access handle for this operation: the chain's view of its
        /// isolated store for [`VfsAsker::Lua`], or the tool call's forked
        /// access on the caller-supplied filesystem for [`VfsAsker::Tool`].
        access: Arc<Access>,
        /// Validated filesystem operation to perform.
        op: VfsOp,
    },
    /// One sleep of `duration` backing an Engine timed wait. Answer with
    /// [`EffectAnswer::Timer`] when the duration elapses, or
    /// [`EffectAnswer::Dropped`] if withdrawn or abandoned.
    Timer {
        /// How long to wait before answering with [`EffectAnswer::Timer`].
        duration: Duration,
    },
}

/// One value's serde wire form. Every type recorded here serializes
/// infallibly (strings, numbers, and JSON values), so the `Null` fallback
/// is unreachable in practice and stands only so the projection stays
/// total.
fn wire_value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn vfs_receipt_record(receipt: &VfsReceipt) -> Value {
    match receipt {
        VfsReceipt::Done => Value::from("Done"),
        VfsReceipt::Bytes(count) => json!({ "Bytes": count }),
        VfsReceipt::Count(count) => json!({ "Count": count }),
        VfsReceipt::Bool(flag) => json!({ "Bool": flag }),
        VfsReceipt::Stat(stat) => json!({ "Stat": wire_value(stat) }),
    }
}

impl Effect {
    /// Converts this effect into its loggable and replay-comparable JSON
    /// record, omitting live handles and unrecorded fields (`access`,
    /// `round.origin`, `frozen_tools`, `model`, `survives_stop`, and all of
    /// `Render`'s `binding` except `alias`).
    ///
    /// For [`Effect::Chat`], the record stores requested invocation settings at
    /// top level, omits the first `keep` shared leading messages, records only
    /// each tool's effective wire name, and stores locally resolved options
    /// under `effective` (which may be `null` during playback if the current
    /// deployment is unknown or would reject the request).
    #[must_use]
    pub fn record(&self) -> Value {
        match self {
            Effect::Chat {
                binding,
                messages,
                after,
                tools,
                round,
                frozen_tools: _,
            } => {
                let invocation = binding.invocation();
                let (after, keep) = match *after {
                    Some((after, keep)) => (Some(after), keep),
                    None => (None, 0),
                };
                let kept = usize::try_from(keep).unwrap_or(usize::MAX);
                let effective = binding
                    .effective_options(chat_has_tools(messages, tools))
                    .ok();
                let messages: Vec<Value> = messages.iter().skip(kept).map(wire_value).collect();
                let tools: Vec<Cow<'_, str>> = tools
                    .iter()
                    .map(|tool| tool.effective_wire_name())
                    .collect();
                json!({
                    "Chat": {
                        "round": round.id,
                        "alias": binding.alias(),
                        "after": after,
                        "keep": keep,
                        "messages": messages,
                        "tools": tools,
                        "temperature": invocation.temperature.map(SamplingTemperature::get),
                        "max_tokens": invocation.max_tokens.map(std::num::NonZeroU32::get),
                        "thinking": invocation.thinking,
                        "effort": invocation.effort,
                        "thinking_budget": invocation.thinking_budget,
                        "effective": effective,
                    }
                })
            }
            Effect::Render {
                entry,
                binding,
                offered,
            } => {
                let offered: Vec<Value> = offered
                    .iter()
                    .map(|sets| {
                        let static_set: Vec<Cow<'_, str>> = sets
                            .static_set
                            .iter()
                            .map(ToolDescriptor::qualified_name)
                            .collect();
                        let dynamic_set: Vec<Cow<'_, str>> = sets
                            .dynamic_set
                            .iter()
                            .map(ToolDescriptor::qualified_name)
                            .collect();
                        json!({
                            "pack": sets.pack,
                            "static_set": static_set,
                            "dynamic_set": dynamic_set,
                        })
                    })
                    .collect();
                json!({
                    "Render": {
                        "alias": binding.alias(),
                        "entry": entry,
                        "offered": offered,
                    }
                })
            }
            Effect::ToolCall {
                tool,
                alias,
                args,
                origin,
                ..
            } => json!({
                "ToolCall": {
                    "tool": tool,
                    "alias": alias,
                    "args": args,
                    "origin": wire_value(origin),
                }
            }),
            Effect::Vfs { asker, op, .. } => match asker {
                VfsAsker::Lua { store } => json!({
                    "Vfs": {
                        "store": store.to_string(),
                        "op": wire_value(op),
                    }
                }),
                VfsAsker::Tool { call } => json!({
                    "Vfs": {
                        "call": call.get(),
                        "op": wire_value(op),
                    }
                }),
            },
            Effect::Timer { duration } => json!({
                "Timer": {
                    "seconds": duration.as_secs_f64(),
                }
            }),
        }
    }

    /// Returns the effect's record in the typed test form.
    #[cfg(test)]
    pub(crate) fn to_record(&self) -> EffectRecord {
        match self {
            Effect::Chat {
                binding,
                messages,
                after,
                tools,
                round,
                frozen_tools: _,
            } => {
                let invocation = binding.invocation();
                let (after, keep) = match *after {
                    Some((after, keep)) => (Some(after), keep),
                    None => (None, 0),
                };
                let kept = usize::try_from(keep).unwrap_or(usize::MAX);
                EffectRecord::Chat {
                    round: round.id,
                    alias: binding.alias().to_owned(),
                    after,
                    keep,
                    messages: messages.iter().skip(kept).map(wire_value).collect(),
                    tools: tools
                        .iter()
                        .map(|tool| tool.effective_wire_name().into_owned())
                        .collect(),
                    requested: invocation.clone(),
                    effective: Box::new(
                        binding
                            .effective_options(chat_has_tools(messages, tools))
                            .expect("every issued round has validated options"),
                    ),
                }
            }
            Effect::Render {
                entry,
                binding,
                offered,
            } => EffectRecord::Render {
                alias: binding.alias().to_owned(),
                entry: entry.clone(),
                offered: offered
                    .iter()
                    .map(|sets| {
                        let ids = |tools: &[ToolDescriptor]| {
                            tools
                                .iter()
                                .filter_map(|tool| ToolId::from_tool_info(tool).ok())
                                .collect()
                        };
                        PackToolSets::new(
                            sets.pack.clone(),
                            ids(&sets.static_set),
                            ids(&sets.dynamic_set),
                        )
                    })
                    .collect(),
            },
            Effect::ToolCall {
                tool,
                alias,
                args,
                origin,
                ..
            } => EffectRecord::ToolCall {
                tool: tool.clone(),
                alias: alias.clone(),
                args: args.clone(),
                origin: origin.clone(),
            },
            Effect::Vfs { asker, op, .. } => EffectRecord::Vfs {
                asker: asker.clone(),
                op: op.clone(),
            },
            Effect::Timer { duration } => EffectRecord::Timer {
                seconds: duration.as_secs_f64(),
            },
        }
    }
}

/// Response delivered to `Run::resume` for one issued [`Effect`].
///
/// Every issued effect (including withdrawn ones) takes exactly one answer.
/// Use [`EffectAnswer::RenderFailed`] for fatal pre-render failures,
/// [`EffectAnswer::VfsReceipt`] for tool-call file requests, and
/// [`EffectAnswer::Dropped`] for withdrawn or abandoned effects. The enum is
/// intentionally closed (like [`Effect`]) so new effect and answer variants
/// force every caller `match` to update at compile time.
#[derive(Debug)]
pub enum EffectAnswer {
    /// Completion of an [`Effect::Chat`] round paired with its resolved
    /// dispatch [`ModelDescriptor`], or the round's failure.
    Chat(std::result::Result<(Box<InferenceResponse>, Box<ModelDescriptor>), runvil_types::Error>),
    /// Rendered tools returned for an [`Effect::Render`], one entry per
    /// offered Pack in the exact order requested.
    Render(Vec<PackToolSets<ToolDescriptor>>),
    /// A capability the section read conflicts with the live render target.
    /// The waiting call resumes with this error so Lua can try another role.
    RenderRefused(runvil_types::Error),
    /// Fatal preparation or model-binding failure before an [`Effect::Render`]
    /// could run. Ends the run immediately with this error without resuming
    /// Lua. Choose [`EffectAnswer::Dropped`] instead when a Pack declines a
    /// render.
    RenderFailed(runvil_types::Error),
    /// Raw output or failure from an [`Effect::ToolCall`], before the Engine
    /// applies its trust rule.
    ToolCall(std::result::Result<ToolOutput, runvil_types::Error>),
    /// Full outcome or structured failure for a Lua-requested [`Effect::Vfs`]
    /// ([`VfsAsker::Lua`]); the waiting `store` call resumes with it.
    Vfs(std::result::Result<VfsOutcome, VfsError>),
    /// Compact receipt or structured failure for a tool-requested
    /// [`Effect::Vfs`] ([`VfsAsker::Tool`]); does not resume Lua or close the
    /// parent tool call.
    VfsReceipt(std::result::Result<VfsReceipt, VfsError>),
    /// Signals that an [`Effect::Timer`] duration elapsed.
    Timer,
    /// Signals that the caller skipped, aborted, or gave up on the effect.
    ///
    /// Always use this for ids listed in `withdrawn` of `Step::Pending`. When
    /// used on a non-withdrawn awaited effect, the run's cancel handle stays
    /// clear; see `Run::resume` for the per-effect behavior.
    Dropped,
}

impl EffectAnswer {
    /// Converts this answer into its loggable JSON record, keeping the fields
    /// a run log stores verbatim.
    ///
    /// For [`EffectAnswer::Chat`]`(Ok)`, the resolved [`ModelDescriptor`] is
    /// omitted and `reply` is `null` only when visible text is empty while
    /// pending tool calls are present. Error answers record `kind` and
    /// `message`.
    #[must_use]
    pub fn record(&self) -> Value {
        match self {
            EffectAnswer::Chat(Ok((completion, _))) => {
                let text = completion.visible_text();
                let tool_calls: Vec<_> = completion
                    .iter_pending_calls()
                    .map(ToolCall::name)
                    .collect();
                let reply = (!text.is_empty() || tool_calls.is_empty()).then_some(text);
                json!({
                    "Chat": {
                        "Ok": {
                            "model": completion.model(),
                            "finish_reason": completion.stop_reason().as_str(),
                            "reply": reply,
                            "tool_calls": tool_calls,
                        }
                    }
                })
            }
            EffectAnswer::Chat(Err(error)) => json!({
                "Chat": {
                    "Err": {
                        "kind": error.code.tag(),
                        "message": error.prose,
                    }
                }
            }),
            EffectAnswer::Render(rendered) => json!({ "Render": wire_value(rendered) }),
            EffectAnswer::RenderRefused(error) => json!({
                "RenderRefused": { "kind": error.code.tag(), "message": error.prose }
            }),
            EffectAnswer::RenderFailed(error) => json!({
                "RenderFailed": { "kind": error.code.tag(), "message": error.prose }
            }),
            EffectAnswer::ToolCall(Ok(output)) => json!({
                "ToolCall": {
                    "Ok": {
                        "text": output.text(),
                        "trust": wire_value(&output.trust()),
                    }
                }
            }),
            EffectAnswer::ToolCall(Err(error)) => json!({
                "ToolCall": {
                    "Err": {
                        "kind": error.code.tag(),
                        "message": error.prose,
                    }
                }
            }),
            EffectAnswer::Vfs(Ok(outcome)) => json!({
                "Vfs": { "Ok": wire_value(outcome) }
            }),
            EffectAnswer::Vfs(Err(error)) => json!({
                "Vfs": {
                    "Err": {
                        "kind": error.tag(),
                        "message": error.to_string(),
                    }
                }
            }),
            EffectAnswer::VfsReceipt(Ok(receipt)) => json!({
                "VfsReceipt": { "Ok": vfs_receipt_record(receipt) }
            }),
            EffectAnswer::VfsReceipt(Err(error)) => json!({
                "VfsReceipt": {
                    "Err": {
                        "kind": error.tag(),
                        "message": error.to_string(),
                    }
                }
            }),
            EffectAnswer::Timer => Value::from("Timer"),
            EffectAnswer::Dropped => Value::from("Dropped"),
        }
    }

    /// Returns the answer's record in the typed test form.
    #[cfg(test)]
    pub(crate) fn to_record(&self) -> AnswerRecord {
        match self {
            EffectAnswer::Chat(result) => AnswerRecord::Chat(match result {
                Ok((completion, _)) => Ok(ChatAnswerRecord::from(completion.as_ref())),
                Err(error) => Err(FailureRecord::new(error.code.tag(), error.prose.clone())),
            }),
            EffectAnswer::Render(rendered) => AnswerRecord::Render(rendered.clone()),
            EffectAnswer::RenderRefused(error) => AnswerRecord::RenderRefused(FailureRecord::new(
                error.code.tag(),
                error.prose.clone(),
            )),
            EffectAnswer::RenderFailed(error) => AnswerRecord::RenderFailed(FailureRecord::new(
                error.code.tag(),
                error.prose.clone(),
            )),
            EffectAnswer::ToolCall(result) => AnswerRecord::ToolCall(match result {
                Ok(output) => Ok(ToolAnswerRecord::new(output.text(), output.trust())),
                Err(error) => Err(FailureRecord::new(error.code.tag(), error.prose.clone())),
            }),
            EffectAnswer::Vfs(result) => AnswerRecord::Vfs(match result {
                Ok(outcome) => Ok(outcome.clone()),
                Err(error) => Err(FailureRecord::new(error.tag(), error.to_string())),
            }),
            EffectAnswer::VfsReceipt(result) => AnswerRecord::VfsReceipt(match result {
                Ok(receipt) => Ok(receipt.clone()),
                Err(error) => Err(FailureRecord::new(error.tag(), error.to_string())),
            }),
            EffectAnswer::Timer => AnswerRecord::Timer,
            EffectAnswer::Dropped => AnswerRecord::Dropped,
        }
    }
}

#[cfg(test)]
use crate::test_support::scenario_serial::{
    AnswerRecord, ChatAnswerRecord, EffectRecord, FailureRecord, ToolAnswerRecord,
};

#[cfg(test)]
impl EffectRecord {
    pub(crate) fn record(&self) -> Value {
        match self {
            EffectRecord::Chat {
                round,
                alias,
                after,
                keep,
                messages,
                tools,
                requested,
                effective,
            } => json!({
                "Chat": {
                    "round": round,
                    "alias": alias,
                    "after": after,
                    "keep": keep,
                    "messages": messages,
                    "tools": tools,
                    "temperature": requested.temperature.map(SamplingTemperature::get),
                    "max_tokens": requested.max_tokens,
                    "thinking": requested.thinking,
                    "effort": requested.effort,
                    "thinking_budget": requested.thinking_budget,
                    "effective": effective,
                }
            }),
            EffectRecord::Render {
                alias,
                entry,
                offered,
            } => json!({
                "Render": {
                    "alias": alias,
                    "entry": entry,
                    "offered": wire_value(offered),
                }
            }),
            EffectRecord::ToolCall {
                tool,
                alias,
                args,
                origin,
            } => json!({
                "ToolCall": {
                    "tool": tool,
                    "alias": alias,
                    "args": args,
                    "origin": wire_value(origin),
                }
            }),
            EffectRecord::Vfs { asker, op } => match asker {
                VfsAsker::Lua { store } => json!({
                    "Vfs": {
                        "store": store.to_string(),
                        "op": wire_value(op),
                    }
                }),
                VfsAsker::Tool { call } => json!({
                    "Vfs": {
                        "call": call.get(),
                        "op": wire_value(op),
                    }
                }),
            },
            EffectRecord::Timer { seconds } => json!({
                "Timer": {
                    "seconds": seconds,
                }
            }),
        }
    }
}

#[cfg(test)]
impl AnswerRecord {
    pub(crate) fn record(&self) -> Value {
        let err_val = |err: &FailureRecord| {
            json!({
                "kind": err.kind,
                "message": err.message,
            })
        };
        match self {
            AnswerRecord::Chat(Ok(chat)) => json!({
                "Chat": {
                    "Ok": {
                        "model": chat.model,
                        "finish_reason": chat.finish_reason,
                        "reply": chat.reply,
                        "tool_calls": chat.tool_calls,
                    }
                }
            }),
            AnswerRecord::Chat(Err(err)) => json!({ "Chat": { "Err": err_val(err) } }),
            AnswerRecord::Render(rendered) => json!({ "Render": wire_value(rendered) }),
            AnswerRecord::RenderRefused(err) => json!({ "RenderRefused": err_val(err) }),
            AnswerRecord::RenderFailed(err) => json!({ "RenderFailed": err_val(err) }),
            AnswerRecord::ToolCall(Ok(tool)) => json!({
                "ToolCall": {
                    "Ok": {
                        "text": tool.text,
                        "trust": wire_value(&tool.trust),
                    }
                }
            }),
            AnswerRecord::ToolCall(Err(err)) => json!({ "ToolCall": { "Err": err_val(err) } }),
            AnswerRecord::Vfs(Ok(outcome)) => {
                json!({ "Vfs": { "Ok": wire_value(outcome) } })
            }
            AnswerRecord::Vfs(Err(err)) => json!({ "Vfs": { "Err": err_val(err) } }),
            AnswerRecord::VfsReceipt(Ok(receipt)) => {
                json!({ "VfsReceipt": { "Ok": vfs_receipt_record(receipt) } })
            }
            AnswerRecord::VfsReceipt(Err(err)) => json!({ "VfsReceipt": { "Err": err_val(err) } }),
            AnswerRecord::Timer => Value::from("Timer"),
            AnswerRecord::Dropped => Value::from("Dropped"),
        }
    }
}

#[cfg(test)]
#[path = "run-tests.rs"]
mod tests;
