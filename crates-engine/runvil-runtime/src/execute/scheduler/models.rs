//! Local lookups against the active ordered catalog.

use std::collections::BTreeMap;
use std::sync::Arc;

use runvil_context::{
    lookup_catalog_model, resolve_model_selection, resolve_role_descriptor, resolve_role_options,
};
use runvil_lua::{Answer, ModelSelectTarget};
use runvil_prompt::ModelRequirements;
use runvil_types::{
    Error, ErrorCode, ModelBinding, ModelBindingOptions, ModelCatalog, ModelDescriptor, ModelRole,
    ModelSelection, ModelTarget, ModelWorkload,
};

use super::{ChainIndex, Phase, Scheduler};
use crate::Result;

type Roles = BTreeMap<ModelRole, ModelDescriptor>;

pub(in crate::execute) fn resolve(
    catalog: &ModelCatalog,
    selection: &ModelSelection,
) -> Result<Roles> {
    resolve_model_selection(catalog, selection)
}

#[derive(Default)]
pub(in crate::execute) struct Snapshot {
    pub(in crate::execute) catalog: ModelCatalog,
    pub(in crate::execute) roles: Roles,
    pub(in crate::execute) selection: ModelSelection,
    pub(in crate::execute) requirements: Arc<ModelRequirements>,
}

impl Snapshot {
    pub(super) fn role_binding_options(&self, base: &ModelBinding) -> ModelBindingOptions {
        match base.target() {
            ModelTarget::Role { role } => resolve_role_options(&self.selection, role, |name| {
                self.requirements.fallback_of(name)
            })
            .cloned()
            .unwrap_or_default(),
            _ => base.binding_options().clone(),
        }
    }

    pub(super) fn default_for(&self, ctx: &super::ChainState) -> Option<ModelBinding> {
        let default = ModelRole::default_role();
        let base = ctx.role_base(&default);
        let opts = self.role_binding_options(&base);
        Some(rebuild_binding(
            &base,
            Some(self.descriptor(&base).ok()?.clone()),
            opts,
        ))
    }

    fn descriptor(&self, base: &ModelBinding) -> Result<&ModelDescriptor> {
        match base.target() {
            ModelTarget::Role { role } => resolve_role_descriptor(&self.roles, role, |name| {
                self.requirements.fallback_of(name)
            })
            .ok_or_else(|| Error::phrased(ErrorCode::ModelRequired)),
            ModelTarget::Catalog { id } => lookup_catalog_model(&self.catalog, id, None),
            _ => Err(Error::phrased(ErrorCode::ModelRequired)),
        }
    }

    pub(super) fn bind(&self, base: &ModelBinding) -> Result<ModelBinding> {
        let opts = self.role_binding_options(base);
        base.clone()
            .with_binding_options(opts)
            .rebind(self.descriptor(base)?.clone())
    }
}

/// Rebuilds `base` against a newly observed `ModelDescriptor` (or marks it
/// anonymous/unknown when `info` is `None`), preserving its structured
/// [`ModelTarget`], active caller `binding_options`, Lua `invocation` settings,
/// and prompt requirements.
pub(super) fn rebuild_binding(
    base: &ModelBinding,
    info: Option<ModelDescriptor>,
    binding_options: ModelBindingOptions,
) -> ModelBinding {
    match info {
        Some(desc) => ModelBinding::new(
            base.target().clone(),
            desc.description(),
            desc.id().clone(),
            ModelBindingOptions::new(),
            desc.context(),
        )
        .with_required_thinking(base.required_thinking())
        .with_minimum_context(base.minimum_context())
        .with_catalog_info(desc)
        .with_binding_options(binding_options)
        .with_invocation(base.invocation().clone()),
        None => match base.target() {
            ModelTarget::Role { role } => {
                ModelBinding::anonymous(role.clone(), base.required_thinking())
                    .with_minimum_context(base.minimum_context())
                    .with_binding_options(binding_options)
                    .with_invocation(base.invocation().clone())
            }
            _ => ModelBinding::new(
                base.target().clone(),
                "",
                base.id().clone(),
                ModelBindingOptions::new(),
                None,
            )
            .with_required_thinking(base.required_thinking())
            .with_minimum_context(base.minimum_context())
            .with_binding_options(binding_options)
            .with_invocation(base.invocation().clone()),
        },
    }
}

impl Scheduler {
    pub(in crate::execute) fn set_models(
        &mut self,
        catalog: ModelCatalog,
        selection: &ModelSelection,
    ) -> Result<()> {
        if matches!(self.phase, Phase::Ending(_) | Phase::Done) {
            return Err(Error::from_text(
                ErrorCode::InvalidValue,
                "cannot replace models on a finished run",
            ));
        }
        let roles = resolve(&catalog, selection)?;
        let snapshot = Snapshot {
            catalog,
            roles,
            selection: selection.clone(),
            requirements: Arc::clone(&self.models.requirements),
        };
        let default = ModelRole::default_role();
        for chain in self
            .chains
            .iter_mut()
            .filter(|chain| chain.access.is_some())
        {
            let base = chain
                .current_model()?
                .unwrap_or_else(|| chain.ctx.role_base(&default));
            let opts = snapshot.role_binding_options(&base);
            let current = rebuild_binding(&base, snapshot.descriptor(&base).ok().cloned(), opts);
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
            ModelSelectTarget::Name(name) => {
                if name != ModelRole::DEFAULT && !self.models.requirements.contains(&name) {
                    let valid = self.models.requirements.valid_role_names().join(", ");
                    let error = Error::setup(
                        "invalid_value",
                        format!(
                            "unknown model role `{name}` (valid roles for this prompt: {valid})"
                        ),
                    );
                    return self.answer_inline(id, Err(error));
                }
                let role = match ModelRole::new(name) {
                    Ok(role) => role,
                    Err(error) => return self.answer_inline(id, Err(error)),
                };
                self.chains[id].ctx.role_base(&role)
            }
            ModelSelectTarget::Handle(binding) => *binding,
        };
        let answer = (|| {
            let info = self.models.descriptor(&base)?;
            let opts = self.models.role_binding_options(&base);
            let selected = rebuild_binding(&base, Some(info.clone()), opts)
                .configure(changes, reset_thinking)?;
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
        let default = ModelRole::default_role();
        let base = self.chains[id]
            .current_model()?
            .unwrap_or_else(|| self.chains[id].ctx.role_base(&default));
        let answer = self
            .models
            .bind(&base)
            .map(|b| Answer::ModelHandle(Box::new(b)));
        self.answer_inline(id, answer)
    }
}
