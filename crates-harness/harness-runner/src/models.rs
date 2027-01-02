use std::sync::Arc;

use runvil_context::{InferenceBroker, InferenceRequest};
use runvil_types::{Error, ErrorCode, ErrorFact, ModelBinding, ModelCatalog, ModelSelection};

use crate::harness::RunSetup;

/// The broker and choices available for live work. The Engine owns the
/// bindings that apply at this step.
pub(crate) enum LiveRouting {
    Ready {
        broker: Arc<dyn InferenceBroker>,
        catalog: ModelCatalog,
        selection: ModelSelection,
    },
    Unavailable(Error),
}

impl LiveRouting {
    pub(crate) fn new(setup: &RunSetup, selection: ModelSelection) -> Self {
        match setup.broker() {
            Ok(broker) => Self::Ready {
                broker: Arc::clone(broker),
                catalog: broker.catalog(),
                selection,
            },
            Err(e) => Self::Unavailable(e.clone()),
        }
    }

    pub(crate) fn refusal(&self) -> Option<&Error> {
        match self {
            Self::Ready { .. } => None,
            Self::Unavailable(error) => Some(error),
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
    use std::sync::Arc;

    use runvil_engine::{Prompt, Run, RunParams, RunSeed};
    use runvil_types::{
        ErrorCode, ModelBinding, ModelCatalog, ModelDescriptor, ModelId, ModelRole,
        ModelRoleMember, ModelSelection, ModelTarget, RoleAssignment, Timestamp,
    };

    #[test]
    fn before_the_first_step_rebinding_follows_fallbacks_and_keeps_catalog_pins() {
        use runvil_engine::prompt::{ModelDeclarationSite, ModelRequirement, ModelRequirements};

        let alpha = ModelId::new("provider", "alpha").unwrap();
        let beta = ModelId::new("provider", "beta").unwrap();
        let missing = ModelId::new("provider", "missing").unwrap();
        let desc = |id: &ModelId| ModelDescriptor::new(id.clone(), id.name(), None, None);

        let source = "---\nname: jobs\ndescription: Fallback chain\nrunvil: 0\n\
            models:\n  writer: { fallback: default }\n  judge: { fallback: writer }\n  isolated: {}\n---\n\n\
            ## Only\n\n```lua\nreturn 'ok'\n```\n";
        let prompt = Prompt::parse(&|_: &str| Ok(source.to_owned()), "jobs.md").unwrap();
        let requirements: &ModelRequirements = prompt.model_requirements();
        let judge: &ModelRequirement = requirements.get("judge").unwrap();
        let site: &ModelDeclarationSite = &judge.locations()[0];
        assert_eq!(site.file(), "jobs.md");

        let catalog = ModelCatalog::new([desc(&alpha), desc(&beta)]).unwrap();
        let selection = ModelSelection {
            selected_model: Some(alpha.clone()),
            roles: ["writer", "isolated"]
                .map(|name| {
                    let member = ModelRoleMember {
                        id: beta.clone(),
                        options: runvil_types::ModelBindingOptions::new(),
                    };
                    (
                        ModelRole::new(name).unwrap(),
                        RoleAssignment::Scalar(member),
                    )
                })
                .into(),
        };
        let params = RunParams::new(RunSeed::from_bytes([7; 32]), Timestamp::UNIX_EPOCH)
            .with_models(catalog.clone(), selection);
        let mut run = Run::new(Arc::new(prompt), "{}", params);

        let judge = ModelBinding::anonymous(ModelRole::new("judge").unwrap(), None);
        let bound_judge = run.rebind_model(&judge).unwrap();
        assert_eq!(bound_judge.id(), &beta);
        assert_eq!(
            bound_judge.target(),
            &ModelTarget::role(ModelRole::new("judge").unwrap())
        );

        // Removing `writer` redirects even the saved judge through both fallbacks.
        run.set_models(
            catalog,
            ModelSelection {
                selected_model: Some(alpha.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(run.rebind_model(&bound_judge).unwrap().id(), &alpha);

        let isolated = ModelBinding::anonymous(ModelRole::new("isolated").unwrap(), None);
        assert_eq!(
            run.rebind_model(&isolated).unwrap_err().code,
            ErrorCode::ModelRequired
        );

        let pinned = ModelBinding::catalog(desc(&beta));
        assert_eq!(run.rebind_model(&pinned).unwrap().id(), &beta);
        let absent = ModelBinding::catalog(desc(&missing));
        assert_eq!(
            run.rebind_model(&absent).unwrap_err().code,
            ErrorCode::RequirementsUnmet
        );
    }
}
