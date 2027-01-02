use std::sync::Arc;

use runvil_context::{InferenceBroker, InferenceRequest};
use runvil_models::{ModelRequirements, ModelSnapshot};
use runvil_types::{Error, ErrorCode, ErrorFact, ModelBinding, ModelCatalog, ModelSelection};

use crate::harness::RunSetup;

/// Pre-resolved live routing so `Effect::Chat` binds synchronously and calls
/// `broker.infer` on its first poll; keep async awaits out of `bind` and Chat dispatch.
#[derive(Clone)]
pub(crate) enum LiveRouting {
    Ready {
        broker: Arc<dyn InferenceBroker>,
        models: Arc<ModelSnapshot>,
    },
    Unavailable(Error),
}
impl LiveRouting {
    pub(crate) fn new(setup: &RunSetup, requirements: Arc<ModelRequirements>) -> Self {
        match setup.broker() {
            Ok(broker) => Self::Ready {
                broker: Arc::clone(broker),
                models: Arc::new(ModelSnapshot::new(
                    broker.catalog(),
                    setup.selection(),
                    requirements,
                )),
            },
            Err(e) => Self::Unavailable(e.clone()),
        }
    }
    pub(crate) fn snapshot(&self) -> Option<(ModelCatalog, ModelSelection)> {
        match self {
            Self::Ready { models, .. } => {
                Some((models.catalog().clone(), models.selection().clone()))
            }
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
        match self {
            Self::Ready { models, .. } => models.rebind(binding),
            Self::Unavailable(_) => Err(Error::unavailable()),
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
        use runvil_engine::prompt::{ModelDeclarationSite, ModelRequirement, ModelRequirements};

        let alpha = ModelId::new("provider", "alpha").unwrap();
        let beta = ModelId::new("provider", "beta").unwrap();
        let missing = ModelId::new("provider", "missing").unwrap();
        let desc = |id: &ModelId| ModelDescriptor::new(id.clone(), id.name(), None, None);

        let source = "---\nname: jobs\ndescription: Fallback chain\nrunvil: 0\n\
            models:\n  writer: { fallback: default }\n  judge: { fallback: writer }\n  isolated: {}\n---\n\n\
            ## Only\n\n```lua\nreturn 'ok'\n```\n";
        let prompt = Prompt::parse(&|_: &str| Ok(source.to_owned()), "jobs.md").unwrap();
        let requirements: Arc<ModelRequirements> = Arc::new(prompt.model_requirements().clone());
        let judge: &ModelRequirement = requirements.get("judge").unwrap();
        let site: &ModelDeclarationSite = &judge.locations()[0];
        assert_eq!(site.file(), "jobs.md");

        let broker = Arc::new(StaticBroker {
            catalog: ModelCatalog::new([desc(&alpha), desc(&beta)]).unwrap(),
            selection: ModelSelection {
                selected_model: Some(alpha.clone()),
                roles: BTreeMap::from([(
                    ModelRole::new("writer").unwrap(),
                    runvil_types::RoleAssignment::Scalar(runvil_types::ModelRoleMember {
                        id: beta.clone(),
                        options: runvil_types::ModelBindingOptions::new(),
                    }),
                )]),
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
