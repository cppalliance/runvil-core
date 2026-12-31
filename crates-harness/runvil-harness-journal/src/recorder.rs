//! Synchronous recording and verified publication for one session.

use std::sync::{Arc, OnceLock, PoisonError};

use runvil_harness::event::Event;
use runvil_harness::harness::{
    Control, ControlPoint, Record, RecordDetail, RunId, RunMeta, RunRecorder, StopAt,
    make_recorder_error,
};
use runvil_types::Error;
use serde_json::Value;

use crate::answer;
use crate::db::DbWriter;
use crate::debug::BreakpointHit;
use crate::error::JournalError;
use crate::session::{Observed, Shared};

#[cfg(test)]
mod tests;

pub(crate) struct JournalRecorder {
    shared: Arc<Shared>,
    // Several setups can reference a session. Only the one that actually
    // started the run owns its lease.
    run: OnceLock<RunId>,
}

impl Drop for JournalRecorder {
    fn drop(&mut self) {
        if self.run.get().is_some() {
            self.shared.release();
        }
    }
}

impl JournalRecorder {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            run: OnceLock::new(),
        }
    }

    fn check_run(&self, run: RunId) -> Result<(), Error> {
        if self.run.get() == Some(&run) {
            Ok(())
        } else {
            Err(make_recorder_error(JournalError::UnknownRun(run.get())))
        }
    }

    fn record_entry(
        &self,
        run: RunId,
        record: &Record,
        event: Option<&Event>,
        detail: Option<Value>,
    ) -> Result<(), Error> {
        self.check_run(run)?;
        match self.shared.observe(record, detail) {
            Observed::Replayed => self.publish_if_matched(run),
            Observed::Diverged(reason) => Err(self.shared.diverged(run, reason)),
            Observed::Live { seq, answer } => {
                self.shared
                    .write(run, |writer| writer.append(seq, record, answer.as_ref()))
                    .map_err(make_recorder_error)?;
                self.shared.check_breakpoint(seq, record, event);
                Ok(())
            }
        }
    }

    fn publish_if_matched(&self, run: RunId) -> Result<(), Error> {
        self.shared.publish_or_diverge(run)
    }
}

impl Shared {
    pub(crate) fn publish_or_diverge(&self, run: RunId) -> Result<(), Error> {
        if let Err(error) = self.publish_if_matched(run) {
            let reason = format!("could not publish replay of run {}: {error}", run.get());
            if matches!(
                error,
                JournalError::Database {
                    source: runvil_journal::Error::CommitUnknown { .. }
                }
            ) {
                self.release();
                return Err(make_recorder_error(reason));
            }
            return Err(self.diverged(run, reason));
        }
        Ok(())
    }
    pub(crate) fn diverged(&self, run: RunId, reason: String) -> Error {
        let error = make_recorder_error(reason);
        let cleared = self.clear_cancel_metadata(run);
        if let Err(write) = self.finalize(run, &Err(error.clone()), None) {
            return write.with_cause(&error);
        }
        if let Err(write) = cleared {
            return write.with_cause(&error);
        }
        error
    }

    pub(crate) fn clear_cancel_metadata(&self, run: RunId) -> Result<(), Error> {
        let mut manifest = self.manifest.lock().unwrap_or_else(PoisonError::into_inner);
        if manifest
            .as_object_mut()
            .and_then(|fields| fields.remove("cancel"))
            .is_none()
        {
            return Ok(());
        }
        self.write(run, |writer| writer.set_metadata(&manifest))
            .map_err(make_recorder_error)
    }

    fn finalize(
        &self,
        run: RunId,
        result: &Result<String, Error>,
        pause: Option<BreakpointHit>,
    ) -> Result<(), Error> {
        let unread = self.unread.lock().unwrap_or_else(PoisonError::into_inner);
        let saved = self.write(run, |writer| persist(writer, result, pause, &unread));
        drop(unread);
        self.release();
        saved.map_err(make_recorder_error)?;
        self.checkpoint();
        self.notify_run_end(run, result);
        Ok(())
    }
}

impl RunRecorder for JournalRecorder {
    fn begin_run(&self, meta: RunMeta) -> Result<RunId, Error> {
        if self.shared.claim() {
            return Err(make_recorder_error(JournalError::Begun));
        }
        let run = self
            .shared
            .begin(&meta)
            .inspect_err(|_| self.shared.release())
            .map_err(make_recorder_error)?;
        self.run
            .set(run)
            .map_err(|_| make_recorder_error(JournalError::Begun))?;
        self.publish_if_matched(run)?;
        Ok(run)
    }

    fn append(&self, run: RunId, record: &Record) -> Result<(), Error> {
        self.record_entry(run, record, None, None)
    }

    fn append_event(&self, run: RunId, record: &Record, event: &Event) -> Result<(), Error> {
        self.record_entry(run, record, Some(event), None)
    }

    fn append_events(&self, run: RunId, events: &[(Record, &Event)]) -> Result<(), Error> {
        self.check_run(run)?;
        if events.len() > 1
            && self
                .shared
                .try_event_batch(run, events)
                .map_err(make_recorder_error)?
        {
            return Ok(());
        }
        for (record, event) in events {
            self.append_event(run, record, event)?;
        }
        Ok(())
    }

    fn append_detailed(
        &self,
        run: RunId,
        record: &Record,
        detail: RecordDetail<'_>,
    ) -> Result<(), Error> {
        self.check_run(run)?;
        let event = match detail {
            RecordDetail::Inbox { event, .. } => Some(event),
            _ => None,
        };
        let value = self.shared.encode(record, detail)?;
        self.record_entry(run, record, event, value)
    }

    fn record_control(
        &self,
        run: RunId,
        point: ControlPoint,
        control: &Control,
    ) -> Result<(), Error> {
        self.check_run(run)?;
        match control {
            Control::Cancel => self.record_cancel(run, point),
            Control::Stop(reached) => self.record_stop(
                run,
                StopAt {
                    after: point.after,
                    check: point.check,
                    at: point.at,
                    reached: *reached,
                },
            ),
            Control::Catalog(c, s) => {
                if self
                    .shared
                    .catalog_changed(point, c, s)
                    .map_err(|reason| self.shared.diverged(run, reason))?
                {
                    self.shared
                        .write(run, |w| w.switch(point, c, s))
                        .map_err(make_recorder_error)
                } else {
                    self.publish_if_matched(run)
                }
            }
            Control::Refusal(_) | Control::Fail(_) => {
                if self
                    .shared
                    .refusal_changed(point, control)
                    .map_err(|msg| self.shared.diverged(run, msg))?
                {
                    self.shared
                        .write(run, |w| w.refusal(point, control))
                        .map_err(make_recorder_error)
                } else {
                    self.publish_if_matched(run)
                }
            }
        }
    }
    fn record_interrupted(&self, run: RunId, after: u64) -> Result<(), Error> {
        self.check_run(run)?;
        self.shared.mark_interrupted();
        let mut manifest = self
            .shared
            .manifest
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(fields) = manifest.as_object_mut() {
            fields.remove("cancel");
        }
        manifest["interrupted_at"] = Value::from(after);
        self.shared
            .write(run, |writer| writer.set_metadata(&manifest))
            .map_err(make_recorder_error)
    }

    fn end_run(&self, run: RunId, result: Result<String, Error>) -> Result<(), Error> {
        self.check_run(run)?;
        if let Err(reason) = self.shared.ending(&result) {
            return Err(self.shared.diverged(run, reason));
        }
        let cleared = if result
            .as_ref()
            .is_err_and(|error| error.code == runvil_types::ErrorCode::RecorderFailed)
        {
            self.shared.clear_cancel_metadata(run)
        } else {
            Ok(())
        };
        let finalized = self
            .shared
            .finalize(run, &result, self.shared.breakpoint_hit());
        cleared?;
        finalized
    }
}

impl JournalRecorder {
    fn record_cancel(&self, run: RunId, point: ControlPoint) -> Result<(), Error> {
        self.check_run(run)?;
        let persist = self
            .shared
            .accept_cancel(point)
            .map_err(|reason| self.shared.diverged(run, reason))?;
        if !persist {
            return Ok(());
        }
        let mut manifest = self
            .shared
            .manifest
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(fields) = manifest.as_object_mut() {
            fields.remove("interrupted_at");
        }
        manifest["cancel"] = serde_json::json!({
            "after":point.after,"checks_done":point.check,"at":point.at.as_str()
        });
        self.shared
            .write(run, |writer| writer.set_metadata(&manifest))
            .map_err(make_recorder_error)
    }

    pub(crate) fn record_stop(&self, run: RunId, stop: StopAt) -> Result<(), Error> {
        self.check_run(run)?;
        match self.shared.stopped(stop) {
            Ok(true) => self
                .shared
                .write(run, |writer| writer.stop(stop))
                .map_err(make_recorder_error),
            Ok(false) => self.publish_if_matched(run),
            Err(reason) => Err(self.shared.diverged(run, reason)),
        }
    }
}

fn persist(
    writer: &mut DbWriter,
    result: &Result<String, Error>,
    pause: Option<BreakpointHit>,
    unread: &[String],
) -> Result<(), JournalError> {
    if let Some(hit) = pause {
        let cutoff = usize::try_from(hit.pause_seq)
            .map_err(|_| JournalError::Corrupt("invalid pause cutoff".into()))?;
        return writer.end_archive("paused", &hit.reason, Some(cutoff), unread, None);
    }
    match result {
        Ok(text) => writer.end_archive("completed", text, None, unread, None),
        Err(error) => {
            let status = if error.is_canceled() {
                "canceled"
            } else {
                "failed"
            };
            let encoded = answer::of_tool(&Err(error.clone()))
                .map_err(|e| JournalError::Corrupt(e.located_message()))?;
            let failure = encoded
                .get("Err")
                .ok_or_else(|| JournalError::Corrupt("missing recorded failure".into()))?;
            writer.end_archive(
                status,
                &error.located_message(),
                None,
                unread,
                Some(failure),
            )
        }
    }
}
