//! Model observations (`models.available`, `models.get`, `models.use`,
//! `models.current`, `sys.model`, and pre-dispatch checks) enter the Engine
//! strictly through `Effect::Models` and `EffectAnswer::Models`.

use std::collections::BTreeMap;

use runvil_prompt::test_support::{PromptSource, one_section};
use runvil_types::{ModelDescriptor, ModelRole, ThinkingSupport, ToolCall};

use super::fixtures::echo_tool;
use super::*;
use crate::execute::{ModelQuery, ModelQueryAnswer, ModelTarget};
use crate::test_support::drive;
use crate::test_support::scenario::{pass_through, test_model, test_model_with};

fn small() -> ModelDescriptor {
    test_model_with("yesterday", 4096, ThinkingSupport::Never)
}

#[test]
fn models_available_and_selection_flow_through_models_effect() {
    let source = one_section(
        "local list = models.available()\n\
         local picked = models.use('fast', { temperature = 0.25 })\n\
         local cur = models.current()\n\
         return #list .. ':' .. list[1].model_id .. ':' .. picked.model_id .. ':' .. cur.temperature",
    );
    let fast = test_model("fast-model");
    let listed = test_model("listed-model");
    let run = Scenario::new(source)
        .params(RunParams::with_deferred_models)
        .into_run();
    let mut queries = Vec::new();
    let (result, _) = drive(run, |_, effect| match effect {
        Effect::Models(query) => {
            queries.push(query.clone());
            EffectAnswer::Models(match query {
                ModelQuery::List { .. } => ModelQueryAnswer::List(vec![listed.clone()]),
                ModelQuery::Resolve { .. } => {
                    ModelQueryAnswer::Resolved(Some(Box::new(fast.clone())))
                }
            })
        }
        other => panic!("unexpected effect {other:?}"),
    });
    assert_eq!(result.unwrap(), "1:listed-model:fast-model:0.25");
    assert_eq!(queries.len(), 3);
    assert!(matches!(queries[0], ModelQuery::List { kind: None }));
    assert!(matches!(
        queries[1],
        ModelQuery::Resolve {
            target: ModelTarget::Role(ModelRole::Fast),
            ..
        }
    ));
    assert!(matches!(
        queries[2],
        ModelQuery::Resolve {
            target: ModelTarget::Role(ModelRole::Fast),
            ..
        }
    ));
}

#[test]
fn caught_refusals_keep_the_previous_selection_and_render_precedes_chat() {
    let prompt = "---\nname: roles\ndescription: test\nrunvil: 0\n\
         models:\n  default:\n    thinking: true\n---\n\n\
         ## Run\n\n```lua\n\
         local ok, err = pcall(models.use, 'default', { thinking = false })\n\
         assert(not ok and err.reason == 'requirement_conflict')\n\
         tools.offer('tools/echo')\n\
         context:user('hello')\n\
         return models.loop()\n```\n";
    let default = test_model("capable");
    let default_param = default.clone();
    let run = Scenario::new(prompt)
        .params(move |p| p.with_models(BTreeMap::from([(ModelRole::Default, default_param)])))
        .tool(echo_tool())
        .into_run();
    let mut seen = Vec::new();
    let (result, _) = drive(run, |_, effect| match effect {
        Effect::Models(query) => {
            seen.push("Models");
            EffectAnswer::Models(match query {
                ModelQuery::List { .. } => ModelQueryAnswer::List(vec![default.clone()]),
                ModelQuery::Resolve { .. } => {
                    ModelQueryAnswer::Resolved(Some(Box::new(default.clone())))
                }
            })
        }
        Effect::Render { .. } => {
            seen.push("Render");
            pass_through(effect)
        }
        Effect::Chat { binding, .. } => {
            seen.push("Chat");
            assert_eq!(binding.required_thinking(), Some(true));
            EffectAnswer::Chat(Ok((
                Box::new(runvil_context::InferenceResponse::text("capable", "done").unwrap()),
                Box::new(default.clone()),
            )))
        }
        other => panic!("unexpected effect {other:?}"),
    });
    assert_eq!(result.unwrap(), "done");
    assert_eq!(seen, ["Models", "Models", "Render", "Chat"]);
}

#[test]
fn deferred_chat_answer_supplies_dispatch_model_for_subsequent_tool_call() {
    let prompt = PromptSource::new()
        .section(
            "Run",
            "tools.offer('tools/echo')\n\
             context:user('call echo')\n\
             return models.loop()",
        )
        .build();
    let served = small();
    let run = Scenario::new(prompt)
        .params(RunParams::with_deferred_models)
        .tool(echo_tool())
        .into_run();
    let mut round = 0_u32;
    let mut tool_model = None;
    let (result, _) = drive(run, |_, effect| match effect {
        Effect::Models(ModelQuery::List { .. }) => {
            EffectAnswer::Models(ModelQueryAnswer::List(vec![]))
        }
        Effect::Models(ModelQuery::Resolve { .. }) => {
            EffectAnswer::Models(ModelQueryAnswer::Resolved(None))
        }
        Effect::Render { .. } => pass_through(effect),
        Effect::Chat { .. } => {
            round += 1;
            if round == 1 {
                let call = ToolCall::from_parts("call-1", "tools_echo", json!({ "value": "hi" }))
                    .expect("valid tool call");
                let reply =
                    runvil_context::InferenceResponse::tool_calls(served.id().name(), vec![call])
                        .unwrap();
                EffectAnswer::Chat(Ok((Box::new(reply), Box::new(served.clone()))))
            } else {
                EffectAnswer::Chat(Ok((
                    Box::new(
                        runvil_context::InferenceResponse::text(served.id().name(), "ok").unwrap(),
                    ),
                    Box::new(served.clone()),
                )))
            }
        }
        Effect::ToolCall { model, .. } => {
            tool_model = model.clone();
            EffectAnswer::ToolCall(Ok(runvil_types::ToolOutput::trusted("hi")))
        }
        other => panic!("unexpected effect {other:?}"),
    });
    assert_eq!(result.unwrap(), "ok");
    assert_eq!(
        tool_model.as_ref().map(ModelDescriptor::id),
        Some(served.id())
    );
}
