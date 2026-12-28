//! `RunRecorder` implementation backed by a [`crate::Session`].

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use runvil_harness::event::Event;
use runvil_harness::harness::{
    CancelAt, Record, RecordDetail, RunId, RunMeta, RunRecorder, StopAt, make_recorder_error,
};
use runvil_types::{BoxFuture, Error};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::task::consume_budget;

use crate::answer;
use crate::db::Db;
use crate::debug::BreakpointHit;
use crate::error::JournalError;
use crate::session::{Observed, Shared};

#[cfg(test)]
mod tests;

pub(crate) struct JournalRecorder {
    shared: Arc<Shared>,
    writer: Mutex<Option<(RunId, Writer)>>,
}

// Finalization takes this guard from the recorder. A dropped caller cannot
// release it early, and a retained recorder cannot keep it after an error.
struct Writer {
    shared: Arc<Shared>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.shared.leave();
    }
}

impl JournalRecorder {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        JournalRecorder {
            shared,
            writer: Mutex::new(None),
        }
    }

    fn writer(&self) -> MutexGuard<'_, Option<(RunId, Writer)>> {
        self.writer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn check_run(&self, run: RunId) -> Result<(), Error> {
        if self.writer().as_ref().is_some_and(|(id, _)| *id == run) {
            Ok(())
        } else {
            Err(make_recorder_error(JournalError::UnknownRun(run.get())))
        }
    }

    async fn record_entry(
        &self,
        run: RunId,
        record: Record,
        event: Option<&Event>,
        detail: Option<Value>,
    ) -> Result<(), Error> {
        self.check_run(run)?;
        match self.shared.observe(&record, detail) {
            Observed::Replayed {
                seq,
                payload,
                stored_answer,
            } => {
                let record = Record { payload, ..record };
                if self.shared.is_fork() {
                    let mut db = self.shared.db.lock().await;
                    db.append(run.get(), seq, &record, stored_answer.as_ref())
                        .map_err(make_recorder_error)?;
                    if seq.checked_add(1) == Some(self.shared.replayed_prefix_len()) {
                        self.finish_copy(&mut db, run)?;
                    }
                }
                consume_budget().await;
                Ok(())
            }
            Observed::Diverged(reason) => Err(self.diverged(run, reason).await),
            Observed::Live { seq, answer } => {
                {
                    let mut db = self.shared.db.lock().await;
                    db.append(run.get(), seq, &record, answer.as_ref())
                        .map_err(make_recorder_error)?;
                }
                self.shared.check_breakpoint(seq, &record, event);
                Ok(())
            }
        }
    }

    fn finish_copy(&self, db: &mut Db, run: RunId) -> Result<(), Error> {
        if self.shared.prefix_complete() {
            let mut manifest = self
                .shared
                .manifest
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if manifest["copy_pending"] == true {
                let mut updated = manifest.clone();
                updated["copy_pending"] = Value::Bool(false);
                db.set_manifest(run.get(), &updated)
                    .map_err(make_recorder_error)?;
                *manifest = updated;
            }
        }
        Ok(())
    }
}

impl RunRecorder for JournalRecorder {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        Box::pin(async move {
            if self.shared.claim() {
                return Err(make_recorder_error(JournalError::Begun));
            }
            let writer = Writer {
                shared: Arc::clone(&self.shared),
            };
            let begun = self.begun(&meta).await;
            match &begun {
                Ok(run) => {
                    *self.writer() = Some((*run, writer));
                }
                Err(_) => self.shared.refuse().await,
            }
            begun
        })
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.record_entry(run, record, None, None).await })
    }

    fn append_event<'a>(
        &'a self,
        run: RunId,
        record: Record,
        event: &'a Event,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move { self.record_entry(run, record, Some(event), None).await })
    }

    fn append_detailed<'a>(
        &'a self,
        run: RunId,
        record: Record,
        detail: RecordDetail<'a>,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.check_run(run)?;
            let event = match detail {
                RecordDetail::Inbox { event, .. } => Some(event),
                _ => None,
            };
            let value = self.shared.encode(&record, detail)?;
            self.record_entry(run, record, event, value).await
        })
    }

    fn record_cancel(&self, run: RunId, point: CancelAt) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.check_run(run)?;
            // A new cancellation during comparison interrupts the replay;
            // never overwrite an unfinished parent's control history.
            if !self.shared.prefix_complete() && !self.shared.is_fork() {
                return Ok(());
            }
            let mut db = self.shared.db.lock().await;
            let mut manifest = self
                .shared
                .manifest
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut updated = manifest.clone();
            updated["cancel"] = serde_json::json!({"after":point.after,"checks_done":point.checks_done,"at":point.at.as_str()});
            db.set_manifest(run.get(), &updated)
                .map_err(make_recorder_error)?;
            *manifest = updated;
            Ok(())
        })
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.check_run(run)?;
            let live_stop = match self.shared.stopped(stop) {
                Ok(live_stop) => live_stop,
                Err(reason) => return Err(self.diverged(run, reason).await),
            };
            if live_stop || self.shared.is_fork() {
                let mut db = self.shared.db.lock().await;
                db.stop(run.get(), stop).map_err(make_recorder_error)?;
                if !live_stop && stop.after == self.shared.replayed_prefix_len() {
                    self.finish_copy(&mut db, run)?;
                }
            }
            Ok(())
        })
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.check_run(run)?;
            if let Err(reason) = self.shared.ending(&result) {
                return Err(self.diverged(run, reason).await);
            }
            self.finalize(run, result, self.shared.breakpoint_hit())
                .await
        })
    }
}

impl JournalRecorder {
    async fn diverged(&self, run: RunId, reason: String) -> Error {
        let error = make_recorder_error(reason);
        if self.shared.is_fork()
            && let Err(write) = self.finalize(run, Err(error.clone()), None).await
        {
            return write.with_cause(&error);
        }
        error
    }

    async fn finalize(
        &self,
        run: RunId,
        result: Result<String, Error>,
        pause: Option<BreakpointHit>,
    ) -> Result<(), Error> {
        let (_, writer) = self
            .writer()
            .take_if(|(id, _)| *id == run)
            .ok_or_else(|| make_recorder_error(JournalError::UnknownRun(run.get())))?;
        let finish = async move {
            // Release the connection and the blocking worker before checkpoint
            // requests another worker, even when the pool has only one thread.
            let (writer, result) = tokio::task::spawn_blocking(move || {
                persist(&writer.shared, run, &result, pause)?;
                writer.shared.mark_ended();
                Ok::<_, Error>((writer, result))
            })
            .await
            .map_err(make_recorder_error)??;
            writer.shared.checkpoint().await;
            writer.shared.notify_run_end(run, &result);
            Ok(())
        };
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn(finish).await.map_err(make_recorder_error)?
        } else {
            // A live run can be driven by a non-Tokio executor.
            let (send, receive) = tokio::sync::oneshot::channel();
            std::thread::Builder::new()
                .spawn(move || {
                    let outcome = tokio::runtime::Builder::new_current_thread()
                        .build()
                        .map_err(make_recorder_error)
                        .and_then(|runtime| runtime.block_on(finish));
                    let _ = send.send(outcome);
                })
                .map_err(make_recorder_error)?;
            receive.await.map_err(make_recorder_error)?
        }
    }

    async fn begun(&self, meta: &RunMeta) -> Result<RunId, Error> {
        self.shared.own().await.map_err(make_recorder_error)?;
        let run = if let Some(run) = self.shared.resumed_run() {
            run
        } else {
            let mut db = self.shared.db.lock().await;
            self.insert(&mut db, meta)
                .map(RunId::from_raw)
                .map_err(make_recorder_error)?
        };
        self.shared.begin(run).map_err(make_recorder_error)?;
        Ok(run)
    }

    fn insert(&self, db: &mut Db, meta: &RunMeta) -> Result<i64, JournalError> {
        let parent = self.shared.fork_parent();
        let replayed = self.shared.replayed_prefix_len();
        let manifest = self
            .shared
            .manifest
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        if manifest.is_null() {
            return db.begin(
                &self.shared.launch,
                meta.seed,
                meta.started_at,
                parent,
                replayed,
            );
        }
        db.begin_archive(
            &self.shared.launch,
            meta.seed,
            meta.started_at,
            parent,
            replayed,
            &manifest,
        )
    }
}

fn persist(
    shared: &Shared,
    run: RunId,
    result: &Result<String, Error>,
    pause: Option<BreakpointHit>,
) -> Result<(), Error> {
    let mut db = shared.db.blocking_lock();
    let unread = shared.unread.lock().unwrap_or_else(PoisonError::into_inner);
    let run = run.get();
    if let Some(hit) = pause {
        let cutoff = usize::try_from(hit.pause_seq).map_err(make_recorder_error)?;
        return db
            .end_archive(run, "paused", &hit.reason, Some(cutoff), &unread, None)
            .map_err(make_recorder_error);
    }
    match result {
        Ok(text) => db.end_archive(run, "completed", text, None, &unread, None),
        Err(error) => {
            let status = if error.is_canceled() {
                "canceled"
            } else {
                "failed"
            };
            // Use the same structured error as an individual effect failure.
            let encoded = answer::of_tool(&Err(error.clone()))?;
            let failure = encoded
                .get("Err")
                .ok_or_else(|| make_recorder_error("missing recorded failure"))?;
            db.end_archive(
                run,
                status,
                &error.located_message(),
                None,
                &unread,
                Some(failure),
            )
        }
    }
    .map_err(make_recorder_error)
}
