use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
}

impl RunRecorder for JournalRecorder {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        Box::pin(async move {
            if self.shared.claim() {
                return Err(make_recorder_error(JournalError::Begun));
            }
            self.claimed.store(true, Ordering::SeqCst);
            let begun = self.begun(meta).await;
            if begun.is_err() {
                self.shared.refuse();
            }
            begun
        })
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            match self.shared.observe(&record) {
                Observed::Replayed => {
                    consume_budget().await;
                    Ok(())
                }
                Observed::Diverged(difference) => Err(make_recorder_error(difference)),
                Observed::Live { seq, answer } => {
                    let mut db = self.shared.db.lock().await;
                    db.append(run.get(), seq, &record, answer.as_ref())
                        .map_err(make_recorder_error)
                }
            }
        })
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            if self.shared.stopped(stop).map_err(make_recorder_error)? {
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
            self.shared.ending(&result).map_err(make_recorder_error)?;
            let (status, result) = match result {
                Ok(text) => ("completed", text),
                Err(error) if error.is_canceled() => ("canceled", error.located_message()),
                Err(error) => ("failed", error.located_message()),
            };
            let mut db = self.shared.db.lock().await;
            db.end(run.get(), status, &result)
                .map_err(make_recorder_error)
        })
    }
}

impl JournalRecorder {
    async fn begun(&self, meta: RunMeta) -> Result<RunId, Error> {
        self.shared.own().await.map_err(make_recorder_error)?;
        let run = if let Some(run) = self.shared.resumed_run() {
            run
        } else {
            let mut db = self.shared.db.lock().await;
            db.begin(&self.shared.launch, meta.seed, meta.started_at)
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
