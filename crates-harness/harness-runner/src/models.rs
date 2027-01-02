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

    use runvil_context::InferenceResponse;
    use runvil_engine::effect::{Effect, EffectAnswer, LiveWork};
    use runvil_engine::{Prompt, Run, RunParams, RunSeed, Step};
    use runvil_types::{
        ErrorCode, ModelCatalog, ModelDescriptor, ModelId, ModelRole, ModelRoleMember,
        ModelSelection, ModelTarget, RoleAssignment, Timestamp,
    };

    #[test]
    fn pending_chats_follow_fallbacks_and_keep_catalog_pins() {
        use runvil_engine::prompt::{ModelDeclarationSite, ModelRequirement, ModelRequirements};

        let alpha = ModelId::new("provider", "alpha").unwrap();
        let beta = ModelId::new("provider", "beta").unwrap();
        let desc = |id: &ModelId| ModelDescriptor::new(id.clone(), id.name(), None, None);

        let source = "---\nname: jobs\ndescription: Fallback chain\nrunvil: 0\n\
            models:\n  writer: { fallback: default }\n  judge: { fallback: writer }\n  isolated: {}\n---\n\n\
            ## Only\n\n```lua\n\
            local target = tasks.receive()\n\
            local model = target == 'pin' and models.available()[2] or models.get(target)\n\
            return models.infer(model, 'review')\n```\n";
        let prompt = Arc::new(Prompt::parse(&|_: &str| Ok(source.to_owned()), "jobs.md").unwrap());
        let requirements: &ModelRequirements = prompt.model_requirements();
        let judge: &ModelRequirement = requirements.get("judge").unwrap();
        let site: &ModelDeclarationSite = &judge.locations()[0];
        assert_eq!(site.file(), "jobs.md");

        let catalog = ModelCatalog::new([desc(&alpha), desc(&beta)]).unwrap();
        let alpha_only = ModelCatalog::new([desc(&alpha)]).unwrap();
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
        for (target, live, expected) in [
            ("judge", &catalog, Ok(&alpha)),
            ("isolated", &catalog, Err(ErrorCode::ModelRequired)),
            ("pin", &catalog, Ok(&beta)),
            ("pin", &alpha_only, Err(ErrorCode::RequirementsUnmet)),
        ] {
            let params = RunParams::new(RunSeed::from_bytes([7; 32]), Timestamp::UNIX_EPOCH)
                .with_models(catalog.clone(), selection.clone());
            let mut run = Run::new(Arc::clone(&prompt), "{}", params);
            let _ = run.deliver(target.to_owned());
            let Step::Pending { effects, .. } = run.step() else {
                panic!("expected a pending chat for {target}");
            };
            let [issued]: [_; 1] = effects.try_into().unwrap();
            let Effect::Chat { binding, .. } = issued.effect() else {
                panic!("expected a chat for {target}");
            };
            assert_eq!(binding.id(), &beta);
            if target == "judge" {
                assert_eq!(
                    binding.target(),
                    &ModelTarget::role(ModelRole::new("judge").unwrap())
                );
            }

            // Removing writer redirects the judge through both fallbacks.
            run.set_models(
                live.clone(),
                ModelSelection {
                    selected_model: Some(alpha.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
            let (id, _, work) = run.prepare_live(issued).unwrap().into_parts();
            let answer = match work {
                LiveWork::Chat { binding, .. } => {
                    assert_eq!(Ok(binding.id()), expected, "{target}");
                    let reply = InferenceResponse::text(binding.id().name(), "ok").unwrap();
                    EffectAnswer::Chat(Ok((Box::new(reply), Box::new(binding.render_info()))))
                }
                LiveWork::Answer(answer @ EffectAnswer::Chat(Err(_))) => answer,
                _ => panic!("expected a live chat or its refusal for {target}"),
            };
            run.resume(id, answer);
            let Step::Done { result, .. } = run.step() else {
                panic!("expected the chat to settle for {target}");
            };
            assert_eq!(
                result.map_err(|error| error.code),
                expected.map(|_| "ok".to_owned()),
                "{target}"
            );
        }
    }
}
