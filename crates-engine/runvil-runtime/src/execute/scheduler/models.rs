//! Local lookups against the active ordered catalog.

use runvil_lua::{Answer, ModelSelectTarget};
use runvil_types::{
    Error, ErrorCode, ModelBinding, ModelBindingOptions, ModelCatalog, ModelSelection, ModelTarget,
    ModelWorkload,
};

use super::{ChainIndex, Phase, Scheduler};
use crate::Result;

impl Scheduler {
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

        let snapshot = self.models.replacement(catalog, selection)?;
        let mut updates = Vec::new();
        for (id, chain) in self
            .chains
            .iter()
            .filter(|(_, chain)| chain.access.is_some())
        {
            let base = chain
                .current_model()?
                .unwrap_or_else(|| snapshot.default_binding());
            let current = if matches!(base.target(), ModelTarget::RoleMember { .. }) {
                snapshot.rebind(&base)?
            } else {
                snapshot.reconstruct(&base)
            };
            updates.push((id, current));
        }
        for (id, current) in updates {
            let chain = &mut self.chains[id];
            if let Ok(frame) = chain.frame() {
                frame.vm().set_current_model(current)?;
            } else {
                *chain.selection.lock().map_err(|_| {
                    crate::error::make_internal_error("model selection lock was poisoned")
                })? = Some(current);
            }
            chain.anchor = super::chain::ChatAnchor::default();
        }
        self.models = snapshot;
        self.inference_refusal = None;
        Ok(())
    }

    pub(super) fn dispatch_model_available(
        &mut self,
        id: ChainIndex,
        kind: Option<ModelWorkload>,
    ) -> Result<()> {
        let list = self
            .models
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
            let base = match target {
                ModelSelectTarget::Name(name) => self.models.get(&name)?,
                ModelSelectTarget::Handle(binding) => *binding,
            };
            let selected = self.models.configure(&base, changes, reset_thinking)?;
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
        let base = self.chains[id]
            .current_model()?
            .unwrap_or_else(|| self.models.default_binding());
        let answer = self
            .models
            .rebind(&base)
            .map(|b| Answer::ModelHandle(Box::new(b)));
        self.answer_inline(id, answer)
    }
}
