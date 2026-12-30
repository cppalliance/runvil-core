//! Replay is driven by the next record, not by the executor. The same
//! Engine step, withdrawal and control paths run on both sides of a cut.

use std::collections::BTreeMap;

use runvil_engine::effect::{Effect, EffectAnswer, EffectId, IssuedEffect};
use runvil_engine::ids::Provenance;
use runvil_engine::vfs::VfsOp;

use super::{
    Dispatch, DriveError, Driver, Flight, FlightKind, LiveRouting, Reach, Replay, RunReport,
    RunSetup, StopCheck, Woken,
};
use crate::recorder::Control;

pub(super) struct ReplayDriver {
    pub(super) end: u64,
    pub(super) turns: BTreeMap<u64, Turn>,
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
    ) -> Result<(EffectId, Flight), &'static str> {
        let IssuedEffect {
            id,
            provenance,
            effect,
            ..
        } = issued;
        let survives_stop = matches!(
            effect,
            Effect::ToolCall {
                survives_stop: true,
                ..
            }
        );
        for (at, op) in dispatch.files {
            self.insert(at, Turn::File(id, op))?;
        }
        let kind = match dispatch.replay {
            Replay::Live => FlightKind::Pending(Box::new(effect)),
            disposition => {
                if let Replay::Recorded { at, answer } = disposition {
                    self.insert(at, Turn::Answer(id, answer))?;
                }
                FlightKind::Recorded {
                    round: matches!(effect, Effect::Chat { .. }),
                    tool: matches!(effect, Effect::ToolCall { .. }),
                }
            }
        };
        Ok((
            id,
            Flight {
                provenance,
                survives_stop,
                kind,
            },
        ))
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
    pub(super) fn replay_inbox(&self) -> Vec<String> {
        if self.log.blocked() {
            return Vec::new();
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
                    self.active = (catalog.clone(), selection.clone());
                    self.active_refusal = None;
                }
                Control::Refusal(reason) => {
                    self.run.set_inference_refusal(reason.clone());
                    self.active_refusal = reason.clone();
                }
                Control::Stop(_) | Control::Cancel => unreachable!(),
            }
        }
        Ok(())
    }

    /// The recorder publishes the prefix as it accepts its last row. Move
    /// outstanding work in issue order, without repeating the request commit.
    pub(super) fn handoff(&mut self, phase: StopCheck) -> Result<Option<RunReport>, DriveError> {
        if self.control.cancel.is_canceled() {
            return Ok(None);
        }
        let point = self.log.point(phase);
        if let Some(replay) = &self.replay {
            if self.log.position() < replay.end {
                return Ok(None);
            }
            if self.log.remaining() {
                return Err(self.log.missed());
            }
            if !replay.turns.is_empty()
                || self
                    .flights
                    .slots
                    .values()
                    .any(|slot| !matches!(slot.kind, FlightKind::Pending(_)))
            {
                return Err(self.invalid_history("unsettled replay work at the cutoff"));
            }
            if !self.run.is_ended() {
                if let Some((catalog, selection)) = self.models.snapshot()
                    && (catalog != self.active.0
                        || selection.selected_model != self.active.1.selected_model
                        || selection.role_models != self.active.1.role_models)
                {
                    if let Err(error) = crate::harness::resolve_roles(
                        selection.selected_model.as_ref(),
                        &selection.role_models,
                        &catalog,
                    ) {
                        return self.refuse(error);
                    }
                    self.log
                        .catalog(point, &Control::Catalog(catalog.clone(), selection.clone()))?;
                    if let Err(error) = self.run.set_models(catalog.clone(), selection.clone()) {
                        return self.refuse(error);
                    }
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
            self.replay = None;
        }
        if let LiveRouting::Unavailable(error) = &self.models {
            let error = error.clone();
            if self.flights.slots.values().any(|slot| {
                matches!(&slot.kind, FlightKind::Pending(effect) if matches!(effect.as_ref(), Effect::Chat { .. } | Effect::Render { .. }))
            }) {
                return self.refuse(error);
            }
        }
        let pending = self
            .flights
            .slots
            .extract_if(.., |_, s| matches!(s.kind, FlightKind::Pending(_)))
            .collect::<Vec<_>>();
        for (id, slot) in pending {
            let FlightKind::Pending(effect) = slot.kind else {
                unreachable!()
            };
            self.perform_live(id, slot.provenance, *effect, true);
        }
        Ok(None)
    }
    fn refuse(&mut self, error: runvil_types::Error) -> Result<Option<RunReport>, DriveError> {
        self.drop_in_flight(Reach::All)?;
        let mut unread = std::mem::take(&mut self.pending_sends);
        unread.extend(self.control.sends.end());
        self.log.finish(unread, Err(error)).map(Some)
    }

    pub(super) fn replay_wake(&mut self) -> Result<Woken, DriveError> {
        if self.control.cancel.is_canceled() {
            return Ok(Woken::Cancel);
        }
        if self.control.stop.is_raised() {
            return Ok(Woken::Stop);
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
        let Some(replay) = &mut self.replay else {
            return Ok(None);
        };
        if !matches!(replay.turns.get(&position), Some(Turn::Answer(..))) {
            return Ok(None);
        }
        let Some(Turn::Answer(id, answer)) = replay.turns.remove(&position) else {
            unreachable!()
        };
        let Some(slot) = self.flights.slots.remove(&id) else {
            return Err(self.invalid_history("recorded answer has no pending request"));
        };
        Ok(Some((id, slot.provenance, answer)))
    }
}
