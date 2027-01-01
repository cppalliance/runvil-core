use std::sync::Arc;

use runvil_context::{
    InferenceBroker, InferenceRequest, lookup_catalog_model, resolve_role_id, resolve_role_options,
};
use runvil_engine::prompt::ModelRequirements;
use runvil_types::{
    Error, ErrorCode, ErrorFact, ModelBinding, ModelCatalog, ModelSelection, ModelTarget,
};

use crate::harness::RunSetup;

/// Pre-resolved live routing so `Effect::Chat` binds synchronously and calls
/// `broker.infer` on its first poll; keep async awaits out of `bind` and Chat dispatch.
#[derive(Clone)]
pub(crate) enum LiveRouting {
    Ready {
        broker: Arc<dyn InferenceBroker>,
        catalog: ModelCatalog,
        selection: ModelSelection,
        requirements: Arc<ModelRequirements>,
    },
    Unavailable(Error),
}
impl LiveRouting {
    pub(crate) fn new(setup: &RunSetup, requirements: Arc<ModelRequirements>) -> Self {
        match setup.broker() {
            Ok(broker) => Self::Ready {
                broker: Arc::clone(broker),
                catalog: broker.catalog(),
                selection: setup.selection(),
                requirements,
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
            catalog,
            selection,
            requirements,
            ..
        } = self
        else {
            return Err(Error::unavailable());
        };
        // A catalog handle means the exact model Lua picked. For a role,
        // resolve just that choice and its declared fallback chain: a missing
        // unrelated role cannot block it.
        match binding.target() {
            ModelTarget::Role { role } => {
                let id = resolve_role_id(selection, role, |r| requirements.fallback_of(r))
                    .ok_or_else(|| Error::phrased(ErrorCode::ModelRequired))?;
                let info = lookup_catalog_model(catalog, id, Some(role))?;
                let opts = resolve_role_options(selection, role, |r| requirements.fallback_of(r))
                    .cloned()
                    .unwrap_or_default();
                binding
                    .clone()
                    .with_binding_options(opts)
                    .rebind(info.clone())
            }
            ModelTarget::Catalog { id } => {
                let info = lookup_catalog_model(catalog, id, None)?;
                binding.rebind(info.clone())
            }
            _ => Err(Error::phrased(ErrorCode::ModelRequired)),
        }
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, OfflineBroker};
    use runvil_engine::Prompt;
    use runvil_types::{
        BoxFuture, Error, ErrorCode, ModelBinding, ModelCatalog, ModelDescriptor, ModelId,
        ModelRole, ModelSelection, StreamEventSink,
    };

    use super::LiveRouting;
    use crate::harness::RunSetup;
    use crate::performers::Timer;
    use crate::recorder::MemoryRecorder;

    struct UnusedTimer;

    impl Timer for UnusedTimer {
        fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
            unreachable!()
        }
    }

    struct StaticBroker {
        catalog: ModelCatalog,
        selection: ModelSelection,
    }

    impl InferenceBroker for StaticBroker {
        fn model_selection(&self) -> ModelSelection {
            self.selection.clone()
        }

        fn catalog(&self) -> ModelCatalog {
            self.catalog.clone()
        }

        fn supports_streaming(&self) -> bool {
            false
        }

        fn infer(
            &self,
            request: InferenceRequest,
            on_event: Option<StreamEventSink>,
        ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
            OfflineBroker.infer(request, on_event)
        }
    }

    #[test]
    fn live_routing_binds_custom_roles_fallbacks_and_pinned_catalog_targets() {
        let alpha = ModelId::new("provider", "alpha").unwrap();
        let beta = ModelId::new("provider", "beta").unwrap();
        let missing = ModelId::new("provider", "missing").unwrap();
        let desc = |id: &ModelId| ModelDescriptor::new(id.clone(), id.name(), None, None);

        let source = "---\nname: jobs\ndescription: Fallback chain\nrunvil: 0\n\
            models:\n  writer: { fallback: default }\n  judge: { fallback: writer }\n  isolated: {}\n---\n\n\
            ## Only\n\n```lua\nreturn 'ok'\n```\n";
        let prompt = Prompt::parse(&|_: &str| Ok(source.to_owned()), "jobs.md").unwrap();
        let requirements = Arc::new(prompt.model_requirements().clone());

        let broker = Arc::new(StaticBroker {
            catalog: ModelCatalog::new([desc(&alpha), desc(&beta)]).unwrap(),
            selection: ModelSelection {
                selected_model: Some(alpha.clone()),
                role_models: BTreeMap::from([(ModelRole::new("writer").unwrap(), beta.clone())]),
                ..ModelSelection::default()
            },
        });
        let setup = RunSetup::new(
            Arc::new(MemoryRecorder::new()),
            broker,
            Arc::new(UnusedTimer),
        );
        let routing = LiveRouting::new(&setup, Arc::clone(&requirements));

        // `judge` is unbound -> follows declared fallback `writer` -> `beta`.
        let judge = ModelBinding::anonymous(ModelRole::new("judge").unwrap(), None);
        let bound_judge = routing.bind(&judge).unwrap();
        assert_eq!(bound_judge.id(), &beta);
        assert_eq!(
            bound_judge.target(),
            &runvil_types::ModelTarget::role(ModelRole::new("judge").unwrap())
        );

        // Removing `writer` makes `judge` walk two hops: `judge -> writer -> default` -> `alpha`.
        let fallback_setup = setup.role_models(BTreeMap::new());
        let fallback_routing = LiveRouting::new(&fallback_setup, Arc::clone(&requirements));
        assert_eq!(fallback_routing.bind(&judge).unwrap().id(), &alpha);

        // `isolated` declares no fallback -> stays unbound with ModelRequired.
        let isolated = ModelBinding::anonymous(ModelRole::new("isolated").unwrap(), None);
        assert_eq!(
            fallback_routing.bind(&isolated).unwrap_err().code,
            ErrorCode::ModelRequired
        );

        // Catalog target stays pinned to its exact ModelId and fails when absent.
        let pinned = ModelBinding::catalog(desc(&beta));
        assert_eq!(fallback_routing.bind(&pinned).unwrap().id(), &beta);
        let absent = ModelBinding::catalog(desc(&missing));
        assert_eq!(
            fallback_routing.bind(&absent).unwrap_err().code,
            ErrorCode::RequirementsUnmet
        );
    }
}
