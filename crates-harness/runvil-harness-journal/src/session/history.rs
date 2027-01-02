//! Match each effect using the provenance supplied by the Harness. The
//! journal never needs to infer identity from tool arguments or durations.

use std::sync::PoisonError;

use runvil_harness::effect::{EffectAnswer, EffectId};
use runvil_harness::harness::{
    FileObservation, Record, RecordDetail, RecordKind, Replay, RunHistory, RunId,
    make_recorder_error,
};
use runvil_harness::ids::Provenance;
use runvil_harness::vfs::VfsOp;
use runvil_harness::{Prompt, RunControl, RunSetup};
use runvil_types::{Error, InferenceRoundId, ModelBinding, Timestamp};
use serde::Deserialize;
use serde_json::Value;

use super::Shared;
use crate::history_codec;

impl RunHistory for Shared {
    fn refused_before_start(&self) {
        // Serialize with start_program: another setup may already own this session.
        let mut state = self.state();
        if state.control.is_none() && state.run.is_none() {
            state.failed = true;
        }
    }

    fn start(
        &self,
        control: RunControl,
        prompt: &Prompt,
        setup: &mut RunSetup,
    ) -> Result<Option<Timestamp>, Error> {
        self.start_program(control, prompt, setup)
    }

    fn recorded_inputs(
        &self,
    ) -> Result<
        Option<(
            Value,
            runvil_types::ModelCatalog,
            runvil_types::ModelSelection,
        )>,
        Error,
    > {
        self.prepared_manifest()?
            .map(|raw| {
                let (catalog, selection) = self
                    .models
                    .clone()
                    .ok_or_else(|| make_recorder_error("missing model snapshot"))?;
                Ok((raw["packs"].clone(), catalog, selection))
            })
            .transpose()
    }

    fn recorded_refusal(&self) -> Result<Option<Error>, Error> {
        Shared::recorded_refusal(self)
    }
    fn prepared(
        &self,
        run: RunId,
        packs: Value,
        catalog: &runvil_types::ModelCatalog,
        selection: &runvil_types::ModelSelection,
    ) -> Result<(), Error> {
        self.prepare_inputs(run, packs, catalog, selection)
    }
    fn dispatched(
        &self,
        id: EffectId,
        round: InferenceRoundId,
        binding: &ModelBinding,
        options: &runvil_types::InferenceOptions,
    ) {
        self.state()
            .rounds
            .dispatched(id.get(), round, binding, options);
    }

    fn replayed_prefix_len(&self) -> u64 {
        Shared::replayed_prefix_len(self)
    }

    fn replay(&self, provenance: &Provenance) -> Result<(Replay, Vec<(usize, VfsOp)>), Error> {
        let mut state = self.state();
        let key = (provenance.task.to_string(), provenance.seq);
        let Some(&at) = state.answers.get(&key) else {
            return Ok((Replay::Live, Vec::new()));
        };
        let row = &state.old[at];
        if row.record.payload.get("Vfs").is_some() {
            // Lua stores are private and start empty. Recompute inline and
            // compare the whole answer at the normal recorder boundary.
            return Ok((Replay::Live, Vec::new()));
        }
        let replay = if state.stopped.contains(&at) {
            Replay::Stopped
        } else {
            let answer = if row.record.payload == "Dropped" {
                history_codec::restore(row)?
            } else {
                let answer = state.typed.remove(&at).ok_or_else(|| {
                    make_recorder_error(format!("missing or reused replay answer at record {at}"))
                })?;
                // Only outstanding answers need both representations: the
                // driver takes the typed value and the recorder checks it.
                if !matches!(answer, EffectAnswer::VfsReceipt(_)) {
                    let row = &mut state.old[at];
                    row.record.payload = answer.record();
                    if matches!(
                        answer,
                        EffectAnswer::Chat(_)
                            | EffectAnswer::ToolCall(_)
                            | EffectAnswer::RenderRefused(_)
                            | EffectAnswer::RenderFailed(_)
                    ) {
                        row.answer = history_codec::answer(&answer, None)?;
                    }
                }
                answer
            };
            Replay::Recorded { at, answer }
        };
        let mut files = Vec::new();
        if let Some(children) = state.files.get(&key) {
            for &turn in children {
                let op = VfsOp::deserialize(&state.old[turn].record.payload["Vfs"]["op"])
                    .map_err(|_| make_recorder_error("invalid nested file operation"))?;
                files.push((turn, op));
            }
        }
        Ok((replay, files))
    }

    fn take_inbox(&self) -> Vec<String> {
        Shared::take_inbox(self)
    }

    fn unread(&self, texts: &[String]) {
        *self.unread.lock().unwrap_or_else(PoisonError::into_inner) = texts.to_vec();
    }
}

impl Shared {
    /// Resolve private evidence while the typed value is still borrowed.
    pub(crate) fn encode(
        &self,
        record: &Record,
        detail: RecordDetail<'_>,
    ) -> Result<Option<Value>, Error> {
        match detail {
            RecordDetail::Effect { id, effect }
                if record.kind == RecordKind::Effect && record.effect_id == Some(id.get()) =>
            {
                let value = history_codec::request(effect, &record.payload)?;
                if let runvil_harness::effect::Effect::Chat { round, .. } = effect {
                    self.state().rounds.requested(id.get(), round.id);
                }
                Ok(Some(value))
            }
            RecordDetail::Answer { id, answer, file }
                if record.kind == RecordKind::Answer && record.effect_id == Some(id.get()) =>
            {
                let observed = match file {
                    Some(FileObservation::Live(file)) => Some(file),
                    Some(FileObservation::Recorded(at)) => {
                        let state = self.state();
                        let saved = state
                            .old
                            .get(at)
                            .filter(|row| {
                                matches!(answer, EffectAnswer::VfsReceipt(_))
                                    && row.record.kind == RecordKind::Answer
                                    && row.record.payload == record.payload
                                    && row.record.task_id == record.task_id
                                    && row.record.task_seq == record.task_seq
                            })
                            .and_then(|row| row.answer.clone())
                            .ok_or_else(|| {
                                make_recorder_error("mismatched recorded file receipt")
                            })?;
                        return Ok(Some(saved));
                    }
                    None => None,
                };
                let mut detail = history_codec::answer(answer, observed)?;
                if let EffectAnswer::Chat(Ok((reply, _))) = answer
                    && let Some(reported) = reply
                        .reported_model
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                    && let Some(fields) = &mut detail
                {
                    fields["attribution"] = serde_json::json!({"reported_model":reported});
                }
                Ok(detail)
            }
            RecordDetail::Inbox { after, .. }
                if record.kind == RecordKind::Event && record.effect_id.is_none() =>
            {
                Ok(Some(serde_json::json!({"send_after":after})))
            }
            _ => Err(make_recorder_error("record and typed detail disagree")),
        }
    }
}
