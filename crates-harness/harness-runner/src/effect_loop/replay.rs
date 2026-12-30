//! Replay is driven by the next record, not by the executor. The same
//! Engine step, withdrawal and control paths run on both sides of a cut.

use std::collections::BTreeMap;

use runvil_engine::effect::{Effect, EffectAnswer, EffectId, IssuedEffect};
use runvil_engine::ids::Provenance;
use runvil_engine::vfs::VfsOp;

use super::{Dispatch, DriveError, Driver, Flight, FlightKind, Replay, RunSetup, Woken};

pub(super) struct ReplayDriver {
    end: u64,
    turns: BTreeMap<u64, Turn>,
}

enum Turn {
    Answer(EffectId, EffectAnswer),
    File(EffectId, VfsOp),
}

impl ReplayDriver {
    pub(super) fn new(setup: &RunSetup) -> Option<Self> {
        let end = setup.history.as_ref()?.replayed_prefix_len();
        (end != 0).then(|| Self {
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
            Effect::Models(_)
                | Effect::ToolCall {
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
        self.log
            .setup
            .history
            .as_ref()
            .map_or_else(Vec::new, |h| h.take_inbox())
    }

    /// The recorder publishes the prefix as it accepts its last row. Move
    /// outstanding work in issue order, without repeating the request commit.
    pub(super) fn handoff(&mut self) -> Result<(), DriveError> {
        let Some(replay) = &self.replay else {
            return Ok(());
        };
        if self.log.position() < replay.end || self.control.cancel.is_canceled() {
            return Ok(());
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
        self.replay = None;
        for (id, slot) in std::mem::take(&mut self.flights.slots) {
            let FlightKind::Pending(effect) = slot.kind else {
                unreachable!()
            };
            self.admit_live(id, slot.provenance, *effect);
        }
        Ok(())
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
        if self
            .log
            .next_stop()
            .is_some_and(|stop| stop.after <= position)
        {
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
