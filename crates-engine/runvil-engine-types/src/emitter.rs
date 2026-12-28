//! The run-level event buffer and the task-scoped emitter over it.
//!
//! The Engine reports as values: every boundary, content report, and
//! debug capture becomes one [`Event`] pushed into the run's buffer,
//! stamped with a [`Provenance`] - the nearest enclosing task and that
//! task's next sequence number - and drained by the run's `step` and
//! `deliver` through the [`EventSink`]. The caller reads each drained
//! batch, the one path by which an event leaves this module.
//!
//! An [`Emitter`] is one chain's handle onto the buffer: it knows its task
//! (the main walk is task `0`; a `call` child shares its caller's emitter,
//! so it reports under the caller's task; a spawned chain gets its own
//! through [`Emitter::for_task`]) and stamps every event it pushes with
//! that task's next `seq`. The counters sit in the buffer, under its one
//! lock, so a task's sequence is dense from zero however its chains and
//! the run's leaf tasks interleave.
//! Each task has `u32::MAX` ordinary positions. The first request beyond
//! that allowance closes the shared sink with one root failure event.
//!
//! The emitter is the one reporting seam every Engine crate takes: the
//! section VM reports its chunk boundaries through it, the tool-dispatch
//! body its results, the scheduler everything else. It sits in this crate
//! so those crates can name it without depending on the runtime.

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

/// Names one phase of loading a library section into a section's environment.
///
/// [`Emitter::library_load`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LibraryLoad {
    /// Loading began.
    Started,
    /// The library's blocks ran to completion.
    Succeeded,
    /// Loading the library or running its blocks returned an error.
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

/// Shared by the run's emitters. Checking, stamping and publishing an
/// event all hold the same lock, including on the last available stamp.
#[derive(Clone, Debug)]
pub struct EventSink(Arc<Sink>);

impl Default for EventSink {
    fn default() -> Self {
        Self::for_run("", CancelHandle::new())
    }
}

impl EventSink {
    /// Interrupt the run's Lua hooks on exhaustion. Supply a private child
    /// handle so the interruption never cancels a caller or another run.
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

    /// Whether this run exhausted a task's stamp allowance.
    #[must_use]
    pub fn exhausted(&self) -> bool {
        self.lock().closed
    }

    /// Start a runtime boundary test near exhaustion without billions of calls.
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

    /// Takes every event pushed since the last drain, in push order.
    #[must_use]
    pub fn take(&self) -> Vec<Event> {
        std::mem::take(&mut self.lock().buffer.events)
    }
}

/// One task's handle onto the run's event buffer: every event it pushes is
/// stamped with the task's next sequence number. Cheap to clone; a clone
/// shares the task and the buffer.
///
/// Every report is write-only: the Engine never reads an event back
/// through this path, so recording every event or dropping them all
/// leaves a run's outputs, errors, and ordering unchanged.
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
    /// Builds the emitter for `task` over `sink`, capturing debug
    /// bodies when `debug` is set.
    #[must_use]
    pub fn new(sink: EventSink, task: TaskId, debug: bool) -> Self {
        Self { sink, task, debug }
    }

    /// The root task's emitter over `sink`: the main walk is task `0`.
    #[must_use]
    pub fn root(sink: EventSink, debug: bool) -> Self {
        Self::new(sink, TaskId::from(ChainId::root()), debug)
    }

    /// The emitter a spawned chain reports through: the same buffer under
    /// the chain's own task.
    #[must_use]
    pub fn for_task(&self, task: TaskId) -> Self {
        Self {
            sink: self.sink.clone(),
            task,
            debug: self.debug,
        }
    }

    /// The task this emitter stamps its events with.
    #[must_use]
    pub fn task(&self) -> &TaskId {
        &self.task
    }

    /// Sequence number of the next event or effect for this task. Local
    /// checks use this position even when earlier events are still buffered.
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

    /// Whether the run captures model-turn debug events.
    #[must_use]
    pub fn captures_debug(&self) -> bool {
        self.debug
    }

    /// Cancels only this run's private child handle (never the caller's
    /// handle or sibling runs sharing the same parent).
    pub fn interrupt(&self) {
        self.sink.0.interrupt.cancel();
    }

    /// Stamps one issued effect, or an event the Engine returns to its
    /// caller instead of pushing it: this task's next provenance, drawn
    /// from the counter its events advance, so the stamped value orders
    /// among them.
    /// Returns None when the run has exhausted its stamp allowance.
    #[must_use]
    pub fn stamp_effect(&self) -> Option<Provenance> {
        self.sink.record(&self.task, |_, key| key)
    }

    /// Pushes one event built from this task's next coordinates: the
    /// general form every named report below is a case of, for the
    /// variants with a payload and no dedicated method.
    pub fn emit(&self, section: &str, build: impl FnOnce(String, Provenance) -> Event) {
        self.sink.record(&self.task, |events, key| {
            events.push(build(section.to_owned(), key));
        });
    }

    /// Reports one payload-free lifecycle boundary under `section`.
    pub fn report(&self, section: &str, boundary: Lifecycle) {
        self.emit(section, boundary);
    }

    /// Reports one boundary of loading `library`, the library section's
    /// path from the top of the prompt, into `section`'s environment.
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

    /// Reports the author's `log(message)` checkpoint.
    pub fn lua(&self, section: &str, message: &str) {
        self.emit(section, |section, provenance| Event::Lua {
            section,
            provenance,
            message: message.to_owned(),
        });
    }

    /// Reports one completed block of model thinking from `round`.
    /// An owned string moves into the event without copying its bytes.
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

    /// Reports one completed assistant reply: `round`'s text reply with
    /// its [`InferenceRoundOrigin`] provenance.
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

    /// Reports one batch of tool calls the model requested in `round`,
    /// unexecuted. The builder runs once for an accepted report while the
    /// sink is locked. It must not call back into that sink.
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

    /// Reports the result of one dispatched tool call. `tool_call_id` is
    /// empty for a script call. `tool` is the tool `alias` resolved to.
    /// Pass `runvil` for discovery tools and the Pack's roster vendor
    /// when known for other tools. The event records `trusted` as `true`
    /// only for [`ToolOutputTrust::Trusted`].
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

    /// Captures the request body of one completed model turn. The caller
    /// gates on [`captures_debug`](Self::captures_debug) so a run that did
    /// not opt in never clones a body.
    pub fn request(&self, section: &str, turn: u32, body: Value) {
        self.emit(section, |section, provenance| Event::Request {
            section,
            provenance,
            turn,
            body,
        });
    }

    /// Captures the response body of one completed model turn, with its
    /// parsed metadata. Gated as [`request`](Self::request) is.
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
