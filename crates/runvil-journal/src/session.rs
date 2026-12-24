use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::future::{Future, poll_fn};
use std::io;
use std::ops::{Deref, DerefMut};
use std::panic::resume_unwind;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;
use std::time::Duration;

use runvil::event::Event;
use runvil::harness::{
    InferenceBroker, Record, RecordKind, RunId, RunMeta, StopAt, Timer, make_recorder_error,
};
use runvil::model::ModelId;
use runvil::plugin::PackRegistry;
use runvil::{
    Error, Harness, Host, PackWrapper, PromptFinder, RunControl, RunSeed, RunSetup, Timestamp,
    ToolInfo,
};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, Notify, OnceCell, watch};
use tokio::task::unconstrained;
use tokio::time::{Instant, Sleep, sleep};

use crate::answer;
use crate::broker::JournalBroker;
use crate::db::{Db, Stored};
use crate::debug::{BreakpointHit, RecordObserver, StopCondition};
use crate::error::JournalError;
use crate::journal::Launch;
use crate::packs;
use crate::recorder::JournalRecorder;
use crate::timer::JournalTimer;
use crate::vfs;

/// Handle for recording or replaying a single run.
#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
}

impl Session {
    /// Returns the launch parameters for this session.
    #[must_use]
    pub fn launch(&self) -> &Launch {
        &self.shared.launch
    }

    /// Builds a [`RunSetup`] wired to this session's recorder, broker, and timer.
    ///
    /// For a shared [`Host`], add [`Session::pack_wrapper`] to the setup.
    /// [`Session::harness`] installs it automatically.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the configured model identifier is invalid.
    pub fn setup(
        &self,
        broker: Arc<dyn InferenceBroker>,
        timer: Arc<dyn Timer>,
    ) -> Result<RunSetup, Error> {
        let selected_model = self
            .shared
            .launch
            .model
            .as_deref()
            .map(ModelId::gateway)
            .transpose()?;
        Ok(RunSetup {
            args: self.shared.launch.args.clone(),
            selected_model,
            seed: self.shared.seed,
            stops: self.shared.stops.clone(),
            ..RunSetup::new(
                Arc::new(JournalRecorder::new(Arc::clone(&self.shared))),
                Arc::new(JournalBroker::new(Arc::clone(&self.shared), broker)),
                Arc::new(JournalTimer::new(Arc::clone(&self.shared), timer)),
            )
        })
    }

    /// Records and replays Pack calls and renders for one execution on a shared [`Host`].
    ///
    /// Pass `setup.pack_wrapper(session.pack_wrapper())` to [`Harness::new`],
    /// then call [`Session::bind_control`] with the Harness's control before running it.
    /// Use an unwrapped registry so the Host can serve other sessions.
    #[must_use]
    pub fn pack_wrapper(&self) -> PackWrapper {
        packs::wrapper(Arc::clone(&self.shared))
    }

    /// Builds a standalone [`Harness`] from unwrapped `packs`, setting the
    /// setup's Pack wrapper and binding this session's run control.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if parsing the prompt or binding the control fails.
    pub fn harness(
        &self,
        packs: PackRegistry,
        prompts: Arc<dyn PromptFinder>,
        setup: RunSetup,
    ) -> Result<Harness, Error> {
        let host = Host::builder(prompts)
            .with_rust_plugin(move |registry| {
                *registry = packs;
                Ok(())
            })
            .build();
        let prompt = host.parse(&self.shared.launch.prompt)?;
        let mut state = self.shared.state();
        if state.control.is_some() {
            return Err(make_recorder_error(JournalError::Begun));
        }
        let harness = Harness::new(host, prompt, setup.pack_wrapper(self.pack_wrapper()));
        state.control = Some(harness.control());
        Ok(harness)
    }

    /// Wraps every Pack currently in `registry` so tool calls and renders
    /// participate in this session's journal recording and replay.
    ///
    /// This binds the registry's factories to one session. Use it only for a
    /// standalone registry, instead of [`Session::pack_wrapper`] or
    /// [`Session::harness`]. For a shared [`Host`] or linked and library
    /// Plugins installed by a Host builder, use [`Session::pack_wrapper`].
    /// Their scoped registry entries refuse direct creation by a wrapper.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if any wrapped Pack cannot be re-inserted into the registry.
    pub fn wrap_packs(&self, registry: &mut PackRegistry) -> Result<(), Error> {
        let existing = std::mem::replace(registry, PackRegistry::new());
        *registry = packs::wrap_registry(&self.pack_wrapper(), existing)?;
        Ok(())
    }

    /// Binds a [`Harness`]'s [`RunControl`] to this session for callers that
    /// construct [`Host`] and [`Harness`] directly instead of calling
    /// [`Session::harness`].
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if a control handle was already bound on this session.
    pub fn bind_control(&self, control: RunControl) -> Result<(), Error> {
        let mut state = self.shared.state();
        if state.control.is_some() {
            return Err(make_recorder_error(JournalError::Begun));
        }
        state.control = Some(control);
        Ok(())
    }

    /// Installs a live breakpoint condition that pauses the run when matched.
    pub fn set_stop_condition(&self, condition: StopCondition) {
        self.shared.state().stop_condition = Some(condition);
    }

    /// Installs an observer that receives every replayed and live record.
    pub fn set_observer(&self, observer: Arc<dyn RecordObserver>) {
        self.shared.state().observer = Some(observer);
    }

    /// Returns the breakpoint that paused this run, if any.
    #[must_use]
    pub fn breakpoint_hit(&self) -> Option<BreakpointHit> {
        self.shared.breakpoint_hit()
    }

    /// Returns the journal run id assigned to this session once started.
    #[must_use]
    pub fn run_id(&self) -> Option<RunId> {
        self.shared.state().run.map(RunId::from_raw)
    }

    /// Reports whether replay of stored records is still in progress.
    #[must_use]
    pub fn replaying(&self) -> bool {
        !self.shared.progress.borrow().settled()
    }

    /// Waits until replay settles and returns whether the run reached live execution.
    pub async fn replayed(&self) -> bool {
        self.shared.replayed().await
    }

    pub(crate) fn new(
        db: Arc<DbLock>,
        lock: LockFile,
        launch: Launch,
        resumed: Option<Resumed>,
    ) -> Self {
        let (run, fork_parent, started_at, seed, old, stops) = match resumed {
            Some(resumed) => (
                resumed.run,
                resumed.fork_parent,
                Some(resumed.started_at),
                Some(resumed.seed),
                resumed.records,
                resumed.stops,
            ),
            None => (None, None, None, None, Vec::new(), Vec::new()),
        };
        let answers = old
            .iter()
            .enumerate()
            .filter(|(_, old)| old.record.kind == RecordKind::Answer)
            .map(|(index, old)| (key(&old.record), index))
            .collect::<HashMap<_, _>>();
        let calls = old
            .iter()
            .filter(|old| {
                old.record.kind == RecordKind::Effect
                    && old.record.payload.get("ToolCall").is_some()
            })
            .filter_map(|old| Some((old.record.effect_id?, key(&old.record))))
            .collect::<HashMap<_, _>>();
        let mut files = HashMap::<Key, Vec<usize>>::new();
        for (index, old) in old.iter().enumerate() {
            if old.record.kind == RecordKind::Effect
                && let Some(call) = old
                    .record
                    .payload
                    .pointer("/Vfs/call")
                    .and_then(Value::as_u64)
                && let Some(key) = calls.get(&call)
            {
                files.entry(key.clone()).or_default().push(index);
            }
        }
        let unchecked = files
            .values()
            .flatten()
            .filter(|index| reads(&old[**index].record.payload))
            .filter_map(|index| answers.get(&key(&old[*index].record)).copied())
            .filter(|answer| old[*answer].record.payload.get("VfsReceipt").is_some())
            .collect::<HashSet<_>>();
        let releases = releases(&old, &stops);
        let mut stopped = HashSet::<usize>::new();
        for stop in &stops {
            // lint-allow(swallowed-error): stop position beyond usize cannot index recorded entries
            let Ok(at) = usize::try_from(stop.after) else {
                continue;
            };
            let end = at
                .saturating_add(usize::try_from(stop.reached).unwrap_or(usize::MAX))
                .min(old.len());
            stopped.extend((at..end).take_while(|turn| dropped(&old[*turn])));
        }
        let total = old.len();
        let (progress, _) = watch::channel(Progress {
            cursor: 0,
            total,
            stops: stops.len(),
            armed: false,
            diverged: false,
        });
        let bound = OnceCell::new_with(launch.model.is_some().then_some(()));
        Session {
            shared: Arc::new(Shared {
                db,
                launch,
                lock,
                owned: Mutex::new(None),
                claimed: AtomicBool::new(false),
                bound,
                seed,
                fork_parent,
                replayed_prefix_len: u64::try_from(total).unwrap_or(u64::MAX),
                stops: stops.clone(),
                progress,
                state: Mutex::new(State {
                    run,
                    begun: false,
                    ended: false,
                    notified_end: false,
                    started_at,
                    next_seq: u64::try_from(total).unwrap_or(u64::MAX),
                    old,
                    answers,
                    files,
                    unchecked,
                    stops,
                    stopped,
                    releases,
                    sent: 0,
                    divergence: None,
                    cursor: 0,
                    rounds: HashMap::new(),
                    calls: Vec::new(),
                    timers: Vec::new(),
                    renders: Vec::new(),
                    stash: HashMap::new(),
                    control: None,
                    stop_condition: None,
                    breakpoint_hit: None,
                    live_records: 0,
                    observer: None,
                }),
            }),
        }
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Session")
            .field("launch", &self.shared.launch)
            .field("progress", &*self.shared.progress.borrow())
            .finish_non_exhaustive()
    }
}

pub(crate) struct Resumed {
    pub(crate) run: Option<i64>,
    pub(crate) fork_parent: Option<i64>,
    pub(crate) started_at: Timestamp,
    pub(crate) seed: RunSeed,
    pub(crate) records: Vec<Stored>,
    pub(crate) stops: Vec<StopAt>,
}

#[derive(Debug)]
pub(crate) struct DbLock {
    mutex: AsyncMutex<Db>,
    released: Notify,
    closing: watch::Sender<usize>,
}

struct DeferredClose {
    db: Arc<DbLock>,
    owned: Option<Owned>,
}

impl DeferredClose {
    fn new(db: Arc<DbLock>, owned: Option<Owned>) -> Self {
        db.closing.send_modify(|pending| *pending += 1);
        DeferredClose { db, owned }
    }
}

impl Drop for DeferredClose {
    fn drop(&mut self) {
        drop(self.owned.take());
        self.db.closing.send_modify(|pending| *pending -= 1);
    }
}

struct NotifyOnDrop<'a>(&'a Notify);

impl Drop for NotifyOnDrop<'_> {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

pub(crate) struct DbGuard<'a> {
    guard: AsyncMutexGuard<'a, Db>,
    _notify: NotifyOnDrop<'a>,
}

impl Deref for DbGuard<'_> {
    type Target = Db;

    fn deref(&self) -> &Db {
        &self.guard
    }
}

impl DerefMut for DbGuard<'_> {
    fn deref_mut(&mut self) -> &mut Db {
        &mut self.guard
    }
}

impl DbLock {
    pub(crate) fn new(db: Db) -> Self {
        let (closing, _) = watch::channel(0);
        DbLock {
            mutex: AsyncMutex::new(db),
            released: Notify::new(),
            closing,
        }
    }

    pub(crate) async fn lock(&self) -> DbGuard<'_> {
        DbGuard {
            guard: self.mutex.lock().await,
            _notify: NotifyOnDrop(&self.released),
        }
    }

    pub(crate) fn blocking_lock(&self) -> DbGuard<'_> {
        DbGuard {
            guard: self.mutex.blocking_lock(),
            _notify: NotifyOnDrop(&self.released),
        }
    }

    pub(crate) fn try_lock(&self) -> Option<DbGuard<'_>> {
        match self.mutex.try_lock() {
            Ok(guard) => Some(DbGuard {
                guard,
                _notify: NotifyOnDrop(&self.released),
            }),
            Err(_) => None,
        }
    }

    pub(crate) async fn settled(&self) {
        if *self.closing.borrow() == 0 {
            return;
        }
        let mut closing = self.closing.subscribe();
        let _ = closing.wait_for(|&pending| pending == 0).await;
    }

    pub(crate) async fn lock_unfair(&self) -> DbGuard<'_> {
        loop {
            let mut notified = pin!(self.released.notified());
            notified.as_mut().enable();
            if let Ok(guard) = self.mutex.try_lock() {
                return DbGuard {
                    guard,
                    _notify: NotifyOnDrop(&self.released),
                };
            }
            notified.await;
        }
    }
}

pub(crate) struct Shared {
    pub(crate) db: Arc<DbLock>,
    pub(crate) launch: Launch,
    lock: LockFile,
    owned: Mutex<Option<Owned>>,
    claimed: AtomicBool,
    bound: OnceCell<()>,
    seed: Option<RunSeed>,
    fork_parent: Option<i64>,
    replayed_prefix_len: u64,
    stops: Vec<StopAt>,
    progress: watch::Sender<Progress>,
    state: Mutex<State>,
}

pub(crate) type Key = (String, u32);

pub(crate) enum Claim {
    Stored {
        turn: usize,
        payload: Value,
        answer: Option<Value>,
    },
    Dropped {
        turn: usize,
    },
    Stopped,
    Live {
        key: Option<Key>,
    },
}

pub(crate) enum Rendered {
    Stored { turn: usize, tools: Vec<ToolInfo> },
    Dropped { turn: usize },
    Stopped,
    Unreadable { turn: usize },
    Live,
}

pub(crate) enum Observed {
    Replayed {
        seq: u64,
        stored_answer: Option<Value>,
    },
    Diverged(String),
    Live {
        seq: u64,
        answer: Option<Value>,
    },
}

impl Shared {
    pub(crate) fn resumed_run(&self) -> Option<RunId> {
        self.state().run.map(RunId::from_raw)
    }

    pub(crate) fn is_fork(&self) -> bool {
        self.fork_parent.is_some()
    }

    pub(crate) fn fork_parent(&self) -> Option<i64> {
        self.fork_parent
    }

    pub(crate) fn replayed_prefix_len(&self) -> u64 {
        self.replayed_prefix_len
    }

    pub(crate) fn breakpoint_hit(&self) -> Option<BreakpointHit> {
        self.state().breakpoint_hit.clone()
    }

    pub(crate) fn notify_run_start(&self, run: RunId, meta: &RunMeta) {
        let observer = self.state().observer.clone();
        if let Some(observer) = observer {
            observer.on_run_start(run, meta);
        }
    }

    pub(crate) fn notify_record(
        &self,
        run: RunId,
        seq: u64,
        record: &Record,
        event: Option<&Event>,
        replayed: bool,
    ) {
        let observer = self.state().observer.clone();
        if let Some(observer) = observer {
            observer.on_record(run, seq, record, event, replayed);
        }
    }

    pub(crate) fn notify_run_end(&self, run: RunId, result: &Result<String, Error>) {
        let observer = {
            let mut state = self.state();
            if state.notified_end {
                return;
            }
            state.notified_end = true;
            state.observer.clone()
        };
        if let Some(observer) = observer {
            observer.on_run_end(run, result);
        }
    }

    pub(crate) fn mark_ended(&self) {
        self.state().ended = true;
    }

    pub(crate) fn check_breakpoint(&self, seq: u64, record: &Record, event: Option<&Event>) {
        let cancel = {
            let mut state = self.state();
            if state.breakpoint_hit.is_some() {
                return;
            }
            state.live_records += 1;
            let live_records = state.live_records;
            let Some(condition) = state.stop_condition.as_ref() else {
                return;
            };
            let Some(hit) = condition.evaluate(seq, live_records, record, event) else {
                return;
            };
            state.breakpoint_hit = Some(hit);
            state.control.clone()
        };
        if let Some(control) = cancel {
            control.cancel();
        }
    }

    pub(crate) fn started_at(&self) -> Option<Timestamp> {
        let state = self.state();
        let started = state.started_at?;
        if state.begun && state.cursor >= state.old.len() && state.stops.is_empty() {
            None
        } else {
            Some(started)
        }
    }

    pub(crate) fn claim(&self) -> bool {
        self.claimed.swap(true, Ordering::SeqCst)
    }

    pub(crate) async fn own(&self) -> Result<(), JournalError> {
        let (run, read, controlled) = {
            let state = self.state();
            (state.run, state.old.len(), state.control.is_some())
        };
        if !controlled && (read > 0 || !self.stops.is_empty()) {
            return Err(JournalError::Unbound);
        }
        self.db.settled().await;
        let file = own(self.lock.clone()).await?;
        let mut db = self.db.lock().await;
        if let Some(run) = run {
            let row = db.run(run)?;
            if row.ended {
                return Err(JournalError::RunEnded(run));
            }
            if row.launch.model != self.launch.model || db.count(run)? != (read, self.stops.len()) {
                return Err(JournalError::Changed(run));
            }
        } else if self.fork_parent.is_none()
            && let Some(latest) = db.latest()?
            && !latest.ended
        {
            return Err(JournalError::Unfinished(latest.id));
        }
        drop(db);
        *self.owned() = Some(file);
        Ok(())
    }

    pub(crate) async fn refuse(&self) {
        if let Some((run_id, reason, begun)) = self.pending_aborted_fork() {
            {
                let mut db = self.db.lock().await;
                if !self.state().ended {
                    // lint-allow(drop-call-result): UPDATE_RUN_ENDED is idempotent and begin_run already failed
                    let _ = db.end(run_id, "failed", &reason, None);
                    self.mark_ended();
                }
            }
            if begun {
                let failed = Err(make_recorder_error(reason));
                self.notify_run_end(RunId::from_raw(run_id), &failed);
            }
        }
        let owned = self.owned().take();
        drop(owned);
        self.progress
            .send_modify(|progress| progress.diverged = true);
    }

    pub(crate) fn leave(self: &Arc<Self>) {
        self.close_aborted_fork_or_release();
        self.progress.send_if_modified(|progress| {
            let unsettled = !progress.settled();
            progress.diverged |= unsettled;
            unsettled
        });
    }

    fn pending_aborted_fork(&self) -> Option<(i64, String, bool)> {
        if !self.is_fork() {
            return None;
        }
        let state = self.state();
        if state.ended {
            return None;
        }
        let run_id = state.run?;
        let reason = state
            .divergence
            .clone()
            .unwrap_or_else(|| String::from("the forked run aborted before completion"));
        Some((run_id, reason, state.begun))
    }

    fn close_aborted_fork_or_release(self: &Arc<Self>) {
        let Some((run_id, reason, begun)) = self.pending_aborted_fork() else {
            let owned = self.owned().take();
            drop(owned);
            return;
        };
        if let Some(mut db) = self.db.try_lock() {
            if !self.state().ended {
                // lint-allow(drop-call-result): UPDATE_RUN_ENDED is idempotent and Drop cannot propagate errors
                let _ = db.end(run_id, "failed", &reason, None);
                self.mark_ended();
            }
            drop(db);
            let owned = self.owned().take();
            drop(owned);
        } else {
            let deferred = DeferredClose::new(Arc::clone(&self.db), self.owned().take());
            let shared = Arc::clone(self);
            let reason_for_db = reason.clone();
            if let Ok(runtime) = Handle::try_current() {
                runtime.spawn(async move {
                    let deferred = deferred;
                    let mut db = shared.db.lock().await;
                    if !shared.state().ended {
                        // lint-allow(drop-call-result): UPDATE_RUN_ENDED is idempotent and Drop cannot propagate errors
                        let _ = db.end(run_id, "failed", &reason_for_db, None);
                        shared.mark_ended();
                    }
                    drop(db);
                    drop(deferred);
                });
            } else {
                std::thread::spawn(move || {
                    let deferred = deferred;
                    let mut db = shared.db.blocking_lock();
                    if !shared.state().ended {
                        // lint-allow(drop-call-result): UPDATE_RUN_ENDED is idempotent and Drop cannot propagate errors
                        let _ = db.end(run_id, "failed", &reason_for_db, None);
                        shared.mark_ended();
                    }
                    drop(db);
                    drop(deferred);
                });
            }
        }
        if begun {
            let failed = Err(make_recorder_error(reason));
            self.notify_run_end(RunId::from_raw(run_id), &failed);
        }
    }

    pub(crate) fn begin(self: &Arc<Self>, run: RunId) -> Result<(), &'static str> {
        let replaying = {
            let mut state = self.state();
            state.run = Some(run.get());
            state.deliver();
            state.cursor < state.old.len() || !state.stops.is_empty()
        };
        if replaying {
            let runtime = Handle::try_current().map_err(|_| NO_RUNTIME)?;
            runtime.spawn(watch_replay(
                Arc::downgrade(self),
                self.progress.subscribe(),
                Box::pin(sleep(REPLAY_STALL)),
            ));
        }
        self.state().begun = true;
        Ok(())
    }

    pub(crate) fn arm_stall(&self) {
        self.progress.send_if_modified(|progress| {
            let first = !progress.armed;
            progress.armed = true;
            first
        });
    }

    pub(crate) async fn bind(&self, model: &ModelId) {
        if model.server() != ModelId::GATEWAY {
            return;
        }
        let _ = self
            .bound
            .get_or_try_init(|| async {
                let Some(run) = self.state().run else {
                    return Err(());
                };
                let mut db = self.db.lock_unfair().await;
                db.bind(run, model.name()).map_err(|_| ())
            })
            .await;
    }

    pub(crate) fn ending(&self, result: &Result<String, Error>) -> Result<(), String> {
        let state = self.state();
        if let Some(divergence) = &state.divergence {
            return Err(divergence.clone());
        }
        if state.cursor == state.old.len() && state.stops.is_empty() {
            return Ok(());
        }
        self.progress
            .send_modify(|progress| progress.diverged = true);
        let ended = match result {
            Ok(_) => "a result".to_owned(),
            Err(error) => format!("the error: {}", error.located_message()),
        };
        let pending = state.stops.first().map_or_else(String::new, |stop| {
            format!(
                ", before its stop at check {} {} after record {}",
                stop.check,
                stop.at.as_str(),
                stop.after
            )
        });
        let disposition = if self.is_fork() {
            "so the journal marks the forked run failed"
        } else {
            "so the journal keeps the run open"
        };
        Err(format!(
            "the run ended after replaying {} of the journal's {} records{pending}, {disposition}; it ended with {ended}",
            state.cursor,
            state.old.len()
        ))
    }

    pub(crate) fn observe(&self, record: &Record) -> Observed {
        let mut state = self.state();
        if let Some(divergence) = &state.divergence {
            return Observed::Diverged(divergence.clone());
        }
        let key = key(record);
        match record.kind {
            RecordKind::Effect => state.note(&key, &record.payload),
            RecordKind::Answer => state.settle(&key),
            RecordKind::Event => {}
        }
        if let Some(stop) = state
            .stops
            .first()
            .copied()
            .filter(|stop| u64::try_from(state.cursor).is_ok_and(|cursor| stop.after <= cursor))
        {
            let divergence = format!(
                "replay diverged at record {} of run {}: the run produced {} before its stop at check {} {} after record {}",
                state.cursor,
                state.run.unwrap_or_default(),
                render(record),
                stop.check,
                stop.at.as_str(),
                stop.after
            );
            state.divergence = Some(divergence.clone());
            self.progress
                .send_modify(|progress| progress.diverged = true);
            return Observed::Diverged(divergence);
        }
        if state.cursor == state.old.len() {
            let answer = (record.kind == RecordKind::Answer)
                .then(|| state.stash.remove(&key))
                .flatten()
                .filter(|answer| {
                    record.payload.get("Chat").is_some() || answer::agrees(answer, &record.payload)
                });
            let seq = state.next_seq;
            state.next_seq += 1;
            return Observed::Live { seq, answer };
        }
        let kept = &state.old[state.cursor].record;
        let placed = (kept.kind, &kept.task_id, kept.task_seq, kept.effect_id)
            == (
                record.kind,
                &record.task_id,
                record.task_seq,
                record.effect_id,
            );
        let answered = kept.payload == record.payload
            || (state.unchecked.contains(&state.cursor)
                && record.payload.get("VfsReceipt").is_some());
        if !(placed && answered) {
            let divergence = format!(
                "replay diverged at record {} of run {}: the journal holds {}, the run produced {}",
                state.cursor,
                state.run.unwrap_or_default(),
                render(kept),
                render(record)
            );
            state.divergence = Some(divergence.clone());
            self.progress
                .send_modify(|progress| progress.diverged = true);
            return Observed::Diverged(divergence);
        }
        let seq = u64::try_from(state.cursor).unwrap_or(u64::MAX);
        let stored_answer = state.old[state.cursor].answer.clone();
        state.cursor += 1;
        state.deliver();
        self.progress
            .send_modify(|progress| progress.cursor = state.cursor);
        Observed::Replayed { seq, stored_answer }
    }

    pub(crate) fn claim_round(&self, round: u64) -> Claim {
        let mut state = self.state();
        let key = state.rounds.remove(&round);
        state.claim(key)
    }

    pub(crate) fn claim_call(&self, call: &Value) -> (Claim, Vec<(usize, Value)>) {
        let mut state = self.state();
        let key = state
            .calls
            .iter()
            .position(|(pending, _)| pending == call)
            .map(|at| state.calls.remove(at).1);
        let files = key
            .as_ref()
            .and_then(|key| state.files.get(key))
            .into_iter()
            .flatten()
            .map(|&turn| (turn, state.old[turn].record.payload["Vfs"]["op"].clone()))
            .collect::<Vec<_>>();
        (state.claim(key), files)
    }

    pub(crate) fn claim_timer(&self, seconds: f64) -> Claim {
        let mut state = self.state();
        let key = state
            .timers
            .iter()
            .position(|(pending, _)| *pending == seconds.to_bits())
            .map(|at| state.timers.remove(at).1);
        state.claim(key)
    }

    pub(crate) fn claim_render(&self, entry: &str, pack: &Value) -> Rendered {
        let mut state = self.state();
        let state = &mut *state;
        let pack_key = pack.to_string();
        let index = state
            .renders
            .iter()
            .position(|(name, pending)| {
                name == entry
                    && pending.calls.get(&pack_key).copied().unwrap_or_default()
                        < expected_render_calls(&pending.offered, pack)
            })
            .or_else(|| state.renders.iter().position(|(name, _)| name == entry));
        let Some(index) = index else {
            return Rendered::Live;
        };
        let pending = &mut state.renders[index].1;
        let call = pending.calls.entry(pack_key).or_default();
        let nth = *call;
        *call += 1;
        let set = pending
            .offered
            .as_array()
            .and_then(|offered| offered.iter().find(|sets| sets.get("pack") == Some(pack)))
            .and_then(|sets| {
                ["static_set", "dynamic_set"]
                    .into_iter()
                    .filter(|set| {
                        sets.get(*set)
                            .and_then(Value::as_array)
                            .is_some_and(|tools| !tools.is_empty())
                    })
                    .nth(nth)
            });
        let Some(turn) = state.answers.get(&pending.key).copied() else {
            return Rendered::Live;
        };
        if state.stopped.contains(&turn) {
            return Rendered::Stopped;
        }
        if dropped(&state.old[turn]) {
            return Rendered::Dropped { turn };
        }
        let tools = set
            .and_then(|set| {
                state.old[turn]
                    .record
                    .payload
                    .get("Render")?
                    .as_array()?
                    .iter()
                    .find(|sets| sets.get("pack") == Some(pack))?
                    .get(set)
                    .cloned()
            })
            .and_then(|tools| serde_json::from_value::<Vec<ToolInfo>>(tools).ok());
        match tools {
            Some(tools) => Rendered::Stored { turn, tools },
            None => Rendered::Unreadable { turn },
        }
    }

    pub(crate) async fn answer<Answer, Live>(
        &self,
        claim: Claim,
        stored: impl FnOnce(Option<&Value>, &Value) -> Answer,
        live: impl FnOnce() -> Live,
        full: impl FnOnce(&Answer) -> Option<Value>,
    ) -> Answer
    where
        Live: Future<Output = Answer>,
    {
        match claim {
            Claim::Stored {
                turn,
                payload,
                answer,
            } => {
                self.turn(turn).await;
                stored(answer.as_ref(), &payload)
            }
            Claim::Dropped { turn } => self.dropped(turn).await,
            Claim::Stopped => self.held().await,
            Claim::Live { key } => {
                if !self.live().await {
                    drop_here();
                }
                let answer = live().await;
                if let Some(key) = key {
                    self.stash(key, full(&answer));
                }
                answer
            }
        }
    }

    pub(crate) async fn turn(&self, turn: usize) {
        let later = self
            .stops
            .iter()
            .filter(|stop| usize::try_from(stop.after).map_or(true, |after| after > turn))
            .count();
        let mut progress = self.progress.subscribe();
        let _ = unconstrained(progress.wait_for(|progress| {
            progress.diverged || (progress.cursor >= turn && progress.stops <= later)
        }))
        .await;
    }

    pub(crate) async fn dropped<T>(&self, turn: usize) -> T {
        self.turn(turn).await;
        drop_here()
    }

    pub(crate) async fn held<T>(&self) -> T {
        let mut progress = self.progress.subscribe();
        let _ = progress.wait_for(|progress| progress.diverged).await;
        drop_here()
    }

    pub(crate) fn stopped(&self, stop: StopAt) -> Result<bool, String> {
        let mut state = self.state();
        if let Some(divergence) = &state.divergence {
            return Err(divergence.clone());
        }
        if state.stops.first() == Some(&stop) {
            state.stops.remove(0);
            state.deliver();
            let stops = state.stops.len();
            self.progress.send_modify(|progress| progress.stops = stops);
            return Ok(false);
        }
        if state.cursor == state.old.len() && state.stops.is_empty() {
            return Ok(true);
        }
        let place = format!(
            "replay diverged at record {} of run {}: the run's stop at its check {} {} after record {}",
            state.cursor,
            state.run.unwrap_or_default(),
            stop.check,
            stop.at.as_str(),
            stop.after
        );
        let divergence = match state.stops.first() {
            Some(kept)
                if (kept.after, kept.check, kept.at) == (stop.after, stop.check, stop.at) =>
            {
                format!(
                    "{place} reached {}, where the journal's reached {}",
                    effects(stop.reached),
                    effects(kept.reached)
                )
            }
            _ => format!(
                "{place} is not one the journal holds, as a stop the Host raised during the replay or a run that took another path makes"
            ),
        };
        state.divergence = Some(divergence.clone());
        self.progress
            .send_modify(|progress| progress.diverged = true);
        Err(divergence)
    }

    pub(crate) async fn live(&self) -> bool {
        self.replayed().await
    }

    pub(crate) fn diverged(&self) -> bool {
        self.progress.borrow().diverged
    }

    pub(crate) async fn replayed(&self) -> bool {
        let mut progress = self.progress.subscribe();
        progress
            .wait_for(|progress| progress.settled())
            .await
            .is_ok_and(|progress| !progress.diverged)
    }

    fn stall(&self) {
        let control = {
            let mut state = self.state();
            if state.divergence.is_some() {
                return;
            }
            let run = state.run.unwrap_or_default();
            let stalled = if state.cursor < state.old.len() {
                format!(
                    "replay stalled at record {} of the journal's {} records of run {run}",
                    state.cursor,
                    state.old.len()
                )
            } else if let Some(stop) = state.stops.first() {
                format!(
                    "replay stalled after the journal's {} records of run {run}, before its stop at check {} {} after record {}",
                    state.old.len(),
                    stop.check,
                    stop.at.as_str(),
                    stop.after
                )
            } else {
                return;
            };
            state.divergence = Some(format!(
                "{stalled}: it made no progress for {} s",
                REPLAY_STALL.as_secs()
            ));
            state.control.clone()
        };
        self.progress
            .send_modify(|progress| progress.diverged = true);
        if let Some(control) = control {
            control.cancel();
        }
    }

    fn stash(&self, key: Key, answer: Option<Value>) {
        if let Some(answer) = answer {
            self.state().stash.insert(key, answer);
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn owned(&self) -> MutexGuard<'_, Option<Owned>> {
        self.owned.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LockFile {
    pub(crate) path: Option<PathBuf>,
    pub(crate) id: Option<Holder>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Holder {
    #[cfg(unix)]
    File(u64, u64),
    Memory(u64),
}

pub(crate) struct Owned {
    _file: Option<File>,
    id: Option<Holder>,
}

impl Drop for Owned {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            claimed().retain(|held| *held != id);
        }
    }
}

struct OwnSlot {
    canceled: bool,
    result: Option<Result<Owned, JournalError>>,
}

struct CancelOwn {
    slot: Arc<Mutex<OwnSlot>>,
    armed: bool,
}

impl Drop for CancelOwn {
    fn drop(&mut self) {
        if self.armed {
            let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            slot.canceled = true;
            slot.result = None;
        }
    }
}

pub(crate) async fn own(lock: LockFile) -> Result<Owned, JournalError> {
    let Ok(runtime) = Handle::try_current() else {
        return own_blocking(&lock);
    };
    let slot = Arc::new(Mutex::new(OwnSlot {
        canceled: false,
        result: None,
    }));
    let mut cancel = CancelOwn {
        slot: Arc::clone(&slot),
        armed: true,
    };
    let worker = Arc::clone(&slot);
    runtime
        .spawn_blocking(move || {
            let mut slot = worker.lock().unwrap_or_else(PoisonError::into_inner);
            if !slot.canceled {
                slot.result = Some(own_blocking(&lock));
            }
        })
        .await
        .map_err(|source| JournalError::Io {
            context: String::from("lock journal"),
            source: io::Error::other(source),
        })?;
    cancel.armed = false;
    slot.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .result
        .take()
        .unwrap_or(Err(JournalError::InUse))
}

fn own_blocking(lock: &LockFile) -> Result<Owned, JournalError> {
    let file = lock.path.as_deref().map(locked).transpose()?;
    if let Some(id) = lock.id {
        let mut held = claimed();
        if held.contains(&id) {
            return Err(JournalError::InUse);
        }
        held.push(id);
    }
    Ok(Owned {
        _file: file,
        id: lock.id,
    })
}

pub(crate) fn drop_here() -> ! {
    resume_unwind(Box::new(REPLAYED_DROP))
}

fn claimed() -> MutexGuard<'static, Vec<Holder>> {
    static CLAIMED: Mutex<Vec<Holder>> = Mutex::new(Vec::new());
    CLAIMED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn locked(path: &Path) -> Result<File, JournalError> {
    let io = |source| JournalError::Io {
        context: format!("lock {}", path.display()),
        source,
    };
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(io)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err(JournalError::InUse),
        Err(TryLockError::Error(source)) => return Err(io(source)),
    }
    Ok(file)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Progress {
    cursor: usize,
    total: usize,
    stops: usize,
    armed: bool,
    diverged: bool,
}

impl Progress {
    fn settled(self) -> bool {
        self.diverged || (self.cursor >= self.total && self.stops == 0)
    }
}

struct State {
    run: Option<i64>,
    begun: bool,
    ended: bool,
    notified_end: bool,
    started_at: Option<Timestamp>,
    old: Vec<Stored>,
    answers: HashMap<Key, usize>,
    files: HashMap<Key, Vec<usize>>,
    unchecked: HashSet<usize>,
    stops: Vec<StopAt>,
    stopped: HashSet<usize>,
    releases: Vec<(usize, usize)>,
    sent: usize,
    divergence: Option<String>,
    cursor: usize,
    next_seq: u64,
    rounds: HashMap<u64, Key>,
    calls: Vec<(Value, Key)>,
    timers: Vec<(u64, Key)>,
    renders: Vec<(String, Render)>,
    stash: HashMap<Key, Value>,
    control: Option<RunControl>,
    stop_condition: Option<StopCondition>,
    breakpoint_hit: Option<BreakpointHit>,
    live_records: usize,
    observer: Option<Arc<dyn RecordObserver>>,
}

struct Render {
    key: Key,
    offered: Value,
    calls: HashMap<String, usize>,
}

impl State {
    fn note(&mut self, key: &Key, payload: &Value) {
        if let Some(round) = payload
            .get("Chat")
            .and_then(|chat| chat.get("round"))
            .and_then(Value::as_u64)
        {
            self.rounds.insert(round, key.clone());
        } else if let Some(call) = payload.get("ToolCall") {
            let call = Value::Array(
                ["tool", "args", "origin"]
                    .into_iter()
                    .map(|part| call.get(part).cloned().unwrap_or_default())
                    .collect::<Vec<_>>(),
            );
            self.calls.push((call, key.clone()));
        } else if let Some(seconds) = payload
            .get("Timer")
            .and_then(|timer| timer.get("seconds"))
            .and_then(Value::as_f64)
        {
            self.timers.push((seconds.to_bits(), key.clone()));
        } else if let Some(render) = payload.get("Render")
            && let Some(entry) = render.get("entry").and_then(Value::as_str)
        {
            self.renders.push((
                entry.to_owned(),
                Render {
                    key: key.clone(),
                    offered: render.get("offered").cloned().unwrap_or_default(),
                    calls: HashMap::new(),
                },
            ));
        }
    }

    fn settle(&mut self, key: &Key) {
        self.rounds.retain(|_, pending| pending != key);
        self.calls.retain(|(_, pending)| pending != key);
        self.timers.retain(|(_, pending)| pending != key);
        self.renders.retain(|(_, pending)| pending.key != *key);
    }

    fn claim(&self, key: Option<Key>) -> Claim {
        let Some(turn) = key.as_ref().and_then(|key| self.answers.get(key)).copied() else {
            return Claim::Live { key };
        };
        if self.stopped.contains(&turn) {
            return Claim::Stopped;
        }
        let stored = &self.old[turn];
        if dropped(stored) {
            return Claim::Dropped { turn };
        }
        Claim::Stored {
            turn,
            payload: stored.record.payload.clone(),
            answer: stored.answer.clone(),
        }
    }

    fn deliver(&mut self) {
        let Some(control) = &self.control else {
            return;
        };
        if self
            .stops
            .first()
            .is_some_and(|stop| usize::try_from(stop.after).is_ok_and(|after| after <= self.cursor))
        {
            return;
        }
        while let Some(&(at, release)) = self.releases.get(self.sent)
            && self.cursor >= release
        {
            let text = self.old[at].record.payload.get("text");
            if let Some(text) = text.and_then(Value::as_str) {
                let _ = control.send(text.to_owned());
            }
            self.sent += 1;
        }
    }
}

const SHOWN: usize = 200;

const DROPPED: &str = "Dropped";

const REPLAY_STALL: Duration = Duration::from_secs(30);

const NO_RUNTIME: &str = "a replay needs a Tokio runtime with its timer to bound its stalls";

const REPLAYED_DROP: &str = "the journal replays this effect's recorded drop";

async fn watch_replay(
    shared: Weak<Shared>,
    mut progress: watch::Receiver<Progress>,
    mut stall: Pin<Box<Sleep>>,
) {
    if progress
        .wait_for(|progress| progress.armed || progress.cursor > 0 || progress.settled())
        .await
        .is_err()
    {
        return;
    }
    loop {
        if progress.borrow_and_update().settled() {
            return;
        }
        stall.as_mut().reset(Instant::now() + REPLAY_STALL);
        let mut changed = pin!(progress.changed());
        let advanced = poll_fn(|cx| {
            if let Poll::Ready(changed) = changed.as_mut().poll(cx) {
                return Poll::Ready(changed.is_ok());
            }
            stall.as_mut().poll(cx).map(|()| false)
        })
        .await;
        if !advanced {
            if stall.is_elapsed()
                && let Some(shared) = shared.upgrade()
            {
                shared.stall();
            }
            return;
        }
    }
}

fn dropped(stored: &Stored) -> bool {
    stored.record.kind == RecordKind::Answer && stored.record.payload == DROPPED
}

fn key(record: &Record) -> Key {
    (record.task_id.clone(), record.task_seq)
}

fn releases(old: &[Stored], stops: &[StopAt]) -> Vec<(usize, usize)> {
    let mut releases = Vec::<(usize, usize)>::new();
    for at in (0..old.len()).filter(|at| message(&old[*at])) {
        let release = match releases.last() {
            Some(&(previous, release))
                if previous + 1 == at
                    && !stops
                        .iter()
                        .any(|stop| usize::try_from(stop.after) == Ok(at)) =>
            {
                release
            }
            _ => at,
        };
        releases.push((at, release));
    }
    releases
}

fn message(old: &Stored) -> bool {
    let record = &old.record;
    record.kind == RecordKind::Event
        && record.task_id == "0"
        && record.payload.get("kind").and_then(Value::as_str) == Some("inbox_message")
}

fn render(record: &Record) -> String {
    let payload = record.payload.to_string();
    let shown = match payload.char_indices().nth(SHOWN) {
        Some((end, _)) => format!("{}...", &payload[..end]),
        None => payload,
    };
    format!(
        "{} {}:{} {shown}",
        record.kind.as_str(),
        record.task_id,
        record.task_seq
    )
}

fn reads(effect: &Value) -> bool {
    effect.pointer("/Vfs/op").is_some_and(vfs::is_read)
}

fn expected_render_calls(offered: &Value, pack: &Value) -> usize {
    offered
        .as_array()
        .and_then(|offered| offered.iter().find(|sets| sets.get("pack") == Some(pack)))
        .map_or(0, |sets| {
            ["static_set", "dynamic_set"]
                .into_iter()
                .filter(|set| {
                    sets.get(*set)
                        .and_then(Value::as_array)
                        .is_some_and(|tools| !tools.is_empty())
                })
                .count()
        })
}

fn effects(count: u32) -> String {
    if count == 1 {
        "1 effect".to_owned()
    } else {
        format!("{count} effects")
    }
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::fs;
    use std::future::{Future, poll_fn};
    use std::num::NonZeroU32;
    use std::path::{Path, PathBuf};
    use std::pin::pin;
    use std::process;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use runvil::effect::Round;
    use runvil::event::Event;
    use runvil::harness::{
        FindTextPrompt, InferenceBroker, MemoryRecorder, OfflineBroker, PieceSink, Record,
        RecordKind, RunId, RunMeta, RunRecorder, StopAt, StopCheck, Timer,
    };
    use runvil::model::{
        Completion, CompletionOptions, CompletionResult, Message, ModelBinding, ModelCatalog,
        ModelId, ModelInfo, ThinkingMode,
    };
    use runvil::{
        BoxFuture, Error, Harness, Host, RunControl, RunSeed, RunSetup, Timestamp, ToolInfo,
    };
    use serde_json::{Map, Value, json};
    use tokio::sync::Notify;
    use tokio::time::{sleep, timeout};

    use super::{DbLock, Holder, LockFile, Rendered, Resumed, Session, own, own_blocking, reads};
    use crate::db::{Db, Stored};
    use crate::debug::RecordObserver;
    use crate::error::JournalError;
    use crate::inspect::RunStatus;
    use crate::journal::{ForkPoint, Journal, Launch};
    use crate::recorder::JournalRecorder;
    use crate::timer::JournalTimer;

    #[tokio::test]
    async fn a_binding_round_never_waits_in_line_for_the_journal_ahead_of_the_loop() {
        let db = Arc::new(DbLock::new(Db::open(Path::new(":memory:")).unwrap()));
        let session = Session::new(
            Arc::clone(&db),
            LockFile {
                path: None,
                id: None,
            },
            Launch {
                prompt: "desk.md".to_owned(),
                args: "{}".to_owned(),
                model: None,
            },
            None,
        );
        session.shared.state().run = Some(1);
        let model = ModelId::gateway("stub-model").unwrap();
        let reader = db.lock().await;
        let mut binding = pin!(session.shared.bind(&model));
        let mut appending = pin!(async { drop(db.lock().await) });
        let first = poll_fn(|cx| {
            Poll::Ready((
                binding.as_mut().poll(cx).is_pending(),
                appending.as_mut().poll(cx).is_pending(),
            ))
        })
        .await;
        drop(reader);

        let appended = timeout(Duration::from_secs(1), appending).await;

        assert_eq!((first, appended), ((true, true), Ok(())));
    }

    #[tokio::test(start_paused = true)]
    async fn a_zero_record_replay_with_a_stop_stalls_once_armed() {
        let db = Arc::new(DbLock::new(Db::open(Path::new(":memory:")).unwrap()));
        let stop = StopAt {
            after: 0,
            check: 1,
            at: StopCheck::BeforeStep,
            reached: 0,
        };
        let session = Session::new(
            db,
            LockFile {
                path: None,
                id: None,
            },
            Launch {
                prompt: "desk.md".to_owned(),
                args: "{}".to_owned(),
                model: None,
            },
            Some(Resumed {
                run: Some(1),
                fork_parent: None,
                started_at: Timestamp::from_unix_millis(0),
                seed: RunSeed::from_bytes([0; 32]),
                records: Vec::new(),
                stops: Vec::from([stop]),
            }),
        );
        session.shared.state().control = Some(test_control());
        session.shared.begin(RunId::from_raw(1)).unwrap();
        session.shared.arm_stall();
        sleep(Duration::from_secs(31)).await;

        assert_eq!(
            (
                session.shared.diverged(),
                session.shared.state().divergence.clone(),
            ),
            (
                true,
                Some(
                    "replay stalled after the journal's 0 records of run 1, before its stop at \
                     check 1 before_step after record 0: it made no progress for 30 s"
                        .to_owned()
                ),
            )
        );
    }

    #[tokio::test]
    async fn an_inbox_message_at_record_zero_waits_for_a_stop_at_record_zero() {
        let db = Arc::new(DbLock::new(Db::open(Path::new(":memory:")).unwrap()));
        let stop = StopAt {
            after: 0,
            check: 1,
            at: StopCheck::BeforeStep,
            reached: 0,
        };
        let session = Session::new(
            db,
            LockFile {
                path: None,
                id: None,
            },
            Launch {
                prompt: "desk.md".to_owned(),
                args: "{}".to_owned(),
                model: None,
            },
            Some(Resumed {
                run: Some(1),
                fork_parent: None,
                started_at: Timestamp::from_unix_millis(0),
                seed: RunSeed::from_bytes([0; 32]),
                records: Vec::from([Stored {
                    record: Record {
                        task_id: "0".to_owned(),
                        task_seq: 0,
                        kind: RecordKind::Event,
                        effect_id: None,
                        payload: json!({
                            "kind": "inbox_message",
                            "text": "hello",
                        }),
                    },
                    answer: None,
                }]),
                stops: Vec::from([stop]),
            }),
        );
        session.shared.state().control = Some(test_control());
        session.shared.begin(RunId::from_raw(1)).unwrap();
        let before_stop = session.shared.state().sent;
        let live = session.shared.stopped(stop);
        let after_stop = session.shared.state().sent;
        session.shared.leave();

        assert_eq!((before_stop, live, after_stop), (0, Ok(false), 1));
    }

    #[test]
    fn only_the_seven_read_operations_count_as_reads() {
        let kinds = [
            "Write",
            "Append",
            "Read",
            "ReadNumbered",
            "StrReplace",
            "Delete",
            "Glob",
            "Exists",
            "Stat",
            "List",
            "ReadRange",
            "Mkdir",
            "Remove",
            "Rename",
            "Copy",
        ];
        let read = kinds
            .into_iter()
            .filter(|kind| {
                let op = Map::from_iter([(String::from(*kind), json!({}))]);
                reads(&json!({ "Vfs": { "call": 1, "op": Value::Object(op) } }))
            })
            .collect::<Vec<_>>();

        assert_eq!(
            read,
            [
                "Read",
                "ReadNumbered",
                "Glob",
                "Exists",
                "Stat",
                "List",
                "ReadRange"
            ]
        );
    }

    #[tokio::test]
    async fn concurrent_renders_for_same_entry_do_not_overwrite_each_other() {
        let db = Arc::new(DbLock::new(Db::open(Path::new(":memory:")).unwrap()));
        let pack = json!("pack_a");
        let offered = json!([{
            "pack": pack,
            "static_set": [{ "name": "t" }],
            "dynamic_set": []
        }]);
        let ask = |task_id: &str| Stored {
            record: Record {
                kind: RecordKind::Effect,
                task_id: String::from(task_id),
                task_seq: 1,
                effect_id: Some(1),
                payload: json!({
                    "Render": {
                        "entry": "sub.md",
                        "offered": offered
                    }
                }),
            },
            answer: None,
        };
        let answer = |task_id: &str, tool: &str| Stored {
            record: Record {
                kind: RecordKind::Answer,
                task_id: String::from(task_id),
                task_seq: 1,
                effect_id: Some(1),
                payload: json!({
                    "Render": [{
                        "pack": pack,
                        "static_set": [{
                            "name": tool,
                            "description": "tool",
                            "input_schema": { "type": "object" }
                        }],
                        "dynamic_set": []
                    }]
                }),
            },
            answer: None,
        };
        let session = Session::new(
            db,
            LockFile {
                path: None,
                id: None,
            },
            Launch {
                prompt: String::from("desk.md"),
                args: String::from("{}"),
                model: None,
            },
            Some(Resumed {
                run: Some(1),
                fork_parent: None,
                started_at: Timestamp::from_unix_millis(0),
                seed: RunSeed::from_bytes([0; 32]),
                records: Vec::from([
                    ask("task_a"),
                    ask("task_b"),
                    answer("task_a", "tool_a"),
                    answer("task_b", "tool_b"),
                ]),
                stops: Vec::new(),
            }),
        );
        {
            let mut state = session.shared.state();
            let ask_a = state.old[0].record.payload.clone();
            let ask_b = state.old[1].record.payload.clone();
            state.note(&(String::from("task_a"), 1), &ask_a);
            state.note(&(String::from("task_b"), 1), &ask_b);
        }

        let first = match session.shared.claim_render("sub.md", &pack) {
            Rendered::Stored { turn, tools } => (
                turn,
                tools.into_iter().map(|tool| tool.name).collect::<Vec<_>>(),
            ),
            _ => panic!("expected first render to match stored tools"),
        };
        let second = match session.shared.claim_render("sub.md", &pack) {
            Rendered::Stored { turn, tools } => (
                turn,
                tools.into_iter().map(|tool| tool.name).collect::<Vec<_>>(),
            ),
            _ => panic!("expected second render to match stored tools"),
        };

        assert_eq!(first, (2, Vec::from([String::from("tool_a")])));
        assert_eq!(second, (3, Vec::from([String::from("tool_b")])));
    }

    #[tokio::test]
    async fn resumed_timer_returns_started_at_until_live() {
        let db = Arc::new(DbLock::new(
            Db::open(Path::new(":memory:")).expect("in-memory db opens"),
        ));
        let recorded = Timestamp::from_unix_millis(1_000);
        let live = Timestamp::from_unix_millis(9_000);
        let session = Session::new(
            db,
            LockFile {
                path: None,
                id: None,
            },
            Launch {
                prompt: String::from("desk.md"),
                args: String::from("{}"),
                model: None,
            },
            Some(Resumed {
                run: Some(1),
                fork_parent: None,
                started_at: recorded,
                seed: RunSeed::from_bytes([0; 32]),
                records: Vec::new(),
                stops: Vec::new(),
            }),
        );
        let timer = JournalTimer::new(Arc::clone(&session.shared), Arc::new(FixedTimer(live)));

        let before_begin = timer.now();
        session
            .shared
            .begin(RunId::from_raw(1))
            .expect("zero-record resume begins");
        let after_begin = timer.now();

        assert_eq!((before_begin, after_begin), (recorded, live));
    }

    #[tokio::test]
    async fn bind_retries_after_an_earlier_attempt_could_not_persist() {
        let mut db = Db::open(Path::new(":memory:")).expect("in-memory db opens");
        let launch = Launch {
            prompt: String::from("desk.md"),
            args: String::from("{}"),
            model: None,
        };
        let run = db
            .begin(
                &launch,
                RunSeed::from_bytes([0; 32]),
                Timestamp::from_unix_millis(1_000),
                None,
                0,
            )
            .expect("run inserts");
        let db = Arc::new(DbLock::new(db));
        let session = Session::new(
            Arc::clone(&db),
            LockFile {
                path: None,
                id: None,
            },
            launch,
            None,
        );
        let model = ModelId::new(ModelId::GATEWAY, "gpt-5").expect("gateway model id");

        session.shared.bind(&model).await;
        session
            .shared
            .begin(RunId::from_raw(run))
            .expect("run begins");
        session.shared.bind(&model).await;

        let stored = db.lock().await.run(run).expect("run reloads").launch.model;
        assert_eq!(stored, Some(String::from("gpt-5")));
    }

    #[tokio::test]
    async fn dropping_an_in_flight_own_releases_the_lock_before_returning() {
        // lint-allow(fixed-temp-path): AGENTS.md requires temp paths named from test label and pid
        let path = env::temp_dir().join(format!("run-journal-cancel-own-{}.db-lck", process::id()));
        // lint-allow(drop-call-result): best-effort removal of stale lock file before test
        let _ = fs::remove_file(&path);
        let lock = LockFile {
            path: Some(path.clone()),
            id: Some(Holder::Memory(u64::MAX)),
        };
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..32 {
            let mut acquiring = Box::pin(own(lock.clone()));
            let _ = acquiring.as_mut().poll(&mut cx);
            drop(acquiring);
            let held = own(lock.clone())
                .await
                .expect("lock is free after dropping own");
            drop(held);
        }
        // lint-allow(drop-call-result): best-effort cleanup of test lock file
        let _ = fs::remove_file(&path);
    }

    #[tokio::test]
    async fn contended_fork_drop_closes_row_once_db_unlocks_and_allows_next_start() {
        let path = temp_journal_path("contended_fork_drop");
        let journal = Journal::open(&path).await.unwrap();
        let launch = Launch {
            prompt: String::from("one.md"),
            args: String::from("{}"),
            model: None,
        };
        let parent_id = run_one_step(&journal, &launch).await;

        let entered = Arc::new(Notify::new());
        let mut notified = Box::pin(entered.notified());
        notified.as_mut().enable();

        let fork_session = journal
            .fork(parent_id, ForkPoint::Record(0), None)
            .await
            .unwrap();
        let observer = Arc::new(EndCounter::default());
        fork_session.set_observer(Arc::clone(&observer) as Arc<dyn RecordObserver>);
        let setup = fork_session
            .setup(
                Arc::new(PendingChatBroker {
                    entered: Arc::clone(&entered),
                }),
                Arc::new(FixedTimer(Timestamp::from_unix_millis(2_000))),
            )
            .unwrap();
        let wrap = fork_session.clone();
        let host = Host::builder(FindTextPrompt::new("one.md", ONE_STEP_PROMPT))
            .with_rust_plugin(move |reg| wrap.wrap_packs(reg))
            .build();
        let parsed = host.parse("one.md").unwrap();
        let harness = Harness::new(host, parsed, setup);
        fork_session.bind_control(harness.control()).unwrap();

        let task = tokio::spawn(async move { harness.run().await });
        notified.await;
        let fork_id = fork_session.run_id().expect("fork run id assigned");

        let held = fork_session.shared.db.lock().await;
        task.abort();
        let _ = task.await;

        assert!(!fork_session.shared.state().ended);
        assert_eq!(observer.ended.load(Ordering::SeqCst), 1);
        assert!(matches!(
            own_blocking(&fork_session.shared.lock),
            Err(JournalError::InUse)
        ));

        drop(held);

        assert_eq!(journal.unfinished().await.unwrap(), None);
        let fork_info = journal.run_info(fork_id).await.unwrap();
        assert_eq!(fork_info.status, RunStatus::Failed);
        assert!(fork_session.shared.state().ended);
        assert_eq!(observer.ended.load(Ordering::SeqCst), 1);

        let next_id = run_one_step(&journal, &launch).await;
        assert_eq!(next_id.get(), fork_id.get() + 1);

        drop(fork_session);
        drop(journal);
        remove_temp_journal(&path);
    }

    #[tokio::test]
    async fn contended_fork_drop_outside_tokio_runtime_closes_row_via_thread() {
        let path = temp_journal_path("contended_fork_drop_thread");
        let journal = Journal::open(&path).await.unwrap();
        let launch = Launch {
            prompt: String::from("one.md"),
            args: String::from("{}"),
            model: None,
        };
        let parent_id = run_one_step(&journal, &launch).await;

        let fork_session = journal
            .fork(parent_id, ForkPoint::Record(0), None)
            .await
            .unwrap();
        let recorder = JournalRecorder::new(Arc::clone(&fork_session.shared));
        let fork_id = recorder
            .begin_run(RunMeta {
                started_at: Timestamp::from_unix_millis(3_000),
                seed: RunSeed::from_bytes([7; 32]),
            })
            .await
            .unwrap();

        let held = fork_session.shared.db.lock().await;
        std::thread::spawn(move || drop(recorder)).join().unwrap();

        assert!(!fork_session.shared.state().ended);
        assert!(matches!(
            own_blocking(&fork_session.shared.lock),
            Err(JournalError::InUse)
        ));

        drop(held);

        assert_eq!(journal.unfinished().await.unwrap(), None);
        assert_eq!(
            journal.run_info(fork_id).await.unwrap().status,
            RunStatus::Failed
        );
        assert!(fork_session.shared.state().ended);

        let next_id = run_one_step(&journal, &launch).await;
        assert_eq!(next_id.get(), fork_id.get() + 1);

        drop(fork_session);
        drop(journal);
        remove_temp_journal(&path);
    }

    const ONE_STEP_PROMPT: &str = "\
---
name: one
description: One step prompt
runvil: 0
---

## Run

```lua
return models.infer('hello')
```
";

    fn temp_journal_path(test: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = env::temp_dir().join(format!(
            "run-journal-session-{test}-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join("journal.db")
    }

    fn remove_temp_journal(path: &Path) {
        if let Some(dir) = path.parent() {
            // lint-allow(drop-call-result): best-effort cleanup of test directory
            let _ = fs::remove_dir_all(dir);
        }
    }

    async fn run_one_step(journal: &Journal, launch: &Launch) -> RunId {
        let session = journal.start(launch.clone());
        let setup = session
            .setup(
                Arc::new(ReplyBroker),
                Arc::new(FixedTimer(Timestamp::from_unix_millis(1_000))),
            )
            .unwrap();
        let wrap = session.clone();
        let host = Host::builder(FindTextPrompt::new("one.md", ONE_STEP_PROMPT))
            .with_rust_plugin(move |reg| wrap.wrap_packs(reg))
            .build();
        let parsed = host.parse("one.md").unwrap();
        let harness = Harness::new(host, parsed, setup);
        session.bind_control(harness.control()).unwrap();
        let report = harness.run().await.unwrap();
        assert_eq!(report.result.unwrap(), "ok");
        report.run_id
    }

    #[derive(Default)]
    struct EndCounter {
        ended: AtomicUsize,
    }

    impl RecordObserver for EndCounter {
        fn on_record(
            &self,
            _run: RunId,
            _seq: u64,
            _record: &Record,
            _event: Option<&Event>,
            _replayed: bool,
        ) {
        }

        fn on_run_end(&self, _run: RunId, _result: &Result<String, Error>) {
            self.ended.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct ReplyBroker;

    impl InferenceBroker for ReplyBroker {
        fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
            let window = NonZeroU32::new(131_072).unwrap();
            let catalog = ModelCatalog::new([ModelInfo::new(
                ModelId::gateway("stub-model").unwrap(),
                "stub",
                window,
                ThinkingMode::Never,
            )]);
            Box::pin(async move { catalog })
        }

        fn supports_streaming(&self) -> bool {
            false
        }

        fn chat(
            &self,
            _binding: ModelBinding,
            _messages: Vec<Message>,
            _tools: Vec<Arc<ToolInfo>>,
            _options: CompletionOptions,
            _round: Round,
            _on_piece: Option<PieceSink>,
        ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
            Box::pin(async move {
                Completion::from_result(CompletionResult::Text(String::from("ok")), "stub-model")
                    .map(Box::new)
            })
        }
    }

    struct PendingChatBroker {
        entered: Arc<Notify>,
    }

    impl InferenceBroker for PendingChatBroker {
        fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
            ReplyBroker.models()
        }

        fn supports_streaming(&self) -> bool {
            false
        }

        fn chat(
            &self,
            _binding: ModelBinding,
            _messages: Vec<Message>,
            _tools: Vec<Arc<ToolInfo>>,
            _options: CompletionOptions,
            _round: Round,
            _on_piece: Option<PieceSink>,
        ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
            let entered = Arc::clone(&self.entered);
            Box::pin(async move {
                entered.notify_waiters();
                std::future::pending().await
            })
        }
    }

    struct FixedTimer(Timestamp);

    impl Timer for FixedTimer {
        fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
            Box::pin(tokio::time::sleep(duration))
        }

        fn now(&self) -> Timestamp {
            self.0
        }
    }

    struct StubTimer;

    impl Timer for StubTimer {
        fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
            Box::pin(tokio::time::sleep(duration))
        }
    }

    fn test_control() -> RunControl {
        let host = Host::builder(Arc::new(|_: &str| {
            Ok("---\nname: stub\ndescription: stub\nrunvil: 0\n---\n\n## Only\n\n```lua\nreturn ''\n```\n".to_owned())
        }))
        .build();
        let prompt = host.parse("stub").unwrap();
        Harness::new(
            host,
            prompt,
            RunSetup::new(MemoryRecorder::new(), OfflineBroker, StubTimer),
        )
        .control()
    }
}
