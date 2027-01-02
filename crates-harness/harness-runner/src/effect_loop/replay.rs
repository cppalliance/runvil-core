//! Replay is driven by the next record, not by the executor. The same
//! Engine step, withdrawal and control paths run on both sides of a cut.

use std::collections::BTreeMap;

use runvil_engine::effect::{Effect, EffectAnswer, EffectId, IssuedEffect};
use runvil_engine::ids::Provenance;
use runvil_engine::vfs::VfsOp;

use super::{
    Dispatch, DriveError, Driver, FlightKind, LiveRouting, Replay, RunSetup, StopCheck, Woken,
};
use crate::recorder::{CancelWake, Control, ControlPoint};

pub(super) struct ReplayDriver {
    pub(super) end: u64,
    pub(super) turns: BTreeMap<u64, Turn>,
    pub(super) inbox: Option<(u64, Vec<String>)>,
}

pub(super) enum Turn {
    Answer(EffectId, EffectAnswer),
    File(EffectId, VfsOp),
}

impl ReplayDriver {
    pub(super) fn new(setup: &RunSetup) -> Option<Self> {
        let end = setup.history.as_ref()?.replayed_prefix_len();
        Some(Self {
            end,
            turns: BTreeMap::new(),
            inbox: None,
        })
    }

    fn insert(&mut self, at: usize, turn: Turn) -> Result<(), &'static str> {
        let at = u64::try_from(at).map_err(|_| "invalid replay position")?;
        if at >= self.end || self.turns.insert(at, turn).is_some() {
            return Err("duplicate or out-of-prefix replay position");
        }
        Ok(())
    }

    pub(super) fn hold(
        &mut self,
        issued: IssuedEffect,
        dispatch: Dispatch,
    ) -> Result<FlightKind, &'static str> {
        let id = issued.id();
        for (at, op) in dispatch.files {
            self.insert(at, Turn::File(id, op))?;
        }
        Ok(match dispatch.replay {
            Replay::Live => FlightKind::Pending(Box::new(issued)),
            disposition => {
                if let Replay::Recorded { at, answer } = disposition {
                    self.insert(at, Turn::Answer(id, answer))?;
                }
                FlightKind::Recorded {
                    round: matches!(issued.effect(), Effect::Chat { .. }),
                    tool: matches!(issued.effect(), Effect::ToolCall(_)),
                }
            }
        })
    }

    // The Engine can withdraw an effect before its recorded drop is due
    // to be drained. The normal answer commit still compares that drop.
    pub(super) fn withdrawn(&mut self, position: u64, id: EffectId) {
        if matches!(self.turns.get(&position), Some(Turn::Answer(key, EffectAnswer::Dropped)) if *key == id)
        {
            self.turns.remove(&position);
        }
    }
}

impl Driver<'_> {
    pub(super) fn replay_inbox(&mut self) -> Vec<String> {
        if self.log.blocked() {
            return Vec::new();
        }
        let position = self.log.position();
        if let Some((_, texts)) = self
            .replay
            .as_mut()
            .and_then(|r| r.inbox.take_if(|(at, _)| *at == position))
        {
            return texts;
        }
        self.log
            .setup
            .history
            .as_ref()
            .map_or_else(Vec::new, |h| h.take_inbox())
    }

    pub(super) fn apply_catalogs(&mut self, phase: StopCheck) -> Result<(), DriveError> {
        let point = self.log.point(phase);
        while let Some(control) = self.log.take_catalog(point) {
            self.log.catalog(point, control)?;
            match control {
                Control::Catalog(catalog, selection) => {
                    self.run
                        .set_models(catalog.clone(), selection.clone())
                        .map_err(|_| self.invalid_history("invalid archived catalog"))?;
                    self.active = (catalog, selection);
                    self.active_refusal = None;
                }
                Control::Refusal(reason) => {
                    self.run.set_inference_refusal(reason.clone());
                    self.active_refusal = reason.clone();
                }
                Control::Fail(error) => self.run.fail(error.clone()),
                Control::Stop(_) | Control::Cancel | Control::CancelWithWake(_) => unreachable!(),
            }
        }
        Ok(())
    }

    /// Phase boundary between **replay** (`self.replay.is_some()`) and **live handoff**:
    /// - During **replay**, unanswered effects stay inert as `FlightKind::Pending` data;
    ///   never construct, submit or poll live inference, render, tool or timer futures
    ///   while `self.replay.is_some()`.
    /// - At **live handoff**, once every prefix record and control matches, clear
    ///   `self.replay`, apply any live catalog change, and release pending effects to
    ///   the scheduler via `prepare_live` in issue order without re-recording requests.
    ///
    /// Keep these two phases strictly separate; never interleave live futures into replay.
    pub(super) fn handoff(&mut self, phase: StopCheck) -> Result<(), DriveError> {
        if self.control.cancel.is_canceled() {
            return Ok(());
        }
        let point = self.log.point(phase);
        if let Some(replay) = &self.replay {
            if self.log.position() < replay.end {
                return Ok(());
            }
            // A terminal cancellation can be the only input at the end
            // of the prefix. Its wait still belongs to replay.
            if self
                .log
                .next_wake()
                .is_some_and(|(after, _, _)| after == replay.end)
            {
                return Ok(());
            }
            if self.log.remaining() {
                return Err(self.log.missed());
            }
            if !replay.turns.is_empty()
                || replay.inbox.is_some()
                || self
                    .flights
                    .slots
                    .values()
                    .any(|slot| !matches!(slot.kind, FlightKind::Pending(_)))
            {
                return Err(self.invalid_history("unsettled replay work at the cutoff"));
            }
            self.replay = None;
            if !self.run.is_ended() {
                if let LiveRouting::Ready {
                    catalog, selection, ..
                } = self.models
                    && (catalog, selection) != self.active
                {
                    if let Err(error) = self.run.set_models(catalog.clone(), selection.clone()) {
                        return self.refuse(point, error);
                    }
                    self.log
                        .catalog(point, &Control::Catalog(catalog.clone(), selection.clone()))?;
                    self.active = (catalog, selection);
                    self.active_refusal = None;
                }
                let desired_refusal = self
                    .active
                    .0
                    .models()
                    .is_empty()
                    .then(|| self.models.refusal().cloned())
                    .flatten();
                if desired_refusal != self.active_refusal {
                    self.log
                        .catalog(point, &Control::Refusal(desired_refusal.clone()))?;
                    self.run.set_inference_refusal(desired_refusal.clone());
                    self.active_refusal = desired_refusal;
                }
            }
        }
        if self.run.is_ended() {
            return Ok(());
        }
        if !self.flights.tools_only()
            && let LiveRouting::Unavailable(error) = self.models
        {
            let error = error.clone();
            if self.flights.slots.values().any(|slot| {
                matches!(&slot.kind, FlightKind::Pending(issued) if matches!(issued.effect(), Effect::Chat { .. } | Effect::Render { .. }))
            }) {
                return self.refuse(point, error);
            }
        }
        // An inline file answer can cause another step before the first
        // poll. Let standalone controls at Waiting run before preparation.
        if phase == StopCheck::BeforeStep && self.log.remaining() {
            return Ok(());
        }
        for issued in self.flights.take_pending() {
            self.release(issued)?;
        }
        Ok(())
    }
    fn refuse(
        &mut self,
        point: ControlPoint,
        error: runvil_types::Error,
    ) -> Result<(), DriveError> {
        self.log.catalog(point, &Control::Fail(error.clone()))?;
        self.run.fail(error);
        Ok(())
    }

    pub(super) fn replay_wake(&mut self) -> Result<Woken, DriveError> {
        if self.control.cancel.is_canceled() {
            return Ok(Woken::Cancel);
        }
        if self.control.stop.is_raised() {
            return Ok(Woken::Stop);
        }
        let here = self.log.point(StopCheck::Waiting);
        if let Some((after, check, wake)) = self.log.next_wake()
            && after <= here.after
        {
            if (after, check) != (here.after, here.check) {
                return Err(self.invalid_history("cancellation wake differs from this wait"));
            }
            return match wake {
                CancelWake::Send { texts, .. } if !texts.is_empty() => {
                    Ok(Woken::Sent(texts.clone()))
                }
                CancelWake::Send { .. } => Err(self.invalid_history("empty canceled send")),
                CancelWake::File { parent, .. } => {
                    // The Engine issued the child before cancellation. Teardown
                    // events precede its record, but another turn cannot.
                    let next = self.replay.as_mut().and_then(|r| r.turns.pop_first());
                    match next {
                        Some((at, Turn::File(call, op)))
                            if at >= after
                                && call.get() == *parent
                                && self.flights.recorded_tool(call) =>
                        {
                            Ok(Woken::RecordedFile(call, op))
                        }
                        _ => Err(self.invalid_history("expected the canceled tool's file request")),
                    }
                }
            };
        }
        let texts = self.replay_inbox();
        if !texts.is_empty() {
            return Ok(Woken::Sent(texts));
        }
        let position = self.log.position();
        if let Some((id, provenance, answer)) = self.recorded_answer()? {
            return Ok(Woken::Landed(id, provenance, answer));
        }
        let turn = self
            .replay
            .as_mut()
            .and_then(|replay| replay.turns.remove(&position));
        if let Some(Turn::File(call, op)) = turn
            && self.flights.recorded_tool(call)
        {
            return Ok(Woken::RecordedFile(call, op));
        }
        Err(self.invalid_history(
            "expected an answer, nested file operation or inbox input while waiting",
        ))
    }

    pub(super) fn recorded_answer(
        &mut self,
    ) -> Result<Option<(EffectId, Provenance, EffectAnswer)>, DriveError> {
        let position = self.log.position();
        if self.log.blocked() {
            return Ok(None);
        }
        // A preceding drain must stop at the release position. The send's
        // own drain resumes here with the batch in pending_sends.
        if self.pending_sends.is_empty()
            && self
                .log
                .next_wake()
                .is_some_and(|(after, _, _)| after <= position)
        {
            return Ok(None);
        }
        if self
            .replay
            .as_ref()
            .is_none_or(|r| !matches!(r.turns.get(&position), Some(Turn::Answer(..))))
        {
            return Ok(None);
        }
        // An external inbox batch released at this position belongs to the next
        // wake so its `send_after` boundary stays aligned with this answer.
        let due = self.replay_inbox();
        if !due.is_empty() {
            if let Some(replay) = &mut self.replay {
                replay.inbox = Some((position, due));
            }
            return Ok(None);
        }
        let Some(replay) = &mut self.replay else {
            return Ok(None);
        };
        let Some(Turn::Answer(id, answer)) = replay.turns.remove(&position) else {
            unreachable!()
        };
        let Some(slot) = self.flights.slots.remove(&id) else {
            return Err(self.invalid_history("recorded answer has no pending request"));
        };
        Ok(Some((id, slot.provenance, answer)))
    }
}
