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
//! During replay the driver holds requests as data, applies answers and
//! nested file operations at their recorded positions, and rebuilds Lua
//! stores inline. Only a verified prefix can release outstanding work to
//! live performers. The Engine prepares each live attempt from the original
//! issuance after any catalog control. New Host messages stay queued until
//! replay finishes.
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
//! When `Run::request_file` refuses the operation, the loop hands the
//! refusal to the desk and stays in the current wait.
//! When the loop sees a stop and no cancel as it takes a request, it
//! leaves the request at the call's desk and acts on the stop instead.
//! A request from a call that has landed or was aborted is dropped, and a
//! Vfs effect whose call has gone since it asked is answered `Dropped`
//! unperformed, which no stop or cancel lets happen: the step after a
//! file request has no stop check, and a cancel answers that step's
//! effects before it drops the call.
//!
//! The recorder runs inline. The loop performs a request and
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
//! on through `RunRecorder::record_control` before it drops anything.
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

mod commit_log;

mod replay;

use std::collections::BTreeMap;
use std::fmt;
use std::future::poll_fn;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use futures_util::FutureExt as _;
use futures_util::task::AtomicWaker;
use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::{
    Effect, EffectAnswer, EffectId, IssuedEffect, LiveWork, PackToolSets, PreparedEffect, VfsAsker,
    VfsReceipt, VfsRequest,
};
use runvil_engine::ids::{ChainId, Provenance, TaskId};
use runvil_engine::vfs::{VfsError, VfsOp, VfsOutcome};
use runvil_engine::{Run, Step};
use runvil_scheduler::{Completion, Lane, Scheduler};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, InferenceRoundOrigin, ModelCatalog, ModelSelection,
    StreamEvent, StreamEventSink, ToolDescriptor, ToolId,
};
use tracing::Instrument as _;

use crate::LiveServices;
use crate::harness::{RunReport, RunSetup};
use crate::history::Replay;
use crate::models::LiveRouting;
use crate::packs::RunPacks;
use crate::performers::panic_message;
use crate::recorder::{
    CancelWake, Control, ControlPoint, FileObservation, StopAt, StopCheck, make_recorder_error,
    refused,
};
use crate::tool_files::{Asked, CallDesk};
pub(crate) use commit_log::CommitLog;
use replay::ReplayDriver;

fn check_render(
    id: EffectId,
    services: &dyn LiveServices,
    offered: &[PackToolSets<ToolDescriptor>],
) -> Result<(), Error> {
    let ids = offered
        .iter()
        .filter(|sets| !sets.static_set.is_empty() || !sets.dynamic_set.is_empty())
        .map(|sets| sets.pack.clone())
        .collect::<Vec<_>>();
    std::panic::catch_unwind(AssertUnwindSafe(|| services.prepare_render(&ids)))
        .unwrap_or_else(|panic| {
            tracing::error!(effect = %id, panic = panic_message(&*panic), "render preparation panicked");
            Err(Error::from_text(ErrorCode::Internal, "render preparation panicked"))
        })
}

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
    Diverged(Error),
    StopsDiffer(Error),
}

/// Drives `run` to its end under `control`, recording events, effects,
/// answers, and the final result in `log`.
pub(crate) async fn drive(
    run: Run,
    log: CommitLog<'_>,
    packs: RunPacks,
    models: &LiveRouting,
    active: (&ModelCatalog, &ModelSelection),
    active_refusal: Option<Error>,
    control: &RunControl,
) -> Result<RunReport, DriveError> {
    let mut driver = Driver {
        run,
        flights: Flights::new(
            log.setup.max_tool_calls_in_flight,
            log.setup.history.is_none() && log.remaining(),
        ),
        replay: ReplayDriver::new(log.setup),
        log,
        packs: Arc::new(packs),
        models,
        active,
        active_refusal,
        control,
        observers: BTreeMap::new(),
        asked: Arc::new(Asked::default()),
        pending_sends: Vec::new(),
        sent_at: None,
        rendered_tasks: Vec::new(),
        render_failed: false,
        carried: Vec::new(),
        requested: None,
    };
    Box::pin(driver.drive()).await.map_err(|error| {
        driver.pending_sends.extend(control.sends.end());
        driver.log.close_mismatch(error, driver.pending_sends)
    })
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
    log: CommitLog<'a>,
    replay: Option<ReplayDriver>,
    packs: Arc<RunPacks>,
    models: &'a LiveRouting,
    active: (&'a ModelCatalog, &'a ModelSelection),
    active_refusal: Option<Error>,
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
    sent_at: Option<ControlPoint>,
    /// Tasks whose `EffectAnswer::Render(_)` resumed `Run` since the
    /// previous step completed, except those a before-step stop moved to
    /// `carried`.
    rendered_tasks: Vec<TaskId>,
    /// A terminal answer can arrive while draining a partial withdrawal.
    /// Even effects already issued by that step must now be dropped.
    render_failed: bool,
    carried: Vec<TaskId>,
    requested: Option<FileStep>,
}

/// A desk request skips the next stop checks even if its call just closed.
struct FileStep {
    parent: EffectId,
    child: Option<EffectId>,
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
    /// The next historical request belongs to a recorded tool call.
    RecordedFile(EffectId, VfsOp),
    /// An effect's future landed with its answer.
    Landed(EffectId, Provenance, EffectAnswer),
}

impl Driver<'_> {
    /// Drives the run to its end.
    async fn drive(&mut self) -> Result<RunReport, DriveError> {
        let early = if self.replay.as_ref().is_some_and(|r| r.end > 0) || self.log.blocked() {
            self.replay_inbox()
        } else {
            self.control.sends.take()
        };
        if self.control.cancel.is_canceled() {
            self.pending_sends = early;
        } else {
            self.deliver(early)?;
        }
        loop {
            // Reconcile control signals in `cancel > stop` order before
            // stepping, so a cancel never lets `act_on_stop` launch waiting
            // stop-surviving tool calls, and a stop raised after a `Render`
            // landed still reaches the `Chat` round queued inside `Run`.
            // The step after a file request has no stop check, and the loop
            // notes each stop to the recorder before it drops anything.
            let canceled = self.canceled(StopCheck::BeforeStep)?;
            let requested = self.requested.take().is_some();
            let mut stopped = if canceled {
                self.rendered_tasks.clear();
                self.carried.clear();
                Vec::new()
            } else if requested {
                Vec::new()
            } else if let Some((stop, expected)) = self.stop_due(StopCheck::BeforeStep)? {
                let answered = self.act_on_stop(Reach::AllButSurvivors, stop, expected)?;
                self.carried.append(&mut self.rendered_tasks);
                if answered {
                    continue;
                }
                std::mem::take(&mut self.carried)
            } else {
                std::mem::take(&mut self.carried)
            };
            if !self.control.cancel.is_canceled() {
                self.apply_catalogs(StopCheck::BeforeStep)?;
            }
            self.handoff(StopCheck::BeforeStep)?;
            let step_start = self.log.position();
            // A recorded failure can decide the run before its first step.
            let starting_replay = step_start == 0
                && self.replay.as_ref().is_some_and(|r| r.end > 0)
                && !self.run.is_ended();
            let step = self.run.step();
            if self.run.canceled_in_step() {
                self.log.interrupted(step_start)?;
            }
            match step {
                Step::Done {
                    result,
                    events,
                    mut unread,
                } => {
                    self.log.unreached(
                        self.control.cancel.is_canceled()
                            && result.as_ref().is_err_and(Error::is_canceled),
                        result.as_ref().err(),
                    )?;
                    unread.extend(std::mem::take(&mut self.pending_sends));
                    unread.extend(self.control.sends.end());
                    self.log.events(events)?;
                    if self.replay.as_ref().is_some_and(|r| {
                        self.log.position() < r.end || !r.turns.is_empty() || r.inbox.is_some()
                    }) && !self.control.cancel.is_canceled()
                    {
                        if starting_replay
                            && self.log.position() == 0
                            && let Err(error) = &result
                            && error.code == ErrorCode::RequirementsUnmet
                            && error
                                .facts
                                .get(&ErrorFact::Reason)
                                .is_some_and(|reason| reason == "model_requirements")
                        {
                            return Err(self.invalid_history(&error.located_message()));
                        }
                        return Err(self.invalid_history("run ended before cutoff"));
                    }
                    // answered, so nothing is in flight.
                    return self.log.finish(unread, result);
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
                    self.log.events(events)?;
                    if self.canceled(StopCheck::AfterStep)? {
                        self.drop_step_effects(effects)?;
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
                            if matches!(issued.effect(), Effect::Chat { round, .. } if round.origin == InferenceRoundOrigin::Chat)
                                && withdrawn.binary_search(&issued.id()).is_ok()
                            {
                                stopped.push(issued.provenance().task.clone());
                            }
                        }
                        stopped.append(&mut self.rendered_tasks);
                        let reach = if withdrawn.is_empty() {
                            Reach::AllButSurvivors
                        } else {
                            Reach::StopOrWithdrawn(&withdrawn)
                        };
                        self.act_on_stop(reach, stop, expected)?
                    } else {
                        self.rendered_tasks.clear();
                        if withdrawn.is_empty() {
                            false
                        } else {
                            self.drop_in_flight(Reach::Withdrawn(&withdrawn))?;
                            true
                        }
                    };
                    if self.canceled(StopCheck::AfterStep)? {
                        self.drop_step_effects(effects)?;
                        continue;
                    }
                    for issued in effects {
                        let dispatch = self.commit_effect(&issued)?;
                        let reissued = matches!(issued.effect(), Effect::Chat { round, .. } if round.origin == InferenceRoundOrigin::Chat)
                            && stopped.contains(&issued.provenance().task);
                        if self.render_failed
                            || reissued
                            || withdrawn.binary_search(&issued.id()).is_ok()
                        {
                            self.answer(
                                issued.id(),
                                issued.provenance().clone(),
                                EffectAnswer::Dropped,
                                None,
                            )?;
                            answered = true;
                            continue;
                        }
                        if self.perform(issued, dispatch)? {
                            answered = true;
                        }
                    }
                    if !self.pending_sends.is_empty() {
                        if self.canceled(StopCheck::AfterStep)? {
                            self.drop_in_flight(Reach::All)?;
                            continue;
                        }
                        let texts = std::mem::take(&mut self.pending_sends);
                        self.deliver(texts)?;
                        continue;
                    }
                    if answered {
                        continue;
                    }
                    if self.flights.is_empty() && !waiting_for_input {
                        let stalled =
                            Error::new(ErrorCode::Internal, STALLED, ErrorCode::Internal.prose());
                        self.log.unreached(false, Some(&stalled))?;
                        self.flights.clear();
                        let mut unread = std::mem::take(&mut self.pending_sends);
                        unread.extend(self.control.sends.end());
                        return self.log.finish(unread, Err(stalled));
                    }
                    let Some(waiting) = self.begin_wait()? else {
                        continue;
                    };
                    self.handoff(StopCheck::Waiting)?;
                    if !self.run.is_ended() {
                        self.await_answer(waiting).await?;
                    }
                }
            }
        }
    }

    fn canceled(&mut self, at: StopCheck) -> Result<bool, DriveError> {
        // Neither the eventual file record nor the final unread list
        // identifies what woke this wait. Capture it only on cancellation.
        self.log.canceled(self.control, at, || {
            if let Some(file) = &self.requested {
                return Some(CancelWake::File {
                    parent: file.parent.get(),
                    child: file.child?.get(),
                });
            }
            let release = self.sent_at?;
            Some(CancelWake::Send {
                released_after: release.after,
                check: release.check,
                texts: self.pending_sends.clone(),
            })
        })
    }

    /// Commits and answers `Dropped` for every effect of a canceled step,
    /// then drops everything still in flight.
    fn drop_step_effects(&mut self, effects: Vec<IssuedEffect>) -> Result<(), DriveError> {
        self.rendered_tasks.clear();
        for issued in effects {
            self.commit_effect(&issued)?;
            self.answer(
                issued.id(),
                issued.provenance().clone(),
                EffectAnswer::Dropped,
                None,
            )?;
        }
        self.drop_in_flight(Reach::All)
    }

    /// Honor recorded controls before preparing or polling any live work.
    fn begin_wait(&mut self) -> Result<Option<StopAt>, DriveError> {
        let waiting = self.log.checkpoint(StopCheck::Waiting);
        if !self.control.cancel.is_canceled() {
            self.apply_catalogs(StopCheck::Waiting)?;
        }
        if !self.control.cancel.is_canceled()
            && let Some(expected) = self.log.replayed(waiting)?
        {
            self.act_on_stop(Reach::AllButSurvivors, waiting, Some(expected))?;
            if !self.control.cancel.is_canceled() {
                self.apply_catalogs(StopCheck::Waiting)?;
            }
            return Ok(None);
        }
        if self.canceled(StopCheck::Waiting)? {
            self.drop_in_flight(Reach::All)?;
            return Ok(None);
        }
        if self.wait_policy(waiting)? == WaitPolicy::ToolsOnly {
            self.flights.hold_non_tools();
        }
        Ok(Some(waiting))
    }

    fn wait_policy(&self, here: StopAt) -> Result<WaitPolicy, DriveError> {
        let Some((next, action)) = self.log.next_control() else {
            return Ok(WaitPolicy::All);
        };
        if next.after > here.after {
            return Ok(WaitPolicy::All);
        }
        if let Some(stop) = self.log.next_stop() {
            return Err(differs(stop, &place(here)));
        }
        // Routing is never applied after a step, even at a later check.
        if next.at == StopCheck::AfterStep
            && matches!(
                action,
                Control::Catalog(..) | Control::Refusal(_) | Control::Fail(_)
            )
        {
            return Err(self.log.missed());
        }
        if next.after != here.after || next.check < here.check {
            return Err(self.log.missed());
        }
        if next.check > here.check {
            return Ok(WaitPolicy::All);
        }
        match (next.at, action) {
            (StopCheck::BeforeStep, Control::Cancel | Control::CancelWithWake(_))
            | (StopCheck::Waiting, Control::CancelWithWake(CancelWake::Send { .. })) => {
                Ok(WaitPolicy::All)
            }
            (StopCheck::BeforeStep, _) if self.flights.can_request_file() => Ok(WaitPolicy::All),
            // Only a nested file step skips both stop checks. Replay
            // already keeps its effects inert until the recorded turn.
            (StopCheck::AfterStep, Control::Cancel) if self.flights.can_request_file() => {
                Ok(if self.replay.is_some() {
                    WaitPolicy::All
                } else {
                    WaitPolicy::ToolsOnly
                })
            }
            _ => Err(self.log.missed()),
        }
    }

    /// Process a stop before an accompanying send, and accept already-ready
    /// answers before delivering a message that could withdraw those rounds.
    async fn await_answer(&mut self, waiting: StopAt) -> Result<(), DriveError> {
        loop {
            let wake = if self.replay.is_some() {
                self.replay_wake()?
            } else {
                self.wake().await
            };
            match wake {
                Woken::Cancel => {
                    self.canceled(StopCheck::Waiting)?;
                    return self.drop_in_flight(Reach::All);
                }
                Woken::Stop => {
                    return if self.canceled(StopCheck::Waiting)? {
                        self.drop_in_flight(Reach::All)
                    } else {
                        self.act_on_stop(Reach::AllButSurvivors, waiting, None)
                            .map(drop)
                    };
                }
                Woken::Sent(texts) => {
                    self.sent_at = Some(self.log.point(StopCheck::Waiting));
                    self.pending_sends = texts;
                    if self.canceled(StopCheck::Waiting)? {
                        return self.drop_in_flight(Reach::All);
                    }
                    if self.control.stop.is_raised() {
                        self.sent_at = None;
                        self.control
                            .sends
                            .prepend(std::mem::take(&mut self.pending_sends));
                        return self
                            .act_on_stop(Reach::AllButSurvivors, waiting, None)
                            .map(drop);
                    }
                    self.answer_landed()?;
                    if self.canceled(StopCheck::BeforeStep)? {
                        return self.drop_in_flight(Reach::All);
                    }
                    if self.rendered_tasks.contains(&TaskId::from(ChainId::root())) {
                        return Ok(());
                    }
                    let texts = std::mem::take(&mut self.pending_sends);
                    return self.deliver(texts);
                }
                Woken::RecordedFile(call, op) => {
                    let Ok(Some(child)) = self.run.request_file(call, op) else {
                        return Err(
                            self.invalid_history("the Engine refused a recorded file request")
                        );
                    };
                    self.requested = Some(FileStep {
                        parent: call,
                        child: Some(child),
                    });
                    return Ok(());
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
                            .map(drop);
                    }
                    if let Some((ticket, op)) =
                        self.flights.desk(call).and_then(|desk| desk.next_request())
                    {
                        match self.run.request_file(call, op) {
                            Ok(Some(effect_id)) => {
                                if let Some(desk) = self.flights.desk(call) {
                                    desk.bind(effect_id, ticket);
                                }
                                self.requested = Some(FileStep {
                                    parent: call,
                                    child: Some(effect_id),
                                });
                                return Ok(());
                            }
                            Ok(None) => {
                                if let Some(desk) = self.flights.desk(call) {
                                    desk.deliver_ticket(
                                        ticket,
                                        Err(VfsError::ScopeEnded {
                                            path: String::new(),
                                        }),
                                    );
                                }
                                self.requested = Some(FileStep {
                                    parent: call,
                                    child: None,
                                });
                                return Ok(());
                            }
                            Err(error) => {
                                if let Some(desk) = self.flights.desk(call) {
                                    desk.deliver_ticket(ticket, Err(error));
                                }
                            }
                        }
                    }
                }
                Woken::Landed(id, provenance, answer) => {
                    self.answer(id, provenance, answer, None)?;
                    return self.answer_landed();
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
    fn act_on_stop(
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
        self.log.stop(stop)?;
        let owed = self.flights.len();
        let aborted = if self.canceled(stop.at)? {
            self.flights.abort_all_from(reach)
        } else {
            self.flights.abort(reach)
        };
        self.drop_aborted(aborted)?;
        Ok(self.flights.len() < owed)
    }

    fn stop_due(&mut self, at: StopCheck) -> Result<Option<(StopAt, Option<StopAt>)>, DriveError> {
        let here = self.log.checkpoint(at);
        let expected = self.log.replayed(here)?;
        Ok((expected.is_some() || self.control.stop.is_raised()).then_some((here, expected)))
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
    fn answer_landed(&mut self) -> Result<(), DriveError> {
        // A nonblocking scheduler poll can start a waiting tool. A control
        // due before the next answer takes precedence over that poll.
        while !self.render_failed && !self.log.blocked() {
            let next = if self.replay.is_some() {
                self.recorded_answer()?
            } else {
                self.flights.landed_now()
            };
            let Some((id, provenance, answer)) = next else {
                break;
            };
            self.answer(id, provenance, answer, None)?;
        }
        Ok(())
    }

    /// Answers `Dropped`, in effect order, each effect waiting or in
    /// flight that `reach` takes. The aborted futures are then torn down,
    /// so whatever a dropped performer held is gone before the run steps
    /// on; an effect `reach` spared that landed meanwhile is answered too.
    fn drop_in_flight(&mut self, reach: Reach<'_>) -> Result<(), DriveError> {
        let aborted = self.flights.abort(reach);
        self.drop_aborted(aborted)
    }

    fn drop_aborted(&mut self, aborted: Vec<(EffectId, Provenance)>) -> Result<(), DriveError> {
        for (id, provenance) in aborted {
            if let Some(replay) = &mut self.replay {
                replay.withdrawn(self.log.position(), id);
            }
            self.answer(id, provenance, EffectAnswer::Dropped, None)?;
        }
        self.answer_landed()
    }

    /// Records one answer and resumes the run with it.
    fn answer(
        &mut self,
        id: EffectId,
        provenance: Provenance,
        answer: EffectAnswer,
        file: Option<FileObservation<'_>>,
    ) -> Result<(), DriveError> {
        let rendered = matches!(answer, EffectAnswer::Render(_));
        self.log.answer(id, &provenance, &answer, file)?;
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

    /// Files settle inline. Other requests are either held for replay or
    /// submitted to the live scheduler, never both.
    fn perform(&mut self, issued: IssuedEffect, dispatch: Dispatch) -> Result<bool, DriveError> {
        if let Effect::Vfs(file) = issued.effect() {
            if self.replay.is_none() {
                return self.release(issued);
            }
            self.file(
                issued.id(),
                issued.provenance().clone(),
                file,
                dispatch.replay,
            )?;
            return Ok(true);
        }
        let unavailable = matches!(self.models, LiveRouting::Unavailable(_))
            && matches!(issued.effect(), Effect::Chat { .. } | Effect::Render { .. });
        if self.replay.is_none() && !self.log.remaining() && !unavailable {
            return self.release(issued);
        }
        let id = issued.id();
        let provenance = issued.provenance().clone();
        let survives_stop = matches!(issued.effect(), Effect::ToolCall(call) if call.survives_stop);
        let kind = match &mut self.replay {
            Some(replay) => replay
                .hold(issued, dispatch)
                .map_err(|reason| self.invalid_history(reason))?,
            None => FlightKind::Pending(Box::new(issued)),
        };
        self.flights.slots.insert(
            id,
            Flight {
                provenance,
                survives_stop,
                kind,
            },
        );
        Ok(false)
    }

    /// Returns whether the answer settled inline.
    fn release(&mut self, issued: IssuedEffect) -> Result<bool, DriveError> {
        let id = issued.id();
        let provenance = issued.provenance().clone();
        let is_round = matches!(issued.effect(), Effect::Chat { .. });
        // Only the driver may borrow the Engine. Deliver preparation panics
        // through the same cancellation and panic guard as performer panics.
        match std::panic::catch_unwind(AssertUnwindSafe(|| self.run.prepare_live(issued))) {
            Ok(Ok(prepared)) => return self.perform_live(prepared),
            Ok(Err(error)) => return Err(self.invalid_history(&error.located_message())),
            Err(panic) => {
                let cancel = self.control.cancel.clone();
                self.flights.start(
                    id,
                    provenance,
                    is_round,
                    Box::pin(async move {
                        if cancel.is_canceled() {
                            return EffectAnswer::Dropped;
                        }
                        std::panic::resume_unwind(panic)
                    }),
                );
            }
        }
        Ok(false)
    }

    fn perform_live(&mut self, prepared: PreparedEffect) -> Result<bool, DriveError> {
        let setup = self.log.setup;
        let (id, provenance, work) = prepared.into_parts();
        let is_round = matches!(
            work,
            LiveWork::Chat { .. } | LiveWork::Answer(EffectAnswer::Chat(_))
        );
        let live: BoxFuture<'static, EffectAnswer> = match work {
            LiveWork::Answer(answer) => {
                let cancel = self.control.cancel.clone();
                Box::pin(async move {
                    if cancel.is_canceled() {
                        EffectAnswer::Dropped
                    } else {
                        answer
                    }
                })
            }
            LiveWork::Chat {
                binding,
                request,
                round,
            } => {
                let LiveRouting::Ready { broker, .. } = self.models else {
                    unreachable!("handoff refuses pending inference without a broker")
                };
                let broker = Arc::clone(broker);
                let history = setup.history.clone();
                let cancel = self.control.cancel.clone();
                // An Infer round uses only the finished reply, so it gets None.
                let on_event: Option<StreamEventSink> = match (&setup.streaming, round.origin) {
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
                let chat = async move {
                    if cancel.is_canceled() {
                        return EffectAnswer::Dropped;
                    }
                    if let Some(history) = history {
                        history.dispatched(id, round.id, &binding, request.options());
                    }
                    let dispatch_model = Box::new(binding.render_info());
                    EffectAnswer::Chat(
                        broker
                            .infer(request, on_event)
                            .await
                            .map(|response| (Box::new(response), dispatch_model)),
                    )
                };
                Box::pin(chat)
            }
            LiveWork::Render {
                entry,
                model,
                offered,
            } => {
                let services = setup.tool_services().cloned();
                let cancel = self.control.cancel.clone();
                let packs = Arc::clone(&self.packs);
                let render = async move {
                    if cancel.is_canceled() {
                        return EffectAnswer::Dropped;
                    }
                    if let Some(services) = services
                        && let Err(error) = check_render(id, services.as_ref(), &offered)
                    {
                        return EffectAnswer::RenderFailed(error);
                    }
                    if cancel.is_canceled() {
                        return EffectAnswer::Dropped;
                    }
                    match packs.render(entry, model, offered).await {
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
                Box::pin(render)
            }
            LiveWork::ToolCall(call) => {
                let desk = CallDesk::open(id, &self.asked);
                let prepare = setup
                    .tool_services()
                    .map(|s| (s.clone(), call.tool.clone()));
                let cancel = self.control.cancel.clone();
                let survives_stop = call.survives_stop;
                let perform = self
                    .packs
                    .call(call, desk.clone(), Some((id, setup)))
                    .map(EffectAnswer::ToolCall);
                let answer = Box::pin(async move {
                    if cancel.is_canceled() {
                        return EffectAnswer::Dropped;
                    }
                    if let Some((services, tool)) = prepare {
                        let prepared = services.prepare_tool(&tool).await;
                        if cancel.is_canceled() {
                            return EffectAnswer::Dropped;
                        }
                        if let Err(error) = prepared {
                            return EffectAnswer::ToolCall(Err(error));
                        }
                    }
                    perform.await
                });
                self.flights
                    .queue(id, provenance, survives_stop, desk, answer);
                return Ok(false);
            }
            LiveWork::Vfs(file) => {
                self.file(id, provenance, &file, Replay::Live)?;
                return Ok(true);
            }
            LiveWork::Timer { duration } => {
                let timer = Arc::clone(&setup.timer);
                let sleep = async move {
                    timer.sleep(duration).await;
                    EffectAnswer::Timer
                };
                Box::pin(sleep)
            }
        };
        self.flights.start(id, provenance, is_round, live);
        Ok(false)
    }

    /// A file answer is always the very next record. Waiting for a later
    /// turn here would block the only task that can advance the history.
    fn file(
        &mut self,
        id: EffectId,
        provenance: Provenance,
        file: &VfsRequest,
        replay: Replay,
    ) -> Result<(), DriveError> {
        // A control between a file request and its inline answer cannot
        // be reached. Refuse it before touching the caller's filesystem.
        if self.log.blocked() {
            return Err(self.log.missed());
        }
        let recorded = match replay {
            Replay::Live => None,
            Replay::Recorded { at, answer } if u64::try_from(at) == Ok(self.log.position()) => {
                Some((at, answer))
            }
            _ => return Err(self.invalid_history("the file answer is not the next record")),
        };
        let VfsAsker::Tool { call } = &file.asker else {
            if let Some((_, EffectAnswer::Dropped)) = recorded {
                return self.answer(id, provenance, EffectAnswer::Dropped, None);
            }
            // Rebuild the private store for later Lua calls, including a live suffix.
            let outcome = file.access.perform(&file.op);
            if let Some((_, answer)) = recorded
                && !matches!(answer, EffectAnswer::Vfs(expected) if expected == outcome)
            {
                return Err(
                    self.invalid_history("the Lua store outcome differs from its recording")
                );
            }
            return self.answer(id, provenance, EffectAnswer::Vfs(outcome), None);
        };
        // A missing child of a recorded call must never fall back to live I/O.
        if self.flights.recorded_tool(*call) != recorded.is_some() {
            return Err(self.invalid_history("the file and its tool call disagree about replay"));
        }
        if let Some((at, answer)) = recorded {
            if !matches!(answer, EffectAnswer::VfsReceipt(_) | EffectAnswer::Dropped) {
                return Err(self.invalid_history("expected a tool file receipt or drop"));
            }
            // History keeps the original observation. The Engine consumes its receipt.
            let evidence = matches!(answer, EffectAnswer::VfsReceipt(_))
                .then_some(FileObservation::Recorded(at));
            return self.answer(id, provenance, answer, evidence);
        }
        let Some(files) = self.flights.desk(*call).cloned() else {
            return self.answer(id, provenance, EffectAnswer::Dropped, None);
        };
        let outcome = perform_contained(file);
        let receipt = outcome.as_ref().map(VfsReceipt::of).map_err(Clone::clone);
        self.answer(
            id,
            provenance,
            EffectAnswer::VfsReceipt(receipt),
            Some(FileObservation::Live(&outcome)),
        )?;
        files.deliver(id, outcome);
        Ok(())
    }

    /// Delivers each of `texts`, oldest first, to the run's main chain
    /// for the next step to apply, and records the events each delivery
    /// returns, in order, as it is made: those of the answers resumed
    /// since the last step, then the message's `InboxMessage` event.
    fn deliver(&mut self, texts: Vec<String>) -> Result<(), DriveError> {
        let sent_after = self.sent_at.take().map_or(0, |point| point.after);
        if !texts.is_empty()
            && self
                .log
                .next_wake()
                .is_some_and(|(after, _, _)| after <= sent_after)
        {
            return Err(self.invalid_history("canceled send did not reach its checkpoint"));
        }
        for text in texts {
            // Run::deliver separates events buffered by prior resume calls
            // from the accepted InboxMessage event.
            let (events, message) = self.run.deliver(text);
            self.log.events(events)?;
            let Some(message) = message else {
                // Out of stamps. The Engine returns the text unread and
                // reports the failure through the ordinary step loop.
                continue;
            };
            self.log.event(&message, Some(sent_after))?;
        }
        Ok(())
    }

    /// Decide replay only after the request and its detail are accepted.
    fn commit_effect(&mut self, issued: &IssuedEffect) -> Result<Dispatch, DriveError> {
        let inherited = self
            .replay
            .as_ref()
            .is_some_and(|r| self.log.position() < r.end);
        self.log.effect(issued)?;
        let (true, Some(history)) = (inherited, &self.log.setup.history) else {
            return Ok(Dispatch {
                replay: Replay::Live,
                files: Vec::new(),
            });
        };
        let (replay, files) = history
            .replay(issued.provenance())
            .map_err(|error| DriveError::Diverged(refused(self.log.run_id, error)))?;
        if matches!(replay, Replay::Recorded { at, .. } if u64::try_from(at).is_ok_and(|at| at < self.log.position()))
        {
            return Err(self.invalid_history("the answer precedes its request"));
        }
        if !files.is_empty()
            && (!matches!(issued.effect(), Effect::ToolCall(_)) || matches!(replay, Replay::Live))
        {
            return Err(self.invalid_history("only a replayed tool call may have recorded files"));
        }
        let mut first = usize::try_from(self.log.position()).unwrap_or(usize::MAX);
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
                (issued.effect(), answer),
                (_, EffectAnswer::Dropped)
                    | (Effect::Chat { .. }, EffectAnswer::Chat(_))
                    | (Effect::ToolCall(_), EffectAnswer::ToolCall(_))
                    | (Effect::Render { .. }, EffectAnswer::Render(_) | EffectAnswer::RenderFailed(_))
                    | (Effect::Timer { .. }, EffectAnswer::Timer)

                    // Inline answers are checked against their asker in `file`.
                    | (Effect::Vfs(_), _)
            )
        {
            return Err(self.invalid_history("the recorded answer has the wrong effect kind"));
        }
        if !matches!(replay, Replay::Live)
            && let Effect::ToolCall(call) = issued.effect()
            && let Some(pack) = self.packs.observer(&call.tool)
        {
            self.observers.insert(
                issued.id(),
                Observation {
                    pack,
                    tool: call.tool.clone(),
                    args: call.args.clone(),
                    origin: call.origin.clone(),
                    model: call.model.clone(),
                },
            );
        }
        Ok(Dispatch { replay, files })
    }

    fn invalid_history(&self, reason: &str) -> DriveError {
        let message = format!(
            "invalid history at record {}: {reason}",
            self.log.position()
        );
        DriveError::Diverged(refused(self.log.run_id, make_recorder_error(message)))
    }
}

struct Dispatch {
    replay: Replay,
    files: Vec<(usize, VfsOp)>,
}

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
    /// together before the scheduler admits waiting calls.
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

/// The effect determines its lane and how to answer a performer panic.
enum FlightKind {
    /// A model round in flight, which a message can withdraw for the run to reissue.
    Round,
    Other,
    Tool(Arc<CallDesk>),
    /// The original issuance, held until replay and due controls are verified.
    Pending(Box<IssuedEffect>),
    /// A historical request awaiting a recorded answer, withdrawal or stop.
    Recorded {
        round: bool,
        tool: bool,
    },
}

/// One effect tracked in [`Flights`], either running or waiting for a tool-call slot.
struct Flight {
    /// The provenance the effect was issued under, for its answer record.
    provenance: Provenance,
    /// Whether the effect survives stops.
    survives_stop: bool,
    kind: FlightKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitPolicy {
    All,
    ToolsOnly,
}

/// The scheduler owns the futures. Keep their metadata here in effect
/// order so a stop or withdrawal can select a whole group before refill.
struct Flights {
    scheduler: Scheduler<EffectId, EffectAnswer>,
    slots: BTreeMap<EffectId, Flight>,
    // Standalone controls can restrict a wait after submission. Once
    // restricted, only cancellation or a mismatch can finish the wait.
    tools_only: Option<Arc<AtomicBool>>,
}

/// The answer for a performer that panicked while polled.
fn panicked_answer(kind: &FlightKind) -> EffectAnswer {
    match kind {
        FlightKind::Round => {
            EffectAnswer::Chat(Err(Error::from_text(ErrorCode::Internal, ROUND_PANICKED)))
        }
        FlightKind::Tool(_) => {
            EffectAnswer::ToolCall(Err(Error::from_text(ErrorCode::Internal, TOOL_PANICKED)))
        }
        FlightKind::Other => EffectAnswer::Dropped,
        FlightKind::Pending(_) | FlightKind::Recorded { .. } => {
            unreachable!("held effects have no performer")
        }
    }
}

impl Flights {
    fn new(cap: NonZeroUsize, standalone: bool) -> Self {
        Self {
            scheduler: Scheduler::new(cap),
            slots: BTreeMap::new(),
            tools_only: standalone.then(|| Arc::new(AtomicBool::new(false))),
        }
    }

    fn hold_non_tools(&self) {
        let Some(held) = &self.tools_only else {
            unreachable!("only standalone controls restrict live polling")
        };
        held.store(true, Ordering::Relaxed);
    }

    fn tools_only(&self) -> bool {
        self.tools_only
            .as_ref()
            .is_some_and(|held| held.load(Ordering::Relaxed))
    }

    fn take_pending(&mut self) -> Vec<IssuedEffect> {
        let tools_only = self.tools_only();
        self.slots
            .extract_if(.., |_, slot| {
                matches!(&slot.kind, FlightKind::Pending(issued)
                if !tools_only || matches!(issued.effect(), Effect::ToolCall(_)))
            })
            .map(|(_, slot)| match slot.kind {
                FlightKind::Pending(issued) => *issued,
                _ => unreachable!("only pending slots were extracted"),
            })
            .collect()
    }

    fn can_request_file(&self) -> bool {
        self.slots.values().any(|slot| match &slot.kind {
            FlightKind::Tool(_) | FlightKind::Recorded { tool: true, .. } => true,
            FlightKind::Pending(issued) => matches!(issued.effect(), Effect::ToolCall(_)),
            _ => false,
        })
    }

    fn landed(
        &mut self,
        (id, result): Completion<EffectId, EffectAnswer>,
    ) -> (EffectId, Provenance, EffectAnswer) {
        let Some(flight) = self.slots.remove(&id) else {
            unreachable!("every completed effect is owed an answer")
        };
        let answer = match result {
            Ok(answer) => answer,
            Err(panic) => {
                let answer = panicked_answer(&flight.kind);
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
        };
        (id, flight.provenance, answer)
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
        self.abort(Reach::All);
        // Reclaim even aborted futures before the stalled run finishes.
        let _ = self.scheduler.try_next();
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
        let kind = if is_round {
            FlightKind::Round
        } else {
            FlightKind::Other
        };
        self.submit(id, provenance, survives_stop, kind, answer);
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
        desk: Arc<CallDesk>,
        answer: BoxFuture<'static, EffectAnswer>,
    ) {
        self.submit(
            id,
            provenance,
            survives_stop,
            FlightKind::Tool(desk),
            answer,
        );
    }

    fn submit(
        &mut self,
        id: EffectId,
        provenance: Provenance,
        survives_stop: bool,
        kind: FlightKind,
        answer: BoxFuture<'static, EffectAnswer>,
    ) {
        let mut answer = answer;
        let lane = if matches!(kind, FlightKind::Tool(_)) {
            Lane::Capped
        } else {
            // Both the blocking poll and the ready-answer drain reach
            // this wrapper. Keep held futures available for withdrawal.
            if let Some(held) = self.tools_only.clone() {
                let mut work = answer;
                answer = Box::pin(poll_fn(move |cx| {
                    if held.load(Ordering::Relaxed) {
                        Poll::Pending
                    } else {
                        work.as_mut().poll(cx)
                    }
                }));
            }
            Lane::Immediate
        };
        let span = tracing::info_span!(
            "effect",
            effect = %id,
            task = %provenance.task,
            seq = provenance.seq
        );
        if self
            .scheduler
            .submit(id, lane, answer.instrument(span))
            .is_err()
        {
            unreachable!("the Engine issues each effect id once")
        }
        self.slots.insert(
            id,
            Flight {
                provenance,
                survives_stop,
                kind,
            },
        );
    }

    /// Only a polled tool can have asked for a file operation.
    fn desk(&self, call: EffectId) -> Option<&Arc<CallDesk>> {
        match &self.slots.get(&call)?.kind {
            FlightKind::Tool(desk) => Some(desk),
            _ => None,
        }
    }

    fn recorded_tool(&self, call: EffectId) -> bool {
        matches!(
            self.slots.get(&call).map(|flight| &flight.kind),
            Some(FlightKind::Recorded { tool: true, .. })
        )
    }

    /// The task of each model round in flight among `ids`, the effects a
    /// step withdrew.
    fn round_tasks(&self, ids: &[EffectId]) -> Vec<TaskId> {
        ids.iter()
            .filter_map(|id| self.slots.get(id))
            .filter(|flight| match &flight.kind {
                FlightKind::Recorded { round, .. } => *round,
                FlightKind::Pending(issued) => matches!(issued.effect(), Effect::Chat { .. }),
                kind => matches!(kind, FlightKind::Round),
            })
            .map(|flight| flight.provenance.task.clone())
            .collect()
    }

    /// Polls for the next effect whose future landed, with its provenance
    /// and answer.
    fn poll_landed(&mut self, cx: &mut Context<'_>) -> Poll<(EffectId, Provenance, EffectAnswer)> {
        match self.scheduler.poll_next(cx) {
            Poll::Ready(Some(completion)) => Poll::Ready(self.landed(completion)),
            // An empty set can still be waiting on the Host's inbox.
            Poll::Ready(None) | Poll::Pending => Poll::Pending,
        }
    }

    /// Drain ready answers before a message can withdraw their rounds.
    fn landed_now(&mut self) -> Option<(EffectId, Provenance, EffectAnswer)> {
        let completion = self.scheduler.try_next()?;
        Some(self.landed(completion))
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
        self.cancel_group(&aborted);
        aborted
    }

    fn abort_all_from(&mut self, first: Reach<'_>) -> Vec<(EffectId, Provenance)> {
        let mut aborted = self.extract(first);
        aborted.extend(self.extract(Reach::All));
        self.cancel_group(&aborted);
        aborted
    }

    fn extract(&mut self, reach: Reach<'_>) -> Vec<(EffectId, Provenance)> {
        self.slots
            .extract_if(.., |id, flight| reach.takes(*id, flight.survives_stop))
            .map(|(id, flight)| (id, flight.provenance))
            .collect()
    }

    fn cancel_group(&mut self, aborted: &[(EffectId, Provenance)]) {
        if self.scheduler.is_empty() {
            return;
        }
        let keys: Vec<_> = aborted.iter().map(|&(id, _)| id).collect();
        // Some selected requests may still be waiting for replay verification.
        self.scheduler.cancel(&keys);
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

/// Performs a tool's file request through its scoped access and
/// turns a panic inside it into a backend failure. The policy and the
/// backends behind the access of a tool call are the Host's own code, and
/// a panic there must reach the tool as a failed operation, where it
/// would otherwise unwind through the run's future.
fn perform_contained(file: &VfsRequest) -> Result<VfsOutcome, VfsError> {
    std::panic::catch_unwind(AssertUnwindSafe(|| file.access.perform(&file.op))).unwrap_or_else(
        |_| {
            Err(VfsError::Backend {
                message: "the file operation panicked".to_owned(),
            })
        },
    )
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
