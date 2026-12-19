//! The recorder seam: where the Harness writes a run's history, and the
//! values it writes.
//!
//! The Harness hands a [`RunRecorder`] each run's start, then every
//! effect, answer, and event in effect-loop order, with a note of each
//! stop the loop acts on, then its end. The
//! Host supplies the recorder, so the Harness holds no database and no
//! storage path. [`MemoryRecorder`] keeps runs in memory for tests and
//! simple Hosts.
//!
//! An effect and an answer each reach the recorder as a [`Record`],
//! through [`RunRecorder::append`]. An event reaches it through
//! [`RunRecorder::append_event`], as its record and as the event itself,
//! so a Host that shows a run's progress reads the value and parses
//! nothing. The default of that method stores the record through
//! `append`.
//!
//! The Harness awaits each call before it goes on, so a step's events
//! reach the recorder before the step's effects start. Calls within one
//! run never overlap. Calls from different runs may, so an implementation
//! serializes its own state. A recorder that fails stops its run: the
//! Harness never skips a record. A Host that prefers to keep running logs
//! the failure inside its recorder and returns `Ok`.
//!
//! A run ends with its result: the final text, or the error that ended
//! it, where a cancel is the error whose code is `canceled`. A run the
//! Engine runs ends with the result its last step returned. A run that
//! ends before the Engine runs it ends with an error of its own: the
//! cancel, when a cancel comes before or during the model lookup, or the
//! lookup's failure. A run the effect loop loses track of ends with an
//! `Internal` error. A resumed run that would end any of these ways with
//! notes of `RunSetup::stops` left is refused as `RecorderFailed` instead
//! and never ends at the recorder, unless a cancel ends it with the
//! `canceled` error.

use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use runvil_engine::event::Event;
use runvil_engine::{BoxFuture, Error, ErrorCode, ErrorFact};
use runvil_engine::{RunSeed, Timestamp};
use serde_json::Value;

/// Builds the `RecorderFailed` error a recorder returns when it fails to
/// store a write, from the error or the message that made it fail.
///
/// The Harness stops the run that received it. Its message is `the run
/// recorder failed: ` followed by the cause chain, and its prose is the
/// code's default.
#[must_use]
pub fn make_recorder_error(cause: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Error {
    let cause = cause.into();
    let code = ErrorCode::RecorderFailed;
    Error::new(code, "the run recorder failed", code.prose()).with_cause(&*cause)
}

/// A recorder's refusal of a write for run `run`: `RecorderFailed` with
/// the run's `Run` fact, the refusal built with [`make_recorder_error`] when
/// the recorder returned another code.
pub(crate) fn refused(run: RunId, mut error: Error) -> Error {
    let mut error = if error.code == ErrorCode::RecorderFailed {
        error
    } else {
        let facts = std::mem::take(&mut error.facts);
        let mut wrapped = make_recorder_error(error);
        wrapped.facts = facts;
        wrapped
    };
    error.facts.insert(ErrorFact::Run, run.get().into());
    error
}

/// The storage that the Harness writes each run's history to.
///
/// For each run, the Harness calls [`begin_run`](Self::begin_run) once,
/// then [`append`](Self::append) for the record of every effect and
/// answer, [`append_event`](Self::append_event) for every event, and
/// [`record_stop`](Self::record_stop) for every stop the loop acts on,
/// then [`end_run`](Self::end_run) once, unless the run is refused: a
/// write the recorder refused, or a resumed run whose stops differ from
/// `RunSetup::stops`. The recorder issues each run's [`RunId`]. If a
/// write returns an error, the Harness stops the run it belongs to and
/// hands the error on as a `RecorderFailed` refusal, whatever code the
/// recorder gave it.
///
/// Each method returns a [`BoxFuture`] that can be sent between threads
/// and borrows the recorder.
pub trait RunRecorder: Send + Sync {
    /// Opens a run's history and returns its id.
    ///
    /// # Errors
    ///
    /// Returns the recorder's own failure, built with [`make_recorder_error`].
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>>;

    /// Adds one record to an open run: the record of an effect or of an
    /// answer, and the record of an event when
    /// [`append_event`](Self::append_event) keeps its default.
    ///
    /// # Errors
    ///
    /// Returns the recorder's own failure, built with [`make_recorder_error`].
    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>>;

    /// Adds the record of one event to an open run, with the event
    /// itself.
    ///
    /// The Harness calls it in place of [`append`](Self::append) for an
    /// event. `record` is the record that `append` would take: its kind
    /// is [`RecordKind::Event`], and its payload is `event`, serialized.
    /// The default stores the record through `append`, so a recorder that
    /// only stores a run leaves this method as it is.
    ///
    /// A recorder that shows a run's progress, or that stores a part of
    /// an event in a place of its own, overrides it and reads `event`.
    /// It has the record and the event in one call, so it decides in
    /// which order it stores and shows, and an error from it stops the
    /// run as an error from `append` does. A recorder that wraps another
    /// recorder passes the call on to the `append_event` of that
    /// recorder, so that recorder is handed the event too.
    ///
    /// # Errors
    ///
    /// Returns the recorder's own failure, built with [`make_recorder_error`].
    fn append_event<'a>(
        &'a self,
        run: RunId,
        record: Record,
        _event: &'a Event,
    ) -> BoxFuture<'a, Result<(), Error>> {
        self.append(run, record)
    }

    /// Notes a stop the effect loop acts on, before the answers of the
    /// effects it drops. On a resumed run the loop calls it again for each
    /// stop of `RunSetup::stops` it reaches. The default does nothing. A
    /// recorder that wraps another passes the call on. The loop lowers the
    /// stop before this call, so a stop the recorder raises on its own run
    /// from here is a new one that the loop notes at its next check, and a
    /// recorder that raises one from every call keeps the loop noting
    /// stops without ever waiting.
    fn record_stop(&self, _run: RunId, _stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// Closes a run with its result: the run's final text, or the error
    /// that ended it, where a cancel is the error whose code is
    /// `canceled`. The Harness calls it once for each run it began, unless
    /// the run is refused: a write the recorder refused, or a resumed run
    /// whose stops differ from `RunSetup::stops`.
    ///
    /// # Errors
    ///
    /// Returns the recorder's own failure, built with [`make_recorder_error`].
    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>>;
}

/// The id a recorder assigns to a run.
///
/// [`RunRecorder::begin_run`] returns it. It means something only to the
/// recorder that issued it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RunId(i64);

impl RunId {
    /// Wraps a raw id, for callers that stored one.
    #[must_use]
    pub const fn from_raw(raw: i64) -> Self {
        Self(raw)
    }

    /// The raw id.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What the Harness knows about a run when it begins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunMeta {
    /// The seed the Harness drew and passed to the Engine. A replay passes
    /// it back through `RunSetup::seed`, and the run's id derives from it.
    pub seed: RunSeed,
    /// When the run started, as the timer of its setup read it. The Engine
    /// receives the same value as `started_at`, so the record and the
    /// run agree.
    pub started_at: Timestamp,
}

/// Which side of the effect loop a record came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordKind {
    /// An effect the Engine issued. The record's payload is the JSON
    /// `Effect::record` returns.
    Effect,
    /// The answer to an effect. The record's payload is the JSON
    /// `EffectAnswer::record` returns.
    Answer,
    /// An event the Engine emitted. The record's payload is an `Event`.
    Event,
}

impl RecordKind {
    /// The text that stores this kind: `effect`, `answer`, or `event`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Effect => "effect",
            Self::Answer => "answer",
            Self::Event => "event",
        }
    }

    /// Parses the stored text of a kind. Returns `None` for any other
    /// text.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "effect" => Some(Self::Effect),
            "answer" => Some(Self::Answer),
            "event" => Some(Self::Event),
            _ => None,
        }
    }
}

/// Where the effect loop acted on a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopCheck {
    /// Before a step.
    BeforeStep,
    /// After a step, before its effects start.
    AfterStep,
    /// While it waited for an answer, or as it took a message or a file
    /// request then.
    Waiting,
}

impl StopCheck {
    /// The text that stores this check: `before_step`, `after_step`, or
    /// `waiting`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BeforeStep => "before_step",
            Self::AfterStep => "after_step",
            Self::Waiting => "waiting",
        }
    }

    /// Parses the stored text of a check. Returns `None` for any other
    /// text.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "before_step" => Some(Self::BeforeStep),
            "after_step" => Some(Self::AfterStep),
            "waiting" => Some(Self::Waiting),
            _ => None,
        }
    }
}

/// A stop the effect loop acted on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopAt {
    /// How many records the run had handed its recorder.
    pub after: u64,
    /// Which of the loop's checks for a stop since that record, counting from 1.
    pub check: u32,
    /// Where the loop acted.
    pub at: StopCheck,
    /// How many effects in flight or waiting for a slot the stop reached,
    /// those the step withdrew included; an effect of the step that the
    /// loop drops before it starts, such as a reissued round, is not
    /// counted.
    pub reached: u32,
}

/// One entry in a run's history, as the Harness appends it.
///
/// The recorder decides each record's position and time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The id of the nearest enclosing task, in the text form of the
    /// Engine's `TaskId`.
    ///
    /// The id is a dot-separated path of child indices. The run's root
    /// task is `0`, and its second child task is `0.1`.
    pub task_id: String,
    /// The record's position within its task.
    pub task_seq: u32,
    /// Which side of the effect loop the record came from.
    pub kind: RecordKind,
    /// The in-flight effect handle, for effects and their answers.
    pub effect_id: Option<u64>,
    /// The effect's or answer's record, or the serialized `Event`.
    pub payload: Value,
}

/// A recorder that keeps every run in memory, for tests and doc examples.
///
/// It forgets everything when dropped. Run ids start at `1` and count up
/// in the order runs begin. A write to an id outside the runs this recorder
/// began, a write to a run that has ended, and a second
/// [`end_run`](RunRecorder::end_run) each fail, so a test notices a Harness
/// that breaks the call order. Each such failure has the `Reason` fact
/// `unknown_run` or `run_ended` and the run id as the `Run` fact.
#[derive(Debug, Default)]
pub struct MemoryRecorder {
    runs: Mutex<Vec<MemoryRun>>,
}

#[derive(Debug)]
struct MemoryRun {
    meta: RunMeta,
    records: Vec<Record>,
    stops: Vec<StopAt>,
    result: Option<Result<String, Error>>,
}

impl MemoryRecorder {
    /// An empty recorder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the records of run `run` in the order they were appended.
    ///
    /// The list is empty when `run` lies outside the runs this recorder began.
    #[must_use]
    pub fn records(&self, run: RunId) -> Vec<Record> {
        self.lock()
            .get(slot(run))
            .map(|found| found.records.clone())
            .unwrap_or_default()
    }

    /// Returns the stops the effect loop noted for run `run`, in order.
    ///
    /// The list is empty when `run` lies outside the runs this recorder began.
    #[must_use]
    pub fn stops(&self, run: RunId) -> Vec<StopAt> {
        self.lock()
            .get(slot(run))
            .map(|found| found.stops.clone())
            .unwrap_or_default()
    }

    /// Returns the `RunMeta` that run `run` began with.
    ///
    /// Returns `None` when `run` lies outside the runs this recorder began.
    #[must_use]
    pub fn meta(&self, run: RunId) -> Option<RunMeta> {
        self.lock().get(slot(run)).map(|found| found.meta.clone())
    }

    /// Returns the result run `run` ended with: its final text, or the
    /// error that ended it.
    ///
    /// Returns `None` while the run is still open, or when `run` lies outside
    /// the runs this recorder began.
    #[must_use]
    pub fn result(&self, run: RunId) -> Option<Result<String, Error>> {
        self.lock()
            .get(slot(run))
            .and_then(|found| found.result.clone())
    }

    fn lock(&self) -> MutexGuard<'_, Vec<MemoryRun>> {
        // Every writer leaves the vector whole between its pushes and
        // stores, so a poisoned lock still holds a usable value.
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Where run `run` sits in the vector: id `1` is the first run. An id the
/// recorder never issued maps past the end, so a lookup misses.
fn slot(run: RunId) -> usize {
    usize::try_from(run.get())
        .ok()
        .and_then(|id| id.checked_sub(1))
        .unwrap_or(usize::MAX)
}

/// The run `run`, if it exists and still takes writes.
fn open_run(runs: &mut [MemoryRun], run: RunId) -> Result<&mut MemoryRun, Error> {
    let found = runs
        .get_mut(slot(run))
        .ok_or_else(|| make_refused_error(run, false))?;
    if found.result.is_some() {
        return Err(make_refused_error(run, true));
    }
    Ok(found)
}

/// A write to `run` the recorder refuses because `run` is unknown (`ended = false`)
/// or has already ended (`ended = true`).
fn make_refused_error(run: RunId, ended: bool) -> Error {
    let (reason, text) = if ended {
        ("run_ended", format!("memory recorder: run {run} has ended"))
    } else {
        ("unknown_run", format!("memory recorder: unknown run {run}"))
    };
    let mut error = make_recorder_error(text);
    error.facts.insert(ErrorFact::Reason, Value::from(reason));
    error.facts.insert(ErrorFact::Run, Value::from(run.get()));
    error
}

impl RunRecorder for MemoryRecorder {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        Box::pin(async move {
            let mut runs = self.lock();
            let id = i64::try_from(runs.len() + 1).map_err(make_recorder_error)?;
            runs.push(MemoryRun {
                meta,
                records: Vec::new(),
                stops: Vec::new(),
                result: None,
            });
            Ok(RunId::from_raw(id))
        })
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            let mut runs = self.lock();
            open_run(&mut runs, run).map(|open| open.records.push(record))
        })
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            let mut runs = self.lock();
            open_run(&mut runs, run).map(|open| open.stops.push(stop))
        })
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            let mut runs = self.lock();
            open_run(&mut runs, run).map(|open| open.result = Some(result))
        })
    }
}
