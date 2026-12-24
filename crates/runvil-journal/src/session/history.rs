//! Match each effect using the provenance supplied by the Harness. The
//! journal never needs to infer identity from tool arguments or durations.

use std::future::pending;
use std::sync::PoisonError;

use runvil::effect::{Effect, EffectAnswer};
use runvil::harness::{Replay, RunHistory, RunId, RunModels, StopAt, make_recorder_error};
use runvil::ids::Provenance;
use runvil::model::ModelId;
use runvil::vfs::{VfsError, VfsOp, VfsOutcome};
use runvil::{BoxFuture, Error, Prompt, RunControl, RunSetup, Timestamp};
use serde_json::Value;

use super::Shared;
use crate::{history_codec, vfs};

impl RunHistory for Shared {
    fn start(
        &self,
        control: RunControl,
        prompt: &Prompt,
        setup: &mut RunSetup,
    ) -> Result<Option<Timestamp>, Error> {
        self.start_program(control, prompt, setup)
    }

    fn models(&self) -> Result<Option<RunModels>, Error> {
        self.saved_models()
    }

    fn prepared<'a>(
        &'a self,
        run: RunId,
        models: &'a RunModels,
        packs: Value,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(self.prepare_program(run, models, packs))
    }

    fn effect(&self, effect: &Effect) -> Result<(), Error> {
        let detail = history_codec::request(effect)?;
        self.state().staged = Some(detail);
        Ok(())
    }

    fn answer(
        &self,
        answer: &EffectAnswer,
        file: Option<&Result<VfsOutcome, VfsError>>,
    ) -> Result<(), Error> {
        if matches!(answer, EffectAnswer::VfsReceipt(_)) {
            let mut state = self.state();
            if let Some(row) = state.old.get(state.cursor) {
                // The driver consumes the receipt. Keep the full validated
                // observation from the parent, even for a count-only read.
                if row.record.payload != answer.record() || row.answer.is_none() {
                    return Err(make_recorder_error("mismatched recorded file receipt"));
                }
                let detail = row.answer.clone();
                state.staged = detail;
                return Ok(());
            }
        }
        let detail = history_codec::answer(answer, file)?;
        self.state().staged = detail;
        Ok(())
    }

    fn replay(&self, provenance: &Provenance) -> Result<(Replay, Vec<(usize, VfsOp)>), Error> {
        let state = self.state();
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
            Replay::Recorded {
                at,
                answer: history_codec::restore(row)?,
            }
        };
        let mut files = Vec::new();
        if let Some(children) = state.files.get(&key) {
            for &turn in children {
                let op = vfs::op(&state.old[turn].record.payload["Vfs"]["op"])
                    .ok_or_else(|| make_recorder_error("invalid nested file operation"))?;
                files.push((turn, op));
            }
        }
        Ok((replay, files))
    }

    fn wait(&self, at: Option<usize>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let allowed = if let Some(turn) = at {
                self.turn(turn).await;
                !self.diverged()
            } else {
                self.replayed().await
            };
            if !allowed {
                // The driver cancels outstanding futures on divergence.
                pending::<()>().await;
            }
        })
    }

    fn bind<'a>(&'a self, model: &'a ModelId) -> BoxFuture<'a, ()> {
        Box::pin(Shared::bind(self, model))
    }

    fn inbox(&self, after: u64) {
        self.state().staged = Some(serde_json::json!({"send_after": after}));
    }

    fn cancel_at(&self, point: StopAt, canceled: bool) -> bool {
        if canceled || self.cancel == Some(point) {
            self.state().pending_cancel = Some(point);
            return true;
        }
        false
    }

    fn unread(&self, texts: &[String]) {
        *self.unread.lock().unwrap_or_else(PoisonError::into_inner) = texts.to_vec();
    }
}
