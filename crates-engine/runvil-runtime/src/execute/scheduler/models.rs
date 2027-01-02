//! Local lookups against the active ordered catalog.

use runvil_lua::{Answer, ModelSelectTarget};
use runvil_models::{ModelChanges, ModelSnapshot};
use runvil_types::{
    Error, ErrorCode, ModelBinding, ModelBindingOptions, ModelCatalog, ModelSelection,
    ModelWorkload,
};

use super::{ChainIndex, Phase, Scheduler};
use crate::Result;

/// Only a conflict with the section's own observations can resume a
/// refused render. A failure resolving its live target remains terminal.
pub(super) enum LiveModelError {
    Binding(Error),
    Observation(Error),
}

impl Scheduler {
    pub(in crate::execute) fn models(&self) -> Result<&ModelSnapshot> {
        self.models.as_ref().ok_or_else(|| {
            self.ctx.refusal().cloned().unwrap_or_else(|| {
                crate::error::make_internal_error("a runnable prompt requires prepared models")
            })
        })
    }

    pub(super) fn live_model(
        &self,
        id: ChainIndex,
        issued: &ModelBinding,
    ) -> std::result::Result<ModelBinding, LiveModelError> {
        let live = self
            .models()
            .and_then(|models| models.rebind(issued))
            .map_err(LiveModelError::Binding)?;
        let frame = self.chains[id].frame().map_err(LiveModelError::Binding)?;
        if let Err(error) = frame.vm().check_model_reads(&live) {
            return Err(match error.code {
                ErrorCode::RequirementsUnmet => LiveModelError::Observation(error),
                _ => LiveModelError::Binding(error),
            });
        }
        Ok(live)
    }

    /// The caller's terminal refusal applies both before and after a render.
    pub(super) fn check_inference(&self) -> Result<()> {
        if let Some(error) = &self.inference_refusal
            && self.models()?.catalog().models().is_empty()
        {
            return Err(error.clone());
        }
        Ok(())
    }

    pub(in crate::execute) fn set_models(
        &mut self,
        catalog: ModelCatalog,
        selection: ModelSelection,
    ) -> Result<()> {
        if matches!(self.phase, Phase::Ending(_) | Phase::Done) {
            return Err(Error::from_text(
                ErrorCode::InvalidValue,
                "cannot replace models on a finished run",
            ));
        }

        let mut ids = Vec::new();
        let mut active = Vec::new();
        for (id, chain) in self
            .chains
            .iter()
            .filter(|(_, chain)| chain.access.is_some())
        {
            ids.push(id);
            active.push(chain.current_model()?);
        }
        let (candidate, updated) = ModelSnapshot::replace_all(
            &catalog,
            &selection,
            self.ctx.prompt().model_requirements(),
            &active,
        )?;
        // Release the input catalog and old binding copies before taking locks.
        drop((catalog, selection, active));
        if updated.len() != ids.len() {
            return Err(crate::error::make_internal_error(format!(
                "expected a model for each of {} active chains, got {}",
                ids.len(),
                updated.len()
            )));
        }

        // Each chain owns a distinct selection lock shared with its VM. Reserve
        // it exactly once, and finish every fallible operation before writing.
        let mut frames = Vec::new();
        let mut frameless = Vec::new();
        for (&id, binding) in ids.iter().zip(updated) {
            let chain = &self.chains[id];
            if let Some(entered) = &chain.entered {
                frames.push(entered.frame.vm().stage_current_model(binding)?);
            } else {
                let guard = chain.selection.lock().map_err(|_| {
                    crate::error::make_internal_error("model selection lock was poisoned")
                })?;
                frameless.push((guard, binding));
            }
        }
        for install in frames {
            install();
        }
        for (mut guard, binding) in frameless {
            *guard = Some(binding);
        }
        for id in ids {
            self.chains[id].anchor = super::chain::ChatAnchor::default();
        }
        self.models = Some(candidate);
        self.inference_refusal = None;
        Ok(())
    }

    pub(super) fn dispatch_model_available(
        &mut self,
        id: ChainIndex,
        kind: Option<ModelWorkload>,
    ) -> Result<()> {
        let list = self
            .models()?
            .catalog()
            .models()
            .iter()
            .filter(|info| kind.is_none_or(|k| info.kind == Some(k)))
            .cloned()
            .map(ModelBinding::catalog)
            .collect();
        self.answer_inline(id, Ok(Answer::ModelHandleList(list)))
    }

    pub(super) fn dispatch_model_select(
        &mut self,
        id: ChainIndex,
        target: ModelSelectTarget,
        changes: ModelBindingOptions,
        reset_thinking: bool,
        set_current: bool,
    ) -> Result<()> {
        let answer = (|| {
            let changes = ModelChanges {
                options: changes,
                reset_thinking,
            };
            let selected = match target {
                ModelSelectTarget::Name(name) => self.models()?.select(&name, changes)?,
                ModelSelectTarget::Handle(saved) => self.models()?.edit(&saved, changes)?,
            };
            if set_current {
                self.chains[id]
                    .frame()?
                    .vm()
                    .set_current_model(selected.clone())?;
            }
            Ok(Answer::ModelHandle(Box::new(selected)))
        })();
        self.answer_inline(id, answer)
    }

    pub(super) fn dispatch_model_current(&mut self, id: ChainIndex) -> Result<()> {
        let models = self.models()?;
        let base = self.chains[id]
            .current_model()?
            .unwrap_or_else(|| models.default_binding());
        let answer = models
            .rebind(&base)
            .map(|b| Answer::ModelHandle(Box::new(b)));
        self.answer_inline(id, answer)
    }
}

#[cfg(test)]
#[path = "models-tests.rs"]
mod tests;
