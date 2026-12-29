//! Bind live renders and model rounds after history releases them.

use std::sync::Arc;

use futures_util::future::{FutureExt as _, Shared};
use runvil_context::{InferenceBroker, InferenceRequest};
use runvil_engine::cancel::CancelHandle;
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, ModelBinding, ModelCatalog, ModelDescriptor, ModelRole,
    ModelSelection,
};

use crate::harness::{BrokerSource, RunSetup, list_models, lookup_catalog_model};

/// Fresh runs already did discovery and validation before the first step.
/// For replay, only the live performer futures poll the shared lookup.
#[derive(Clone)]
pub(crate) enum LiveModels {
    Fresh(Arc<dyn InferenceBroker>),
    Resumed(Shared<BoxFuture<'static, Result<Arc<Current>, Error>>>),
}

pub(crate) struct Current {
    broker: Arc<dyn InferenceBroker>,
    selection: ModelSelection,
    catalog: ModelCatalog,
}

impl LiveModels {
    pub(crate) fn resumed(setup: &RunSetup, cancel: CancelHandle) -> Self {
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
        Self::Resumed(lookup.boxed().shared())
    }

    pub(crate) async fn bind(
        self,
        binding: ModelBinding,
    ) -> Result<(Arc<dyn InferenceBroker>, ModelBinding), Error> {
        match self {
            Self::Fresh(broker) => Ok((broker, binding)),
            Self::Resumed(lookup) => {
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
