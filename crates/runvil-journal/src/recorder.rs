//! `RunRecorder` implementation backed by a [`crate::Session`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use runvil::event::Event;
use runvil::harness::{Record, RunId, RunMeta, RunRecorder, StopAt, make_recorder_error};
use runvil::{BoxFuture, Error};
use tokio::task::consume_budget;

use crate::error::JournalError;
use crate::session::{Observed, Shared};

pub(crate) struct JournalRecorder {
    shared: Arc<Shared>,
    claimed: AtomicBool,
}

impl JournalRecorder {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        JournalRecorder {
            shared,
            claimed: AtomicBool::new(false),
        }
    }

    async fn record_entry(
        &self,
        run: RunId,
        record: Record,
        event: Option<&Event>,
    ) -> Result<(), Error> {
        match self.shared.observe(&record) {
            Observed::Replayed { seq, stored_answer } => {
                if self.shared.is_fork() {
                    let mut db = self.shared.db.lock().await;
                    db.append(run.get(), seq, &record, stored_answer.as_ref())
                        .map_err(make_recorder_error)?;
                }
                self.shared.notify_record(run, seq, &record, event, true);
                consume_budget().await;
                Ok(())
            }
            Observed::Diverged(difference) => {
                if self.shared.is_fork() {
                    Err(self.fail_fork(run, difference).await)
                } else {
                    Err(make_recorder_error(difference))
                }
            }
            Observed::Live { seq, answer } => {
                {
                    let mut db = self.shared.db.lock().await;
                    db.append(run.get(), seq, &record, answer.as_ref())
                        .map_err(make_recorder_error)?;
                }
                self.shared.notify_record(run, seq, &record, event, false);
                self.shared.check_breakpoint(seq, &record, event);
                Ok(())
            }
        }
    }
}

impl RunRecorder for JournalRecorder {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        Box::pin(async move {
            if self.shared.claim() {
                return Err(make_recorder_error(JournalError::Begun));
            }
            self.claimed.store(true, Ordering::SeqCst);
            let begun = self.begun(&meta).await;
            match &begun {
                Ok(run) => self.shared.notify_run_start(*run, &meta),
                Err(_) => self.shared.refuse().await,
            }
            begun
        })
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.record_entry(run, record, None).await })
    }

    fn append_event<'a>(
        &'a self,
        run: RunId,
        record: Record,
        event: &'a Event,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move { self.record_entry(run, record, Some(event)).await })
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            let live_stop = match self.shared.stopped(stop) {
                Ok(live_stop) => live_stop,
                Err(reason) => {
                    if self.shared.is_fork() {
                        return Err(self.fail_fork(run, reason).await);
                    }
                    return Err(make_recorder_error(reason));
                }
            };
            if live_stop || self.shared.is_fork() {
                let mut db = self.shared.db.lock().await;
                db.stop(run.get(), stop).map_err(make_recorder_error)?;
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
            if let Err(reason) = self.shared.ending(&result) {
                if self.shared.is_fork() {
                    return Err(self.fail_fork(run, reason).await);
                }
                return Err(make_recorder_error(reason));
            }
            self.shared.notify_run_end(run, &result);
            let (status, text, paused_at_seq) = if let Some(hit) = self.shared.breakpoint_hit() {
                ("paused", hit.reason, Some(hit.pause_seq))
            } else {
                match result {
                    Ok(text) => ("completed", text, None),
                    Err(error) if error.is_canceled() => {
                        ("canceled", error.located_message(), None)
                    }
                    Err(error) => ("failed", error.located_message(), None),
                }
            };
            let mut db = self.shared.db.lock().await;
            db.end(run.get(), status, &text, paused_at_seq)
                .map_err(make_recorder_error)?;
            self.shared.mark_ended();
            Ok(())
        })
    }
}

impl JournalRecorder {
    async fn fail_fork(&self, run: RunId, reason: String) -> Error {
        {
            let mut db = self.shared.db.lock().await;
            // lint-allow(drop-call-result): UPDATE_RUN_ENDED is idempotent and the divergence error takes precedence
            let _ = db.end(run.get(), "failed", &reason, None);
        }
        self.shared.mark_ended();
        let error = make_recorder_error(reason);
        let failed = Err(error.clone());
        self.shared.notify_run_end(run, &failed);
        error
    }

    async fn begun(&self, meta: &RunMeta) -> Result<RunId, Error> {
        self.shared.own().await.map_err(make_recorder_error)?;
        let run = if let Some(run) = self.shared.resumed_run() {
            run
        } else {
            let mut db = self.shared.db.lock().await;
            db.begin(
                &self.shared.launch,
                meta.seed,
                meta.started_at,
                self.shared.fork_parent(),
                self.shared.replayed_prefix_len(),
            )
            .map(RunId::from_raw)
            .map_err(make_recorder_error)?
        };
        self.shared.begin(run).map_err(make_recorder_error)?;
        Ok(run)
    }
}

impl Drop for JournalRecorder {
    fn drop(&mut self) {
        if self.claimed.load(Ordering::SeqCst) {
            self.shared.leave();
        }
    }
}
