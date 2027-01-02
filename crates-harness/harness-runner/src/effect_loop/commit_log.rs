//! The accepted prefix of one run. Only a successful append advances the
//! position. Stops and cancellation refer to checks at that position.

use runvil_engine::effect::{EffectAnswer, EffectId, IssuedEffect};
use runvil_engine::event::Event;
use runvil_engine::ids::Provenance;
use runvil_types::Error;

use super::{DriveError, Flights, RunControl, differs, differs_error, place};
use crate::harness::{RunReport, RunSetup};
use crate::recorder::{
    CancelWake, Control, ControlPoint, FileObservation, Record, RecordDetail, RecordKind, RunId,
    RunMeta, StopAt, StopCheck, make_recorder_error, refused,
};

pub(crate) struct CommitLog<'a> {
    pub(super) setup: &'a RunSetup,
    pub(crate) run_id: RunId,
    appended: u64,
    checks: u32,
    cancel_seen: bool,
    controls: &'a [(ControlPoint, Control)],
}

enum Evidence<'a> {
    Event(&'a Event),
    Detail(RecordDetail<'a>),
}

impl<'a> CommitLog<'a> {
    pub(crate) fn begin(setup: &'a RunSetup, meta: &RunMeta) -> Result<Self, Error> {
        let run_id = setup.recorder.begin_run(meta.clone())?;
        setup.notify(|o| o.on_run_start(run_id, meta));
        Ok(Self {
            setup,
            run_id,
            appended: 0,
            checks: 0,
            cancel_seen: false,
            controls: &setup.controls,
        })
    }

    pub(super) fn position(&self) -> u64 {
        self.appended
    }

    pub(super) fn refusal(&self, error: Error) -> DriveError {
        DriveError::Recorder(refused(self.run_id, error))
    }

    pub(super) fn events(&mut self, events: Vec<Event>) -> Result<(), DriveError> {
        // A cut can be inside this step. Preserve individual comparisons
        // for the whole step and notify observers at the original positions.
        if events.len() < 2
            || !self.controls.is_empty()
            || self.setup.observer.is_some()
            || self
                .setup
                .history
                .as_ref()
                .is_some_and(|history| self.appended < history.replayed_prefix_len())
        {
            for event in events {
                self.event(&event, None)?;
            }
            return Ok(());
        }
        let batch = events
            .iter()
            .map(|event| self.event_record(event).map(|record| (record, event)))
            .collect::<Result<Vec<_>, _>>()?;
        self.setup
            .recorder
            .append_events(self.run_id, &batch)
            .map_err(|e| self.refusal(e))?;
        self.appended += batch.len() as u64;
        self.checks = 0;
        Ok(())
    }

    fn event_record(&self, event: &Event) -> Result<Record, DriveError> {
        let payload =
            serde_json::to_value(event).map_err(|e| self.refusal(make_recorder_error(e)))?;
        Ok(record(event.provenance(), RecordKind::Event, None, payload))
    }

    pub(super) fn event(&mut self, event: &Event, after: Option<u64>) -> Result<(), DriveError> {
        let record = self.event_record(event)?;
        let evidence = match after {
            Some(after) => Evidence::Detail(RecordDetail::Inbox { event, after }),
            None => Evidence::Event(event),
        };
        self.append(&record, evidence)
    }

    pub(super) fn effect(&mut self, issued: &IssuedEffect) -> Result<(), DriveError> {
        let record = record(
            issued.provenance(),
            RecordKind::Effect,
            Some(issued.id().get()),
            issued.effect().record(),
        );
        self.append(
            &record,
            Evidence::Detail(RecordDetail::Effect {
                id: issued.id(),
                effect: issued.effect(),
            }),
        )
    }

    pub(super) fn answer(
        &mut self,
        id: EffectId,
        provenance: &Provenance,
        answer: &EffectAnswer,
        file: Option<FileObservation<'_>>,
    ) -> Result<(), DriveError> {
        let record = record(
            provenance,
            RecordKind::Answer,
            Some(id.get()),
            answer.record(),
        );
        self.append(
            &record,
            Evidence::Detail(RecordDetail::Answer { id, answer, file }),
        )
    }

    fn append(&mut self, record: &Record, evidence: Evidence<'_>) -> Result<(), DriveError> {
        if self.blocked() && !self.cancel_seen && self.next_stop().is_none() {
            return Err(self.missed());
        }
        let recorder = &self.setup.recorder;
        let event = match evidence {
            Evidence::Event(event) => {
                recorder
                    .append_event(self.run_id, record, event)
                    .map_err(|e| self.refusal(e))?;
                Some(event)
            }
            Evidence::Detail(detail) => {
                let event = match detail {
                    RecordDetail::Inbox { event, .. } => Some(event),
                    _ => None,
                };
                recorder
                    .append_detailed(self.run_id, record, detail)
                    .map_err(|e| self.refusal(e))?;
                event
            }
        };
        let seq = self.appended;
        self.appended += 1;
        self.checks = 0;
        // The recorder has returned and released its locks. Share the same
        // compact record with the observer while its typed input is alive.
        if self.setup.observer.is_some() {
            let replayed = self
                .setup
                .history
                .as_ref()
                .is_some_and(|h| seq < h.replayed_prefix_len());
            self.setup
                .notify(|o| o.on_record(self.run_id, seq, record, event, replayed));
        }
        Ok(())
    }

    pub(super) fn checkpoint(&mut self, at: StopCheck) -> StopAt {
        self.checks += 1;
        StopAt {
            after: self.appended,
            check: self.checks,
            at,
            reached: 0,
        }
    }

    fn next_stop(&self) -> Option<StopAt> {
        let (point, Control::Stop(reached)) = self.controls.first()? else {
            return None;
        };
        Some(StopAt {
            after: point.after,
            check: point.check,
            at: point.at,
            reached: *reached,
        })
    }

    pub(super) fn replayed(&mut self, here: StopAt) -> Result<Option<StopAt>, DriveError> {
        let Some(next) = self.next_stop() else {
            return Ok(None);
        };
        if (next.after, next.check) > (here.after, here.check) {
            return Ok(None);
        }
        if (next.after, next.check, next.at) != (here.after, here.check, here.at) {
            return Err(differs(next, &place(here)));
        }
        self.controls = &self.controls[1..];
        Ok(Some(next))
    }

    pub(super) fn stop(&self, stop: StopAt) -> Result<(), DriveError> {
        self.setup
            .recorder
            .record_control(
                self.run_id,
                ControlPoint {
                    after: stop.after,
                    check: stop.check,
                    at: stop.at,
                },
                &Control::Stop(stop.reached),
            )
            .map_err(|e| self.refusal(e))?;
        self.setup.notify(|o| o.on_stop(self.run_id, stop));
        Ok(())
    }

    pub(super) fn blocked(&self) -> bool {
        self.controls
            .first()
            .is_some_and(|(p, _)| p.after <= self.appended)
    }
    pub(super) fn missed(&self) -> DriveError {
        DriveError::Diverged(refused(
            self.run_id,
            make_recorder_error("unreached or wrong-phase control"),
        ))
    }
    pub(super) fn remaining(&self) -> bool {
        !self.controls.is_empty()
    }

    /// Waiting controls have been consumed. Check the next opportunity
    /// before a live poll can start work or wait indefinitely for input.
    pub(super) fn validate_wait(&self, here: StopAt, flights: &Flights) -> Result<(), DriveError> {
        let Some((next, action)) = self.controls.first() else {
            return Ok(());
        };
        if next.after > here.after {
            return Ok(());
        }
        if let Some(stop) = self.next_stop() {
            return Err(differs(stop, &place(here)));
        }
        if (next.after, next.check) > (here.after, here.check) {
            return Ok(());
        }
        if (next.after, next.check) == (here.after, here.check) {
            // A send can observe cancellation before delivery. A tool's
            // file step skips both stop checks, but still checks controls
            // before the step and cancellation again after it.
            match (next.at, action) {
                (StopCheck::BeforeStep, Control::Cancel | Control::CancelWithWake(_))
                | (StopCheck::Waiting, Control::CancelWithWake(CancelWake::Send { .. })) => {
                    return Ok(());
                }
                (StopCheck::BeforeStep, _) | (StopCheck::AfterStep, Control::Cancel)
                    if flights.can_request_file() =>
                {
                    return Ok(());
                }
                _ => {}
            }
        }
        Err(self.missed())
    }

    pub(crate) fn take_cancel(&mut self, p: ControlPoint) -> bool {
        if matches!(self.controls.first(),Some((next,Control::Cancel)) if *next==p) {
            self.controls = &self.controls[1..];
            true
        } else {
            false
        }
    }

    /// Cancellation is terminal. A deferred send can precede other
    /// controls still to be consumed before that cancellation.
    pub(super) fn next_wake(&self) -> Option<(u64, u32, &'a CancelWake)> {
        let (point, Control::CancelWithWake(wake)) = self.controls.last()? else {
            return None;
        };
        let (after, check) = match wake {
            CancelWake::File { .. } => (point.after, point.check),
            CancelWake::Send {
                released_after,
                check,
                ..
            } => (*released_after, *check),
        };
        Some((after, check, wake))
    }

    pub(super) fn take_catalog(&mut self, p: ControlPoint) -> Option<&'a Control> {
        let (next, c @ (Control::Catalog(..) | Control::Refusal(..) | Control::Fail(_))) =
            self.controls.first()?
        else {
            return None;
        };
        if *next != p {
            return None;
        }
        self.controls = &self.controls[1..];
        Some(c)
    }
    pub(super) fn catalog(&self, p: ControlPoint, c: &Control) -> Result<(), DriveError> {
        self.setup
            .recorder
            .record_control(self.run_id, p, c)
            .map_err(|e| self.refusal(e))
    }
    pub(crate) fn point(&self, at: StopCheck) -> ControlPoint {
        ControlPoint {
            after: self.appended,
            check: self.checks,
            at,
        }
    }

    pub(crate) fn record_cancel(
        &mut self,
        point: ControlPoint,
        wake: Option<CancelWake>,
    ) -> Result<(), DriveError> {
        let action = wake.map_or(Control::Cancel, Control::CancelWithWake);
        self.setup
            .recorder
            .record_control(self.run_id, point, &action)
            .map_err(|e| self.refusal(e))?;
        self.cancel_seen = true;
        Ok(())
    }

    pub(super) fn interrupted(&mut self, after: u64) -> Result<(), DriveError> {
        if self.cancel_seen {
            return Ok(());
        }
        self.setup
            .recorder
            .record_interrupted(self.run_id, after)
            .map_err(|e| self.refusal(e))?;
        self.cancel_seen = true;
        Ok(())
    }

    /// A cancellation while waiting can be the only input that wakes a run.
    /// Reuse the existing stop count without adding a check.
    pub(super) fn canceled(
        &mut self,
        control: &RunControl,
        at: StopCheck,
        wake: impl FnOnce() -> Option<CancelWake>,
    ) -> Result<bool, DriveError> {
        if self.cancel_seen {
            return Ok(true);
        }
        let point = self.point(at);
        let observed = match self.controls.first() {
            Some((expected, Control::CancelWithWake(saved))) if *expected == point => {
                let observed = wake();
                // Waiting checks cancellation both before and just after
                // taking a batch. Let replay take it before matching it.
                if at == StopCheck::Waiting && observed.is_none() && !control.cancel.is_canceled() {
                    return Ok(false);
                }
                if observed.as_ref() != Some(saved) {
                    return Err(self.missed());
                }
                self.controls = &self.controls[1..];
                observed
            }
            _ if self.take_cancel(point) || control.cancel.is_canceled() => wake(),
            _ => return Ok(false),
        };
        control.cancel();
        self.record_cancel(point, observed)?;
        Ok(true)
    }

    pub(crate) fn unreached(
        &self,
        canceled: bool,
        ended: Option<&Error>,
    ) -> Result<(), DriveError> {
        if let Some(note) = self.next_stop()
            && !canceled
        {
            let refusal = differs_error(note, "the run ended");
            return Err(DriveError::StopsDiffer(match ended {
                Some(error) => refusal.with_cause(error),
                None => refusal,
            }));
        }
        if !canceled && self.remaining() {
            return Err(self.missed());
        }
        Ok(())
    }

    pub(crate) fn finish(
        &self,
        unread: Vec<String>,
        result: Result<String, Error>,
    ) -> Result<RunReport, DriveError> {
        if let Some(history) = &self.setup.history {
            history.unread(&unread);
        }
        let run_id = self.run_id;
        self.setup
            .recorder
            .end_run(run_id, result.clone())
            .map_err(|e| self.refusal(e))?;
        self.setup.notify(|o| o.on_run_end(run_id, &result));
        Ok(RunReport {
            run_id,
            result,
            unread,
        })
    }

    /// A failed write may already have sealed or released its writer.
    /// Only driver-detected mismatches still owe the recorder a terminal call.
    pub(crate) fn close_mismatch(&self, refusal: DriveError, unread: Vec<String>) -> DriveError {
        let original = match &refusal {
            DriveError::Recorder(_) => return refusal,
            DriveError::StopsDiffer(error) | DriveError::Diverged(error) => error,
        };
        if let Err(DriveError::Recorder(write)) = self.finish(unread, Err(original.clone())) {
            return DriveError::Recorder(write.with_cause(original));
        }
        match refusal {
            DriveError::Diverged(error) => DriveError::Recorder(error),
            other => other,
        }
    }
}

fn record(
    provenance: &Provenance,
    kind: RecordKind,
    effect_id: Option<u64>,
    payload: serde_json::Value,
) -> Record {
    Record {
        task_id: provenance.task.to_string(),
        task_seq: provenance.seq,
        kind,
        effect_id,
        payload,
    }
}
