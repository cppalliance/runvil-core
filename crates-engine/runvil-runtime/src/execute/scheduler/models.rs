//! Model-observation effects (`Effect::Models`) for Lua `models.*`, `sys.model`,
//! and pre-dispatch role/catalog resolution.

use std::num::NonZeroU32;

use runvil_lua::{Answer, ModelSelectTarget};
use runvil_types::{ModelBinding, ModelBindingOptions, ModelDescriptor, ModelRole, ModelWorkload};

use super::{ChainIndex, Continuation, Scheduler};
use crate::execute::run::{Effect, ModelQuery, ModelTarget};
use crate::{Result, error};

/// Returns the [`ModelRole`] matching `alias`, if `alias` names a role.
pub(super) fn role_of(alias: &str) -> Option<ModelRole> {
    ModelRole::ALL
        .into_iter()
        .find(|role| role.as_str() == alias)
}

/// Derives the [`ModelTarget`] an [`Effect::Models`] query asks the caller to
/// resolve for `binding`.
pub(super) fn target_of(binding: &ModelBinding) -> ModelTarget {
    match role_of(binding.alias()) {
        Some(role) => ModelTarget::Role(role),
        None => ModelTarget::Id(binding.id().clone()),
    }
}

/// Builds a [`ModelQuery::Resolve`] carrying the binding's requested options
/// and prompt requirements so any prompt edit breaks replay matching at the
/// observation point.
pub(super) fn resolve_query(
    target: ModelTarget,
    options: Option<ModelBindingOptions>,
    reset_thinking: bool,
    required_thinking: Option<bool>,
    minimum_context: Option<NonZeroU32>,
) -> ModelQuery {
    ModelQuery::Resolve {
        target,
        options,
        reset_thinking,
        required_thinking,
        minimum_context,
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
    /// Dispatches `models.available([kind])` via [`Effect::Models`].
    pub(super) fn dispatch_model_available(
        &mut self,
        id: ChainIndex,
        kind: Option<ModelWorkload>,
    ) -> Result<()> {
        let effect = Effect::Models(ModelQuery::List { kind });
        if self
            .issue(id, effect, Continuation::ModelAvailable)
            .is_none()
        {
            return self.answer_inline(id, Err(error::make_stamp_limit_error()));
        }
        Ok(())
    }

    /// Dispatches `models.get` or `models.use` via [`Effect::Models`].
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
        let query = resolve_query(
            target_of(&base),
            Some(changes.clone()),
            reset_thinking,
            base.required_thinking(),
            base.minimum_context(),
        );
        let continuation = Continuation::ModelSelect {
            base: Box::new(base),
            changes,
            reset_thinking,
            set_current,
        };
        if self
            .issue(id, Effect::Models(query), continuation)
            .is_none()
        {
            return self.answer_inline(id, Err(error::make_stamp_limit_error()));
        }
        Ok(())
    }

    /// Dispatches `models.current()` via [`Effect::Models`].
    pub(super) fn dispatch_model_current(&mut self, id: ChainIndex) -> Result<()> {
        let Some(binding) = self.chains[id].frame()?.vm().current_model()? else {
            return self.answer_inline(
                id,
                Err(error::make_lua_runtime_error(
                    "the caller supplied no model",
                )),
            );
        };
        let query = resolve_query(
            target_of(&binding),
            Some(binding.invocation().clone()),
            false,
            binding.required_thinking(),
            binding.minimum_context(),
        );
        if self
            .issue(
                id,
                Effect::Models(query),
                Continuation::ModelCurrent(Box::new(binding)),
            )
            .is_none()
        {
            return self.answer_inline(id, Err(error::make_stamp_limit_error()));
        }
        Ok(())
    }

    /// Completes `models.get` or `models.use` with the observed deployment.
    pub(super) fn accept_model_select(
        &mut self,
        id: ChainIndex,
        base: &ModelBinding,
        changes: ModelBindingOptions,
        reset_thinking: bool,
        set_current: bool,
        info: Option<Box<ModelDescriptor>>,
    ) -> Result<Answer> {
        let resumed = self.chains[id].ctx.resumed();
        if info.is_none() && !resumed && role_of(base.alias()).is_some() {
            return Err(error::make_lua_runtime_error(format!(
                "the caller supplied no model for the {} role",
                base.alias()
            )));
        }
        let resolved = rebuild_binding(base, info.map(|boxed| *boxed));
        let selected = resolved.configure(changes, reset_thinking)?;
        if set_current {
            self.chains[id].round_binding = None;
            self.chains[id]
                .frame()?
                .vm()
                .set_current_model(selected.clone())?;
        }
        Ok(Answer::ModelHandle(Box::new(selected)))
    }

    /// Completes `models.current()` with the observed deployment.
    pub(super) fn accept_model_current(
        &self,
        id: ChainIndex,
        base: &ModelBinding,
        info: Option<Box<ModelDescriptor>>,
    ) -> Result<Answer> {
        let resumed = self.chains[id].ctx.resumed();
        if info.is_none() && !resumed && role_of(base.alias()).is_some() {
            return Err(error::make_lua_runtime_error(
                "the caller supplied no model",
            ));
        }
        let resolved = rebuild_binding(base, info.map(|boxed| *boxed));
        Ok(Answer::ModelHandle(Box::new(resolved)))
    }
}
