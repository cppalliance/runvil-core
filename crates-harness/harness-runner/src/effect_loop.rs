//! The effect loop: the Harness steps an Engine `Run` and performs its effects.
//!
//! The loop is `step -> record -> perform -> await an answer -> record ->
//! resume`. Every step's events are handed to the run's recorder before any
//! of the step's effects is issued, so an effect's record never precedes the
//! events its step reported. The recorder is handed each event as its
//! record and as the event itself. Each effect is appended as its
//! [`record`](runvil_engine::effect::Effect::record) and then handled by
//! kind. A chat, render, tool-call, or timer effect's performer future
//! joins the effects in flight, which the loop polls inside the run's own
//! future: the loop starts no task, so a run is one future that any
//! executor can drive. When an effect's future lands, the loop appends the
//! answer's record and resumes the run with it, then steps again. A Vfs
//! effect has no future: it is one file operation, and file operations
//! are synchronous by design, so the loop performs the operation inline
//! through the effect's access, appends the answer's record, and resumes
//! the run at once. It resumes every Vfs effect of a step this way and
//! then steps once, so the loop awaits an answer only when it answered
//! nothing inline. Vfs operations run one at a time in issue order,
//! whichever chain or tool call asked for each.
//!
//! A history can supply an answer instead of polling the performer. Its
//! future still occupies the same slot, waits for the answer's turn, and
//! can be aborted. A replayed tool asks for its recorded file operations
//! through its desk, so the run sees the same child effects and receipts
//! without touching the Host's filesystem. Lua stores always run inline.
//!
//! The prompt's Lua asks for a Vfs effect with a `store` call, and the
//! operation works on a store of the run. A run has the store it starts
//! with and one more for each prompt an `execute` runs, and the effect's
//! record names its store, so the loop reads the view and never which
//! store it reaches. The loop answers with the operation's whole outcome.
//!
//! A tool call asks through its files, the desk the loop lends it. Each
//! request joins the run's queue of the calls that asked, which the loop
//! reads beside the effects in flight, before and after it polls them.
//! For a request from a call still in flight, the loop reports the
//! operation to the run with `Run::request_file` and steps, with no stop
//! check before or after that step, and the run issues it as a Vfs
//! effect whose asker is the call. The loop performs
//! it on the run's filesystem through the call's own access, inside a
//! guard that turns a panic of the Host's policy or backend into a
//! backend failure, appends the answer's record, resumes the run with
//! the receipt of the outcome, and hands the whole outcome to the call's
//! desk, which wakes the call. The tool call stays in flight throughout.
//! When the loop sees a stop and no cancel as it takes a request, it
//! leaves the request at the call's desk and acts on the stop instead.
//! A request from a call that has landed or was aborted is dropped, and a
//! Vfs effect whose call has gone since it asked is answered `Dropped`
//! unperformed, which no stop or cancel lets happen: the step after a
//! file request has no stop check, and a cancel answers that step's
//! effects before it drops the call.
//!
//! While the recorder answers at once, the loop performs a request and
//! wakes its call without returning to its executor, so it makes that
//! return itself. After a set number of requests, and before it reports
//! the next one, the run's future wakes itself and returns pending once.
//! Which task the executor polls next is the executor's choice, so the
//! return is one more chance for its other tasks, one that raises a
//! cancel or a stop among them, and no promise.
//! An executor that takes its tasks in turn runs them then, however long
//! a tool call keeps asking. No Vfs effect is outstanding at that point,
//! and the request is still at its desk.
//!
//! An effect the step withdraws is answered `Dropped` without being
//! performed, and a withdrawn effect an earlier step issued is aborted
//! and answered `Dropped`, so the step that decides the run leaves the
//! loop nothing to perform.
//!
//! The loop waits on five things at once: the run's cancel flag, the stop
//! a Host raises through [`RunControl::stop_round`],
//! the messages a Host sends through
//! [`RunControl::send`], the next file request
//! of a tool call, and the next effect to
//! land. A cancel aborts every effect in flight,
//! answers each `Dropped`, and steps the run, which reads the same flag,
//! to `Done`. A stop aborts every effect in flight except tool calls that
//! survive stops and answers each `Dropped`, leaving the cancel flag
//! clear, so the run decides what a dropped call means: a `pcall` catches
//! it, and an uncaught one ends the run canceled. The loop looks for a
//! stop before each step and after each step before it starts the step's
//! effects, except around the step right after it hands the run a tool
//! call's file request, and while it waits; it notes each stop it acts
//! on through `RunRecorder::record_stop` before it drops anything.
//! A stop seen before a step drops the round in flight
//! before the step applies a message delivered meanwhile, so the run
//! applies the drop first and the message stays queued. A stop first seen
//! after a step that withdrew a model round for a message also drops,
//! unstarted, each model round that step issued for the same task: that
//! reissue is the request the Host stopped. A drop made before a step's
//! effects start resumes the run as an inline answer does, so once the
//! step's effects start the loop steps again instead of awaiting an
//! answer. A Vfs effect is never in flight at a cancel or a stop: it is
//! answered before the loop waits again. A drop is an answer, recorded
//! like any other, so a completed run records one answer per effect.
//! A refusal or interruption can leave a recorded effect unanswered.
//! Tool calls beyond the setup's cap wait unstarted, oldest first, so none
//! starves, and a cancel, a stop, or a withdrawal reaches them by the same
//! reach as the effects in flight. Chat, render, and timer effects never
//! wait and never count toward the cap.
//!
//! A performer that panics is caught where its future is polled and
//! logged, so a lost performer can never leave the run waiting
//! forever. A panicked model round or tool call is answered with an
//! `Internal` failure naming the panic. A Pack render or timer panic
//! answers `Dropped`; a render guard panic ends the run as `Internal`.
//!
//! The loop delivers each message a Host sends to the run's main chain
//! through `Run::deliver`, and records the events that return before the
//! step that applies the message: those of the answers resumed since the
//! last step, so a reply that landed first is recorded first, then the
//! message's `InboxMessage` event. A message sent before the run starts
//! is delivered before its first step, and a later one the next time the
//! loop waits, or, when the loop sees a stop as it takes the message, at
//! a later wait, and then the loop steps again. A stop
//! raised before a send is handled first, and so is every answer that
//! landed beside it, so a round whose answer arrived is not withdrawn for
//! the message. A message the loop never delivers before the run ends
//! comes back after the run's own unread ones, and the queue refuses every
//! send after that.
//!
//! The run's `Done` ends the run at the recorder with its result. A run
//! that is pending with nothing issued and nothing in flight ends there
//! with an `Internal` error: the run reports a stall itself, so reaching
//! this means the loop lost an effect. The one exception is a run whose
//! main chain waits for input, which the loop leaves waiting for a send
//! or a cancel.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::future::{pending, poll_fn};
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

use futures_util::future::{AbortHandle, Abortable, Aborted, FutureExt as _};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use futures_util::task::AtomicWaker;
use runvil_context::InferenceRequest;
use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::{Effect, EffectAnswer, EffectId, IssuedEffect, VfsAsker, VfsReceipt};
use runvil_engine::event::Event;
use runvil_engine::ids::{ChainId, Provenance, TaskId};
use runvil_engine::vfs::{Access, VfsError, VfsOp, VfsOutcome};
use runvil_engine::{Run, Step};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, InferenceRoundOrigin, StreamEvent, StreamEventSink,
    ToolId,
};
use tracing::Instrument as _;

use crate::harness::{RunReport, RunSetup};
use crate::history::Replay;
use crate::models::{LiveModels, check_context};
use crate::packs::RunPacks;
use crate::performers::panic_message;
use crate::recorder::{
    CancelAt, FileObservation, Record, RecordDetail, RecordKind, RunId, StopAt, StopCheck,
    make_recorder_error, refused,
};
use crate::tool_files::{Asked, CallDesk};

/// The message of the failure a stalled run ends with.
const STALLED: &str = "the effect loop has nothing to await for a pending run";

/// The message of the failure a panicked model round answers with.
const ROUND_PANICKED: &str = "the model round panicked";

/// The message of the failure a panicked tool call answers with.
const TOOL_PANICKED: &str = "the tool call panicked";

/// A handle that sends a run's main chain a message, drops the run's
/// in-flight round, or cancels the run, from outside the future that
/// drives it.
///
/// [`send`](Self::send) hands the main chain a message and
/// [`stop_round`](Self::stop_round) drops the work in flight, and the run
/// goes on. [`cancel`](Self::cancel) ends the run.
///
/// The streaming callback of
/// [`RunSetup::streaming`](crate::RunSetup::streaming) runs inside that
/// future, so the callback must not call `send`, `stop_round`, or
/// `cancel`. A Host calls them from its own code, outside the callback.
///
/// Cloning is cheap, and every clone controls the same run. Take one from
/// [`Harness::control`](crate::Harness::control) before you call
/// [`Harness::run`](crate::Harness::run), because `run` consumes the
/// Harness.
#[derive(Clone)]
pub struct RunControl {
    pub(crate) cancel: CancelHandle,
    stop: Arc<StopSignal>,
    pub(crate) sends: Arc<SendQueue>,
}

impl RunControl {
    /// The control over a run whose Engine cancel flag is `cancel`, with
    /// no stop raised and no message sent.
    pub(crate) fn new(cancel: CancelHandle) -> Self {
        Self {
            cancel,
            stop: Arc::default(),
            sends: Arc::default(),
        }
    }

    /// Sends `text` to the run's main-chain inbox and returns true, or
    /// returns false, dropping the text, once the run has ended or its
    /// Harness, or the future `Harness::run` returned, has been dropped.
    /// Text sent before the run starts is delivered before its first step.
    /// True means accepted, not read: text the run never reads comes back
    /// on `RunReport::unread`, unless `Harness::run` returns an error,
    /// which leaves no report, or the loop stalls, in which case only
    /// messages the loop had not yet delivered to the run are returned.
    ///
    /// Once the run has started, the loop that drives it delivers each
    /// message the next time it waits, or at a later wait when it sees a
    /// stop as it takes the message, oldest first, and it handles a stop
    /// raised before a send first. So a Host that stops and then sends
    /// always gets the stop: the round in flight is dropped, and the
    /// message waits for the run's next read of its inbox instead of
    /// steering that round. A model round the run issues before that
    /// later wait starts and is withdrawn when the message reaches the
    /// run, which costs one model request, unless the round's answer is
    /// ready at its first poll, and the run takes that answer before the
    /// message.
    #[must_use]
    pub fn send(&self, text: String) -> bool {
        self.sends.push(text)
    }

    /// Drops the effects in flight, except tool calls that survive stops,
    /// and lets the run go on.
    ///
    /// A call survives a stop when its tool's info sets
    /// `survives_stop`; for a tool only the model sees, that is the info
    /// its section's render gave it. A chain waiting on its inbox has
    /// nothing in flight, so a stop never reaches its wait.
    /// Every other effect in flight is aborted and answered `Dropped`. The
    /// run's cancel flag stays clear.
    /// A `pcall` around a dropped call catches its canceled error.
    /// Otherwise, the error ends the run canceled.
    ///
    /// A stop also drops the tool calls waiting for a slot, unstarted,
    /// except those that survive stops, which start once a slot frees.
    ///
    /// A stop reaches only the effects in flight or waiting when the loop
    /// that drives the run sees it. The loop looks for a stop while it
    /// waits for an answer, before each step, and before it starts a
    /// step's effects, except in the step after it hands the run a file
    /// request. It lowers the stop, notes it to the recorder, then drops
    /// the effects it reaches, if any, so a stop raised meanwhile is seen at
    /// the loop's next look; a recorder that refuses the note ends the run.
    ///
    /// A message that arrives while a model round has no answer withdraws
    /// the round, and the run reissues it with the message appended. A
    /// stop the loop first sees after the step that reissued the round,
    /// before the reissued round starts, drops that round too, unstarted:
    /// it is the request the stop meant.
    pub fn stop_round(&self) {
        self.stop.raise();
    }

    /// Cancels the run.
    ///
    /// Every effect in flight, tool calls that survive stops included, is
    /// answered `Dropped`, and the run ends canceled. Every tool call
    /// waiting for a slot is answered `Dropped` too, unstarted. A cancel
    /// raised before the run begins still gives the run a record, which
    /// ends canceled before the run starts. Calling `cancel` more
    /// than once is the same as calling it once.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

impl fmt::Debug for RunControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunControl")
            .field("canceled", &self.cancel.is_canceled())
            .field("stop_raised", &self.stop.raised.load(Ordering::SeqCst))
            .field("sends", &self.sends)
            .finish()
    }
}

/// The messages a Host sent through [`RunControl::send`] that the run's
/// effect loop has not delivered yet, oldest first, and whether the run
/// has ended. Any thread can send, and the effect loop is the one taker.
#[derive(Default)]
pub(crate) struct SendQueue {
    sends: Mutex<Sends>,
    waker: AtomicWaker,
}

/// What a [`SendQueue`] guards.
#[derive(Default)]
struct Sends {
    /// The messages accepted and not yet delivered, oldest first.
    queued: Vec<String>,
    /// The run has ended, so every send is refused.
    ended: bool,
}

impl SendQueue {
    /// Queues `text` and wakes the loop waiting on the queue, or refuses it
    /// once the run has ended.
    fn push(&self, text: String) -> bool {
        {
            let mut sends = self.lock();
            if sends.ended {
                return false;
            }
            sends.queued.push(text);
        }
        self.waker.wake();
        true
    }

    /// Takes every queued message, oldest first, without waiting.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().queued)
    }

    /// Ready with every queued message, oldest first, or registers `cx` to
    /// be woken by the next send. The queue is read after the
    /// registration, so a message sent between the two is never lost.
    fn poll_sent(&self, cx: &mut Context<'_>) -> Poll<Vec<String>> {
        self.waker.register(cx.waker());
        let sent = self.take();
        if sent.is_empty() {
            Poll::Pending
        } else {
            Poll::Ready(sent)
        }
    }

    /// Ends the queue as the run ends, so every later send is refused, and
    /// returns the messages it accepted and never delivered, oldest first.
    pub(crate) fn end(&self) -> Vec<String> {
        let mut sends = self.lock();
        sends.ended = true;
        std::mem::take(&mut sends.queued)
    }

    fn prepend(&self, texts: Vec<String>) {
        self.lock().queued.splice(0..0, texts);
    }

    fn lock(&self) -> MutexGuard<'_, Sends> {
        // Every writer leaves the queue whole between its pushes and takes,
        // so a poisoned lock still holds a usable value.
        self.sends.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for SendQueue {
    /// Shows how many messages wait and whether the run has ended, never
    /// their text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sends = self.lock();
        f.debug_struct("SendQueue")
            .field("queued", &sends.queued.len())
            .field("ended", &sends.ended)
            .finish()
    }
}

/// A stop raised from any thread and lowered by the run's effect loop as
/// it acts on it, before it notes the stop and drops what the stop
/// reached.
#[derive(Default)]
struct StopSignal {
    raised: AtomicBool,
    waker: AtomicWaker,
}

impl StopSignal {
    /// Raises the stop and wakes the loop waiting on it.
    fn raise(&self) {
        self.raised.store(true, Ordering::SeqCst);
        self.waker.wake();
    }

    /// Whether a stop is raised.
    fn is_raised(&self) -> bool {
        self.raised.load(Ordering::SeqCst)
    }

    /// Ready while a stop is raised, or registers `cx` to be woken by the
    /// next one. The flag is checked again after the registration, so a
    /// stop raised between the two is never lost.
    fn poll_raised(&self, cx: &mut Context<'_>) -> Poll<()> {
        if self.is_raised() {
            return Poll::Ready(());
        }
        self.waker.register(cx.waker());
        if self.is_raised() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    /// Lowers the stop.
    fn lower(&self) {
        self.raised.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug)]
pub(crate) enum DriveError {
    Recorder(Error),
    StopsDiffer(Error),
}

/// Ends `run_id` at `recorder` with `result` and returns the [`RunReport`],
/// or a [`refused`] `RecorderFailed` error when the recorder refuses `end_run`.
pub(crate) async fn finish_run(
    setup: &RunSetup,
    run_id: RunId,
    unread: Vec<String>,
    result: Result<String, Error>,
) -> Result<RunReport, Error> {
    setup
        .recorder
        .end_run(run_id, result.clone())
        .await
        .map_err(|error| refused(run_id, error))?;
    setup.notify(|o| o.on_run_end(run_id, &result));
    Ok(RunReport {
        run_id,
        result,
        unread,
    })
}

/// Drives `run` to its end under `control`, recording events, effects,
/// answers, and the final result at `setup.recorder` under `run_id`.
pub(crate) async fn drive(
    run: Run,
    setup: &RunSetup,
    packs: RunPacks,
    models: LiveModels,
    run_id: RunId,
    control: &RunControl,
) -> Result<RunReport, DriveError> {
    let mut driver = Driver {
        run,
        setup,
        packs: Arc::new(packs),
        models,
        run_id,
        control,
        flights: Flights::new(setup.max_tool_calls_in_flight),
        observers: BTreeMap::new(),
        asked: Arc::new(Asked::default()),
        pending_sends: Vec::new(),
        sent_after: 0,
        cancel_seen: false,
        rendered_tasks: Vec::new(),
        render_failed: false,
        carried: Vec::new(),
        appended: 0,
        checks: 0,
        checked_after: 0,
        stops: setup.stops.iter().copied().collect(),
        requested: false,
    };
    Box::pin(driver.drive()).await
}

pub(crate) fn unreached(
    next: Option<StopAt>,
    canceled: bool,
    ended: Option<&Error>,
) -> Result<(), DriveError> {
    match next {
        Some(note) if !canceled => {
            let refusal = differs_error(note, "the run ended");
            Err(DriveError::StopsDiffer(match ended {
                Some(error) => refusal.with_cause(error),
                None => refusal,
            }))
        }
        _ => Ok(()),
    }
}

/// Retained only after matching a replay request for an opted-in tool.
struct Observation {
    pack: Arc<dyn runvil_plugin::Pack>,
    tool: ToolId,
    args: serde_json::Value,
    origin: runvil_types::ToolCallOrigin,
    model: Option<runvil_types::ModelDescriptor>,
}

/// One run being driven.
struct Driver<'a> {
    run: Run,
    setup: &'a RunSetup,
    packs: Arc<RunPacks>,
    models: LiveModels,
    run_id: RunId,
    control: &'a RunControl,
    /// The chat, render, tool-call, and timer effects in flight and the
    /// tool calls waiting for a slot. Dropping the driver drops their futures, so
    /// nothing a performer holds outlives the drive however it ends.
    flights: Flights,
    observers: BTreeMap<EffectId, Observation>,
    /// The tool calls that asked for a file operation, one entry for each
    /// request the loop has not taken off its call's desk.
    asked: Arc<Asked>,
    /// Messages popped from `sends` waiting on one `step()` (when a main
    /// `Render` landed beside `Woken::Sent`) or saved for `unread` on cancel.
    pending_sends: Vec<String>,
    /// Where the loop accepted the batch, even if a render defers delivery.
    sent_after: u64,
    cancel_seen: bool,
    /// Tasks whose `EffectAnswer::Render(_)` resumed `Run` since the
    /// previous step completed, except those a before-step stop moved to
    /// `carried`.
    rendered_tasks: Vec<TaskId>,
    /// A terminal answer can arrive while draining a partial withdrawal.
    /// Even effects already issued by that step must now be dropped.
    render_failed: bool,
    carried: Vec<TaskId>,
    appended: u64,
    checks: u32,
    checked_after: u64,
    stops: VecDeque<StopAt>,
    requested: bool,
}

/// What ended the loop's wait.
enum Woken {
    /// The run's cancel flag fired.
    Cancel,
    /// The Host raised a stop.
    Stop,
    /// The Host sent these messages, oldest first.
    Sent(Vec<String>),
    /// This tool call asked for a file operation.
    Asked(EffectId),
    /// An effect's future landed with its answer.
    Landed(EffectId, Provenance, EffectAnswer),
}

impl Driver<'_> {
    /// Drives the run to its end.
    async fn drive(&mut self) -> Result<RunReport, DriveError> {
        let early = self.control.sends.take();
        if self.control.cancel.is_canceled() {
            self.pending_sends = early;
        } else {
            self.deliver(early).await?;
        }
        loop {
            // Reconcile control signals in `cancel > stop` order before
            // stepping, so a cancel never lets `act_on_stop` launch waiting
            // stop-surviving tool calls, and a stop raised after a `Render`
            // landed still reaches the `Chat` round queued inside `Run`.
            // The step after a file request has no stop check, and the loop
            // notes each stop to the recorder before it drops anything.
            let requested = std::mem::take(&mut self.requested);
            let mut stopped = if self.canceled(StopCheck::BeforeStep).await? {
                self.rendered_tasks.clear();
                self.carried.clear();
                Vec::new()
            } else if requested {
                Vec::new()
            } else if let Some((stop, expected)) = self.stop_due(StopCheck::BeforeStep)? {
                let answered = self
                    .act_on_stop(Reach::AllButSurvivors, stop, expected)
                    .await?;
                self.carried.append(&mut self.rendered_tasks);
                if answered {
                    continue;
                }
                std::mem::take(&mut self.carried)
            } else {
                std::mem::take(&mut self.carried)
            };
            match self.run.step() {
                Step::Done {
                    result,
                    events,
                    mut unread,
                } => {
                    unreached(
                        self.stops.front().copied(),
                        self.control.cancel.is_canceled()
                            && result.as_ref().is_err_and(Error::is_canceled),
                        result.as_ref().err(),
                    )?;
                    unread.extend(std::mem::take(&mut self.pending_sends));
                    unread.extend(self.control.sends.end());
                    self.commit_events(events).await?;
                    // `Done` is returned only once every effect is
                    // answered, so nothing is in flight.
                    return self.finish(unread, result).await;
                }
                Step::Pending {
                    effects,
                    events,
                    withdrawn,
                    waiting_for_input,
                } => {
                    debug_assert!(
                        !requested
                            || self.control.cancel.is_canceled()
                            || (events.is_empty() && withdrawn.is_empty() && effects.len() == 1)
                    );
                    self.commit_events(events).await?;
                    if self.canceled(StopCheck::AfterStep).await? {
                        self.drop_step_effects(effects).await?;
                        continue;
                    }
                    let due = if requested {
                        None
                    } else {
                        self.stop_due(StopCheck::AfterStep)?
                    };
                    let mut answered = if let Some((stop, expected)) = due {
                        stopped.extend(self.flights.round_tasks(&withdrawn));
                        for issued in &effects {
                            if matches!(issued.effect, Effect::Chat { round, .. } if round.origin == InferenceRoundOrigin::Chat)
                                && withdrawn.binary_search(&issued.id).is_ok()
                            {
                                stopped.push(issued.provenance.task.clone());
                            }
                        }
                        stopped.append(&mut self.rendered_tasks);
                        let reach = if withdrawn.is_empty() {
                            Reach::AllButSurvivors
                        } else {
                            Reach::StopOrWithdrawn(&withdrawn)
                        };
                        self.act_on_stop(reach, stop, expected).await?
                    } else {
                        self.rendered_tasks.clear();
                        if withdrawn.is_empty() {
                            false
                        } else {
                            self.drop_in_flight(Reach::Withdrawn(&withdrawn)).await?;
                            true
                        }
                    };
                    if self.canceled(StopCheck::AfterStep).await? {
                        self.drop_step_effects(effects).await?;
                        continue;
                    }
                    for issued in effects {
                        let dispatch = self.commit_effect(&issued).await?;
                        let reissued = matches!(issued.effect, Effect::Chat { round, .. } if round.origin == InferenceRoundOrigin::Chat)
                            && stopped.contains(&issued.provenance.task);
                        if self.render_failed
                            || reissued
                            || withdrawn.binary_search(&issued.id).is_ok()
                        {
                            self.answer(issued.id, issued.provenance, EffectAnswer::Dropped, None)
                                .await?;
                            answered = true;
                            continue;
                        }
                        if self.perform(issued, dispatch).await? {
                            answered = true;
                        }
                    }
                    if !self.pending_sends.is_empty() {
                        if self.canceled(StopCheck::AfterStep).await? {
                            self.drop_in_flight(Reach::All).await?;
                            continue;
                        }
                        let texts = std::mem::take(&mut self.pending_sends);
                        self.deliver(texts).await?;
                        continue;
                    }
                    if answered {
                        continue;
                    }
                    if self.flights.is_empty() && !waiting_for_input {
                        let stalled =
                            Error::new(ErrorCode::Internal, STALLED, ErrorCode::Internal.prose());
                        unreached(self.stops.front().copied(), false, Some(&stalled))?;
                        self.flights.clear();
                        let mut unread = std::mem::take(&mut self.pending_sends);
                        unread.extend(self.control.sends.end());
                        return self.finish(unread, Err(stalled)).await;
                    }
                    self.await_answer().await?;
                }
            }
        }
    }

    /// Use the existing stop counter without adding a stop check. A
    /// cancellation while waiting can be the only input that wakes a run.
    async fn canceled(&mut self, at: StopCheck) -> Result<bool, DriveError> {
        let canceled = self.control.cancel.is_canceled();
        if self.cancel_seen {
            return Ok(true);
        }
        let point = CancelAt {
            after: self.appended,
            checks_done: if self.checked_after == self.appended {
                self.checks
            } else {
                0
            },
            at,
        };
        let replay = self
            .setup
            .history
            .as_ref()
            .is_some_and(|history| history.cancel_at(point, canceled));
        if canceled || replay {
            self.control.cancel();
            self.setup
                .recorder
                .record_cancel(self.run_id, point)
                .await
                .map_err(|e| DriveError::Recorder(refused(self.run_id, e)))?;
            self.cancel_seen = true;
        }
        Ok(self.cancel_seen)
    }

    async fn finish(
        &mut self,
        unread: Vec<String>,
        result: Result<String, Error>,
    ) -> Result<RunReport, DriveError> {
        if let Some(history) = &self.setup.history {
            history.unread(&unread);
        }
        finish_run(self.setup, self.run_id, unread, result)
            .await
            .map_err(DriveError::Recorder)
    }

    /// Commits and answers `Dropped` for every effect of a canceled step,
    /// then drops everything still in flight.
    async fn drop_step_effects(&mut self, effects: Vec<IssuedEffect>) -> Result<(), DriveError> {
        self.rendered_tasks.clear();
        for issued in effects {
            self.commit_effect(&issued).await?;
            self.answer(issued.id, issued.provenance, EffectAnswer::Dropped, None)
                .await?;
        }
        self.drop_in_flight(Reach::All).await
    }

    /// Waits for the next thing that lets the run go on. At entry, unless
    /// the run is canceled, it acts on a replayed note due at this wait
    /// before anything is polled, and refuses the run when the next note
    /// sits at this record with a later check. A stop seen with no cancel
    /// as it takes messages or a file request puts them back and ends the
    /// wait with the stop noted; any other request taken goes to the run,
    /// and stale requests are skipped.
    ///
    /// Before a delivery, a stop raised before the messages were sent is
    /// handled, so a Host that stops and then sends gets the stop, and
    /// every effect already landed is answered, so the next step finds a
    /// round whose answer arrived answered and does not withdraw it for the
    /// message.
    async fn await_answer(&mut self) -> Result<(), DriveError> {
        let waiting = self.checkpoint(StopCheck::Waiting);
        if !self.control.cancel.is_canceled()
            && let Some(expected) = self.replayed(waiting)?
        {
            return self
                .act_on_stop(Reach::AllButSurvivors, waiting, Some(expected))
                .await
                .map(drop);
        }
        if let Some(&next) = self.stops.front()
            && next.after == waiting.after
            && !self.control.cancel.is_canceled()
        {
            return Err(differs(next, &place(waiting)));
        }
        if self.canceled(StopCheck::Waiting).await? {
            return self.drop_in_flight(Reach::All).await;
        }
        loop {
            match self.wake().await {
                Woken::Cancel => {
                    self.canceled(StopCheck::Waiting).await?;
                    return self.drop_in_flight(Reach::All).await;
                }
                Woken::Stop => {
                    return if self.canceled(StopCheck::Waiting).await? {
                        self.drop_in_flight(Reach::All).await
                    } else {
                        self.act_on_stop(Reach::AllButSurvivors, waiting, None)
                            .await
                            .map(drop)
                    };
                }
                Woken::Sent(texts) => {
                    if self.canceled(StopCheck::Waiting).await? {
                        self.pending_sends.extend(texts);
                        return self.drop_in_flight(Reach::All).await;
                    }
                    if self.control.stop.is_raised() {
                        self.control.sends.prepend(texts);
                        return self
                            .act_on_stop(Reach::AllButSurvivors, waiting, None)
                            .await
                            .map(drop);
                    }
                    self.sent_after = self.appended;
                    self.pending_sends.extend(texts);
                    self.answer_landed().await?;
                    if self.canceled(StopCheck::BeforeStep).await? {
                        return self.drop_in_flight(Reach::All).await;
                    }
                    if self.rendered_tasks.contains(&TaskId::from(ChainId::root())) {
                        return Ok(());
                    }
                    let texts = std::mem::take(&mut self.pending_sends);
                    return self.deliver(texts).await;
                }
                Woken::Asked(call) => {
                    // Every Vfs effect is answered before the loop waits, so
                    // none is outstanding during the turn, and the request
                    // stays at its desk. A stop or a cancel raised during the
                    // turn is handled as one raised while a call asks.
                    let turned = self.asked.turn_due();
                    if turned {
                        give_a_turn().await;
                    }
                    if self.control.stop.is_raised() && !self.control.cancel.is_canceled() {
                        self.asked.put_back(call, turned);
                        return self
                            .act_on_stop(Reach::AllButSurvivors, waiting, None)
                            .await
                            .map(drop);
                    }
                    if let Some((ticket, op)) = self
                        .flights
                        .desk(call)
                        .and_then(|desk| desk.files.next_request())
                    {
                        match self.run.request_file(call, op) {
                            Ok(Some(effect_id)) => {
                                if let Some(desk) = self.flights.desk(call) {
                                    desk.files.bind(effect_id, ticket);
                                }
                                self.requested = true;
                                return Ok(());
                            }
                            Ok(None) => {
                                if let Some(desk) = self.flights.desk(call) {
                                    if desk.replaying {
                                        desk.files.clear_ticket(ticket);
                                    } else {
                                        desk.files.deliver_ticket(
                                            ticket,
                                            Err(VfsError::ScopeEnded {
                                                path: String::new(),
                                            }),
                                        );
                                    }
                                }
                                self.requested = true;
                                return Ok(());
                            }
                            Err(error) => {
                                if let Some(desk) = self.flights.desk(call) {
                                    desk.files.deliver_ticket(ticket, Err(error));
                                }
                                return Ok(());
                            }
                        }
                    }
                }
                Woken::Landed(id, provenance, answer) => {
                    self.answer(id, provenance, answer, None).await?;
                    return self.answer_landed().await;
                }
            }
        }
    }

    /// Acts on a raised or replayed stop: refuses a resumed run whose note
    /// of this stop names another count of reached effects, else lowers the
    /// stop, notes it through the recorder, then drops whatever is in
    /// flight that `reach` takes, which may be nothing, and, when a cancel
    /// arrived meanwhile, everything else after those. Returns whether it
    /// answered any effect, since each answer resumes a chain the run must
    /// step.
    async fn act_on_stop(
        &mut self,
        reach: Reach<'_>,
        stop: StopAt,
        expected: Option<StopAt>,
    ) -> Result<bool, DriveError> {
        let stop = StopAt {
            reached: self.flights.reached(reach),
            ..stop
        };
        if let Some(note) = expected
            && note.reached != stop.reached
        {
            let reached = effect_count(stop.reached);
            return Err(differs(note, &format!("the stop reached {reached}")));
        }
        self.control.stop.lower();
        self.setup
            .recorder
            .record_stop(self.run_id, stop)
            .await
            .map_err(|error| DriveError::Recorder(refused(self.run_id, error)))?;
        self.setup.notify(|o| o.on_stop(self.run_id, stop));
        let owed = self.flights.len();
        let aborted = if self.canceled(stop.at).await? {
            self.flights.abort_all_from(reach)
        } else {
            self.flights.abort(reach)
        };
        self.drop_aborted(aborted).await?;
        Ok(self.flights.len() < owed)
    }

    fn stop_due(&mut self, at: StopCheck) -> Result<Option<(StopAt, Option<StopAt>)>, DriveError> {
        let here = self.checkpoint(at);
        let expected = self.replayed(here)?;
        Ok((expected.is_some() || self.control.stop.is_raised()).then_some((here, expected)))
    }

    fn checkpoint(&mut self, at: StopCheck) -> StopAt {
        if self.checked_after != self.appended {
            self.checked_after = self.appended;
            self.checks = 0;
        }
        self.checks += 1;
        StopAt {
            after: self.appended,
            check: self.checks,
            at,
            reached: 0,
        }
    }

    fn replayed(&mut self, here: StopAt) -> Result<Option<StopAt>, DriveError> {
        let Some(&next) = self.stops.front() else {
            return Ok(None);
        };
        if (next.after, next.check) > (here.after, here.check) {
            return Ok(None);
        }
        if (next.after, next.check, next.at) != (here.after, here.check, here.at) {
            return Err(differs(next, &place(here)));
        }
        self.stops.pop_front();
        Ok(Some(next))
    }

    /// Waits for the cancel flag, a raised stop, a sent message, a tool
    /// call's file request, or the next effect to land, checked in that
    /// order, so a stop drops a round whose answer or message arrived
    /// beside it. The requests are checked a second time once the effects
    /// in flight are polled, because a tool call asks while it is polled.
    /// Every arm is event-driven: the cancel, the stop, a send, and a
    /// request wake the loop as they are raised and a future wakes it as
    /// it lands, so a fully suspended run costs no wakeups while it waits.
    async fn wake(&mut self) -> Woken {
        let mut canceled = self.control.cancel.canceled();
        let stop = &self.control.stop;
        let sends = &self.control.sends;
        let asked = &self.asked;
        let flights = &mut self.flights;
        poll_fn(|cx| {
            if Pin::new(&mut canceled).poll(cx).is_ready() {
                return Poll::Ready(Woken::Cancel);
            }
            if stop.poll_raised(cx).is_ready() {
                return Poll::Ready(Woken::Stop);
            }
            if let Poll::Ready(texts) = sends.poll_sent(cx) {
                return Poll::Ready(Woken::Sent(texts));
            }
            if let Poll::Ready(call) = asked.poll_next(cx) {
                return Poll::Ready(Woken::Asked(call));
            }
            if let Poll::Ready((id, provenance, answer)) = flights.poll_landed(cx) {
                return Poll::Ready(Woken::Landed(id, provenance, answer));
            }
            asked.poll_next(cx).map(Woken::Asked)
        })
        .await
    }

    /// Answers every effect that has already landed, without waiting.
    async fn answer_landed(&mut self) -> Result<(), DriveError> {
        while !self.render_failed
            && let Some((id, provenance, answer)) = self.flights.landed_now()
        {
            self.answer(id, provenance, answer, None).await?;
        }
        Ok(())
    }

    /// Answers `Dropped`, in effect order, each effect waiting or in
    /// flight that `reach` takes. The aborted futures are then torn down,
    /// so whatever a dropped performer held is gone before the run steps
    /// on; an effect `reach` spared that landed meanwhile is answered too.
    async fn drop_in_flight(&mut self, reach: Reach<'_>) -> Result<(), DriveError> {
        let aborted = self.flights.abort(reach);
        self.drop_aborted(aborted).await
    }

    async fn drop_aborted(
        &mut self,
        aborted: Vec<(EffectId, Provenance)>,
    ) -> Result<(), DriveError> {
        for (id, provenance) in aborted {
            self.answer(id, provenance, EffectAnswer::Dropped, None)
                .await?;
        }
        self.answer_landed().await
    }

    /// Records one answer and resumes the run with it.
    async fn answer(
        &mut self,
        id: EffectId,
        provenance: Provenance,
        answer: EffectAnswer,
        file: Option<FileObservation<'_>>,
    ) -> Result<(), DriveError> {
        let rendered = matches!(answer, EffectAnswer::Render(_));
        self.append(
            record(
                &provenance,
                RecordKind::Answer,
                Some(id.get()),
                answer.record(),
            ),
            RecordDetail::Answer {
                id,
                answer: &answer,
                file,
            },
        )
        .await?;
        if let Some(pending) = self.observers.remove(&id) {
            let result = match &answer {
                EffectAnswer::ToolCall(result) => Some(result),
                EffectAnswer::Dropped => None,
                _ => {
                    return Err(
                        self.invalid_history("expected a tool answer for replay observation")
                    );
                }
            };
            let call = runvil_plugin::ReplayCall {
                tool: &pending.tool,
                args: &pending.args,
                origin: &pending.origin,
                model: pending.model.as_ref(),
                result,
            };
            let observed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pending.pack.observe_replay(call)
            }));
            match observed {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    return Err(self.invalid_history(&format!(
                        "replay observer for {} failed: {}",
                        pending.tool, error.prose
                    )));
                }
                Err(_) => {
                    return Err(self.invalid_history(&format!(
                        "replay observer for {} panicked",
                        pending.tool
                    )));
                }
            }
        }
        // Stop polling immediately. The next Engine step withdraws the
        // outstanding effects and the usual path settles each one once.
        self.render_failed |= matches!(answer, EffectAnswer::RenderFailed(_));
        self.run.resume(id, answer);
        if rendered {
            self.rendered_tasks.push(provenance.task);
        }
        Ok(())
    }

    /// Puts the future of a chat, render, tool-call, or timer effect in
    /// flight (where a tool call may wait for a slot) and returns `Ok(false)`,
    /// or performs a Vfs effect inline and returns `Ok(true)`.
    async fn perform(
        &mut self,
        issued: IssuedEffect,
        dispatch: Dispatch,
    ) -> Result<bool, DriveError> {
        let IssuedEffect {
            id,
            provenance,
            effect,
            ..
        } = issued;
        let (target, live): (Target, BoxFuture<'static, EffectAnswer>) = match effect {
            Effect::Chat {
                binding,
                messages,
                tools,
                round,
                ..
            } => {
                let models = self.models.clone();
                let history = self.setup.history.clone();
                let cancel = self.control.cancel.clone();
                // An Infer round uses only the finished reply, so it gets None.
                let on_event: Option<StreamEventSink> = match (&self.setup.streaming, round.origin)
                {
                    (Some(host), InferenceRoundOrigin::Chat) => {
                        let host = Arc::clone(host);
                        Some(Arc::new(move |event: StreamEvent| {
                            if let Some(piece) = event.into_delta() {
                                host(round, piece);
                            }
                        }))
                    }
                    _ => None,
                };
                // Dispatch polls this only after history releases the round.
                let chat = async move {
                    let recheck = matches!(models, LiveModels::Resumed { .. })
                        && round.origin == InferenceRoundOrigin::Chat;
                    let resolved = models.bind(binding).await;
                    // Lookup or discovery can cancel in the same poll that returns a result.
                    if cancel.is_canceled() {
                        return EffectAnswer::Dropped;
                    }
                    let (broker, binding) = match resolved {
                        Ok(resolved) => resolved,
                        Err(error) => return EffectAnswer::Chat(Err(error)),
                    };
                    let request = match InferenceRequest::from_binding(&binding, messages, &tools) {
                        Ok(request) => request,
                        Err(error) => return EffectAnswer::Chat(Err(error)),
                    };
                    if recheck && let Err(error) = check_context(&binding, &request) {
                        return EffectAnswer::Chat(Err(error));
                    }
                    if cancel.is_canceled() {
                        return EffectAnswer::Dropped;
                    }
                    if let Some(history) = history {
                        history.dispatched(id, round.id, &binding);
                    }
                    let dispatch_model = Box::new(binding.render_info());
                    EffectAnswer::Chat(
                        broker
                            .infer(request, on_event)
                            .await
                            .map(|response| (Box::new(response), dispatch_model)),
                    )
                };
                (Target::Chat, Box::pin(chat))
            }
            Effect::Render {
                entry,
                binding,
                offered,
            } => {
                let services = self.setup.tool_services().cloned();
                let models = self.models.clone();
                let cancel = self.control.cancel.clone();
                let packs = Arc::clone(&self.packs);
                // Dispatch polls this only after history releases live work.
                let render = async move {
                    if cancel.is_canceled() {
                        return EffectAnswer::Dropped;
                    }
                    if let Some(services) = services {
                        let ids = offered
                            .iter()
                            .filter(|sets| {
                                !sets.static_set.is_empty() || !sets.dynamic_set.is_empty()
                            })
                            .map(|sets| sets.pack.clone())
                            .collect::<Vec<_>>();
                        let prepared = std::panic::catch_unwind(AssertUnwindSafe(|| {
                            services.prepare_render(&ids)
                        }));
                        match prepared {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => return EffectAnswer::RenderFailed(error),
                            Err(panic) => {
                                tracing::error!(effect = %id, panic = panic_message(&*panic), "render preparation panicked");
                                return EffectAnswer::RenderFailed(Error::from_text(
                                    ErrorCode::Internal,
                                    "render preparation panicked",
                                ));
                            }
                        }
                        if cancel.is_canceled() {
                            return EffectAnswer::Dropped;
                        }
                    }
                    let resolved = models.bind(binding).await;
                    if cancel.is_canceled() {
                        return EffectAnswer::Dropped;
                    }
                    let (_, binding) = match resolved {
                        Ok(resolved) => resolved,
                        Err(error) => return EffectAnswer::RenderFailed(error),
                    };
                    match packs.render(entry, binding.render_info(), offered).await {
                        Ok(rendered) => EffectAnswer::Render(rendered),
                        Err(error) => {
                            tracing::error!(
                                error = %error,
                                "a render failed; its effect is dropped"
                            );
                            EffectAnswer::Dropped
                        }
                    }
                };
                (Target::Other, Box::pin(render))
            }
            Effect::ToolCall {
                tool,
                alias,
                args,
                origin,
                model,
                survives_stop,
            } => {
                let desk = ToolDesk {
                    files: CallDesk::open(id, &self.asked),
                    replaying: !matches!(dispatch.replay, Replay::Live),
                };
                let target = Target::Tool(tool.clone(), Arc::clone(&desk.files));
                let call = self
                    .packs
                    .call(
                        tool,
                        alias,
                        origin,
                        model,
                        args,
                        desk.files.clone(),
                        Some((id, self.setup)),
                    )
                    .map(EffectAnswer::ToolCall);
                let answer = dispatch.future(self.setup, target, Box::pin(call));
                self.flights
                    .queue(id, provenance, survives_stop, desk, answer);
                return Ok(false);
            }
            Effect::Vfs { asker, access, op } => {
                self.file(id, provenance, asker, &access, &op, dispatch.replay)
                    .await?;
                return Ok(true);
            }
            Effect::Timer { duration } => {
                let timer = Arc::clone(&self.setup.timer);
                let sleep = async move {
                    timer.sleep(duration).await;
                    EffectAnswer::Timer
                };
                (Target::Other, Box::pin(sleep))
            }
            Effect::Models(query) => {
                let models = self.models.clone();
                let lookup = async move { EffectAnswer::Models(models.query(&query)) };
                let answer = dispatch.future(self.setup, Target::Other, Box::pin(lookup));
                self.flights
                    .start_with_stop(id, provenance, false, true, answer);
                return Ok(false);
            }
        };
        let is_round = matches!(target, Target::Chat);
        let answer = dispatch.future(self.setup, target, live);
        self.flights.start(id, provenance, is_round, answer);
        Ok(false)
    }

    /// A file answer is always the very next record. Waiting for a later
    /// turn here would block the only task that can advance the history.
    async fn file(
        &mut self,
        id: EffectId,
        provenance: Provenance,
        asker: VfsAsker,
        access: &Access,
        op: &VfsOp,
        replay: Replay,
    ) -> Result<(), DriveError> {
        let recorded = match replay {
            Replay::Live => None,
            Replay::Recorded { at, answer } if u64::try_from(at) == Ok(self.appended) => {
                Some((at, answer))
            }
            _ => return Err(self.invalid_history("the file answer is not the next record")),
        };
        let VfsAsker::Tool { call } = asker else {
            if let Some((_, EffectAnswer::Dropped)) = recorded {
                return self
                    .answer(id, provenance, EffectAnswer::Dropped, None)
                    .await;
            }
            // Rebuild the private store for later Lua calls, including a live suffix.
            let outcome = access.perform(op);
            if let Some((_, answer)) = recorded
                && !matches!(answer, EffectAnswer::Vfs(expected) if expected == outcome)
            {
                return Err(
                    self.invalid_history("the Lua store outcome differs from its recording")
                );
            }
            return self
                .answer(id, provenance, EffectAnswer::Vfs(outcome), None)
                .await;
        };
        let Some(desk) = self.flights.desk(call) else {
            return self
                .answer(id, provenance, EffectAnswer::Dropped, None)
                .await;
        };
        // A missing child of a recorded call must never fall back to live I/O.
        if desk.replaying != recorded.is_some() {
            return Err(self.invalid_history("the file and its tool call disagree about replay"));
        }
        let files = Arc::clone(&desk.files);
        if let Some((at, answer)) = recorded {
            if !matches!(answer, EffectAnswer::VfsReceipt(_) | EffectAnswer::Dropped) {
                return Err(self.invalid_history("expected a tool file receipt or drop"));
            }
            // History keeps the original observation. The Engine consumes
            // its receipt and only the replay scheduler needs to wake up.
            let evidence = matches!(answer, EffectAnswer::VfsReceipt(_))
                .then_some(FileObservation::Recorded(at));
            self.answer(id, provenance, answer, evidence).await?;
            files.acknowledge(id);
            return Ok(());
        }
        let outcome = perform_contained(access, op);
        let receipt = outcome.as_ref().map(VfsReceipt::of).map_err(Clone::clone);
        self.answer(
            id,
            provenance,
            EffectAnswer::VfsReceipt(receipt),
            Some(FileObservation::Live(&outcome)),
        )
        .await?;
        files.deliver(id, outcome);
        Ok(())
    }

    /// Delivers each of `texts`, oldest first, to the run's main chain
    /// for the next step to apply, and records the events each delivery
    /// returns, in order, as it is made: those of the answers resumed
    /// since the last step, then the message's `InboxMessage` event.
    async fn deliver(&mut self, texts: Vec<String>) -> Result<(), DriveError> {
        for text in texts {
            // Run::deliver separates events buffered by prior resume calls
            // from the accepted InboxMessage event.
            let (events, message) = self.run.deliver(text);
            self.commit_events(events).await?;
            let Some(message) = message else {
                // Out of stamps. The Engine returns the text unread and
                // reports the failure through the ordinary step loop.
                continue;
            };
            self.commit_event(&message, Some(self.sent_after)).await?;
        }
        Ok(())
    }

    /// Appends one step's events to the recorder.
    async fn commit_events(&mut self, events: Vec<Event>) -> Result<(), DriveError> {
        for event in events {
            self.commit_event(&event, None).await?;
        }
        Ok(())
    }

    async fn commit_event(&mut self, event: &Event, after: Option<u64>) -> Result<(), DriveError> {
        let payload = serde_json::to_value(event).map_err(|error| {
            DriveError::Recorder(refused(self.run_id, make_recorder_error(error)))
        })?;
        let event_record = record(event.provenance(), RecordKind::Event, None, payload);
        if let Some(after) = after {
            return self
                .append(event_record, RecordDetail::Inbox { event, after })
                .await;
        }
        let observed = self.setup.observer.as_ref().map(|_| event_record.clone());
        self.setup
            .recorder
            .append_event(self.run_id, event_record, event)
            .await
            .map_err(|error| DriveError::Recorder(refused(self.run_id, error)))?;
        self.accepted(observed.as_ref(), Some(event));
        Ok(())
    }

    /// Decide replay only after the request and its detail are accepted.
    async fn commit_effect(&mut self, issued: &IssuedEffect) -> Result<Dispatch, DriveError> {
        self.append(
            record(
                &issued.provenance,
                RecordKind::Effect,
                Some(issued.id.get()),
                issued.effect.record(),
            ),
            RecordDetail::Effect {
                id: issued.id,
                effect: &issued.effect,
            },
        )
        .await?;
        let Some(history) = &self.setup.history else {
            return Ok(Dispatch {
                replay: Replay::Live,
                files: Vec::new(),
            });
        };
        let (replay, files) = history
            .replay(&issued.provenance)
            .map_err(|error| DriveError::Recorder(refused(self.run_id, error)))?;
        if !files.is_empty()
            && (!matches!(issued.effect, Effect::ToolCall { .. }) || matches!(replay, Replay::Live))
        {
            return Err(self.invalid_history("only a replayed tool call may have recorded files"));
        }
        let mut first = usize::try_from(self.appended).unwrap_or(usize::MAX);
        for (turn, _) in &files {
            // A nested request and its inline answer occupy two positions.
            if *turn < first
                || matches!(replay,Replay::Recorded{at,..} if turn.saturating_add(1)>=at)
            {
                return Err(self.invalid_history("invalid nested file position"));
            }
            first = turn
                .checked_add(2)
                .ok_or_else(|| self.invalid_history("invalid nested file position"))?;
        }
        if let Replay::Recorded { answer, .. } = &replay
            && !matches!(
                (&issued.effect, answer),
                (_, EffectAnswer::Dropped)
                    | (Effect::Chat { .. }, EffectAnswer::Chat(_))
                    | (Effect::ToolCall { .. }, EffectAnswer::ToolCall(_))
                    | (Effect::Render { .. }, EffectAnswer::Render(_) | EffectAnswer::RenderFailed(_))
                    | (Effect::Timer { .. }, EffectAnswer::Timer)
                    | (Effect::Models(_), EffectAnswer::Models(_))
                    // Inline answers are checked against their asker in `file`.
                    | (Effect::Vfs { .. }, _)
            )
        {
            return Err(self.invalid_history("the recorded answer has the wrong effect kind"));
        }
        if !matches!(replay, Replay::Live)
            && let Effect::ToolCall {
                tool,
                args,
                origin,
                model,
                ..
            } = &issued.effect
            && let Some(pack) = self.packs.observer(tool)
        {
            self.observers.insert(
                issued.id,
                Observation {
                    pack,
                    tool: tool.clone(),
                    args: args.clone(),
                    origin: origin.clone(),
                    model: model.clone(),
                },
            );
        }
        Ok(Dispatch { replay, files })
    }

    fn invalid_history(&self, reason: &str) -> DriveError {
        let message = format!("invalid history at record {}: {reason}", self.appended);
        DriveError::Recorder(refused(self.run_id, make_recorder_error(message)))
    }

    fn accepted(&mut self, record: Option<&Record>, event: Option<&Event>) {
        if let Some(record) = record {
            let replayed = self
                .setup
                .history
                .as_ref()
                .is_some_and(|h| self.appended < h.replayed_prefix_len());
            self.setup
                .notify(|o| o.on_record(self.run_id, self.appended, record, event, replayed));
        }
        self.appended += 1;
    }

    async fn append(&mut self, record: Record, detail: RecordDetail<'_>) -> Result<(), DriveError> {
        let event = match detail {
            RecordDetail::Inbox { event, .. } => Some(event),
            _ => None,
        };
        let observed = self.setup.observer.as_ref().map(|_| record.clone());
        self.setup
            .recorder
            .append_detailed(self.run_id, record, detail)
            .await
            .map_err(|error| DriveError::Recorder(refused(self.run_id, error)))?;
        self.accepted(observed.as_ref(), event);
        Ok(())
    }
}

/// The only live effects that need Host resources are model requests
/// and tool calls. A tool's replay uses the same desk as its live call.
enum Target {
    Chat,
    Tool(ToolId, Arc<CallDesk>),
    Other,
}

struct Dispatch {
    replay: Replay,
    files: Vec<(usize, VfsOp)>,
}

impl Dispatch {
    /// Keep all waits, preparation and performer polling in the one
    /// abortable future, behind the ordinary tool concurrency cap.
    fn future(
        self,
        setup: &RunSetup,
        target: Target,
        live: BoxFuture<'static, EffectAnswer>,
    ) -> BoxFuture<'static, EffectAnswer> {
        let history = setup.history.clone();
        let services = match &target {
            Target::Tool(..) => setup.tool_services().cloned(),
            _ => None,
        };
        if history.is_none() && services.is_none() {
            return live;
        }
        Box::pin(async move {
            if let Some(history) = &history {
                if let Target::Tool(_, files) = &target {
                    for (turn, op) in self.files {
                        history.wait(Some(turn)).await;
                        files.replay(op).await;
                    }
                }
                match self.replay {
                    Replay::Recorded { at, answer } => {
                        history.wait(Some(at)).await;
                        return answer;
                    }
                    Replay::Stopped => return pending().await,
                    Replay::Live => history.wait(None).await,
                }
            }
            if let (Some(services), Target::Tool(tool, _)) = (services, &target)
                && let Err(error) = services.prepare_tool(tool).await
            {
                return EffectAnswer::ToolCall(Err(error));
            }
            live.await
        })
    }
}

/// How one future in flight ended: its answer or its panic's payload, or
/// the abort the loop applied.
type Landing = (EffectId, Result<std::thread::Result<EffectAnswer>, Aborted>);

/// Which held effects an abort reaches.
#[derive(Clone, Copy, Debug)]
enum Reach<'a> {
    /// Every effect, waiting or in flight: a cancel.
    All,
    /// Every effect but the tool calls that survive stops: a stop.
    AllButSurvivors,
    /// The listed effects, waiting or in flight: the effects a step
    /// withdrew, in effect order.
    Withdrawn(&'a [EffectId]),
    /// Every effect a stop drops plus every effect a step withdrew, taken
    /// together before `fill_slots` frees slots for waiting calls.
    StopOrWithdrawn(&'a [EffectId]),
}

impl Reach<'_> {
    /// Whether this reach takes effect `id`, which survives stops when
    /// `survives_stop` is set.
    fn takes(self, id: EffectId, survives_stop: bool) -> bool {
        match self {
            Reach::All => true,
            Reach::AllButSurvivors => !survives_stop,
            Reach::Withdrawn(ids) => ids.binary_search(&id).is_ok(),
            Reach::StopOrWithdrawn(ids) => !survives_stop || ids.binary_search(&id).is_ok(),
        }
    }
}

/// Pin the source of a nested file answer to its parent call.
struct ToolDesk {
    files: Arc<CallDesk>,
    replaying: bool,
}

/// State of an effect tracked in [`Flights`].
enum FlightState {
    /// A model round in flight, which a message can withdraw for the run to reissue.
    Round(AbortHandle),
    /// A render or timer in flight.
    Other(AbortHandle),
    /// A tool call in flight, counting toward the concurrency cap.
    RunningTool { abort: AbortHandle, desk: ToolDesk },
    /// The unpolled call and desk are in `ToolSlots::waiting` until admission.
    WaitingTool,
}

/// One effect tracked in [`Flights`], either running or waiting for a tool-call slot.
struct Flight {
    /// The provenance the effect was issued under, for its answer record.
    provenance: Provenance,
    /// Whether the effect is a tool call that survives stops.
    survives_stop: bool,
    state: FlightState,
}

/// Records whether `FuturesUnordered` self-woke during a non-blocking
/// `landed_now` poll (e.g. after cooperative yielding or `Dequeue::Inconsistent`).
#[derive(Default)]
struct WakeFlag(AtomicBool);

impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

/// Track every effect in `slots` for ordered cancellation. Only calls
/// waiting for admission also appear in `tools.waiting`.
///
/// Every future in flight sits in one `FuturesUnordered` as an `Abortable`
/// future under `catch_unwind`. An aborted future leaves `slots` at
/// once, since the loop answers its effect as it aborts it, and is torn
/// down the next time the set is polled; whatever it yields then is
/// discarded, so the run never sees two answers for one effect.
struct Flights {
    futures: FuturesUnordered<BoxFuture<'static, Landing>>,
    slots: BTreeMap<EffectId, Flight>,
    tools: ToolSlots,
    probe_flag: Arc<WakeFlag>,
    probe_waker: Waker,
}

/// Keep the admission order independent of the number of unrelated effects.
/// A withdrawal can remove any waiting call before a slot opens.
struct ToolSlots {
    cap: NonZeroUsize,
    running: usize,
    waiting: BTreeMap<EffectId, (ToolDesk, BoxFuture<'static, EffectAnswer>)>,
}

/// Puts `answer`, the performer future of effect `id`, in flight inside
/// `futures` under a span that records the effect id, the task path, and
/// the task-local sequence, returning its [`AbortHandle`].
fn launch_future(
    futures: &FuturesUnordered<BoxFuture<'static, Landing>>,
    id: EffectId,
    provenance: &Provenance,
    answer: BoxFuture<'static, EffectAnswer>,
) -> AbortHandle {
    let span = tracing::info_span!(
        "effect",
        effect = %id,
        task = %provenance.task,
        seq = provenance.seq
    );
    let (abort, registration) = AbortHandle::new_pair();
    let caught = AssertUnwindSafe(answer.instrument(span)).catch_unwind();
    let landing = Abortable::new(caught, registration).map(move |landed| (id, landed));
    futures.push(Box::pin(landing));
    abort
}

impl ToolSlots {
    fn fill_slots(
        &mut self,
        futures: &FuturesUnordered<BoxFuture<'static, Landing>>,
        slots: &mut BTreeMap<EffectId, Flight>,
    ) {
        while self.running < self.cap.get() {
            let Some((id, (desk, answer))) = self.waiting.pop_first() else {
                break;
            };
            let Some(flight) = slots.get_mut(&id) else {
                unreachable!("a queued call leaves the queue when its flight is withdrawn")
            };
            let abort = launch_future(futures, id, &flight.provenance, answer);
            flight.state = FlightState::RunningTool { abort, desk };
            self.running += 1;
        }
    }
}

/// The answer for a future in `state` that panicked while polled.
fn panicked_answer(state: &FlightState) -> EffectAnswer {
    match state {
        FlightState::Round(_) => {
            EffectAnswer::Chat(Err(Error::from_text(ErrorCode::Internal, ROUND_PANICKED)))
        }
        FlightState::RunningTool { .. } => {
            EffectAnswer::ToolCall(Err(Error::from_text(ErrorCode::Internal, TOOL_PANICKED)))
        }
        // Pack render and timer panics are drops. Waiting tools are never polled.
        FlightState::Other(_) | FlightState::WaitingTool => EffectAnswer::Dropped,
    }
}

/// Polls `futures` for the next effect that landed and removes its entry
/// from `slots`, refilling waiting tool calls when a running tool call lands.
fn poll_landed_inner(
    futures: &mut FuturesUnordered<BoxFuture<'static, Landing>>,
    slots: &mut BTreeMap<EffectId, Flight>,
    tools: &mut ToolSlots,
    cx: &mut Context<'_>,
) -> Poll<(EffectId, Provenance, EffectAnswer)> {
    loop {
        let Poll::Ready(Some((id, landed))) = futures.poll_next_unpin(cx) else {
            return Poll::Pending;
        };
        let Some(flight) = slots.remove(&id) else {
            continue;
        };
        if matches!(flight.state, FlightState::RunningTool { .. }) {
            tools.running -= 1;
            tools.fill_slots(futures, slots);
        }
        let answer = match landed {
            Ok(Ok(answer)) => answer,
            Ok(Err(panic)) => {
                let answer = panicked_answer(&flight.state);
                let message = if matches!(answer, EffectAnswer::Dropped) {
                    "a performer panicked; its effect is dropped"
                } else {
                    "a performer panicked; its effect failed with an internal error"
                };
                tracing::error!(
                    effect = %id,
                    task = %flight.provenance.task,
                    panic = panic_message(&*panic),
                    "{message}"
                );
                answer
            }
            // Only an aborted effect's future yields `Aborted`, and an
            // aborted effect left `slots` as it was aborted.
            Err(Aborted) => EffectAnswer::Dropped,
        };
        return Poll::Ready((id, flight.provenance, answer));
    }
}

impl Flights {
    fn new(cap: NonZeroUsize) -> Self {
        let probe_flag = Arc::new(WakeFlag::default());
        let probe_waker = Waker::from(Arc::clone(&probe_flag));
        Self {
            futures: FuturesUnordered::new(),
            slots: BTreeMap::new(),
            tools: ToolSlots {
                cap,
                running: 0,
                waiting: BTreeMap::new(),
            },
            probe_flag,
            probe_waker,
        }
    }

    /// Whether no effect is owed an answer.
    fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// How many effects are owed an answer, waiting calls included.
    fn len(&self) -> usize {
        self.slots.len()
    }

    /// Tears down every future the set holds, aborted ones not yet polled
    /// included, and every waiting call, with no answer for any of them.
    fn clear(&mut self) {
        self.futures.clear();
        self.slots.clear();
        self.tools.waiting.clear();
        self.tools.running = 0;
    }

    /// Puts `answer`, the future of chat, render, or timer effect `id`, in
    /// flight under `provenance`. It never waits and never counts toward
    /// the cap.
    fn start(
        &mut self,
        id: EffectId,
        provenance: Provenance,
        is_round: bool,
        answer: BoxFuture<'static, EffectAnswer>,
    ) {
        self.start_with_stop(id, provenance, is_round, false, answer);
    }

    fn start_with_stop(
        &mut self,
        id: EffectId,
        provenance: Provenance,
        is_round: bool,
        survives_stop: bool,
        answer: BoxFuture<'static, EffectAnswer>,
    ) {
        let abort = launch_future(&self.futures, id, &provenance, answer);
        let state = if is_round {
            FlightState::Round(abort)
        } else {
            FlightState::Other(abort)
        };
        self.slots.insert(
            id,
            Flight {
                provenance,
                survives_stop,
                state,
            },
        );
    }

    /// Queues `answer`, the performer future of tool call `id`, under
    /// `provenance`, then starts waiting calls, lowest id first, while
    /// fewer than `cap` tool calls are in flight. `survives_stop` marks a
    /// call that survives stops, and `desk` is the call's desk.
    fn queue(
        &mut self,
        id: EffectId,
        provenance: Provenance,
        survives_stop: bool,
        desk: ToolDesk,
        answer: BoxFuture<'static, EffectAnswer>,
    ) {
        let state = if self.tools.running < self.tools.cap.get() {
            debug_assert!(self.tools.waiting.is_empty());
            self.tools.running += 1;
            let abort = launch_future(&self.futures, id, &provenance, answer);
            FlightState::RunningTool { abort, desk }
        } else {
            self.tools.waiting.insert(id, (desk, answer));
            FlightState::WaitingTool
        };
        self.slots.insert(
            id,
            Flight {
                provenance,
                survives_stop,
                state,
            },
        );
    }

    /// The desk of tool call `call`, while the call is in flight. A call
    /// that waits for a slot has not started, so it has asked for nothing.
    fn desk(&self, call: EffectId) -> Option<&ToolDesk> {
        match &self.slots.get(&call)?.state {
            FlightState::RunningTool { desk, .. } => Some(desk),
            _ => None,
        }
    }

    /// The task of each model round in flight among `ids`, the effects a
    /// step withdrew.
    fn round_tasks(&self, ids: &[EffectId]) -> Vec<TaskId> {
        ids.iter()
            .filter_map(|id| self.slots.get(id))
            .filter(|flight| matches!(flight.state, FlightState::Round(_)))
            .map(|flight| flight.provenance.task.clone())
            .collect()
    }

    /// Polls for the next effect whose future landed, with its provenance
    /// and answer.
    fn poll_landed(&mut self, cx: &mut Context<'_>) -> Poll<(EffectId, Provenance, EffectAnswer)> {
        poll_landed_inner(&mut self.futures, &mut self.slots, &mut self.tools, cx)
    }

    /// The next effect that has already landed, without waiting. Polling
    /// also tears down every aborted future the set still holds. Uses a
    /// wake-detecting `Waker` so `FuturesUnordered` early cooperative yields
    /// do not hide ready answers behind yielding futures.
    fn landed_now(&mut self) -> Option<(EffectId, Provenance, EffectAnswer)> {
        let Self {
            futures,
            slots,
            tools,
            probe_flag,
            probe_waker,
        } = self;
        let max_passes = futures.len().div_ceil(2).saturating_add(4);
        let mut cx = Context::from_waker(probe_waker);
        for _ in 0..max_passes {
            probe_flag.0.store(false, Ordering::Relaxed);
            match poll_landed_inner(futures, slots, tools, &mut cx) {
                Poll::Ready(landed) => return Some(landed),
                Poll::Pending => {
                    if !probe_flag.0.swap(false, Ordering::Acquire) {
                        return None;
                    }
                }
            }
        }
        None
    }

    fn reached(&self, reach: Reach<'_>) -> u32 {
        let reached = self
            .slots
            .iter()
            .filter(|(id, flight)| reach.takes(**id, flight.survives_stop))
            .count();
        u32::try_from(reached).unwrap_or(u32::MAX)
    }

    /// Takes every effect waiting or in flight that `reach` takes:
    /// drops each waiting call's future unstarted, aborts each effect in
    /// flight, and returns each one's id and provenance in effect order,
    /// for the loop to answer `Dropped`. Then starts waiting calls in the
    /// slots it freed, so it never starts a call the same reach takes.
    fn abort(&mut self, reach: Reach<'_>) -> Vec<(EffectId, Provenance)> {
        let aborted = self.extract(reach);
        self.tools.fill_slots(&self.futures, &mut self.slots);
        aborted
    }

    fn abort_all_from(&mut self, first: Reach<'_>) -> Vec<(EffectId, Provenance)> {
        let mut aborted = self.extract(first);
        aborted.extend(self.extract(Reach::All));
        aborted
    }

    fn extract(&mut self, reach: Reach<'_>) -> Vec<(EffectId, Provenance)> {
        self.slots
            .extract_if(.., |id, flight| reach.takes(*id, flight.survives_stop))
            .map(|(id, flight)| {
                match flight.state {
                    FlightState::Round(abort) | FlightState::Other(abort) => abort.abort(),
                    FlightState::RunningTool { abort, .. } => {
                        self.tools.running -= 1;
                        abort.abort();
                    }
                    FlightState::WaitingTool => {
                        self.tools.waiting.remove(&id);
                    }
                }
                (id, flight.provenance)
            })
            .collect()
    }
}

/// Returns to the executor once. The future wakes itself before it
/// returns pending, so the executor polls the run again, and the future
/// needs no runtime of its own. Which task the executor polls next is
/// the executor's choice: the return is a chance for its other tasks to
/// run, and no promise that one does before the run is polled again.
async fn give_a_turn() {
    let mut given = false;
    poll_fn(|cx| {
        if given {
            return Poll::Ready(());
        }
        given = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// Performs `op`, an operation a tool call asked for, on `access`, and
/// turns a panic inside it into a backend failure. The policy and the
/// backends behind the access of a tool call are the Host's own code, and
/// a panic there must reach the tool as a failed operation, where it
/// would otherwise unwind through the run's future.
fn perform_contained(access: &Access, op: &VfsOp) -> Result<VfsOutcome, VfsError> {
    std::panic::catch_unwind(AssertUnwindSafe(|| access.perform(op))).unwrap_or_else(|_| {
        Err(VfsError::Backend {
            message: "the file operation panicked".to_owned(),
        })
    })
}

/// One record under `provenance`.
fn record(
    provenance: &Provenance,
    kind: RecordKind,
    effect_id: Option<u64>,
    payload: serde_json::Value,
) -> Record {
    Record {
        task_id: provenance.task.to_string(),
        task_seq: provenance.seq,
        kind,
        effect_id,
        payload,
    }
}

fn effect_count(count: u32) -> String {
    if count == 1 {
        "1 effect".to_owned()
    } else {
        format!("{count} effects")
    }
}

fn place(here: StopAt) -> String {
    let StopAt {
        after, check, at, ..
    } = here;
    let at = at.as_str();
    format!("the loop was at check {check} {at} after record {after}")
}

const STOPS_DIFFER_REASON: &str = "stops_differ";

const STOPS_DIFFER_PROSE: &str = "The resumed run took another path than its first run, \
    so it stopped. Resume it with the setup it first ran with, or abandon it.";

fn differs_error(note: StopAt, what: &str) -> Error {
    let StopAt {
        after,
        check,
        at,
        reached,
    } = note;
    let at = at.as_str();
    let reached = effect_count(reached);
    let mut error = Error::new(
        ErrorCode::RecorderFailed,
        format!(
            "the run differs from the stop it was given at check {check} {at} after record {after}, which reached {reached}: {what}"
        ),
        STOPS_DIFFER_PROSE,
    );
    error
        .facts
        .insert(ErrorFact::Reason, STOPS_DIFFER_REASON.into());
    error
}

fn differs(note: StopAt, what: &str) -> DriveError {
    DriveError::StopsDiffer(differs_error(note, what))
}

#[cfg(test)]
#[path = "effect_loop-tests.rs"]
mod tests;
