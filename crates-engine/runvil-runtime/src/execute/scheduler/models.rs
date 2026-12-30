//! Local lookups against the active ordered catalog.
use runvil_types::{Error, ErrorCode, ErrorFact, ModelCatalog, ModelId, ModelSelection};
use std::collections::BTreeMap;

use runvil_lua::{Answer, ModelSelectTarget};
use runvil_types::{ModelBinding, ModelBindingOptions, ModelDescriptor, ModelRole, ModelWorkload};

use super::{ChainIndex, Phase, Scheduler};
use crate::Result;
use crate::execute::run::ModelTarget;

/// Returns the [`ModelRole`] matching `alias`, if `alias` names a role.
pub(super) fn role_of(alias: &str) -> Option<ModelRole> {
    ModelRole::ALL
        .into_iter()
        .find(|role| role.as_str() == alias)
}

pub(super) fn target_of(binding: &ModelBinding) -> ModelTarget {
    match role_of(binding.alias()) {
        Some(role) => ModelTarget::Role(role),
        None => ModelTarget::Id(binding.id().clone()),
    }
}

fn absent(id: &ModelId) -> Error {
    let name = format!("{}/{}", id.server(), id.name());
    let code = ErrorCode::RequirementsUnmet;
    let mut error = Error::new(
        code,
        format!("model {name} is absent from the catalog"),
        code.prose(),
    );
    error.facts.insert(ErrorFact::Name, name.into());
    error.facts.insert(ErrorFact::Reason, "model_absent".into());
    error
}
type Roles = BTreeMap<ModelRole, ModelDescriptor>;
pub(in crate::execute) fn resolve(
    catalog: &ModelCatalog,
    selection: ModelSelection,
) -> Result<Roles> {
    let mut roles = Roles::new();
    for (role, id) in selection.role_models {
        let model = catalog.get(&id).ok_or_else(|| {
            let mut error = absent(&id);
            error.message = format!("role `{}`: {}", role.as_str(), error.message);
            error
        })?;
        roles.insert(role, model.clone());
    }
    if let std::collections::btree_map::Entry::Vacant(entry) = roles.entry(ModelRole::Default) {
        let default = match &selection.selected_model {
            Some(id) => Some(catalog.get(id).ok_or_else(|| absent(id))?),
            None => catalog.models().first(),
        };
        if let Some(default) = default {
            entry.insert(default.clone());
        }
    }
    Ok(roles)
}
#[derive(Default)]
pub(in crate::execute) struct Snapshot {
    pub(in crate::execute) catalog: ModelCatalog,
    pub(in crate::execute) roles: Roles,
}
impl Snapshot {
    pub(super) fn default_for(&self, ctx: &super::ChainState) -> Option<ModelBinding> {
        let base = ctx.role_base(ModelRole::Default);
        Some(rebuild_binding(
            &base,
            Some(self.descriptor(&base).ok()?.clone()),
        ))
    }
    fn descriptor(&self, base: &ModelBinding) -> Result<&ModelDescriptor> {
        match target_of(base) {
            ModelTarget::Role(role) => self
                .roles
                .get(&role)
                .or_else(|| self.roles.get(&ModelRole::Default))
                .ok_or_else(|| Error::phrased(ErrorCode::ModelRequired)),
            ModelTarget::Id(id) => self.catalog.get(&id).ok_or_else(|| absent(&id)),
        }
    }
    pub(super) fn bind(&self, base: &ModelBinding) -> Result<ModelBinding> {
        base.rebind(self.descriptor(base)?.clone())
    }
}
/// Rebuilds `base` against a newly observed `ModelDescriptor` (or marks it
/// anonymous/unknown when `info` is `None`), preserving its alias, invocation
/// settings, and prompt requirements.
pub(super) fn rebuild_binding(base: &ModelBinding, info: Option<ModelDescriptor>) -> ModelBinding {
    match info {
        Some(desc) => ModelBinding::new(
            base.alias(),
            desc.description(),
            desc.id().clone(),
            ModelBindingOptions::new().with_thinking(base.required_thinking()),
            desc.context(),
        )
        .with_minimum_context(base.minimum_context())
        .with_catalog_info(desc)
        .with_invocation(base.invocation().clone()),
        None => match role_of(base.alias()) {
            Some(role) => ModelBinding::anonymous(role, base.required_thinking())
                .with_minimum_context(base.minimum_context())
                .with_invocation(base.invocation().clone()),
            None => ModelBinding::new(
                base.alias(),
                "",
                base.id().clone(),
                ModelBindingOptions::new().with_thinking(base.required_thinking()),
                None,
            )
            .with_minimum_context(base.minimum_context())
            .with_invocation(base.invocation().clone()),
        },
    }
}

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
        let roles = resolve(&catalog, selection)?;
        let snapshot = Snapshot { catalog, roles };
        for chain in self
            .chains
            .iter_mut()
            .filter(|chain| chain.access.is_some())
        {
            let base = chain
                .current_model()?
                .unwrap_or_else(|| chain.ctx.role_base(ModelRole::Default));
            let current = rebuild_binding(&base, snapshot.descriptor(&base).ok().cloned());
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
            .catalog
            .models()
            .iter()
            .filter(|info| kind.is_none_or(|k| info.kind == Some(k)))
            .cloned()
            .collect();
        self.answer_inline(id, Ok(Answer::ModelList(list)))
    }
    pub(super) fn dispatch_model_select(
        &mut self,
        id: ChainIndex,
        target: ModelSelectTarget,
        changes: ModelBindingOptions,
        reset_thinking: bool,
        set_current: bool,
    ) -> Result<()> {
        let base = match target {
            ModelSelectTarget::Role(role) => self.chains[id].ctx.role_base(role),
            ModelSelectTarget::Handle(binding) => *binding,
        };
        let answer = (|| {
            let info = self.models.descriptor(&base)?;
            let selected =
                rebuild_binding(&base, Some(info.clone())).configure(changes, reset_thinking)?;
            let selected = selected.rebind(info.clone())?;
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
            .unwrap_or_else(|| self.chains[id].ctx.role_base(ModelRole::Default));
        let answer = self
            .models
            .bind(&base)
            .map(|b| Answer::ModelHandle(Box::new(b)));
        self.answer_inline(id, answer)
    }
}
