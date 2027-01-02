use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use runvil_context::InferenceBroker;
use runvil_harness::event::Event;
use runvil_harness::harness::{
    CancelWake, Control, ControlPoint, Record, RecordKind, Recording, RunId, RunMeta, StopAt,
    StopCheck, Timer,
};
use runvil_harness::{RunControl, RunSeed, RunSetup};
use runvil_journal::{Origin, Prefix};
use runvil_types::{Error, ErrorCode, Timestamp};
use serde_json::Value;

use crate::db::{Db, DbWriter, Stored};
use crate::debug::{BreakpointHit, RecordObserver, SafePause, StopCondition};
use crate::error::JournalError;
use crate::history_codec;
use crate::journal::Launch;
use crate::recorder::JournalRecorder;

pub(crate) mod cancel;
mod history;
mod rounds;
mod startup;

/// Handle for recording or replaying a single run.
#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
}

type AdmitHook = Box<dyn FnOnce(RunId, &RunMeta) -> Result<(), Error> + Send>;

// The recorder notifies this listener of terminal commits, including
// failed comparisons. The Harness publishes the other notifications.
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
        self.configure(Ok(broker), timer)
    }

    /// Replay archived inputs and refuse live inference with the supplied error.
    #[must_use]
    pub fn setup_offline(&self, reason: Error, timer: Arc<dyn Timer>) -> RunSetup {
        self.configure(Err(reason), timer)
    }

    fn configure(
        &self,
        broker: Result<Arc<dyn InferenceBroker>, Error>,
        timer: Arc<dyn Timer>,
    ) -> RunSetup {
        let pair = Recording::paired(
            Arc::new(JournalRecorder::new(self.shared.clone())),
            self.shared.clone(),
        );
        let mut setup = RunSetup::restored(pair, broker, timer)
            .args(self.shared.launch.args.clone())
            .controls(self.shared.controls.to_vec());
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
    /// execution prefer [`RunSetup::observe`].
    pub fn set_observer(&self, observer: Arc<dyn RecordObserver>) {
        self.shared.state().observer = Some(observer);
    }

    /// Install a fallible startup hook executed once inside `begin_run`
    /// immediately after journal admission succeeds.
    pub fn on_admit(
        &self,
        hook: impl FnOnce(RunId, &RunMeta) -> Result<(), Error> + Send + 'static,
    ) {
        self.shared.state().admit_hook = Some(Box::new(hook));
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
        let state = self.shared.state();
        !state.published && !state.failed && state.divergence.is_none()
    }

    pub(crate) fn new(db: Db, launch: Launch, selection: Option<Selection>) -> Self {
        let (prefix, started_at, seed, old, typed, mut controls, models, manifest, inputs) =
            match selection {
                Some(selection) => (
                    Some(selection.prefix),
                    Some(selection.started_at),
                    Some(selection.seed),
                    selection.records,
                    selection.answers,
                    selection.controls,
                    selection.models,
                    selection.manifest.unwrap_or_default(),
                    selection.inputs,
                ),
                None => (
                    None,
                    None,
                    None,
                    Vec::new(),
                    HashMap::new(),
                    Vec::new(),
                    None,
                    Value::Null,
                    Inputs::default(),
                ),
            };
        let stops = crate::db::models::stops(&controls);
        if let Some(point) = inputs.cancel {
            controls.push((
                point,
                inputs.wake.map_or(Control::Cancel, Control::CancelWithWake),
            ));
        }
        let controls: Arc<[(ControlPoint, Control)]> = controls.into();
        let stopped = stopped_answers(&old, &stops, inputs.cancel);
        let total = old.len();
        let published = prefix.is_none();
        Session {
            shared: Arc::new(Shared {
                db,
                launch,
                writer: Mutex::new(None),
                claimed: AtomicBool::new(false),
                manifest: Mutex::new(manifest),
                unread: Mutex::default(),
                checkpoint_pending: AtomicBool::new(false),
                seed,
                prefix,
                replayed_prefix_len: total,
                controls: controls.clone(),
                models,
                state: Mutex::new(State {
                    run: None,
                    published,
                    failed: false,
                    interrupted: false,
                    started_at,
                    next_seq: u64::try_from(total).unwrap_or(u64::MAX),
                    old,
                    typed,
                    answers: inputs.answers,
                    files: inputs.files,

                    rounds: rounds::Rounds::default(),

                    outstanding: HashMap::new(),
                    safe: SafePause::default(),
                    deferred: None,
                    controls,
                    consumed: 0,
                    stopped,
                    releases: inputs.releases,
                    sent: 0,
                    divergence: None,
                    cursor: 0,
                    control: None,
                    stop_condition: None,
                    breakpoint_hit: None,
                    live_records: 0,
                    observer: None,
                    admit_hook: None,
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
            .field("replaying", &self.replaying())
            .finish_non_exhaustive()
    }
}

pub(crate) struct Selection {
    pub(crate) inputs: Inputs,
    pub(crate) prefix: Prefix,
    pub(crate) manifest: Option<Value>,
    pub(crate) started_at: Timestamp,
    pub(crate) seed: RunSeed,
    pub(crate) records: Vec<Stored>,
    pub(crate) answers: history_codec::Answers,
    pub(crate) controls: crate::db::models::Controls,
    pub(crate) models: Option<crate::db::models::Models>,
}

pub(crate) struct Shared {
    pub(crate) manifest: Mutex<Value>,
    pub(crate) unread: Mutex<Vec<String>>,
    pub(crate) checkpoint_pending: AtomicBool,
    pub(crate) db: Db,
    pub(crate) launch: Launch,
    writer: Mutex<Option<DbWriter>>,
    claimed: AtomicBool,
    seed: Option<RunSeed>,
    prefix: Option<Prefix>,
    replayed_prefix_len: usize,
    controls: Arc<[(ControlPoint, Control)]>,
    models: Option<crate::db::models::Models>,
    state: Mutex<State>,
}

pub(crate) type Key = (String, u32);

pub(crate) enum Observed {
    Replayed,
    Diverged(String),
    Live { seq: u64, answer: Option<Value> },
}

impl Shared {
    pub(crate) fn is_fork(&self) -> bool {
        self.prefix.is_some()
    }

    pub(crate) fn replayed_prefix_len(&self) -> u64 {
        self.replayed_prefix_len as u64
    }

    pub(crate) fn breakpoint_hit(&self) -> Option<BreakpointHit> {
        self.state().breakpoint_hit.clone()
    }

    pub(crate) fn notify_run_end(&self, run: RunId, result: &Result<String, Error>) {
        let observer = self.state().observer.clone();
        if let Some(observer) = observer {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_run_end(run, result);
            }));
        }
    }

    pub(crate) fn mark_interrupted(&self) {
        let mut state = self.state();
        state.interrupted = true;
        state.deferred = None;
    }

    pub(crate) fn check_breakpoint(&self, seq: u64, record: &Record, event: Option<&Event>) {
        let cancel = {
            let mut state = self.state();
            let safe = state.safe.observe(record);
            if state.interrupted || state.breakpoint_hit.is_some() {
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

    pub(crate) fn begin(&self, meta: &RunMeta) -> Result<RunId, JournalError> {
        {
            let state = self.state();
            if let Some(reason) = &state.divergence {
                return Err(JournalError::Corrupt(reason.clone()));
            }
            if state.control.is_none() && (!state.old.is_empty() || state.pending().is_some()) {
                return Err(JournalError::Unbound);
            }
        }
        let origin = self.prefix.clone().map_or(Origin::Root, Origin::Fork);
        let mut manifest = self.manifest.lock().unwrap_or_else(PoisonError::into_inner);
        let admitted = self.db.admit(
            &self.launch,
            meta.seed,
            meta.started_at,
            origin,
            &mut manifest,
        );
        drop(manifest);
        match admitted {
            Ok(writer) => {
                let id = writer.id();
                *self.writer() = Some(writer);
                self.state().run = Some(id);
                Ok(RunId::from_raw(id))
            }
            Err((id, err)) => {
                if let Some(id) = id {
                    self.state().run = Some(id);
                }
                Err(err)
            }
        }
    }

    fn writer(&self) -> MutexGuard<'_, Option<DbWriter>> {
        self.writer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn write<T>(
        &self,
        run: RunId,
        change: impl FnOnce(&mut DbWriter) -> Result<T, JournalError>,
    ) -> Result<T, JournalError> {
        let mut active = self.writer();
        let writer = active
            .as_mut()
            .filter(|writer| writer.id() == run.get())
            .ok_or(JournalError::UnknownRun(run.get()))?;
        let result = change(writer);
        if matches!(
            &result,
            Err(JournalError::Database {
                source: runvil_journal::Error::CommitUnknown { .. }
            })
        ) {
            active.take();
        }
        result
    }

    pub(crate) fn release(&self) {
        self.writer().take();
        let mut state = self.state();
        if !state.published {
            state.failed = true;
        }
    }

    pub(crate) fn run_admit_hook(&self, run: RunId, meta: &RunMeta) -> Result<(), Error> {
        let hook = self.state().admit_hook.take();
        match hook {
            Some(hook) => hook(run, meta),
            None => Ok(()),
        }
    }

    pub(crate) fn checkpoint(&self) {
        let pending = !matches!(self.db.checkpoint(), Ok(true));
        self.checkpoint_pending.store(pending, Ordering::Release);
    }

    pub(crate) fn take_inbox(&self) -> Vec<String> {
        let mut state = self.state();
        if state.failed
            || state.divergence.is_some()
            || state
                .pending()
                .is_some_and(|s| s.after <= state.cursor as u64)
        {
            return Vec::new();
        }
        let mut messages = Vec::new();
        while let Some(&(at, release)) = state.releases.get(state.sent)
            && state.cursor == release
        {
            let Value::String(text) = &state.old[at].record.payload["text"] else {
                unreachable!("inputs validated the selected inbox message")
            };
            messages.push(text.clone());
            state.sent += 1;
        }
        messages
    }

    pub(crate) fn ending(&self, result: &Result<String, Error>) -> Result<(), String> {
        let mut state = self.state();
        if let Some(divergence) = &state.divergence {
            return Err(divergence.clone());
        }
        if state.published && state.matched() {
            return Ok(());
        }
        state.failed = true;
        // The driver detected a mismatch before the recorder could compare
        // the next entry. Keep its diagnostic and seal the unpublished child.
        if result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::RecorderFailed)
        {
            return Ok(());
        }
        let ended = match result {
            Ok(_) => "a result".to_owned(),
            Err(error) => format!("the error: {}", error.located_message()),
        };
        let pending = if let Some(stop) = state.next_stop() {
            format!(
                ", before its stop at check {} {} after record {}",
                stop.check,
                stop.at.as_str(),
                stop.after
            )
        } else if state.next_cancel().is_some() {
            ", before its recorded cancellation".to_owned()
        } else {
            String::new()
        };
        Err(format!(
            "the run ended after replaying {} of the journal's {} records{pending}; it ended with {ended}",
            state.cursor,
            state.old.len()
        ))
    }

    /// A live event has no round or file evidence. A breakpoint, by
    /// contrast, must see the recorder at each individual event position.
    pub(crate) fn try_event_batch(
        &self,
        run: RunId,
        events: &[(Record, &Event)],
    ) -> Result<bool, JournalError> {
        let seq = {
            let state = self.state();
            if !state.published || !state.matched() || state.stop_condition.is_some() {
                return Ok(false);
            }
            state.next_seq
        };
        self.write(run, |writer| {
            writer.append_events(seq, events.iter().map(|(record, _)| record))
        })?;
        let mut state = self.state();
        state.next_seq += events.len() as u64;
        state.live_records += events.len();
        for (record, _) in events {
            state.safe.observe(record);
        }
        Ok(true)
    }

    pub(crate) fn observe(&self, record: &Record, mut detail: Option<Value>) -> Observed {
        let mut state = self.state();
        if let Some(divergence) = &state.divergence {
            return Observed::Diverged(divergence.clone());
        }
        state.rounds.observe(record, &mut detail);
        let pos = state.position();
        if let Some(point) = state.pending().filter(|point| point.after <= pos) {
            let (action, produced) = if state.next_cancel().is_some() {
                ("cancellation", record.kind.as_str().to_owned())
            } else if state.next_stop().is_some() {
                ("stop", render(record))
            } else {
                ("catalog switch", render(record))
            };
            let divergence = format!(
                "replay diverged at record {pos} of run {}: the run produced {produced} before its {action} at check {} {} after record {}",
                state.run.unwrap_or_default(),
                point.check,
                point.at.as_str(),
                point.after
            );
            state.divergence = Some(divergence.clone());
            state.failed = true;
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
            state.failed = true;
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
                    state.stopped.remove(&cursor);
                }
                RecordKind::Event => {}
            }
        }
        // Replay updates the safety boundary but cannot trigger a breakpoint.
        state.safe.observe(record);
        let consumed = &mut state.old[cursor];
        consumed.answer = None;
        if record.kind == RecordKind::Answer
            && record.payload.get("Vfs").is_none()
            && record.payload.get("VfsReceipt").is_none()
            && record.payload != DROPPED
        {
            consumed.record.payload = Value::Null;
        }
        state.cursor += 1;
        Observed::Replayed
    }

    pub(crate) fn catalog_changed(
        &self,
        point: ControlPoint,
        catalog: &runvil_types::ModelCatalog,
        selection: &runvil_types::ModelSelection,
    ) -> Result<bool, String> {
        let mut state = self.state();
        let pos = state.position();
        if let Some((expected, Control::Catalog(saved, roles))) = state.controls.get(state.consumed)
            && *expected == point
            && point.after == pos
            && saved.models() == catalog.models()
            && roles == selection
        {
            state.consumed += 1;
            return Ok(false);
        }
        if state.published {
            return Ok(true);
        }
        state.failed = true;
        Err(format!(
            "replay diverged at record {pos}: unexpected catalog replacement",
        ))
    }

    pub(crate) fn refusal_changed(
        &self,
        point: ControlPoint,
        control: &Control,
    ) -> Result<bool, String> {
        let mut state = self.state();
        let pos = state.position();
        if let Some((expected, saved)) = state.controls.get(state.consumed)
            && *expected == point
            && point.after == pos
            && match (saved, control) {
                (Control::Refusal(a), Control::Refusal(b)) => a == b,
                (Control::Fail(a), Control::Fail(b)) => a == b,
                _ => false,
            }
        {
            state.consumed += 1;
            return Ok(false);
        }
        if state.published {
            return Ok(true);
        }
        state.failed = true;
        Err(format!(
            "replay diverged at record {pos}: unexpected refusal transition",
        ))
    }

    pub(crate) fn stopped(&self, stop: StopAt) -> Result<bool, String> {
        let mut state = self.state();
        if let Some(divergence) = &state.divergence {
            return Err(divergence.clone());
        }
        let pos = state.position();
        if state.next_stop() == Some(stop) && pos == stop.after {
            state.safe.stop(stop);
            state.consumed += 1;
            return Ok(false);
        }
        if state.published {
            state.safe.stop(stop);
            return Ok(true);
        }
        let place = format!(
            "replay diverged at record {pos} of run {}: the run's stop at its check {} {} after record {}",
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
        state.failed = true;
        Err(divergence)
    }

    pub(crate) fn canceled(
        &self,
        point: ControlPoint,
        wake: Option<&CancelWake>,
    ) -> Result<(), String> {
        let mut state = self.state();
        if state.published {
            return Ok(());
        }
        if state.position() == point.after && state.next_cancel() == Some((point, wake)) {
            state.consumed += 1;
            return Ok(());
        }
        state.failed = true;
        Err(format!(
            "unexpected cancellation at check {} {} after record {} while replaying {} of the journal's {} records",
            point.check,
            point.at.as_str(),
            point.after,
            state.cursor,
            state.old.len()
        ))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct State {
    run: Option<i64>,
    published: bool,
    failed: bool,
    interrupted: bool,
    started_at: Option<Timestamp>,
    old: Vec<Stored>,
    typed: history_codec::Answers,
    answers: HashMap<Key, usize>,
    files: HashMap<Key, Vec<usize>>,

    rounds: rounds::Rounds,

    /// Index in `old` of each unanswered request, keyed by its Engine ID.
    outstanding: HashMap<u64, usize>,
    safe: SafePause,
    deferred: Option<BreakpointHit>,
    controls: Arc<[(ControlPoint, Control)]>,
    consumed: usize,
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
    admit_hook: Option<AdmitHook>,
}

impl State {
    fn position(&self) -> u64 {
        if self.published {
            self.next_seq
        } else {
            self.cursor as u64
        }
    }

    fn matched(&self) -> bool {
        !self.failed
            && self.divergence.is_none()
            && self.cursor == self.old.len()
            && self.pending().is_none()
            && self.stopped.is_empty()
    }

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

    fn pending(&self) -> Option<ControlPoint> {
        self.controls.get(self.consumed).map(|(point, _)| *point)
    }
    fn next_cancel(&self) -> Option<(ControlPoint, Option<&CancelWake>)> {
        self.controls
            .get(self.consumed)
            .and_then(cancel::cancellation)
    }
    fn next_stop(&self) -> Option<StopAt> {
        let (point, Control::Stop(reached)) = self.controls.get(self.consumed)? else {
            return None;
        };
        Some(StopAt {
            after: point.after,
            check: point.check,
            at: point.at,
            reached: *reached,
        })
    }
}

const SHOWN: usize = 200;

const DROPPED: &str = "Dropped";

fn dropped(stored: &Stored) -> bool {
    stored.record.kind == RecordKind::Answer && stored.record.payload == DROPPED
}

// The driver applies these drops at their control boundary. Scan each group once.
fn stopped_answers(
    old: &[Stored],
    stops: &[StopAt],
    cancel: Option<ControlPoint>,
) -> HashSet<usize> {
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
pub(crate) struct Inputs {
    answers: HashMap<Key, usize>,
    files: HashMap<Key, Vec<usize>>,
    releases: Vec<(usize, usize)>,
    cancel: Option<ControlPoint>,
    wake: Option<CancelWake>,
}

/// Only the driver can mark an external message. Lua also produces
/// inbox events, and an adjacent pair need not belong to one batch.
pub(crate) fn inputs(
    old: &[Stored],
    manifest: &Value,
    controls: &[(ControlPoint, Control)],
) -> Result<Inputs, String> {
    let mut inputs = Inputs::default();
    let mut parents = HashMap::new();
    for (index, row) in old.iter().enumerate() {
        let record = &row.record;
        match record.kind {
            RecordKind::Effect => {
                if record.payload.get("ToolCall").is_some()
                    && let Some(id) = record.effect_id
                {
                    parents.insert(id, (index, key(record)));
                } else if let Some(call) =
                    record.payload.pointer("/Vfs/call").and_then(Value::as_u64)
                    && let Some((_, tool)) = parents.get(&call)
                {
                    inputs.files.entry(tool.clone()).or_default().push(index);
                }
                continue;
            }
            RecordKind::Answer => {
                inputs.answers.insert(key(record), index);
                if !dropped(row) {
                    continue;
                }
            }
            RecordKind::Event => {}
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
            inputs.cancel = Some(ControlPoint {
                after,
                check: cancel["check"]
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
        let point = ControlPoint {
            after: saved["after"].as_u64().ok_or_else(invalid)?,
            check: saved["checks_done"]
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
        if let Some(wake) = saved.get("wake") {
            // An observer can cancel immediately after the driver records a stop.
            let stopped = matches!(controls.last(), Some((at, Control::Stop(_))) if *at == point);
            inputs.wake = Some(cancel::decode(
                wake, point, old, &parents, &inputs, stopped,
            )?);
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
mod tests;
