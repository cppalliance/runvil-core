use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::future::{Future, poll_fn};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;
use std::time::Duration;

use runvil::event::Event;
use runvil::harness::{
    BrokerSource, InferenceBroker, LiveServices, Record, RecordKind, RunId, RunMeta, StopAt,
    StopCheck, Timer, make_recorder_error,
};
use runvil::model::ModelId;
use runvil::plugin::PackRegistry;
use runvil::{Error, Harness, Host, PromptFinder, RunControl, RunSeed, RunSetup, Timestamp};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, Notify, OnceCell, watch};
use tokio::task::unconstrained;
use tokio::time::{Instant, Sleep, sleep};

use crate::db::{Db, Stored};
use crate::debug::{BreakpointHit, RecordObserver, SafePause, StopCondition};
use crate::error::JournalError;
use crate::journal::Launch;
use crate::recorder::JournalRecorder;

mod history;
mod startup;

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
    /// Use this setup directly with [`Harness::new`]. The Harness binds
    /// control, records typed answers, and gates live work on this history.
    /// A fresh run or a fork at record zero inherits the broker's model
    /// selection and roles. A name in [`Launch::model`] replaces only the
    /// selected model with a Gateway ID. Use [`RunSetup::selected_model`]
    /// to supply an exact ID instead.
    ///
    /// On resume or a fork with a prefix, setup skips the broker's selection
    /// and leaves both fields empty. At startup the journal checks overrides against
    /// the saved choices and restores the original selection and roles. If
    /// interrupted before saving the catalog, the run lists models again.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the configured model identifier is invalid.
    pub fn setup(
        &self,
        broker: Arc<dyn InferenceBroker>,
        timer: Arc<dyn Timer>,
    ) -> Result<RunSetup, Error> {
        let recorder = Arc::new(JournalRecorder::new(Arc::clone(&self.shared)));
        if self.shared.restores_config() {
            return Ok(self.configure(RunSetup::restored(
                recorder,
                BrokerSource::Ready(broker),
                timer,
            )));
        }
        let mut setup = RunSetup::new(recorder, broker, timer);
        if let Some(name) = &self.shared.launch.model {
            setup.selected_model = Some(ModelId::gateway(name)?);
        }
        Ok(self.configure(setup))
    }

    /// Use when [`Self::recorded_models`] returns `Some`. Restore saved
    /// models and resolve a broker only for live inference.
    /// The same services prepare live tools and renders.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if the saved catalog is missing or invalid. For
    /// discovery, including a resume interrupted before the snapshot was
    /// saved, use [`Self::setup`].
    pub fn setup_deferred(
        &self,
        services: Arc<dyn LiveServices>,
        timer: Arc<dyn Timer>,
    ) -> Result<RunSetup, Error> {
        if self.recorded_models()?.is_none() {
            return Err(make_recorder_error(
                "deferred setup requires saved models; use setup with a ready broker for model discovery",
            ));
        }
        Ok(self.configure(RunSetup::restored(
            Arc::new(JournalRecorder::new(Arc::clone(&self.shared))),
            BrokerSource::Deferred(services),
            timer,
        )))
    }

    fn configure(&self, setup: RunSetup) -> RunSetup {
        RunSetup {
            args: self.shared.launch.args.clone(),
            seed: self.shared.seed,
            stops: self.shared.stops.clone(),
            ..setup.history(self.shared.clone())
        }
    }

    /// True when the terminal transaction committed but the WAL could not
    /// be truncated. Retry `Journal::checkpoint` after releasing readers.
    #[must_use]
    pub fn checkpoint_pending(&self) -> bool {
        self.shared.checkpoint_pending.load(Ordering::Acquire)
    }

    /// Builds a standalone [`Harness`] from the supplied registry.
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
        if self.shared.state().control.is_some() {
            return Err(make_recorder_error(JournalError::Begun));
        }
        Ok(Harness::new(host, prompt, setup))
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

    /// Reports whether replay of recorded entries and stops is still in progress.
    #[must_use]
    pub fn replaying(&self) -> bool {
        !self.shared.progress.borrow().settled()
    }

    /// Returns `true` once all recorded entries and stops have been replayed,
    /// or `false` on divergence. An empty prefix with no stops settles
    /// immediately, even before the Harness starts. A fully recorded run
    /// can also settle without performing any live work.
    pub async fn replayed(&self) -> bool {
        self.shared.replayed().await
    }

    pub(crate) fn new(
        db: Arc<DbLock>,
        lock: LockFile,
        launch: Launch,
        resumed: Option<Resumed>,
    ) -> Self {
        let (run, fork_parent, started_at, seed, old, stops, manifest) = match resumed {
            Some(resumed) => (
                resumed.run,
                resumed.fork_parent,
                Some(resumed.started_at),
                Some(resumed.seed),
                resumed.records,
                resumed.stops,
                resumed.manifest.unwrap_or_default(),
            ),
            None => (None, None, None, None, Vec::new(), Vec::new(), Value::Null),
        };
        // Startup rebuilds the working manifest before begin_run. Remember
        // the version read at resume without retaining a second source graph.
        let resume_stamp = run.map(|_| manifest_stamp(&manifest));
        let answers = old
            .iter()
            .enumerate()
            .filter(|(_, old)| old.record.kind == RecordKind::Answer)
            .map(|(index, old)| (key(&old.record), index))
            .collect::<HashMap<_, _>>();
        let parents = old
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
                && let Some(key) = parents.get(&call)
            {
                files.entry(key.clone()).or_default().push(index);
            }
        }
        let (inputs, divergence) = match inputs(&old) {
            Ok(inputs) => (inputs, None),
            Err(reason) => (Inputs::default(), Some(reason)),
        };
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
        if let Some(cancel) = inputs.cancel {
            // Cancellation, like a stop, must abort these flights itself.
            // A ready Dropped future could otherwise land one step early.
            stopped.extend(old.iter().enumerate().filter_map(|(index, row)| {
                (dropped(row) && u64::try_from(index).is_ok_and(|i| i >= cancel.after))
                    .then_some(index)
            }));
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
                manifest: Mutex::new(manifest),
                resume_stamp,
                unread: Mutex::default(),
                checkpoint_pending: AtomicBool::new(false),
                bound,
                seed,
                fork_parent,
                replayed_prefix_len: u64::try_from(total).unwrap_or(u64::MAX),
                stops: stops.clone(),
                cancel: inputs.cancel,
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
                    staged: None,
                    pending_cancel: None,
                    effect_ids: HashMap::new(),
                    safe: SafePause::default(),
                    deferred: None,
                    stops,
                    stopped,
                    releases: inputs.releases,
                    sent: 0,
                    divergence,
                    cursor: 0,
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
    pub(crate) manifest: Option<Value>,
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
    shared: Arc<Shared>,
    owned: Option<Arc<Owned>>,
}

impl DeferredClose {
    fn new(shared: Arc<Shared>, owned: Arc<Owned>) -> Self {
        shared.db.closing.send_modify(|pending| *pending += 1);
        DeferredClose {
            shared,
            owned: Some(owned),
        }
    }

    fn finish(self, run: i64, reason: &str) {
        let mut db = self.shared.db.blocking_lock();
        if db.end(run, "failed", reason, None).is_ok() {
            self.shared.mark_ended();
            self.shared.checkpoint_blocking(&db);
        }
    }
}

impl Drop for DeferredClose {
    fn drop(&mut self) {
        drop(self.owned.take());
        self.shared.db.closing.send_modify(|pending| *pending -= 1);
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
    pub(crate) manifest: Mutex<Value>,
    resume_stamp: Option<u64>,
    pub(crate) unread: Mutex<Vec<String>>,
    pub(crate) checkpoint_pending: AtomicBool,
    pub(crate) db: Arc<DbLock>,
    pub(crate) launch: Launch,
    lock: LockFile,
    owned: Mutex<Option<Arc<Owned>>>,
    claimed: AtomicBool,
    bound: OnceCell<()>,
    seed: Option<RunSeed>,
    fork_parent: Option<i64>,
    replayed_prefix_len: u64,
    stops: Vec<StopAt>,
    cancel: Option<StopAt>,
    progress: watch::Sender<Progress>,
    state: Mutex<State>,
}

pub(crate) type Key = (String, u32);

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
            let safe = state.safe.observe(record);
            if state.breakpoint_hit.is_some() {
                return;
            }
            state.live_records += 1;
            let deferred = state.deferred.is_some();
            let Some(mut hit) = state.deferred.take().or_else(|| {
                state
                    .stop_condition
                    .as_ref()?
                    .evaluate(seq, state.live_records, record, event)
            }) else {
                return;
            };
            if !safe {
                state.deferred = Some(hit);
                return;
            }
            if deferred {
                // Keep the first match's task and reason, but include every
                // record needed to settle the last pending operation.
                hit.pause_seq = seq.saturating_add(1);
                hit.reason = format!("{}; deferred to record {}", hit.reason, hit.pause_seq);
            }
            state.breakpoint_hit = Some(hit);
            state.control.clone()
        };
        if let Some(control) = cancel {
            control.cancel();
        }
    }

    pub(crate) fn claim(&self) -> bool {
        self.claimed.swap(true, Ordering::SeqCst)
    }

    pub(crate) async fn own(&self) -> Result<(), JournalError> {
        let (run, read, controlled, started_at) = {
            let state = self.state();
            if let Some(reason) = &state.divergence {
                return Err(JournalError::Corrupt(reason.clone()));
            }
            (
                state.run,
                state.old.len(),
                state.control.is_some(),
                state.started_at,
            )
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
            // Records and stops are append-only. Startup can change before
            // either stream grows, for example when another writer prepares
            // its models and exits before the first step.
            if row.launch != self.launch
                || Some(row.started_at) != started_at
                || Some(row.seed()?) != self.seed
                || db.count(run)? != (read, self.stops.len())
                || Some(manifest_stamp(&db.manifest(run)?.unwrap_or_default())) != self.resume_stamp
            {
                return Err(JournalError::Changed(run));
            }
        } else if let Some(parent) = self.fork_parent {
            let mut manifest = self.manifest.lock().unwrap_or_else(PoisonError::into_inner);
            crate::journal::validate_parent(&mut db, parent, &manifest)?;
            if let Some(fields) = manifest.as_object_mut() {
                fields.remove("parent_stamp");
            }
        } else if let Some(latest) = db.latest()?
            && !latest.ended
        {
            return Err(JournalError::Unfinished(latest.id));
        }
        drop(db);
        *self.owned() = Some(Arc::new(file));
        Ok(())
    }

    pub(crate) async fn checkpoint(self: &Arc<Self>) {
        // A canceled waiter cannot release the lease under a busy SQLite worker.
        let owned = self.owned().clone();
        let shared = Arc::clone(self);
        let worker = tokio::task::spawn_blocking(move || {
            let _owned = owned;
            shared.checkpoint_blocking(&shared.db.blocking_lock());
        });
        if worker.await.is_err() {
            self.checkpoint_pending.store(true, Ordering::Release);
        }
    }

    fn checkpoint_blocking(&self, db: &Db) {
        // Busy readers and checkpoint errors do not undo the terminal commit.
        let pending = !matches!(db.checkpoint(), Ok(true));
        self.checkpoint_pending.store(pending, Ordering::Release);
    }

    pub(crate) async fn refuse(self: &Arc<Self>) {
        self.progress
            .send_modify(|progress| progress.diverged = true);
        // An early refusal can precede ownership. Only wait if this
        // recorder actually opened a child that needs to be closed.
        if self.release_or_defer_close() {
            self.db.settled().await;
        }
    }

    pub(crate) fn leave(self: &Arc<Self>) {
        self.release_or_defer_close();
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

    fn release_or_defer_close(self: &Arc<Self>) -> bool {
        let Some(owned) = self.owned().take() else {
            return false;
        };
        let Some((run_id, reason, begun)) = self.pending_aborted_fork() else {
            return false;
        };
        // Even an uncontended connection can wait on a reader during TRUNCATE.
        // Register the close before returning from Drop so the next reader or
        // writer waits for both the commit and release of the lease.
        let deferred = DeferredClose::new(Arc::clone(self), owned);
        let reason_for_db = reason.clone();
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn_blocking(move || deferred.finish(run_id, &reason_for_db));
        } else {
            std::thread::spawn(move || deferred.finish(run_id, &reason_for_db));
        }
        if begun {
            let failed = Err(make_recorder_error(reason));
            self.notify_run_end(RunId::from_raw(run_id), &failed);
        }
        true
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
        let mut staged = state.staged.take();
        // An unstarted effect may still need its full request detail.
        // In that case put the checkpoint on its immediately following drop.
        if staged.is_none()
            && (record.kind == RecordKind::Event
                || (record.kind == RecordKind::Answer && record.payload == DROPPED))
            && let Some(point) = state.pending_cancel.take()
        {
            staged = Some(serde_json::json!({
                "cancel": {"after": point.after, "check": point.check, "at": point.at.as_str()}
            }));
        }
        if let Some(divergence) = &state.divergence {
            return Observed::Diverged(divergence.clone());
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
            let seq = state.next_seq;
            state.next_seq += 1;
            return Observed::Live {
                seq,
                answer: staged,
            };
        }
        let kept = &state.old[state.cursor];
        let difference = if !state.matches_record(record, &kept.record) {
            Some(format!(
                "the journal holds {}, the run produced {}",
                render(&kept.record),
                render(record)
            ))
        } else if kept.answer != staged {
            Some(format!(
                "the typed detail differs for {} {}:{}",
                record.kind.as_str(),
                record.task_id,
                record.task_seq
            ))
        } else {
            None
        };
        if let Some(difference) = difference {
            let divergence = format!(
                "replay diverged at record {} of run {}: {difference}",
                state.cursor,
                state.run.unwrap_or_default()
            );
            state.divergence = Some(divergence.clone());
            self.progress
                .send_modify(|progress| progress.diverged = true);
            return Observed::Diverged(divergence);
        }
        if let (Some(current), Some(saved)) = (record.effect_id, kept.record.effect_id) {
            match record.kind {
                RecordKind::Effect => {
                    state.effect_ids.insert(current, saved);
                }
                RecordKind::Answer => {
                    state.effect_ids.remove(&current);
                }
                RecordKind::Event => {}
            }
        }
        // Replay updates the safety boundary but cannot trigger a breakpoint.
        state.safe.observe(record);
        let seq = u64::try_from(state.cursor).unwrap_or(u64::MAX);
        state.cursor += 1;
        state.deliver();
        self.progress
            .send_modify(|progress| progress.cursor = state.cursor);
        Observed::Replayed {
            seq,
            stored_answer: staged,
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

    pub(crate) fn stopped(&self, stop: StopAt) -> Result<bool, String> {
        let mut state = self.state();
        if let Some(divergence) = &state.divergence {
            return Err(divergence.clone());
        }
        if state.stops.first() == Some(&stop) {
            state.safe.stop(stop);
            state.stops.remove(0);
            state.deliver();
            let stops = state.stops.len();
            self.progress.send_modify(|progress| progress.stops = stops);
            return Ok(false);
        }
        if state.cursor == state.old.len() && state.stops.is_empty() {
            state.safe.stop(stop);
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

    pub(crate) fn diverged(&self) -> bool {
        self.progress.borrow().diverged
    }

    /// The serial recorder cannot wait for a stop it must itself append.
    pub(crate) fn prefix_complete(&self) -> bool {
        let progress = self.progress.borrow();
        progress.settled() && !progress.diverged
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

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn owned(&self) -> MutexGuard<'_, Option<Arc<Owned>>> {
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

fn claimed() -> MutexGuard<'static, Vec<Holder>> {
    static CLAIMED: Mutex<Vec<Holder>> = Mutex::new(Vec::new());
    CLAIMED.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn locked(path: &Path) -> Result<File, JournalError> {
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
    staged: Option<Value>,
    pending_cancel: Option<StopAt>,
    effect_ids: HashMap<u64, u64>,
    safe: SafePause,
    deferred: Option<BreakpointHit>,
    stops: Vec<StopAt>,
    stopped: HashSet<usize>,
    releases: Vec<(usize, usize)>,
    sent: usize,
    divergence: Option<String>,
    cursor: usize,
    next_seq: u64,
    control: Option<RunControl>,
    stop_condition: Option<StopCondition>,
    breakpoint_hit: Option<BreakpointHit>,
    live_records: usize,
    observer: Option<Arc<dyn RecordObserver>>,
}

impl State {
    fn matches_record(&self, current: &Record, saved: &Record) -> bool {
        if current.kind != saved.kind
            || current.task_id != saved.task_id
            || current.task_seq != saved.task_seq
        {
            return false;
        }
        match (current.kind, current.effect_id, saved.effect_id) {
            (RecordKind::Event, None, None) => {}
            (RecordKind::Effect, Some(id), Some(old)) => {
                if self.effect_ids.contains_key(&id) || self.effect_ids.values().any(|&v| v == old)
                {
                    return false;
                }
                // Only the parent's id is run-local. Compare the entire
                // operation, even when the two sets of ids overlap.
                if let Some(call) = current.payload.pointer("/Vfs/call") {
                    let Some(&parent) = call.as_u64().and_then(|id| self.effect_ids.get(&id))
                    else {
                        return false;
                    };
                    if call.as_u64() != Some(parent) {
                        let mut payload = current.payload.clone();
                        payload["Vfs"]["call"] = Value::from(parent);
                        return payload == saved.payload;
                    }
                }
            }
            (RecordKind::Answer, Some(id), Some(old)) if self.effect_ids.get(&id) == Some(&old) => {
            }
            _ => return false,
        }
        current.payload == saved.payload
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

fn manifest_stamp(manifest: &Value) -> u64 {
    let mut hash = DefaultHasher::new();
    manifest.hash(&mut hash);
    hash.finish()
}

fn dropped(stored: &Stored) -> bool {
    stored.record.kind == RecordKind::Answer && stored.record.payload == DROPPED
}

fn key(record: &Record) -> Key {
    (record.task_id.clone(), record.task_seq)
}

#[derive(Default)]
struct Inputs {
    releases: Vec<(usize, usize)>,
    cancel: Option<StopAt>,
}

/// Only the driver can mark an external message. Lua also produces
/// inbox events, and an adjacent pair need not belong to one batch.
fn inputs(old: &[Stored]) -> Result<Inputs, String> {
    let mut inputs = Inputs::default();
    for (index, row) in old.iter().enumerate() {
        if row.record.kind != RecordKind::Event && !dropped(row) {
            continue;
        }
        let Some(detail) = &row.answer else { continue };
        let invalid = || format!("invalid control input at record {index}");
        if let Some(after) = detail.get("send_after") {
            let release = after
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(invalid)?;
            if row.record.kind != RecordKind::Event
                || inputs.cancel.is_some()
                || row.record.task_id != "0"
                || row.record.payload["kind"] != "inbox_message"
                || !row.record.payload["text"].is_string()
                || release > index
                || inputs.releases.last().is_some_and(|&(prior, batch)| {
                    if release == batch {
                        index != prior + 1
                    } else {
                        release <= prior
                    }
                })
            {
                return Err(invalid());
            }
            inputs.releases.push((index, release));
        }
        if let Some(cancel) = detail.get("cancel") {
            let after = cancel["after"].as_u64().ok_or_else(invalid)?;
            let first = usize::try_from(after).map_err(|_| invalid())?;
            if inputs.cancel.is_some()
                || detail.get("send_after").is_some()
                || !(first == index
                    || (first.checked_add(1) == Some(index)
                        && dropped(row)
                        && old[first].record.kind == RecordKind::Effect))
            {
                return Err(invalid());
            }
            inputs.cancel = Some(StopAt {
                after,
                check: cancel["check"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(invalid)?,
                at: cancel["at"]
                    .as_str()
                    .and_then(StopCheck::parse)
                    .ok_or_else(invalid)?,
                reached: 0,
            });
        }
    }
    Ok(inputs)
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

    use runvil::effect::{Effect, EffectAnswer, ToolCallOrigin, ToolCaller, VfsReceipt};
    use runvil::event::Event;
    use runvil::harness::{
        EventSink, FindTextPrompt, InferenceBroker, MemoryRecorder, OfflineBroker, Record,
        RecordKind, Replay, RunHistory, RunId, RunMeta, RunRecorder, StopAt, StopCheck, Timer,
    };
    use runvil::ids::{ChainId, Provenance};
    use runvil::model::{
        InferenceRequest, InferenceResponse, ModelCatalog, ModelId, ModelInfo, ThinkingMode,
    };
    use runvil::vfs::VfsOutcome;
    use runvil::{
        BoxFuture, Error, Harness, Host, RunControl, RunSeed, RunSetup, Timestamp, ToolId,
        ToolOutput,
    };
    use serde_json::{Value, json};
    use tokio::sync::Notify;
    use tokio::time::{sleep, timeout};

    use super::{DbLock, Holder, LockFile, Observed, Resumed, Session, own, own_blocking};
    use crate::db::{Db, Stored};
    use crate::debug::{RecordObserver, StopCondition};
    use crate::error::JournalError;
    use crate::history_codec;
    use crate::inspect::RunStatus;
    use crate::journal::{ForkPoint, Journal, Launch};
    use crate::recorder::JournalRecorder;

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

    fn replay_session(records: Vec<Stored>, stops: Vec<StopAt>) -> Session {
        Session::new(
            Arc::new(DbLock::new(Db::open(Path::new(":memory:")).unwrap())),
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
                manifest: None,
                run: Some(1),
                fork_parent: None,
                started_at: Timestamp::from_unix_millis(0),
                seed: RunSeed::from_bytes([0; 32]),
                records,
                stops,
            }),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_zero_record_replay_with_a_stop_stalls_once_armed() {
        let stop = StopAt {
            after: 0,
            check: 1,
            at: StopCheck::BeforeStep,
            reached: 0,
        };
        let session = replay_session(vec![], vec![stop]);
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
        let stop = StopAt {
            after: 0,
            check: 1,
            at: StopCheck::BeforeStep,
            reached: 0,
        };
        let message = Stored {
            record: Record {
                task_id: "0".to_owned(),
                task_seq: 0,
                kind: RecordKind::Event,
                effect_id: None,
                payload: json!({"kind": "inbox_message", "text": "hello"}),
            },
            answer: Some(json!({"send_after": 0})),
        };
        let session = replay_session(vec![message], vec![stop]);
        session.shared.state().control = Some(test_control());
        session.shared.begin(RunId::from_raw(1)).unwrap();
        let before_stop = session.shared.state().sent;
        let live = session.shared.stopped(stop);
        let after_stop = session.shared.state().sent;
        session.shared.leave();

        assert_eq!((before_stop, live, after_stop), (0, Ok(false), 1));
    }

    #[test]
    fn only_external_inbox_events_release_inputs_and_their_batch_must_be_possible() {
        let runtime = Stored {
            record: Record {
                task_id: "0".to_owned(),
                task_seq: 1,
                kind: RecordKind::Event,
                effect_id: None,
                payload: json!({"kind":"inbox_message","text":"internal"}),
            },
            answer: None,
        };
        let mut external = runtime.clone();
        external.record.task_seq = 2;
        external.answer = Some(json!({"send_after":1}));
        let inputs = super::inputs(&[runtime, external.clone()]).unwrap();
        assert_eq!(inputs.releases, [(1, 1)]);
        assert!(
            super::inputs(&[external]).is_err(),
            "release after delivery"
        );
    }

    fn record(kind: RecordKind, task_seq: u32, id: u64, payload: Value) -> Record {
        Record {
            task_id: "0".to_owned(),
            task_seq,
            kind,
            effect_id: Some(id),
            payload,
        }
    }

    #[test]
    fn identical_calls_replay_their_own_typed_answers_in_completion_order() {
        let call = Effect::ToolCall {
            tool: ToolId::parse("demo/ask").unwrap(),
            alias: "ask".into(),
            args: json!({}),
            origin: ToolCallOrigin::new("Ask", ToolCaller::Model),
            model: None,
            survives_stop: false,
        };
        let live = replay_session(vec![], vec![]);
        let mut rows = Vec::new();
        let mut append = |record: Record| {
            let Observed::Live { seq, answer } = live.shared.observe(&record) else {
                panic!("expected live detail");
            };
            assert_eq!(usize::try_from(seq), Ok(rows.len()));
            assert!(answer.is_some());
            assert!(live.shared.state().staged.is_none());
            rows.push(Stored { record, answer });
        };
        for seq in [1, 2] {
            live.shared.effect(&call).unwrap();
            append(record(
                RecordKind::Effect,
                seq,
                u64::from(seq),
                call.record(),
            ));
        }
        for (seq, text) in [(2, "second"), (1, "first")] {
            let answer = EffectAnswer::ToolCall(Ok(ToolOutput::trusted(text)));
            live.shared.answer(&answer, None).unwrap();
            append(record(
                RecordKind::Answer,
                seq,
                u64::from(seq),
                answer.record(),
            ));
        }

        let session = replay_session(rows.clone(), vec![]);
        let mut answers = Vec::new();
        for (seq, id, expected) in [(1, 2, 3), (2, 1, 2)] {
            session.shared.effect(&call).unwrap();
            let current = record(RecordKind::Effect, seq, id, call.record());
            assert!(matches!(
                session.shared.observe(&current),
                Observed::Replayed { .. }
            ));
            let key = Provenance::new(ChainId::root().into(), seq);
            let (Replay::Recorded { at, answer }, files) = session.shared.replay(&key).unwrap()
            else {
                panic!("expected a recorded call");
            };
            assert!(files.is_empty());
            assert_eq!(at, expected);
            assert_eq!(answer.record(), rows[at].record.payload);
            answers.push((seq, id, at, answer));
        }
        for (seq, id, at, answer) in answers.into_iter().rev() {
            session.shared.answer(&answer, None).unwrap();
            let current = record(RecordKind::Answer, seq, id, answer.record());
            let Observed::Replayed { stored_answer, .. } = session.shared.observe(&current) else {
                panic!("expected a replayed answer");
            };
            assert_eq!(stored_answer, rows[at].answer);
        }
        assert!(!session.replaying());
        assert!(session.shared.state().effect_ids.is_empty());
    }

    #[tokio::test]
    async fn a_typed_mismatch_stops_replay_even_when_the_compact_request_matches() {
        let timer = Effect::Timer {
            duration: Duration::new(10, 17),
        };
        let current = record(RecordKind::Effect, 1, 1, timer.record());
        for answer in [None, Some(json!({"Timer": {"secs": 10, "nanos": 16}}))] {
            let row = Stored {
                record: current.clone(),
                answer,
            };
            let session = replay_session(vec![row], vec![]);
            session.shared.effect(&timer).unwrap();
            let Observed::Diverged(reason) = session.shared.observe(&current) else {
                panic!("missing or changed timer detail was accepted");
            };
            assert!(reason.contains("typed detail"));
            assert!(!session.replayed().await);
            assert_eq!(session.shared.state().cursor, 0);
            assert!(session.shared.state().staged.is_none());
        }
    }

    fn read(call: u64, path: &str) -> Value {
        json!({"Vfs": {"call": call, "op": {"Read": {"path": path, "start": null, "end": null}}}})
    }

    #[test]
    fn nested_files_map_only_the_parent_and_preserve_the_saved_receipt() {
        let receipt = EffectAnswer::VfsReceipt(Ok(VfsReceipt::Bytes(2)));
        let result = Ok(VfsOutcome::Text("hi".to_owned()));
        let detail = history_codec::answer(&receipt, Some(&result)).unwrap();
        let rows = vec![
            Stored {
                record: record(RecordKind::Effect, 1, 7, json!({"ToolCall": {}})),
                answer: None,
            },
            Stored {
                record: record(RecordKind::Effect, 2, 8, read(7, "/note")),
                answer: None,
            },
            Stored {
                record: record(RecordKind::Answer, 2, 8, receipt.record()),
                answer: detail.clone(),
            },
        ];
        for (parent, path, child, bytes) in [
            (7, "/note", 2, 2),
            (1, "/other", 2, 2),
            (1, "/note", 8, 2),
            (1, "/note", 2, 3),
            (1, "/note", 2, 2),
        ] {
            let session = replay_session(rows.clone(), vec![]);
            let shared = &session.shared;
            let call = record(RecordKind::Effect, 1, 1, json!({"ToolCall": {}}));
            assert!(matches!(shared.observe(&call), Observed::Replayed { .. }));
            let file = record(RecordKind::Effect, 2, 2, read(parent, path));
            let observed = shared.observe(&file);
            if parent != 1 || path != "/note" {
                assert!(matches!(observed, Observed::Diverged(_)));
                continue;
            }
            assert!(matches!(observed, Observed::Replayed { .. }));
            shared.answer(&receipt, None).unwrap();
            let compact = json!({"VfsReceipt": {"Ok": {"Bytes": bytes}}});
            let answer = record(RecordKind::Answer, 2, child, compact);
            let observed = shared.observe(&answer);
            if child != 2 || bytes != 2 {
                assert!(matches!(observed, Observed::Diverged(_)));
            } else {
                assert!(
                    matches!(observed, Observed::Replayed { stored_answer, .. } if stored_answer == detail)
                );
            }
        }
    }

    #[test]
    fn before_section_ignores_replay_and_excludes_the_live_event() {
        let event = Record {
            kind: RecordKind::Event,
            task_id: "0".to_owned(),
            task_seq: 1,
            effect_id: None,
            payload: json!({"kind": "section_started", "section": "Work"}),
        };
        let row = Stored {
            record: event.clone(),
            answer: None,
        };
        let session = replay_session(vec![row], vec![]);
        session.set_stop_condition(StopCondition::BeforeSection {
            section: "Work".to_owned(),
            task_id: None,
        });
        let shared = &session.shared;
        assert!(matches!(shared.observe(&event), Observed::Replayed { .. }));
        assert!(session.breakpoint_hit().is_none());
        let next = Record {
            task_seq: 2,
            ..event
        };
        let Observed::Live { seq, .. } = shared.observe(&next) else {
            panic!("expected the next section to be live");
        };
        shared.check_breakpoint(seq, &next, None);
        assert_eq!(session.breakpoint_hit().unwrap().pause_seq, 1);
    }

    #[test]
    fn a_live_breakpoint_waits_for_every_call_and_its_files() {
        let session = replay_session(vec![], vec![]);
        session.set_stop_condition(StopCondition::AfterRecords(1));
        let mut other = record(RecordKind::Effect, 1, 2, json!({"ToolCall": {}}));
        other.task_id = "0.1".to_owned();
        let mut done = record(RecordKind::Answer, 1, 2, json!({"ToolCall": {"Ok": {}}}));
        done.task_id = other.task_id.clone();
        let pending = [
            record(RecordKind::Effect, 1, 1, json!({"ToolCall": {}})),
            other,
            record(RecordKind::Effect, 2, 3, read(1, "/note")),
            record(
                RecordKind::Answer,
                2,
                3,
                json!({"VfsReceipt": {"Ok": {"Bytes": 2}}}),
            ),
            record(RecordKind::Answer, 1, 1, json!({"ToolCall": {"Ok": {}}})),
        ];
        for (seq, item) in (0..).zip(pending) {
            session.shared.check_breakpoint(seq, &item, None);
            assert!(session.breakpoint_hit().is_none());
        }
        session.shared.check_breakpoint(5, &done, None);
        let hit = session.breakpoint_hit().unwrap();
        assert_eq!(hit.task_id, "0");
        assert_eq!(hit.pause_seq, 6);
    }

    #[test]
    fn a_pause_never_splits_a_stop_group() {
        let session = replay_session(vec![], vec![]);
        session.set_stop_condition(StopCondition::AfterRecords(1));
        let stop = StopAt {
            after: 0,
            check: 1,
            at: StopCheck::BeforeStep,
            reached: 2,
        };
        assert_eq!(session.shared.stopped(stop), Ok(true));
        for seq in 0..2 {
            let drop = record(
                RecordKind::Answer,
                u32::try_from(seq).unwrap(),
                seq,
                json!("Dropped"),
            );
            session.shared.check_breakpoint(seq, &drop, None);
            assert_eq!(
                session.breakpoint_hit().map(|hit| hit.pause_seq),
                (seq == 1).then_some(2)
            );
        }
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
    async fn a_reopened_session_rechecks_startup_before_writing_even_without_new_records() {
        let path = temp_journal_path("reopened_startup");
        let journal = Journal::open(&path).await.unwrap();
        let session = journal.start(Launch {
            prompt: "one.md".to_owned(),
            args: "{}".to_owned(),
            model: None,
        });
        let host = Host::builder(FindTextPrompt::new("one.md", ONE_STEP_PROMPT)).build();
        let prompt = host.parse("one.md").unwrap();
        let mut setup = session
            .setup(Arc::new(ReplyBroker), Arc::new(StubTimer))
            .unwrap();
        session
            .shared
            .start_program(test_control(), &prompt, &mut setup)
            .unwrap();
        let run = setup
            .recorder
            .begin_run(RunMeta {
                started_at: Timestamp::UNIX_EPOCH,
                seed: RunSeed::from_bytes([7; 32]),
            })
            .await
            .unwrap();
        drop(setup);
        let reopened = Journal::open_existing(&path).await.unwrap().unwrap();
        let stale = reopened.resume(run).await.unwrap();
        let mut updated = journal.manifest(run).await.unwrap().unwrap();
        updated["agent"] = json!({"revision": 2});
        session
            .shared
            .db
            .lock()
            .await
            .set_manifest(run.get(), &updated)
            .unwrap();

        let setup = stale
            .setup(Arc::new(ReplyBroker), Arc::new(StubTimer))
            .unwrap();
        let error = Harness::new(host, prompt, setup).run().await.unwrap_err();
        assert!(
            error
                .message
                .contains(&JournalError::Changed(run.get()).to_string())
        );
        assert!(!stale.replayed().await);
        assert_eq!(reopened.manifest(run).await.unwrap(), Some(updated));
        assert!(reopened.records(run).await.unwrap().is_empty());
        journal.abandon(run, "finished test").await.unwrap();
        drop(stale);
        drop(reopened);
        drop(session);
        drop(journal);
        remove_temp_journal(&path);
    }

    #[tokio::test]
    async fn a_changed_parent_releases_the_lease_without_inserting_a_child() {
        let journal = Journal::open(Path::new(":memory:")).await.unwrap();
        let session = journal.start(Launch {
            prompt: "one.md".to_owned(),
            args: "{}".to_owned(),
            model: None,
        });
        let recorder = JournalRecorder::new(Arc::clone(&session.shared));
        let parent = recorder
            .begin_run(RunMeta {
                started_at: Timestamp::UNIX_EPOCH,
                seed: RunSeed::from_bytes([7; 32]),
            })
            .await
            .unwrap();
        drop(recorder);
        let fork = journal
            .fork(parent, ForkPoint::Record(0), None)
            .await
            .unwrap();
        journal
            .abandon(parent, "closed after preflight")
            .await
            .unwrap();
        assert!(matches!(
            fork.shared.own().await,
            Err(JournalError::Changed(id)) if id == parent.get()
        ));
        assert_eq!(journal.runs().await.unwrap().len(), 1);
        assert!(journal.checkpoint().await.unwrap());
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
        let host = Host::builder(FindTextPrompt::new("one.md", ONE_STEP_PROMPT)).build();
        let parsed = host.parse("one.md").unwrap();
        let harness = Harness::new(host, parsed, setup);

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
        let manifest = journal.manifest(fork_id).await.unwrap().unwrap();
        assert!(manifest.get("parent_stamp").is_none());
        assert!(!fork_session.checkpoint_pending());
        assert_eq!(
            fs::metadata(path.with_extension("db-wal")).unwrap().len(),
            0
        );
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
        let unbound = journal
            .fork(parent_id, ForkPoint::PauseOrEnd, None)
            .await
            .unwrap();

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

        // A recorder used without its history must fail before acquiring
        // ownership, even while another child is waiting on this guard.
        let setup = unbound
            .setup(Arc::new(ReplyBroker), Arc::new(StubTimer))
            .unwrap();
        let refused = timeout(
            Duration::from_secs(1),
            setup.recorder.begin_run(RunMeta {
                started_at: Timestamp::UNIX_EPOCH,
                seed: RunSeed::from_bytes([7; 32]),
            }),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(refused.message.contains(&JournalError::Unbound.to_string()));
        assert!(!unbound.replayed().await);
        assert!(unbound.run_id().is_none());
        drop(setup);
        drop(unbound);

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
        let host = Host::builder(FindTextPrompt::new("one.md", ONE_STEP_PROMPT)).build();
        let parsed = host.parse("one.md").unwrap();
        let harness = Harness::new(host, parsed, setup);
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

        fn infer(
            &self,
            request: InferenceRequest,
            _: Option<EventSink>,
        ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
            Box::pin(async move { InferenceResponse::text(request.model().name(), "ok") })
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

        fn infer(
            &self,
            _: InferenceRequest,
            _: Option<EventSink>,
        ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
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
            RunSetup::new(
                Arc::new(MemoryRecorder::new()),
                Arc::new(OfflineBroker),
                Arc::new(StubTimer),
            ),
        )
        .control()
    }
}
