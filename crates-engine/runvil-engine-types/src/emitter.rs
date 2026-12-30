//! Drainable run event buffer ([`EventSink`]) and per-task reporting handle ([`Emitter`]).
//!
//! Reach for this module when Engine code needs to report a run event as an [`Event`] value
//! or reserve a [`Provenance`] replay key that shares a task's sequence with its events.
//! The caller receives drained events in push order from `step` and `deliver` via
//! [`EventSink::take`]; Engine execution never reads events back or branches on them.
//!
//! Pick another module when you need the [`Event`] enum definition ([`crate::event`]),
//! payload-free lifecycle constructors ([`crate::event_lifecycle`]), or cancellation
//! signaling without event reporting ([`crate::cancel`]).
//!
//! # Tasks, sequences, and exhaustion
//!
//! Every [`Emitter`] serves one task identified by a [`TaskId`]. The main walk is task `0`
//! (created with [`Emitter::root`]); a `call` child shares its caller's emitter and task,
//! while a spawned chain gets its own task handle through [`Emitter::for_task`]. Sequence
//! counters live inside the shared [`EventSink`] under a single mutex, so each task receives
//! a dense sequence starting at `0` regardless of how chains interleave.
//!
//! Each task has `u32::MAX` ordinary positions (`0` through `u32::MAX - 1`). The first
//! stamp request that reaches `u32::MAX` permanently closes the shared sink, records a
//! single [`Event::RunFailed`] under the root task using the root's next sequence number
//! (saturating at `u32::MAX` if root is also exhausted), and cancels the sink's interrupt
//! [`CancelHandle`] after releasing the lock. Later reporting calls are silently ignored
//! and [`Emitter::stamp_effect`] returns `None`.
//!
//! # Shared reporting seam
//!
//! Because this module lives in `runvil-engine-types`, Engine crates can report through
//! [`Emitter`] without depending on the runtime crate.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use runvil_types::{
    InferenceMetrics, InferenceRoundId, InferenceRoundOrigin, ToolId, ToolOutputTrust,
};
use serde_json::Value;

use crate::cancel::CancelHandle;
use crate::event::Event;
use crate::event_lifecycle::Lifecycle;
use crate::ids::{ChainId, Provenance, TaskId};
use crate::metrics::ToolCallEvent;

/// Phase of loading a library section into a section's environment.
///
/// Pass a variant to [`Emitter::library_load`] to emit the matching
/// [`Event::LuaLibraryLoadStarted`], [`Event::LuaLibraryLoadSucceeded`], or
/// [`Event::LuaLibraryLoadFailed`] event without constructing it by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LibraryLoad {
    /// Library loading began.
    Started,
    /// The library's blocks executed to completion.
    Succeeded,
    /// Loading the library or executing its blocks returned an error.
    Failed,
}

/// The run's event buffer: the events not yet drained, plus one sequence
/// counter per task the run has reported under.
#[derive(Debug, Default)]
struct EventBuffer {
    /// The events pushed since the last drain, in push order.
    events: Vec<Event>,
    /// Each task's next sequence number.
    seqs: HashMap<TaskId, u32>,
}

impl EventBuffer {
    /// Return the current sequence and advance it up to saturation.
    /// The grant decides which task needs an owned key.
    fn next_sequence(&mut self, task: &TaskId) -> u32 {
        if let Some(seq) = self.seqs.get_mut(task) {
            let current = *seq;
            *seq = current.saturating_add(1);
            current
        } else {
            self.seqs.insert(task.clone(), 1);
            0
        }
    }
}

/// One decision per event or effect, including the terminal report.
enum Grant {
    Issued(Provenance),
    Limit(Provenance),
    Closed,
}

#[derive(Debug, Default)]
struct Stamps {
    buffer: EventBuffer,
    closed: bool,
}

impl Stamps {
    fn grant(&mut self, task: &TaskId, root: &TaskId) -> Grant {
        if self.closed {
            return Grant::Closed;
        }
        let seq = self.buffer.next_sequence(task);
        if seq == u32::MAX {
            self.closed = true;
            let root_seq = self.buffer.next_sequence(root);
            return Grant::Limit(Provenance::new(root.clone(), root_seq));
        }
        Grant::Issued(Provenance::new(task.clone(), seq))
    }
}

#[derive(Debug)]
struct Sink {
    stamps: Mutex<Stamps>,
    root: TaskId,
    section: String,
    interrupt: CancelHandle,
}

/// Run-level event buffer and per-task sequence allocator shared by all [`Emitter`] handles in a run.
///
/// Checking exhaustion, allocating a [`Provenance`], and pushing an [`Event`] all run under one
/// mutex, including on the final stamp that closes the sink. Cloning an `EventSink` shares the
/// same underlying buffer, sequence counters, and closed flag.
///
/// Prefer [`Self::for_run`] for real runs so a stamp-limit [`Event::RunFailed`] names the prompt
/// (passed as `section`) and cancels the run's private child [`CancelHandle`]. [`Default`] creates
/// a sink with an empty section name and a standalone [`CancelHandle`], suited for tests and
/// benchmarks.
///
/// If the internal mutex is poisoned by a panic, operations recover the inner state instead of
/// panicking again.
#[derive(Clone, Debug)]
pub struct EventSink(Arc<Sink>);

impl Default for EventSink {
    fn default() -> Self {
        Self::for_run("", CancelHandle::new())
    }
}

impl EventSink {
    /// Creates a shared sink for a run, naming `section` (the prompt's name for run boundaries,
    /// matching [`Event::RunFailed`]) on any stamp-limit failure and holding `interrupt` to cancel
    /// on exhaustion or [`Emitter::interrupt`].
    ///
    /// Pass a private child [`CancelHandle`] (for example `parent.child()`) rather than a shared
    /// parent handle so canceling on exhaustion or [`Emitter::interrupt`] stops only this run and
    /// never the caller or sibling runs. Use [`Default`] instead only when the section name and
    /// external cancellation do not matter, such as in tests or benchmarks.
    #[must_use]
    pub fn for_run(section: &str, interrupt: CancelHandle) -> Self {
        Self(Arc::new(Sink {
            stamps: Mutex::default(),
            root: TaskId::from(ChainId::root()),
            section: section.to_owned(),
            interrupt,
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Stamps> {
        self.0
            .stamps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reports whether any task hit the `u32::MAX` stamp limit and permanently closed this sink.
    ///
    /// Remains `true` even after [`Self::take`] drains the terminal [`Event::RunFailed`] event.
    /// Calling [`Emitter::interrupt`] alone does not set this flag.
    #[must_use]
    pub fn exhausted(&self) -> bool {
        self.lock().closed
    }

    /// Advances `task`'s next sequence number to at least `next` for boundary testing.
    ///
    /// Never lowers an existing counter, emits an event, or closes the sink. While the sink is
    /// open, the next stamp request on `task` observes the raised counter, letting tests exercise
    /// stamp exhaustion without issuing billions of calls.
    #[cfg(feature = "test-support")]
    pub fn set_next_stamp(&self, task: TaskId, next: u32) {
        let mut stamps = self.lock();
        let current = stamps.buffer.seqs.entry(task).or_default();
        *current = (*current).max(next);
    }

    fn record<T>(
        &self,
        task: &TaskId,
        publish: impl FnOnce(&mut Vec<Event>, Provenance) -> T,
    ) -> Option<T> {
        let mut stamps = self.lock();
        match stamps.grant(task, &self.0.root) {
            Grant::Issued(key) => Some(publish(&mut stamps.buffer.events, key)),
            Grant::Limit(provenance) => {
                stamps.buffer.events.push(Event::RunFailed {
                    section: self.0.section.clone(),
                    provenance,
                });
                // Waking a waiter may call back into the sink.
                drop(stamps);
                self.0.interrupt.cancel();
                None
            }
            Grant::Closed => None,
        }
    }

    /// Drains and returns every [`Event`] pushed since the previous call, in push order.
    ///
    /// Empties the buffered events while preserving per-task sequence counters and the closed
    /// state, so later events keep numbering sequentially and an exhausted sink stays closed.
    /// Safe to call repeatedly; returns an empty `Vec` when no new events were pushed.
    #[must_use]
    pub fn take(&self) -> Vec<Event> {
        std::mem::take(&mut self.lock().buffer.events)
    }
}

/// Task-scoped handle for pushing write-only [`Event`] reports and reserving [`Provenance`]
/// replay keys in a shared [`EventSink`].
///
/// Every event or effect stamp allocated through an `Emitter` uses this handle's [`TaskId`] and
/// draws from that task's counter inside the sink. Cloning an `Emitter` is cheap and keeps the
/// same sink, task, and debug flag; use [`Self::for_task`] instead to derive a handle for a
/// spawned child task.
///
/// Reports are strictly write-only: Engine execution never reads events back through this path,
/// so recording every event or dropping them all leaves a run's outputs, errors, and ordering
/// unchanged.
///
/// When any task reaches `u32::MAX` ordinary stamps, the first refused call permanently closes
/// the shared sink, records one [`Event::RunFailed`] under the root task, and cancels the sink's
/// interrupt [`CancelHandle`]. All subsequent reporting calls are silently ignored and
/// [`Self::stamp_effect`] returns `None`.
#[derive(Clone, Debug)]
pub struct Emitter {
    /// The run's buffer.
    sink: EventSink,
    /// The nearest enclosing task of the chain this emitter serves.
    task: TaskId,
    /// Whether the caller asked for debug capture: the model
    /// rounds emit `Request` and `Response` only when it is set, so a run
    /// that did not opt in never clones a body.
    debug: bool,
}

impl Emitter {
    /// Creates an emitter that stamps events and effects under `task` in `sink`, recording
    /// `debug` as whether callers should capture model-turn debug bodies.
    ///
    /// Prefer [`Self::root`] for the run's main walk (task `0`) and [`Self::for_task`] when
    /// spawning a child chain from an existing emitter.
    #[must_use]
    pub fn new(sink: EventSink, task: TaskId, debug: bool) -> Self {
        Self { sink, task, debug }
    }

    /// Creates the root task's emitter (task `0`, `TaskId::from(ChainId::root())`) over `sink`.
    ///
    /// Use this for the run's main walk instead of constructing the root [`TaskId`] manually for
    /// [`Self::new`]. Pass `debug` as `true` to indicate callers should emit debug request and
    /// response bodies.
    #[must_use]
    pub fn root(sink: EventSink, debug: bool) -> Self {
        Self::new(sink, TaskId::from(ChainId::root()), debug)
    }

    /// Derives an emitter for a spawned child chain that shares this emitter's [`EventSink`] and
    /// debug flag while stamping under `task`.
    ///
    /// A `call` child shares its caller's emitter directly so its reports stay under the caller's
    /// task; reach for `for_task` only when starting a chain with its own [`TaskId`].
    #[must_use]
    pub fn for_task(&self, task: TaskId) -> Self {
        Self {
            sink: self.sink.clone(),
            task,
            debug: self.debug,
        }
    }

    /// Returns the [`TaskId`] this emitter stamps onto every event and effect provenance.
    #[must_use]
    pub fn task(&self) -> &TaskId {
        &self.task
    }

    /// Returns the next sequence number this task would draw, without reserving it or checking
    /// whether the sink is closed.
    ///
    /// Returns `0` before the task stamps anything and reflects all stamped events and effects
    /// even while earlier events remain buffered in the sink. After stamp exhaustion, returns the
    /// task's current counter (which may be `u32::MAX`, or the incremented root sequence after
    /// the terminal [`Event::RunFailed`] stamp).
    #[must_use]
    pub fn next_seq(&self) -> u32 {
        self.sink
            .lock()
            .buffer
            .seqs
            .get(&self.task)
            .copied()
            .unwrap_or_default()
    }

    /// Reports whether callers should capture model-turn debug request and response bodies.
    ///
    /// [`Self::request`] and [`Self::response`] do not check this flag automatically; callers must
    /// branch on `captures_debug()` before building or cloning debug payloads.
    #[must_use]
    pub fn captures_debug(&self) -> bool {
        self.debug
    }

    /// Cancels the [`CancelHandle`] supplied to [`EventSink::for_run`].
    ///
    /// Does not emit an event, close the sink, or set [`EventSink::exhausted`]. Because the
    /// caller supplies the handle, it must be a private child handle so interrupting stops only
    /// this run and never the caller or sibling runs.
    pub fn interrupt(&self) {
        self.sink.0.interrupt.cancel();
    }

    /// Reserves and returns this task's next [`Provenance`] without pushing an [`Event`].
    ///
    /// Use this instead of [`Self::emit`] when an issued effect or an event returned directly to
    /// the caller needs a sequence position ordered alongside this task's buffered events.
    ///
    /// Returns `None` once the shared sink is exhausted. The first call hitting `u32::MAX`
    /// records the single root [`Event::RunFailed`], permanently closes the sink, and cancels
    /// the sink's interrupt [`CancelHandle`] before returning `None`. Later calls return `None`
    /// with no side effects, so retrying cannot succeed.
    #[must_use]
    pub fn stamp_effect(&self) -> Option<Provenance> {
        self.sink.record(&self.task, |_, key| key)
    }

    /// Reserves this task's next [`Provenance`], calls `build(section, provenance)`, and pushes
    /// the returned [`Event`] into the shared sink.
    ///
    /// Reach for a dedicated helper ([`Self::report`], [`Self::library_load`], [`Self::lua`],
    /// [`Self::thinking`], [`Self::assistant_reply`], [`Self::assistant_tool_calls`],
    /// [`Self::tool_result`], [`Self::request`], or [`Self::response`]) when one matches the
    /// event; use `emit` for variants that have no dedicated method.
    ///
    /// If the sink is exhausted or this request hits the `u32::MAX` limit, `build` is never
    /// invoked and nothing from it is pushed (the first call hitting the limit instead records
    /// the single root [`Event::RunFailed`], closes the sink, and cancels the interrupt
    /// [`CancelHandle`]).
    ///
    /// `build` runs while the sink's mutex is held, so it must not call back into this sink or
    /// any emitter sharing it, or it will deadlock.
    pub fn emit(&self, section: &str, build: impl FnOnce(String, Provenance) -> Event) {
        self.sink.record(&self.task, |events, key| {
            events.push(build(section.to_owned(), key));
        });
    }

    /// Emits a payload-free lifecycle boundary event under `section`.
    ///
    /// Shorthand for [`Self::emit`] with a [`Lifecycle`] constructor from
    /// [`crate::event_lifecycle`] (such as `RUN_STARTED` or `VFS_WRITE_SUCCEEDED`). Use this
    /// over [`Self::emit`] whenever a [`Lifecycle`] constant exists for the event (variants
    /// without one, such as [`Event::InboxWaiting`], must use [`Self::emit`]). Silently ignored
    /// once the sink is exhausted.
    pub fn report(&self, section: &str, boundary: Lifecycle) {
        self.emit(section, boundary);
    }

    /// Emits the [`Event::LuaLibraryLoadStarted`], [`Event::LuaLibraryLoadSucceeded`], or
    /// [`Event::LuaLibraryLoadFailed`] event matching `phase` under `section`.
    ///
    /// `library` is the library section's path from the top of the prompt. Silently ignored once
    /// the sink is exhausted.
    pub fn library_load(&self, section: &str, library: &str, phase: LibraryLoad) {
        self.emit(section, |section, provenance| {
            let library = library.to_owned();
            match phase {
                LibraryLoad::Started => Event::LuaLibraryLoadStarted {
                    section,
                    provenance,
                    library,
                },
                LibraryLoad::Succeeded => Event::LuaLibraryLoadSucceeded {
                    section,
                    provenance,
                    library,
                },
                LibraryLoad::Failed => Event::LuaLibraryLoadFailed {
                    section,
                    provenance,
                    library,
                },
            }
        });
    }

    /// Emits an [`Event::Lua`] report for a prompt author's `log(message)` checkpoint under
    /// `section`.
    ///
    /// Silently ignored once the sink is exhausted.
    pub fn lua(&self, section: &str, message: &str) {
        self.emit(section, |section, provenance| Event::Lua {
            section,
            provenance,
            message: message.to_owned(),
        });
    }

    /// Emits an [`Event::Thinking`] report for one completed block of model reasoning from
    /// `round` on `turn` using `model`.
    ///
    /// Takes `impl Into<String>` so an owned `String` moves directly into the event without
    /// copying its bytes. Silently ignored once the sink is exhausted.
    pub fn thinking(
        &self,
        section: &str,
        turn: u32,
        round: InferenceRoundId,
        model: &str,
        text: impl Into<String>,
    ) {
        self.emit(section, |section, provenance| Event::Thinking {
            section,
            provenance,
            turn,
            round,
            model: model.to_owned(),
            text: text.into(),
        });
    }

    /// Emits an [`Event::AssistantReply`] for one completed assistant text reply from `round` on
    /// `turn`, including its [`InferenceRoundOrigin`], optional `finish_reason`, `model`, and
    /// optional `metrics`.
    ///
    /// Silently ignored once the sink is exhausted.
    pub fn assistant_reply(
        &self,
        section: &str,
        turn: u32,
        round: InferenceRoundId,
        text: &str,
        finish_reason: Option<&str>,
        model: &str,
        metrics: Option<&InferenceMetrics>,
        origin: InferenceRoundOrigin,
    ) {
        self.emit(section, |section, provenance| Event::AssistantReply {
            section,
            provenance,
            turn,
            round,
            text: text.to_owned(),
            finish_reason: finish_reason.map(str::to_owned),
            model: model.to_owned(),
            metrics: metrics.cloned(),
            origin,
        });
    }

    /// Emits an [`Event::AssistantToolCalls`] report for an unexecuted batch of tool calls the
    /// model requested in `round` on `turn`.
    ///
    /// `calls` runs only if the stamp is accepted, so refused or post-exhaustion reports do not
    /// allocate the batch. Because `calls` runs while the sink's mutex is held, it must not call
    /// back into this sink or any emitter sharing it, or it will deadlock.
    pub fn assistant_tool_calls(
        &self,
        section: &str,
        turn: u32,
        round: InferenceRoundId,
        model: &str,
        calls: impl FnOnce() -> Vec<ToolCallEvent>,
    ) {
        self.emit(section, |section, provenance| Event::AssistantToolCalls {
            section,
            provenance,
            turn,
            round,
            model: model.to_owned(),
            calls: calls(),
        });
    }

    /// Emits an [`Event::ToolResult`] for one dispatched tool call under `section` and `turn`.
    ///
    /// Pass an empty `tool_call_id` for a script-initiated call, or the model's call id for a
    /// model-issued call. `tool` is the resolved [`ToolId`] for `alias`. For `vendor`, pass
    /// `"runvil"` for discovery tools and the Pack's roster vendor when known for other tools
    /// (or `None` when unknown). Records `trusted` as `true` only when `trust` is
    /// [`ToolOutputTrust::Trusted`]. Silently ignored once the sink is exhausted.
    pub fn tool_result(
        &self,
        section: &str,
        turn: u32,
        tool_call_id: &str,
        alias: &str,
        tool: &ToolId,
        vendor: Option<&str>,
        content: &str,
        trust: ToolOutputTrust,
    ) {
        let trusted = trust == ToolOutputTrust::Trusted;
        self.emit(section, |section, provenance| Event::ToolResult {
            section,
            provenance,
            turn,
            tool_call_id: tool_call_id.to_owned(),
            alias: alias.to_owned(),
            tool: tool.clone(),
            vendor: vendor.map(str::to_owned),
            content: content.to_owned(),
            trusted,
        });
    }

    /// Emits an [`Event::Request`] carrying the debug request `body` for model turn `turn`.
    ///
    /// This method does not check [`Self::captures_debug`]. Callers must gate on
    /// `captures_debug()` before building or cloning `body` so runs without debug capture avoid
    /// unnecessary work. Silently ignored once the sink is exhausted.
    pub fn request(&self, section: &str, turn: u32, body: Value) {
        self.emit(section, |section, provenance| Event::Request {
            section,
            provenance,
            turn,
            body,
        });
    }

    /// Emits an [`Event::Response`] carrying the debug response `body` and parsed metadata for
    /// model turn `turn`.
    ///
    /// Like [`Self::request`], this method does not check [`Self::captures_debug`]. Callers must
    /// gate on `captures_debug()` before building or cloning `body` and metadata. Silently
    /// ignored once the sink is exhausted.
    pub fn response(
        &self,
        section: &str,
        turn: u32,
        body: Value,
        finish_reason: Option<String>,
        reasoning_content: Option<String>,
    ) {
        self.emit(section, |section, provenance| Event::Response {
            section,
            provenance,
            turn,
            body,
            finish_reason,
            reasoning_content,
        });
    }
}

#[cfg(test)]
mod tests {
    //! Tests for `Emitter` sequencing, lifecycle reports, and payload events.

    use super::{Emitter, EventSink, LibraryLoad};
    use crate::event::Event;
    use crate::event_lifecycle as lifecycle;
    use crate::ids::{AbandonReason, ChainId, Provenance, TaskId};
    use runvil_types::{InferenceRoundId, ToolId, ToolOutputTrust};

    fn root() -> TaskId {
        TaskId::from(ChainId::root())
    }

    #[test]
    fn a_saturated_child_uses_the_next_root_sequence_for_the_only_failure() {
        let sink = EventSink::default();
        let main = Emitter::root(sink.clone(), false);
        let child = main.for_task("0.1.2".parse().expect("child"));
        sink.lock()
            .buffer
            .seqs
            .insert(child.task().clone(), u32::MAX - 1);
        assert_eq!(main.stamp_effect(), Some(Provenance::new(root(), 0)));
        assert_eq!(
            child.stamp_effect(),
            Some(Provenance::new(child.task().clone(), u32::MAX - 1))
        );
        assert!(child.stamp_effect().is_none());
        assert_eq!(child.next_seq(), u32::MAX);
        assert_eq!(main.next_seq(), 2);
        assert!(matches!(
            sink.take().as_slice(), [Event::RunFailed { provenance, .. }]
            if provenance == &Provenance::new(root(), 1)
        ));
        assert!(main.stamp_effect().is_none());
        assert!(sink.take().is_empty());
    }

    #[test]
    fn exhaustion_closes_every_handle_even_after_draining_the_failure() {
        let sink = EventSink::default();
        let main = Emitter::root(sink.clone(), false);
        let child = main.for_task("0.1".parse().expect("child"));
        {
            let mut state = sink.lock();
            state.buffer.seqs.insert(root(), u32::MAX);
            state.buffer.seqs.insert(child.task().clone(), u32::MAX);
        }
        child.emit("Child", |_, _| {
            panic!("the refused event must not be built")
        });
        let events = sink.take();
        assert!(
            matches!(events.as_slice(), [Event::RunFailed { provenance, .. }]
            if provenance == &Provenance::new(root(), u32::MAX))
        );
        assert!(sink.exhausted());
        assert!(child.stamp_effect().is_none());
        assert!(main.stamp_effect().is_none());
        let sibling = main.for_task("0.2".parse().expect("sibling"));
        sibling.report("Sibling", lifecycle::RUN_STARTED);
        assert!(sibling.stamp_effect().is_none());
        assert!(sink.take().is_empty());
    }

    fn emitter(sink: &EventSink, task: TaskId) -> Emitter {
        Emitter::new(sink.clone(), task, false)
    }

    #[test]
    fn each_task_counts_its_own_sequence_from_zero() {
        let sink = EventSink::default();
        let walk = emitter(&sink, root());
        let arm = walk.for_task("0.0".parse().expect("a task id parses"));
        walk.report("A", lifecycle::SECTION_STARTED);
        arm.report("W", lifecycle::SECTION_STARTED);
        walk.report("A", lifecycle::LUA_CHUNK_STARTED);
        arm.report("W", lifecycle::LUA_CHUNK_STARTED);
        arm.report("W", lifecycle::LUA_CHUNK_SUCCEEDED);

        let stamps: Vec<(String, u32)> = sink
            .take()
            .iter()
            .map(|event| {
                let provenance = event.provenance();
                (provenance.task.to_string(), provenance.seq)
            })
            .collect();
        assert_eq!(
            stamps,
            vec![
                ("0".to_owned(), 0),
                ("0.0".to_owned(), 0),
                ("0".to_owned(), 1),
                ("0.0".to_owned(), 1),
                ("0.0".to_owned(), 2),
            ],
            "interleaved tasks keep independent dense sequences"
        );
        assert!(sink.take().is_empty(), "a drain empties the buffer");
    }

    #[test]
    fn a_lifecycle_report_becomes_the_matching_event_with_its_coordinates() {
        let sink = EventSink::default();
        let walk = emitter(&sink, root());
        walk.report("Gather", lifecycle::VFS_WRITE_SUCCEEDED);
        assert_eq!(
            sink.take(),
            vec![Event::VfsWriteSucceeded {
                section: "Gather".to_owned(),
                provenance: Provenance::new(root(), 0),
            }]
        );
    }

    #[test]
    fn an_effect_stamp_shares_the_task_sequence_with_its_events() {
        let sink = EventSink::default();
        let walk = emitter(&sink, root());
        walk.report("A", lifecycle::SECTION_STARTED);
        let stamp = walk.stamp_effect().expect("second stamp");
        walk.report("A", lifecycle::SECTION_FINISHED);
        let events = sink.take();
        assert_eq!(
            stamp.seq, 1,
            "the effect takes the sequence between the two events"
        );
        assert_eq!(events[0].provenance().seq, 0);
        assert_eq!(events[1].provenance().seq, 2);
    }

    #[test]
    fn payload_variants_cross_field_for_field() {
        let sink = EventSink::default();
        let walk = emitter(&sink, root());
        let task: TaskId = "0.3".parse().expect("a task id parses");
        walk.emit("Spawner", |section, provenance| Event::TaskStarted {
            section,
            provenance,
            task: task.clone(),
            target: "Worker".to_owned(),
            args: Some(serde_json::json!({ "text": "in" })),
            item: Some(serde_json::json!("x")),
            index: Some(2),
            var: serde_json::json!({ "k": 1 }),
        });
        walk.emit("Worker", |section, provenance| Event::TaskAbandoned {
            section,
            provenance,
            task: task.clone(),
            reason: AbandonReason::OwnerFailed,
        });
        walk.lua("Worker", "checkpoint");
        let events = sink.take();
        assert!(matches!(
            &events[0],
            Event::TaskStarted { task: started, target, args: Some(args), item: Some(_), index: Some(2), var, .. }
                if *started == task && target == "Worker" && args["text"] == "in" && var["k"] == 1
        ));
        assert!(matches!(
            &events[1],
            Event::TaskAbandoned { task: ended, reason: AbandonReason::OwnerFailed, .. } if *ended == task
        ));
        assert!(matches!(&events[2], Event::Lua { message, .. } if message == "checkpoint"));
    }

    #[test]
    fn a_library_load_report_stamps_the_coordinates_and_the_library() {
        let sink = EventSink::default();
        let walk = emitter(&sink, root());
        walk.library_load("Main", "/shared_stuff", LibraryLoad::Started);
        walk.library_load("Main", "/shared_stuff", LibraryLoad::Succeeded);
        walk.library_load("Other", "/helpers", LibraryLoad::Failed);
        let stamp = |seq| Provenance::new(root(), seq);
        assert_eq!(
            sink.take(),
            vec![
                Event::LuaLibraryLoadStarted {
                    section: "Main".to_owned(),
                    provenance: stamp(0),
                    library: "/shared_stuff".to_owned(),
                },
                Event::LuaLibraryLoadSucceeded {
                    section: "Main".to_owned(),
                    provenance: stamp(1),
                    library: "/shared_stuff".to_owned(),
                },
                Event::LuaLibraryLoadFailed {
                    section: "Other".to_owned(),
                    provenance: stamp(2),
                    library: "/helpers".to_owned(),
                },
            ],
            "each phase builds its own variant under the loading section"
        );
    }

    #[test]
    fn tool_call_report_keeps_the_batch_and_nested_argument_buffers() {
        let sink = EventSink::default();
        let walk = emitter(&sink, root());
        let args = serde_json::json!({"query": ["what is the weather?"]});
        let events = vec![crate::metrics::ToolCallEvent::new("call_1", "search", args)];
        let batch = events.as_ptr();
        let query = events[0].arguments["query"][0]
            .as_str()
            .expect("text")
            .as_ptr();
        walk.assistant_tool_calls("Chat", 3, InferenceRoundId::new(2), "m", || events);
        let reports = sink.take();
        let [Event::AssistantToolCalls { calls, .. }] = reports.as_slice() else {
            panic!("expected one tool call report")
        };
        assert_eq!(calls.as_ptr(), batch);
        assert_eq!(
            calls[0].arguments["query"][0]
                .as_str()
                .expect("text")
                .as_ptr(),
            query
        );
    }

    #[test]
    fn refused_tool_call_report_skips_the_event_batch() {
        let sink = EventSink::default();
        let walk = emitter(&sink, root());
        sink.lock().buffer.seqs.insert(root(), u32::MAX);
        for _ in 0..2 {
            walk.assistant_tool_calls("Chat", 3, InferenceRoundId::new(2), "m", || {
                panic!("a refused report must not construct the tool call records")
            });
        }
        assert!(matches!(sink.take().as_slice(), [Event::RunFailed { .. }]));
    }

    #[test]
    fn thinking_reuses_the_completed_reasoning_buffer() {
        let sink = EventSink::default();
        let walk = emitter(&sink, root());
        let reasoning = String::from("one completed block");
        let original = reasoning.as_ptr();
        walk.thinking("Chat", 3, InferenceRoundId::new(2), "m", reasoning);
        let events = sink.take();
        assert!(matches!(
            events.as_slice(),
            [Event::Thinking { text, .. }] if text.as_ptr() == original && text == "one completed block"
        ));
    }

    #[test]
    fn content_reports_land_in_the_buffer_in_order() {
        let sink = EventSink::default();
        let walk = emitter(&sink, root());
        let echo = ToolId::parse("tools/echo").expect("a valid tool id");
        walk.tool_result(
            "Chat",
            3,
            "call_1",
            "echo",
            &echo,
            Some("acme"),
            "out",
            ToolOutputTrust::Trusted,
        );
        walk.thinking("Chat", 3, InferenceRoundId::new(2), "m", "hmm");
        let events = sink.take();
        assert!(matches!(
            &events[0],
            Event::ToolResult { turn: 3, tool_call_id, alias, tool, vendor: Some(vendor), content, trusted: true, .. }
                if tool_call_id == "call_1" && alias == "echo" && *tool == echo && vendor == "acme" && content == "out"
        ));
        assert!(matches!(
            &events[1],
            Event::Thinking { text, round, .. } if text == "hmm" && *round == InferenceRoundId::new(2)
        ));
        assert_eq!(events[1].provenance().seq, 1);
    }

    #[test]
    fn an_untrusted_tool_result_reports_the_event_with_trusted_false() {
        let sink = EventSink::default();
        let walk = emitter(&sink, root());
        let fetch = ToolId::parse("web/fetch").expect("a valid tool id");
        walk.tool_result(
            "Chat",
            2,
            "call_9",
            "fetch",
            &fetch,
            None,
            "<html>",
            ToolOutputTrust::Untrusted,
        );
        assert_eq!(
            sink.take(),
            vec![Event::ToolResult {
                section: "Chat".to_owned(),
                provenance: Provenance::new(root(), 0),
                turn: 2,
                tool_call_id: "call_9".to_owned(),
                alias: "fetch".to_owned(),
                tool: fetch,
                vendor: None,
                content: "<html>".to_owned(),
                trusted: false,
            }],
            "an untrusted marking lands on the wire as `trusted: false`"
        );
    }

    #[test]
    fn the_root_emitter_reports_under_task_zero() {
        let sink = EventSink::default();
        let emitter = Emitter::root(sink.clone(), true);
        assert!(emitter.captures_debug());
        assert_eq!(emitter.task(), &root());
        emitter.report("Main", lifecycle::RUN_STARTED);
        let events = sink.take();
        assert_eq!(events[0].provenance().task, root());
    }
}
