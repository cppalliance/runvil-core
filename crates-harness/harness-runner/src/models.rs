//! Freeze live routing once before admitting model work. Lua model queries
//! use the separate local view, including on broker-free continuations.

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt as _;
use runvil_context::{InferenceBroker, InferenceRequest};
use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::{ModelQuery, ModelQueryAnswer, ModelTarget};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, ModelBinding, ModelCatalog, ModelDescriptor, ModelRole,
    ModelSelection,
};

use crate::harness::{BrokerSource, RunSetup, list_models, lookup_catalog_model};

/// Local role-to-descriptor map and catalog snapshot used to answer
/// [`runvil_engine::effect::Effect::Models`] queries.
///
/// An explicitly assigned role whose descriptor is missing from `catalog` is
/// stored as `None` (never falling back to `default`), while a genuinely
/// unassigned role falls back to `default`.
#[derive(Clone, Default)]
pub(crate) struct LocalModels {
    roles: BTreeMap<ModelRole, Option<ModelDescriptor>>,
    catalog: ModelCatalog,
}

impl LocalModels {
    pub(crate) fn from_resolved(
        roles: &BTreeMap<ModelRole, ModelDescriptor>,
        catalog: ModelCatalog,
    ) -> Self {
        let default = roles.get(&ModelRole::Default);
        let mapped = ModelRole::ALL
            .into_iter()
            .map(|role| (role, roles.get(&role).or(default).cloned()))
            .collect();
        Self {
            roles: mapped,
            catalog,
        }
    }

    pub(crate) fn from_selection(selection: &ModelSelection, catalog: ModelCatalog) -> Self {
        let default = match selection.role_models.get(&ModelRole::Default) {
            Some(id) => catalog.get(id),
            None => match &selection.selected_model {
                Some(id) => catalog.get(id),
                None => catalog.models().first(),
            },
        };
        let roles = ModelRole::ALL
            .into_iter()
            .map(|role| {
                let desc = match selection.role_models.get(&role) {
                    Some(id) => catalog.get(id).cloned(),
                    None => default.cloned(),
                };
                (role, desc)
            })
            .collect();
        Self { roles, catalog }
    }

    pub(crate) fn resolved_roles(&self) -> BTreeMap<ModelRole, ModelDescriptor> {
        self.roles
            .iter()
            .filter_map(|(&role, desc)| Some((role, desc.clone()?)))
            .collect()
    }

    pub(crate) fn query(&self, query: &ModelQuery) -> ModelQueryAnswer {
        match query {
            ModelQuery::List { kind } => {
                let entries = self
                    .catalog
                    .models()
                    .iter()
                    .filter(|info| kind.is_none_or(|expected| info.kind == Some(expected)))
                    .cloned()
                    .collect();
                ModelQueryAnswer::List(entries)
            }
            ModelQuery::Resolve { target, .. } => {
                let desc = match target {
                    ModelTarget::Role(role) => self.roles.get(role).and_then(Clone::clone),
                    ModelTarget::Id(id) => self.catalog.get(id).cloned(),
                };
                ModelQueryAnswer::Resolved(desc.map(Box::new))
            }
        }
    }
}

pub(crate) struct LiveModels {
    pub(crate) local: LocalModels,
    state: ModelState,
}

enum ModelState {
    Local,
    // A stop can interrupt preparation. A later request can finish the same
    // lookup without resolving credentials or listing deployments twice.
    Preparing(BoxFuture<'static, Result<PreparedModels, Error>>),
    Ready(Arc<PreparedModels>),
}

pub(crate) struct PreparedModels {
    broker: Arc<dyn InferenceBroker>,
    current: Option<Current>,
}

struct Current {
    selection: ModelSelection,
    catalog: ModelCatalog,
}

impl LiveModels {
    pub(crate) fn fresh(broker: Arc<dyn InferenceBroker>, local: LocalModels) -> Self {
        Self {
            local,
            state: ModelState::Ready(Arc::new(PreparedModels {
                broker,
                current: None,
            })),
        }
    }

    pub(crate) fn resumed(local: LocalModels) -> Self {
        Self {
            local,
            state: ModelState::Local,
        }
    }

    pub(crate) fn ready(&self) -> Option<&Arc<PreparedModels>> {
        match &self.state {
            ModelState::Ready(models) => Some(models),
            ModelState::Local | ModelState::Preparing(_) => None,
        }
    }

    pub(crate) async fn prepare(
        &mut self,
        setup: &RunSetup,
        cancel: &CancelHandle,
    ) -> Result<(), Error> {
        if matches!(self.state, ModelState::Local) {
            let source = setup.broker.clone();
            let resolve = setup.selection_resolver();
            let cancel = cancel.clone();
            self.state = ModelState::Preparing(Box::pin(async move {
                if cancel.is_canceled() {
                    return Err(Error::canceled());
                }
                let (broker, selection) = match source {
                    BrokerSource::Ready(broker) => (broker, resolve(ModelSelection::default())),
                    BrokerSource::Deferred(services) => {
                        let broker = services.resolve_broker().await?;
                        if cancel.is_canceled() {
                            return Err(Error::canceled());
                        }
                        let selection = resolve(broker.model_selection());
                        (broker, selection)
                    }
                };
                if cancel.is_canceled() {
                    return Err(Error::canceled());
                }
                let catalog = list_models(broker.as_ref()).await?;
                Ok(PreparedModels {
                    broker,
                    current: Some(Current { selection, catalog }),
                })
            }));
        }
        let ModelState::Preparing(lookup) = &mut self.state else {
            return Ok(());
        };
        let prepared = AssertUnwindSafe(lookup)
            .catch_unwind()
            .await
            .map_err(|_| {
                Error::from_text(ErrorCode::Internal, "live model preparation panicked")
            })??;
        self.state = ModelState::Ready(Arc::new(prepared));
        Ok(())
    }
}

impl PreparedModels {
    pub(crate) fn broker(&self) -> &dyn InferenceBroker {
        self.broker.as_ref()
    }

    pub(crate) fn resumed(&self) -> bool {
        self.current.is_some()
    }

    pub(crate) fn bind(&self, binding: ModelBinding) -> Result<ModelBinding, Error> {
        match &self.current {
            None => Ok(binding),
            Some(current) => current.rebind(&binding),
        }
    }
}

impl Current {
    fn rebind(&self, binding: &ModelBinding) -> Result<ModelBinding, Error> {
        // A catalog handle means the exact model Lua picked. For a role,
        // resolve just that choice: a missing unrelated role cannot block it.
        let role = ModelRole::ALL
            .into_iter()
            .find(|role| role.as_str() == binding.alias());
        let id = match role {
            None => binding.id(),
            Some(role) => self
                .selection
                .role_models
                .get(&role)
                .or_else(|| self.selection.role_models.get(&ModelRole::Default))
                .or(self.selection.selected_model.as_ref())
                .or_else(|| self.catalog.models().first().map(ModelDescriptor::id))
                .ok_or_else(|| Error::phrased(ErrorCode::ModelRequired))?,
        };
        binding.rebind(lookup_catalog_model(&self.catalog, id, role)?.clone())
    }
}

/// A loop request already issued at the cutoff must fit as issued. A
/// provider overflow would start a new compaction, changing that request.
pub(crate) fn check_context(
    binding: &ModelBinding,
    request: &InferenceRequest,
) -> Result<(), Error> {
    let Some(limit) =
        runvil_context::input_limit(&binding.render_info(), request.options().max_tokens)
    else {
        return Ok(());
    };
    let tokens = runvil_context::estimate_tokens(request.messages());
    if tokens > u64::from(limit) {
        let mut error = Error::from_text(
            ErrorCode::ContextExhausted,
            format!(
                "the issued round needs about {tokens} input tokens; the current model allows {limit}"
            ),
        );
        error.facts.insert(ErrorFact::Reason, "precheck".into());
        return Err(error);
    }
    Ok(())
}
