//! Bind live renders and model rounds after history releases them, and answer
//! `Effect::Models` queries from the run's current local or startup model view.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::future::{FutureExt as _, Shared};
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

/// Fresh runs already did discovery and validation before the first step.
/// For replay, only the live performer futures poll the shared lookup.
#[derive(Clone)]
pub(crate) enum LiveModels {
    Fresh {
        broker: Arc<dyn InferenceBroker>,
        local: Arc<LocalModels>,
    },
    Resumed {
        lookup: Shared<BoxFuture<'static, Result<Arc<Current>, Error>>>,
        local: Arc<LocalModels>,
    },
}

pub(crate) struct Current {
    broker: Arc<dyn InferenceBroker>,
    selection: ModelSelection,
    catalog: ModelCatalog,
}

impl LiveModels {
    pub(crate) fn fresh(broker: Arc<dyn InferenceBroker>, local: LocalModels) -> Self {
        Self::Fresh {
            broker,
            local: Arc::new(local),
        }
    }

    pub(crate) fn resumed(setup: &RunSetup, local: LocalModels, cancel: CancelHandle) -> Self {
        let source = setup.broker.clone();
        let resolve = setup.selection_resolver();
        let lookup = async move {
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
            Ok(Arc::new(Current {
                broker,
                selection,
                catalog,
            }))
        };
        Self::Resumed {
            lookup: lookup.boxed().shared(),
            local: Arc::new(local),
        }
    }

    pub(crate) fn query(&self, query: &ModelQuery) -> ModelQueryAnswer {
        let local = match self {
            Self::Fresh { local, .. } | Self::Resumed { local, .. } => local,
        };
        local.query(query)
    }

    pub(crate) async fn bind(
        self,
        binding: ModelBinding,
    ) -> Result<(Arc<dyn InferenceBroker>, ModelBinding), Error> {
        match self {
            Self::Fresh { broker, .. } => Ok((broker, binding)),
            Self::Resumed { lookup, .. } => {
                let current = lookup.await?;
                let binding = current.rebind(&binding)?;
                Ok((Arc::clone(&current.broker), binding))
            }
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
