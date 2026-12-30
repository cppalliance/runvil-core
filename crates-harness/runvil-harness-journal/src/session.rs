use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{File, TryLockError};
use std::future::{Future, poll_fn};
use std::io;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;
use std::time::Duration;

use runvil_context::InferenceBroker;
use runvil_harness::event::Event;
use runvil_harness::harness::{
    BrokerSource, CancelAt, LiveServices, Record, RecordKind, Recording, RunId, RunMeta, StopAt,
    StopCheck, Timer, make_recorder_error,
};
use runvil_harness::{RunControl, RunSeed, RunSetup};
use runvil_types::{Error, Timestamp};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, oneshot, watch};
use tokio::task::unconstrained;
use tokio::time::{Instant, Sleep, sleep};

use crate::db::{Db, Stored};
use crate::debug::{BreakpointHit, RecordObserver, SafePause, StopCondition};
use crate::error::JournalError;
use crate::history_codec;
use crate::journal::Launch;
use crate::recorder::JournalRecorder;

mod history;
mod rounds;
mod startup;

/// Handle for recording or replaying a single run.
#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
}

// The recorder finishes detached transactions, so it publishes the session
// listener's terminal result. The Harness publishes all other notifications.
struct SessionObserver(Arc<dyn RecordObserver>);

impl RecordObserver for SessionObserver {
    fn on_run_start(&self, run: RunId, meta: &RunMeta) {
        self.0.on_run_start(run, meta);
    }
    fn on_record(
        &self,
        run: RunId,
        seq: u64,
        record: &Record,
        event: Option<&Event>,
        replayed: bool,
    ) {
        self.0.on_record(run, seq, record, event, replayed);
    }
    fn on_stop(&self, run: RunId, stop: StopAt) {
        self.0.on_stop(run, stop);
    }
}

impl Session {
    /// Returns the launch parameters for this session.
    #[must_use]
    pub fn launch(&self) -> &Launch {
        &self.shared.launch
    }

    /// Builds a [`RunSetup`] wired to this session's recorder, broker, and timer.
    ///
    /// Use this setup directly with [`runvil_harness::Harness::new`]. The Harness binds
    /// control, records typed answers, and gates live work on this history.
    /// The current broker supplies the selection and roles for new work.
    /// Use [`RunSetup::selected_model`] to override the selection.
    /// [`Launch::model`] is a display label.
    #[must_use]
    pub fn setup(&self, broker: Arc<dyn InferenceBroker>, timer: Arc<dyn Timer>) -> RunSetup {
        self.configure(BrokerSource::Ready(broker), timer)
    }

    /// Use when [`Self::replay_ready`] returns true. Resolve the current
    /// broker only when a new request needs a model.
    /// The same services prepare live tools and renders.
    ///
    /// # Errors
    ///
    /// Returns [`Error`] if setup was interrupted or the session needs fresh
    /// discovery. In that case use [`Self::setup`] with a ready broker.
    pub fn setup_deferred(
        &self,
        services: Arc<dyn LiveServices>,
        timer: Arc<dyn Timer>,
    ) -> Result<RunSetup, Error> {
        if !self.replay_ready()? {
            return Err(make_recorder_error(
                "deferred setup requires completed startup; use setup with a ready broker for model discovery",
            ));
        }
        Ok(self.configure(BrokerSource::Deferred(services), timer))
    }

    fn configure(&self, broker: BrokerSource, timer: Arc<dyn Timer>) -> RunSetup {
        let pair = Recording::paired(
            Arc::new(JournalRecorder::new(self.shared.clone())),
            self.shared.clone(),
        );
        let mut setup = RunSetup::restored(pair, broker, timer)
            .args(self.shared.launch.args.clone())
            .stops(self.shared.stops.clone());
        setup.seed = self.shared.seed;
        if let Some(observer) = self.shared.state().observer.clone() {
            setup = setup.observe(Arc::new(SessionObserver(observer)));
        }
        setup
    }

    #[cfg(test)]
    pub(crate) fn test_recorder(&self) -> JournalRecorder {
        JournalRecorder::new(self.shared.clone())
    }

    /// True when the terminal transaction committed but the WAL could not
    /// be truncated. Retry `Journal::checkpoint` after releasing readers.
    #[must_use]
    pub fn checkpoint_pending(&self) -> bool {
        self.shared.checkpoint_pending.load(Ordering::Acquire)
    }

    /// Installs a live breakpoint condition that pauses the run when matched.
    pub fn set_stop_condition(&self, condition: StopCondition) {
        self.shared.state().stop_condition = Some(condition);
    }

    /// Set a default observer before constructing a setup. For a single
    /// execution prefer [`RunSetup::observe`]. This session-level listener
    /// also receives terminal commits completed after dropping the run future.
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

    /// Reports whether replay is still comparing history or committing its result.
    #[must_use]
    pub fn replaying(&self) -> bool {
        self.shared.completion.borrow().is_none()
    }

    /// Returns `true` once all recorded entries and stops match and the
    /// journal commits the replay, or `false` if replay fails. This includes
    /// prompt refusal before startup. Retry a failed replay with a new session.
    /// An empty prefix with no stops settles immediately, even before the
    /// Harness starts. A fully recorded run can settle without live work.
    pub async fn replayed(&self) -> bool {
        self.shared.replayed().await
    }

    pub(crate) fn new(
        db: Arc<DbLock>,
        lock: LockFile,
        launch: Launch,
        mut resumed: Option<Resumed>,
    ) -> Self {
        let snapshot = resumed.as_mut().and_then(|r| r.snapshot.take());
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
        let (inputs, divergence) = match inputs(&old, &manifest) {
            Ok(inputs) => (inputs, None),
            Err(reason) => (Inputs::default(), Some(reason)),
        };
        let stopped = stopped_answers(&old, &stops, inputs.cancel);
        let total = old.len();
        let (completion, _) = watch::channel((total == 0 && stops.is_empty()).then_some(true));
        let (progress, _) = watch::channel(Progress {
            cursor: 0,
            total,
            stops: stops.len(),
            armed: false,
            diverged: false,
        });
        Session {
            shared: Arc::new(Shared {
                db,
                launch,
                lock,
                owned: Mutex::new(None),
                claimed: AtomicBool::new(false),
                manifest: Mutex::new(manifest),
                snapshot,
                unread: Mutex::default(),
                checkpoint_pending: AtomicBool::new(false),
                seed,
                fork_parent,
                replayed_prefix_len: u64::try_from(total).unwrap_or(u64::MAX),
                stops: stops.clone(),
                cancel: inputs.cancel,
                progress,
                completion,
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

                    rounds: rounds::Rounds::default(),

                    outstanding: HashMap::new(),
                    safe: SafePause::default(),
                    deferred: None,
                    stops: stops.into_iter(),
                    waiters: HashMap::new(),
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
            .field("completion", &*self.shared.completion.borrow())
            .finish_non_exhaustive()
    }
}

pub(crate) struct Resumed {
    pub(crate) snapshot: Option<crate::journal::Snapshot>,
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

    fn finish(self, run: i64, reason: &str, begun: bool) {
        let mut db = self.shared.db.blocking_lock();
        if db.end(run, "failed", reason, None).is_ok() {
            self.shared.mark_ended();
            self.shared.checkpoint_blocking(&db);
            drop(db);
            if begun {
                // Journal reads wait for this guard. Release it before an
                // observer can read the terminal status of the same run.
                let shared = Arc::clone(&self.shared);
                drop(self);
                shared.notify_run_end(
                    RunId::from_raw(run),
                    &Err(make_recorder_error(reason.to_owned())),
                );
            }
        }
    }
}

impl Drop for DeferredClose {
    fn drop(&mut self) {
        drop(self.owned.take());
        self.shared.db.closing.send_modify(|pending| *pending -= 1);
    }
}

impl DbLock {
    pub(crate) fn new(db: Db) -> Self {
        let (closing, _) = watch::channel(0);
        DbLock {
            mutex: AsyncMutex::new(db),
            closing,
        }
    }

    pub(crate) async fn lock(&self) -> AsyncMutexGuard<'_, Db> {
        self.mutex.lock().await
    }

    pub(crate) fn blocking_lock(&self) -> AsyncMutexGuard<'_, Db> {
        self.mutex.blocking_lock()
    }

    pub(crate) async fn settled(&self) {
        if *self.closing.borrow() == 0 {
            return;
        }
        let mut closing = self.closing.subscribe();
        let _ = closing.wait_for(|&pending| pending == 0).await;
    }
}

pub(crate) struct Shared {
    pub(crate) manifest: Mutex<Value>,
    snapshot: Option<crate::journal::Snapshot>,
    pub(crate) unread: Mutex<Vec<String>>,
    pub(crate) checkpoint_pending: AtomicBool,
    pub(crate) db: Arc<DbLock>,
    pub(crate) launch: Launch,
    lock: LockFile,
    owned: Mutex<Option<Arc<Owned>>>,
    claimed: AtomicBool,
    seed: Option<RunSeed>,
    fork_parent: Option<i64>,
    replayed_prefix_len: u64,
    stops: Vec<StopAt>,
    cancel: Option<CancelAt>,
    // Only the stall timer watches every step. Live work waits for the
    // recorder's commit, even after the last comparison has succeeded.
    progress: watch::Sender<Progress>,
    completion: watch::Sender<Option<bool>>,
    state: Mutex<State>,
}

pub(crate) type Key = (String, u32);

pub(crate) enum Observed {
    Replayed,
    Diverged(String),
    Live { seq: u64, answer: Option<Value> },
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
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_run_end(run, result);
            }));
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
        let (run, read, controlled) = {
            let state = self.state();
            if let Some(reason) = &state.divergence {
                return Err(JournalError::Corrupt(reason.clone()));
            }
            (state.run, state.old.len(), state.control.is_some())
        };
        if !controlled && (read > 0 || !self.stops.is_empty()) {
            return Err(JournalError::Unbound);
        }
        self.db.settled().await;
        let file = own(self.lock.clone()).await?;
        let mut db = self.db.lock().await;
        if let Some(snapshot) = &self.snapshot {
            snapshot.validate(&mut db, run.is_some())?;
        } else if let Some(first) = db.unfinished()?.first() {
            return Err(JournalError::Unfinished(first.id));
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
        self.fail_replay(&mut self.state());
        // An early refusal can precede ownership. Only wait if this
        // recorder actually opened a child that needs to be closed.
        if self.release_or_defer_close() {
            self.db.settled().await;
        }
    }

    pub(crate) fn leave(self: &Arc<Self>) {
        if self.completion.borrow().is_none() {
            self.fail_replay(&mut self.state());
        }
        self.release_or_defer_close();
    }

    fn fail_replay(&self, state: &mut State) {
        self.progress
            .send_modify(|progress| progress.diverged = true);
        self.completion.send_replace(Some(false));
        state.waiters.clear();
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
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn_blocking(move || deferred.finish(run_id, &reason, begun));
        } else {
            std::thread::spawn(move || deferred.finish(run_id, &reason, begun));
        }
        true
    }

    pub(crate) fn begin(self: &Arc<Self>, run: RunId) -> Result<(), &'static str> {
        let replaying = {
            let mut state = self.state();
            state.run = Some(run.get());
            state.deliver();
            state.cursor < state.old.len() || state.next_stop().is_some()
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

    pub(crate) fn ending(&self, result: &Result<String, Error>) -> Result<(), String> {
        let mut state = self.state();
        if let Some(divergence) = &state.divergence {
            return Err(divergence.clone());
        }
        if self.prefix_complete() {
            return Ok(());
        }
        self.fail_replay(&mut state);
        let ended = match result {
            Ok(_) => "a result".to_owned(),
            Err(error) => format!("the error: {}", error.located_message()),
        };
        let pending = state.next_stop().map_or_else(String::new, |stop| {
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

    pub(crate) fn observe(&self, record: &Record, mut detail: Option<Value>) -> Observed {
        let mut state = self.state();
        if let Some(divergence) = &state.divergence {
            return Observed::Diverged(divergence.clone());
        }
        state.rounds.observe(record, &mut detail);
        if let Some(stop) = state
            .next_stop()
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
            self.fail_replay(&mut state);
            return Observed::Diverged(divergence);
        }
        if state.cursor == state.old.len() {
            let seq = state.next_seq;
            state.next_seq += 1;
            return Observed::Live {
                seq,
                answer: detail,
            };
        }
        let kept = &state.old[state.cursor];
        let difference = if !state.matches_record(record, &kept.record) {
            Some(format!(
                "the journal holds {}, the run produced {}",
                render(&kept.record),
                render(record)
            ))
        } else if !history_codec::matches_detail(record.kind, detail.as_ref(), kept.answer.as_ref())
        {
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
            self.fail_replay(&mut state);
            return Observed::Diverged(divergence);
        }
        let cursor = state.cursor;
        if let Some(id) = record.effect_id {
            match record.kind {
                RecordKind::Effect => {
                    state.outstanding.insert(id, cursor);
                }
                RecordKind::Answer => {
                    state.outstanding.remove(&id);
                }
                RecordKind::Event => {}
            }
        }
        // Replay updates the safety boundary but cannot trigger a breakpoint.
        state.safe.observe(record);
        state.cursor += 1;
        self.advance(&mut state);
        Observed::Replayed
    }

    fn advance(&self, state: &mut State) {
        state.deliver();
        self.progress.send_modify(|progress| {
            progress.cursor = state.cursor;
            progress.stops = state.stops.len();
        });
        if state.eligible(state.cursor)
            && let Some(waiters) = state.waiters.remove(&state.cursor)
        {
            for waiter in waiters {
                let _ = waiter.send(());
            }
        }
    }

    async fn turn(&self, turn: usize) {
        let ready = {
            let mut state = self.state();
            // Check and subscribe under the same lock as advance and failure.
            if self.diverged() || state.eligible(turn) {
                return;
            }
            let (send, ready) = oneshot::channel();
            state.waiters.entry(turn).or_default().push(send);
            ready
        };
        let _ = unconstrained(ready).await;
    }

    pub(crate) fn stopped(&self, stop: StopAt) -> Result<bool, String> {
        let mut state = self.state();
        if let Some(divergence) = &state.divergence {
            return Err(divergence.clone());
        }
        if state.next_stop() == Some(&stop) {
            state.safe.stop(stop);
            let _ = state.stops.next();
            self.advance(&mut state);
            return Ok(false);
        }
        if self.prefix_complete() {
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
        let divergence = match state.next_stop() {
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
        self.fail_replay(&mut state);
        Err(divergence)
    }

    pub(crate) fn diverged(&self) -> bool {
        self.progress.borrow().diverged
    }

    pub(crate) fn prefix_complete(&self) -> bool {
        *self.completion.borrow() == Some(true)
    }

    pub(crate) async fn replayed(&self) -> bool {
        let mut completion = self.completion.subscribe();
        completion
            .wait_for(Option::is_some)
            .await
            .is_ok_and(|result| *result == Some(true))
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
            } else if let Some(stop) = state.next_stop() {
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
            self.fail_replay(&mut state);
            state.control.clone()
        };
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
    match journal_storage::claim(path) {
        Ok(file) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(JournalError::InUse),
        Err(TryLockError::Error(source)) => Err(io(source)),
    }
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
    fn matched(self) -> bool {
        !self.diverged && self.cursor == self.total && self.stops == 0
    }

    fn settled(self) -> bool {
        self.diverged || self.matched()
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

    rounds: rounds::Rounds,

    /// Index in `old` of each unanswered request, keyed by its Engine ID.
    outstanding: HashMap<u64, usize>,
    safe: SafePause,
    deferred: Option<BreakpointHit>,
    stops: std::vec::IntoIter<StopAt>,
    waiters: HashMap<usize, Vec<oneshot::Sender<()>>>,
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
        // A live answer can complete a request stored in the parent run. Both must use the same effect ID.
        if current.kind != saved.kind
            || current.effect_id != saved.effect_id
            || current.task_id != saved.task_id
            || current.task_seq != saved.task_seq
        {
            return false;
        }
        match (current.kind, current.effect_id) {
            (RecordKind::Event, None) => {}
            (RecordKind::Effect, Some(id)) => {
                if self.outstanding.contains_key(&id) {
                    return false;
                }
                if let Some(call) = current.payload.pointer("/Vfs/call") {
                    let Some(&at) = call.as_u64().and_then(|id| self.outstanding.get(&id)) else {
                        return false;
                    };
                    let parent = &self.old[at].record;
                    if parent.task_id != current.task_id || parent.payload.get("ToolCall").is_none()
                    {
                        return false;
                    }
                }
            }
            (RecordKind::Answer, Some(id)) => {
                let Some(&at) = self.outstanding.get(&id) else {
                    return false;
                };
                let request = &self.old[at].record;
                if request.task_id != current.task_id || request.task_seq != current.task_seq {
                    return false;
                }
            }
            _ => return false,
        }
        history_codec::matches_payload(current.kind, &current.payload, &saved.payload)
    }

    fn next_stop(&self) -> Option<&StopAt> {
        self.stops.as_slice().first()
    }

    fn eligible(&self, turn: usize) -> bool {
        self.cursor >= turn
            && self
                .next_stop()
                .is_none_or(|stop| usize::try_from(stop.after).map_or(true, |after| after > turn))
    }

    fn deliver(&mut self) {
        let Some(control) = &self.control else {
            return;
        };
        if !self.eligible(self.cursor) {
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

fn dropped(stored: &Stored) -> bool {
    stored.record.kind == RecordKind::Answer && stored.record.payload == DROPPED
}

// A control must abort these flights itself. A ready Dropped future could
// otherwise land one step early. Scan each group once even for tied stops.
fn stopped_answers(old: &[Stored], stops: &[StopAt], cancel: Option<CancelAt>) -> HashSet<usize> {
    let mut stopped = HashSet::new();
    if stops.is_empty() && cancel.is_none() {
        return stopped;
    }
    let mut stops = stops.iter().peekable();
    let mut end = 0;
    for (index, row) in old.iter().enumerate() {
        let pos = u64::try_from(index).unwrap_or(u64::MAX);
        while let Some(stop) = stops.next_if(|stop| stop.after <= pos) {
            end = end.max(stop.after.saturating_add(u64::from(stop.reached)));
        }
        if !dropped(row) {
            end = 0;
        } else if pos < end || cancel.is_some_and(|point| pos >= point.after) {
            stopped.insert(index);
        }
    }
    stopped
}

fn key(record: &Record) -> Key {
    (record.task_id.clone(), record.task_seq)
}

#[derive(Default)]
struct Inputs {
    releases: Vec<(usize, usize)>,
    cancel: Option<CancelAt>,
}

/// Only the driver can mark an external message. Lua also produces
/// inbox events, and an adjacent pair need not belong to one batch.
fn inputs(old: &[Stored], manifest: &Value) -> Result<Inputs, String> {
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
            inputs.cancel = Some(CancelAt {
                after,
                checks_done: cancel["check"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(invalid)?,
                at: cancel["at"]
                    .as_str()
                    .and_then(StopCheck::parse)
                    .ok_or_else(invalid)?,
            });
        }
    }
    if let Some(saved) = manifest.get("cancel") {
        let invalid = || "invalid cancellation position".to_owned();
        let point = CancelAt {
            after: saved["after"].as_u64().ok_or_else(invalid)?,
            checks_done: saved["checks_done"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(invalid)?,
            at: saved["at"]
                .as_str()
                .and_then(StopCheck::parse)
                .ok_or_else(invalid)?,
        };
        if inputs.cancel.is_some_and(|legacy| legacy != point)
            || usize::try_from(point.after).map_or(true, |after| {
                after > old.len()
                    || inputs
                        .releases
                        .last()
                        .is_some_and(|(index, _)| *index >= after)
            })
        {
            return Err(invalid());
        }
        inputs.cancel = Some(point);
    }
    Ok(inputs)
}

fn render(record: &Record) -> String {
    let payload = record.payload.to_string();
    let shown = match payload.char_indices().nth(SHOWN) {
        Some((end, _)) => format!("{}...", &payload[..end]),
        None => payload,
    };
    let id = record
        .effect_id
        .map_or_else(String::new, |id| format!(" id {id}"));
    format!(
        "{} {}:{}{id} {shown}",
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
    use std::future::Future;
    use std::num::NonZeroU32;
    use std::path::{Path, PathBuf};
    use std::process;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::task::{Context, Wake, Waker};
    use std::time::Duration;

    use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, OfflineBroker};
    use runvil_harness::effect::{Effect, EffectAnswer, VfsReceipt};
    use runvil_harness::event::Event;
    use runvil_harness::harness::{
        FindTextPrompt, MemoryRecorder, Record, RecordKind, Replay, RunHistory, RunId, RunMeta,
        RunRecorder, StopAt, StopCheck, Timer,
    };
    use runvil_harness::ids::{ChainId, Provenance};
    use runvil_harness::vfs::VfsOutcome;
    use runvil_harness::{Harness, Host, RunControl, RunSeed, RunSetup};
    use runvil_types::{
        BoxFuture, Error, ModelCatalog, ModelDescriptor, ModelId, StreamEventSink, ThinkingSupport,
        Timestamp, ToolCallOrigin, ToolCaller, ToolId, ToolOutput,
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
                snapshot: None,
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

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn each_waiter_wakes_once_after_the_last_stop_at_its_turn() {
        let event = Record {
            task_id: "0".into(),
            task_seq: 1,
            kind: RecordKind::Event,
            effect_id: None,
            payload: json!({"kind":"section_started","section":"Work"}),
        };
        for (rows, copies, checks) in [(32, 1, 2), (64, 1, 2), (32, 2, 2), (32, 1, 4)] {
            let stops = (0..rows)
                .flat_map(|turn| {
                    (1..=checks).map(move |check| StopAt {
                        after: u64::try_from(turn).unwrap(),
                        check,
                        at: StopCheck::BeforeStep,
                        reached: 0,
                    })
                })
                .collect::<Vec<_>>();
            let row = Stored {
                record: event.clone(),
                answer: None,
            };
            let session = replay_session(vec![row; rows], stops.clone());
            let shared = &session.shared;
            let notifications = Arc::new(Wakes::default());
            let waker = Waker::from(Arc::clone(&notifications));
            let mut cx = Context::from_waker(&waker);
            let mut turns = (0..rows * copies)
                .map(|n| shared.wait(Some(n / copies)))
                .collect::<Vec<_>>();
            let mut live = (0..rows).map(|_| shared.wait(None)).collect::<Vec<_>>();
            for waiter in turns.iter_mut().chain(&mut live) {
                assert!(waiter.as_mut().poll(&mut cx).is_pending());
            }
            for stop in stops {
                let turn = usize::try_from(stop.after).unwrap();
                assert_eq!(shared.stopped(stop), Ok(false));
                let ready = turn + usize::from(stop.check == checks);
                assert_eq!(notifications.0.load(Ordering::Relaxed), ready * copies);
                if stop.check == checks {
                    for waiter in &mut turns[turn * copies..ready * copies] {
                        assert!(waiter.as_mut().poll(&mut cx).is_ready());
                    }
                    assert!(matches!(shared.observe(&event, None), Observed::Replayed));
                }
            }
            assert!(shared.state().waiters.is_empty());
            assert_eq!(notifications.0.load(Ordering::Relaxed), rows * copies);
            // Even the final match must not start a live action before commit.
            shared.leave();
            assert_eq!(notifications.0.load(Ordering::Relaxed), rows * (copies + 1));
            for waiter in &mut live {
                assert!(waiter.as_mut().poll(&mut cx).is_pending());
            }
        }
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
        let notifications = Arc::new(Wakes::default());
        let waker = Waker::from(Arc::clone(&notifications));
        let mut turn = session.shared.wait(Some(0));
        assert!(
            turn.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        session.shared.arm_stall();
        sleep(Duration::from_secs(31)).await;

        assert_eq!(notifications.0.load(Ordering::Relaxed), 1);
        assert!(
            turn.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        assert!(!session.replayed().await);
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
        let inputs = super::inputs(&[runtime, external.clone()], &Value::Null).unwrap();
        assert_eq!(inputs.releases, [(1, 1)]);
        assert!(
            super::inputs(&[external], &Value::Null).is_err(),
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
    fn cancellation_survives_without_a_following_record_and_reads_legacy_zero_checks() {
        let saved = json!({"cancel":{"after":0,"checks_done":0,"at":"waiting"}});
        let point = super::inputs(&[], &saved).unwrap().cancel.unwrap();
        assert_eq!(point.checks_done, 0);
        let old = Stored {
            record: record(RecordKind::Answer, 1, 1, json!("Dropped")),
            answer: Some(json!({"cancel":{"after":0,"check":0,"at":"waiting"}})),
        };
        assert_eq!(
            super::inputs(&[old], &Value::Null).unwrap().cancel,
            Some(point)
        );
        assert!(
            super::inputs(
                &[],
                &json!({"cancel":{"after":1,"checks_done":0,"at":"waiting"}})
            )
            .is_err()
        );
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
        let mut append = |record: Record, detail| {
            let Observed::Live { seq, answer } = live.shared.observe(&record, detail) else {
                panic!("expected live detail");
            };
            assert_eq!(usize::try_from(seq), Ok(rows.len()));
            assert!(answer.is_some());

            rows.push(Stored { record, answer });
        };
        for seq in [1, 2] {
            let payload = call.record();
            append(
                record(RecordKind::Effect, seq, u64::from(seq), payload.clone()),
                Some(history_codec::request(&call, &payload).unwrap()),
            );
        }
        for (seq, text) in [(2, "second"), (1, "first")] {
            let answer = EffectAnswer::ToolCall(Ok(ToolOutput::trusted(text)));

            append(
                record(RecordKind::Answer, seq, u64::from(seq), answer.record()),
                history_codec::answer(&answer, None).unwrap(),
            );
        }

        let session = replay_session(rows.clone(), vec![]);
        let mut answers = Vec::new();
        for (seq, id, expected) in [(1, 1, 3), (2, 2, 2)] {
            let current = record(RecordKind::Effect, seq, id, call.record());
            assert!(matches!(
                session.shared.observe(
                    &current,
                    Some(history_codec::request(&call, &current.payload).unwrap())
                ),
                Observed::Replayed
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
            let current = record(RecordKind::Answer, seq, id, answer.record());
            let Observed::Replayed = session
                .shared
                .observe(&current, history_codec::answer(&answer, None).unwrap())
            else {
                panic!("expected a replayed answer");
            };
            assert_eq!(session.shared.state().cursor, at + 1);
        }
        assert!(session.replaying());
        assert!(session.shared.progress.borrow().settled());
        assert!(session.shared.state().outstanding.is_empty());
    }

    fn assert_replay_diverges(saved: &[Record], current: &[Record], at: usize) {
        let rows = saved
            .iter()
            .cloned()
            .map(|record| Stored {
                record,
                answer: None,
            })
            .collect();
        let session = replay_session(rows, vec![]);
        for record in &current[..at] {
            assert!(matches!(
                session.shared.observe(record, None),
                Observed::Replayed
            ));
        }
        assert!(matches!(
            session.shared.observe(&current[at], None),
            Observed::Diverged(_)
        ));
        assert_eq!(session.shared.state().cursor, at);
    }

    #[test]
    fn swapping_identical_calls_or_their_answers_diverges_at_the_first_changed_id() {
        let records = [
            record(RecordKind::Effect, 1, 1, json!({"ToolCall": {}})),
            record(RecordKind::Effect, 2, 2, json!({"ToolCall": {}})),
            record(RecordKind::Answer, 2, 2, json!("Dropped")),
            record(RecordKind::Answer, 1, 1, json!("Dropped")),
        ];
        for first in [0, 2] {
            let mut saved = records.clone();
            saved[first].effect_id = records[first + 1].effect_id;
            saved[first + 1].effect_id = records[first].effect_id;
            assert_replay_diverges(&saved, &records, first);
        }
    }

    #[test]
    fn matching_ids_still_require_an_outstanding_request_with_the_right_provenance() {
        let request = record(RecordKind::Effect, 1, 7, json!({"ToolCall": {}}));
        let mut other_task = record(RecordKind::Answer, 1, 7, json!("Dropped"));
        other_task.task_id = "0.1".to_owned();
        for invalid in [
            record(RecordKind::Effect, 2, 7, read(7, "/note")),
            record(RecordKind::Effect, 2, 8, read(9, "/note")),
            record(RecordKind::Answer, 1, 8, json!("Dropped")),
            record(RecordKind::Answer, 2, 7, json!("Dropped")),
            other_task,
        ] {
            let records = [request.clone(), invalid];
            assert_replay_diverges(&records, &records, 1);
        }
        let non_tool = [
            record(RecordKind::Effect, 1, 7, json!({"Timer": {}})),
            record(RecordKind::Effect, 2, 8, read(7, "/note")),
        ];
        assert_replay_diverges(&non_tool, &non_tool, 1);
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

            let Observed::Diverged(reason) = session.shared.observe(
                &current,
                Some(history_codec::request(&timer, &current.payload).unwrap()),
            ) else {
                panic!("missing or changed timer detail was accepted");
            };
            assert!(reason.contains("typed detail"));
            assert!(!session.replayed().await);
            assert_eq!(session.shared.state().cursor, 0);
        }
    }

    fn read(call: u64, path: &str) -> Value {
        json!({"Vfs": {"call": call, "op": {"Read": {"path": path, "start": null, "end": null}}}})
    }

    #[test]
    fn nested_files_keep_the_parent_call_id_and_their_own_receipt_id() {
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
        for (parent, path, file_id, answer_id, bytes) in [
            (1, "/note", 8, 8, 2),
            (7, "/other", 8, 8, 2),
            (7, "/note", 2, 8, 2),
            (7, "/note", 8, 7, 2),
            (7, "/note", 8, 8, 3),
            (7, "/note", 8, 8, 2),
        ] {
            let session = replay_session(rows.clone(), vec![]);
            let shared = &session.shared;
            let call = record(RecordKind::Effect, 1, 7, json!({"ToolCall": {}}));
            assert!(matches!(shared.observe(&call, None), Observed::Replayed));
            let file = record(RecordKind::Effect, 2, file_id, read(parent, path));
            let observed = shared.observe(&file, None);
            if parent != 7 || path != "/note" || file_id != 8 {
                assert!(matches!(observed, Observed::Diverged(_)));
                continue;
            }
            assert!(matches!(observed, Observed::Replayed));

            let compact = json!({"VfsReceipt": {"Ok": {"Bytes": bytes}}});
            let answer = record(RecordKind::Answer, 2, answer_id, compact);
            let observed = shared.observe(&answer, detail.clone());
            if answer_id != 8 || bytes != 2 {
                assert!(matches!(observed, Observed::Diverged(_)));
            } else {
                assert!(matches!(observed, Observed::Replayed));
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
        assert!(matches!(shared.observe(&event, None), Observed::Replayed));
        assert!(session.breakpoint_hit().is_none());
        let next = Record {
            task_seq: 2,
            ..event
        };
        let Observed::Live { seq, .. } = shared.observe(&next, None) else {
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
    async fn dropping_an_in_flight_own_releases_the_lock_before_returning() {
        let path = env::temp_dir().join(format!("run-journal-cancel-own-{}.db-lck", process::id()));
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
        let mut setup = session.setup(Arc::new(ReplyBroker), Arc::new(StubTimer));
        session
            .shared
            .start_program(test_control(), &prompt, &mut setup)
            .unwrap();
        let run = session
            .test_recorder()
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

        let setup = stale.setup(Arc::new(ReplyBroker), Arc::new(StubTimer));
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
    async fn failed_publication_closes_the_child_without_releasing_live_work() {
        let path = temp_journal_path("publish_failure");
        let journal = Journal::open(&path).await.unwrap();
        let parent = run_one_step(
            &journal,
            &Launch {
                prompt: "one.md".into(),
                args: "{}".into(),
                model: None,
            },
        )
        .await;
        let child = journal
            .fork(parent, ForkPoint::PauseOrEnd, None)
            .await
            .unwrap();
        let observer = Arc::new(EndCounter::default());
        child.set_observer(observer.clone());
        let mut live = child.shared.wait(None);
        let notifications = Arc::new(Wakes::default());
        let waker = Waker::from(Arc::clone(&notifications));
        assert!(
            live.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_publication BEFORE UPDATE OF replayed_records ON runs
             WHEN NEW.replayed_records > 0
             BEGIN SELECT RAISE(ABORT, 'publication refused'); END;",
            )
            .unwrap();
        let host = Host::builder(FindTextPrompt::new("one.md", ONE_STEP_PROMPT)).build();
        let prompt = host.parse("one.md").unwrap();
        let run = |session: &Session| {
            Harness::new(
                Arc::clone(&host),
                Arc::clone(&prompt),
                session.setup(Arc::new(ReplyBroker), Arc::new(StubTimer)),
            )
        };
        let error = run(&child).run().await.unwrap_err();
        assert!(
            error.message.contains("could not publish replay"),
            "{}",
            error.message
        );
        assert!(!child.replayed().await);
        assert_eq!(notifications.0.load(Ordering::Relaxed), 1);
        assert!(
            live.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        drop(live);
        assert_eq!(observer.ended.load(Ordering::SeqCst), 1);
        let info = journal.run_info(child.run_id().unwrap()).await.unwrap();
        assert_eq!(info.status, RunStatus::Failed);
        assert_eq!(info.parent_run_id, Some(parent));
        assert_eq!(info.replayed_records, 0);
        assert_eq!(info.record_count, 0);
        assert!(
            journal
                .fork(info.id, ForkPoint::Record(0), None)
                .await
                .is_err()
        );
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TRIGGER refuse_publication")
            .unwrap();
        let retry = journal
            .fork(parent, ForkPoint::PauseOrEnd, None)
            .await
            .unwrap();
        assert_eq!(run(&retry).run().await.unwrap().result.unwrap(), "ok");
        assert!(retry.replayed().await);
        drop(retry);
        drop(child);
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
        let observer = Arc::new(EndCounter {
            inspect: Some(journal.clone()),
            ..EndCounter::default()
        });
        fork_session.set_observer(Arc::clone(&observer) as Arc<dyn RecordObserver>);
        let setup = fork_session.setup(
            Arc::new(PendingChatBroker {
                entered: Arc::clone(&entered),
            }),
            Arc::new(FixedTimer(Timestamp::from_unix_millis(2_000))),
        );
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
        assert_eq!(observer.ended.load(Ordering::SeqCst), 0);
        assert!(matches!(
            own_blocking(&fork_session.shared.lock),
            Err(JournalError::InUse)
        ));

        drop(held);

        timeout(Duration::from_secs(3), observer.finished.notified())
            .await
            .expect("the end observer can read the failed fork before returning");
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

        drop(observer);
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
        let setup = unbound.setup(Arc::new(ReplyBroker), Arc::new(StubTimer));
        let refused = timeout(
            Duration::from_secs(1),
            unbound.test_recorder().begin_run(RunMeta {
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
            let _ = fs::remove_dir_all(dir);
        }
    }

    async fn run_one_step(journal: &Journal, launch: &Launch) -> RunId {
        let session = journal.start(launch.clone());
        let setup = session.setup(
            Arc::new(ReplyBroker),
            Arc::new(FixedTimer(Timestamp::from_unix_millis(1_000))),
        );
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
        inspect: Option<Journal>,
        finished: Notify,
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

        fn on_run_end(&self, run: RunId, _result: &Result<String, Error>) {
            self.ended.fetch_add(1, Ordering::SeqCst);
            if let Some(journal) = &self.inspect {
                let info = tokio::runtime::Handle::current()
                    .block_on(timeout(Duration::from_secs(1), journal.run_info(run)))
                    .expect("observer blocked on its own close")
                    .unwrap();
                assert_eq!(info.status, RunStatus::Failed);
            }
            self.finished.notify_one();
        }
    }

    struct ReplyBroker;

    impl InferenceBroker for ReplyBroker {
        fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
            let window = NonZeroU32::new(131_072).unwrap();
            let catalog = ModelCatalog::new([ModelDescriptor::new(
                ModelId::new("test", "stub-model").unwrap(),
                "stub",
                window,
                ThinkingSupport::Never,
            )]);
            Box::pin(async move { catalog })
        }

        fn supports_streaming(&self) -> bool {
            false
        }

        fn infer(
            &self,
            request: InferenceRequest,
            _: Option<StreamEventSink>,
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
            _: Option<StreamEventSink>,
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
