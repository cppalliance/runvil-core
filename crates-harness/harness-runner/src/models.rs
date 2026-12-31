use crate::harness::{RunSetup, lookup_catalog_model};
use runvil_context::{InferenceBroker, InferenceRequest};
use runvil_types::{
    Error, ErrorCode, ErrorFact, ModelBinding, ModelCatalog, ModelDescriptor, ModelRole,
    ModelSelection,
};
use std::sync::Arc;

/// Pre-resolved live routing so `Effect::Chat` binds synchronously and calls
/// `broker.infer` on its first poll; keep async awaits out of `bind` and Chat dispatch.
#[derive(Clone)]
pub(crate) enum LiveRouting {
    Ready {
        broker: Arc<dyn InferenceBroker>,
        catalog: ModelCatalog,
        selection: ModelSelection,
    },
    Unavailable(Error),
}
impl LiveRouting {
    pub(crate) fn new(setup: &RunSetup) -> Self {
        match setup.broker() {
            Ok(broker) => Self::Ready {
                broker: broker.clone(),
                catalog: broker.catalog(),
                selection: setup.selection(),
            },
            Err(e) => Self::Unavailable(e.clone()),
        }
    }
    pub(crate) fn snapshot(&self) -> Option<(ModelCatalog, ModelSelection)> {
        match self {
            Self::Ready {
                catalog, selection, ..
            } => Some((catalog.clone(), selection.clone())),
            Self::Unavailable(_) => None,
        }
    }
    pub(crate) fn refusal(&self) -> Option<&Error> {
        match self {
            Self::Ready { .. } => None,
            Self::Unavailable(error) => Some(error),
        }
    }
    pub(crate) fn bind(&self, binding: &ModelBinding) -> Result<ModelBinding, Error> {
        let Self::Ready {
            catalog, selection, ..
        } = self
        else {
            return Err(Error::unavailable());
        };
        // A catalog handle means the exact model Lua picked. For a role,
        // resolve just that choice: a missing unrelated role cannot block it.
        let role = ModelRole::ALL
            .into_iter()
            .find(|role| role.as_str() == binding.alias());
        let id = match role {
            None => binding.id(),
            Some(role) => selection
                .role_models
                .get(&role)
                .or_else(|| selection.role_models.get(&ModelRole::Default))
                .or(selection.selected_model.as_ref())
                .or_else(|| catalog.models().first().map(ModelDescriptor::id))
                .ok_or_else(|| Error::phrased(ErrorCode::ModelRequired))?,
        };
        binding.rebind(lookup_catalog_model(catalog, id, role)?.clone())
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
