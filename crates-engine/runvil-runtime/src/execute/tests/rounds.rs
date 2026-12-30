//! Round ids: the run numbers its model rounds from 0 in dispatch order,
//! a section's chat rounds and its nested `models.infer` rounds alike, and
//! every content event a round's answer reports - its thinking, its reply,
//! its tool-call batch - holds the id its `Chat` effect held.

use runvil_context::{InferenceRequest, InferenceResponse};
use runvil_engine_types::event::Event;
use runvil_prompt::test_support::one_section;
use runvil_types::{
    BlockContent, InferenceMetrics, InferenceRound, InferenceRoundId, InferenceRoundOrigin,
    InferenceStopReason, MessageBlock, ModelDescriptor, ModelId, ProviderReplayData, TokenUsage,
    ToolCall, ToolExecutor, ToolReply,
};

use super::fixtures::echo_tool;
use super::models_loop::loop_scenario;
use super::*;
use crate::execute::run::{Effect, EffectAnswer};
use crate::test_support::drive;
use crate::test_support::rig::Rig;
use crate::test_support::scenario::{pass_through, text_of};

/// Offers `echo`, infers once, then loops over one tool round and its
/// closing reply.
const INFER_THEN_LOOP: &str = "tools.offer('tools/echo')\n\
    local first = models.infer('first')\n\
    context:user('second')\n\
    local answer = models.loop()\n\
    return first .. '|' .. answer";

/// The round numbered `id`, dispatched with `origin`.
fn round(id: u64, origin: InferenceRoundOrigin) -> InferenceRound {
    InferenceRound {
        id: InferenceRoundId::new(id),
        origin,
    }
}

/// A round's answer from the test model: `result`, with `thought` as its
/// reasoning side channel.
fn thinking(result: MessageBlock, thought: &str) -> EffectAnswer {
    let completion = InferenceResponse::new(
        "test-model",
        vec![SharedItem::new(
            MessageRole::Assistant,
            vec![
                MessageBlock::new(BlockContent::Reasoning {
                    text: Some(thought.to_owned()),
                }),
                result,
            ],
        )],
        InferenceStopReason::Stop,
    )
    .expect("a scripted result is accepted");
    let model = |name: &str| {
        Box::new(ModelDescriptor::new(
            ModelId::new("test", name).expect("static id"),
            "test",
            None,
            None,
        ))
    };
    EffectAnswer::Chat(Ok((Box::new(completion), model("test"))))
}

#[test]
fn round_ids_increase_in_dispatch_order_across_chat_and_nested_infer_rounds() {
    let scripted = ScriptedChat::new(vec![
        text("a"),
        calls(&[("call_1", "echo", r#"{"value":"hi"}"#)]),
        text("b"),
        text("c"),
    ]);
    let source = one_section(&format!(
        "{INFER_THEN_LOOP} .. '|' .. models.infer('third')"
    ));
    let rig = Rig::run(
        loop_scenario(source)
            .offer("echo", echo_tool())
            .chat(&scripted),
    );
    assert_eq!(rig.trace().text(), "a|b|c");
    assert_eq!(
        rig.rounds(),
        vec![
            round(0, InferenceRoundOrigin::Infer),
            round(1, InferenceRoundOrigin::Chat),
            round(2, InferenceRoundOrigin::Chat),
            round(3, InferenceRoundOrigin::Infer),
        ],
        "one counter numbers both kinds in dispatch order"
    );
}

#[test]
fn a_rounds_thinking_reply_and_tool_call_events_hold_the_id_its_chat_effect_held() {
    let run = loop_scenario(one_section(INFER_THEN_LOOP))
        .offer("echo", echo_tool())
        .into_run();
    let call = ToolCall::from_parts("call_1", "echo", json!({ "value": "hi" }))
        .expect("a scripted call is whole");
    let mut answers = vec![
        thinking(MessageBlock::text("a"), "infer thought"),
        thinking(MessageBlock::tool_call(call), "call thought"),
        thinking(MessageBlock::text("b"), "reply thought"),
    ]
    .into_iter();
    let mut issued = Vec::new();
    let (result, events) = drive(run, |_, effect| match effect {
        Effect::Chat { round, .. } => {
            issued.push(*round);
            answers.next().expect("the script covers every round")
        }
        Effect::Render { .. } => pass_through(effect),
        Effect::Models(query) => EffectAnswer::Models(match query {
            crate::execute::ModelQuery::List { .. } => {
                crate::execute::ModelQueryAnswer::List(vec![
                    crate::test_support::scenario::test_model("m"),
                ])
            }
            crate::execute::ModelQuery::Resolve { .. } => {
                crate::execute::ModelQueryAnswer::Resolved(Some(Box::new(
                    crate::test_support::scenario::test_model("m"),
                )))
            }
        }),
        Effect::ToolCall { .. } => EffectAnswer::ToolCall(Ok(ToolOutput::trusted("echoed"))),
        other => panic!("only rounds, the loop's render, and the echo call are issued: {other:?}"),
    });
    assert_eq!(text_of(result), "a|b");
    assert_eq!(
        issued,
        vec![
            round(0, InferenceRoundOrigin::Infer),
            round(1, InferenceRoundOrigin::Chat),
            round(2, InferenceRoundOrigin::Chat),
        ],
        "the nested round has the infer origin and the loop's rounds the chat origin"
    );
    let content: Vec<(&str, InferenceRoundId)> = events
        .iter()
        .filter_map(|event| match event {
            Event::Thinking { round, .. } => Some(("thinking", *round)),
            Event::AssistantReply { round, origin, .. }
                if *origin == InferenceRoundOrigin::Infer =>
            {
                Some(("infer reply", *round))
            }
            Event::AssistantReply { round, .. } => Some(("chat reply", *round)),
            Event::AssistantToolCalls { round, .. } => Some(("tool calls", *round)),
            _ => None,
        })
        .collect();
    assert_eq!(
        content,
        vec![
            ("thinking", InferenceRoundId::new(0)),
            ("infer reply", InferenceRoundId::new(0)),
            ("thinking", InferenceRoundId::new(1)),
            ("tool calls", InferenceRoundId::new(1)),
            ("thinking", InferenceRoundId::new(2)),
            ("chat reply", InferenceRoundId::new(2)),
        ],
        "each content event holds the id of the round that produced it"
    );
}

#[test]
fn models_loop_preserves_tool_call_thought_signature_into_round_two_messages() {
    let prompt = one_section(
        "tools.offer('tools/echo')\n\
         context:user('go')\n\
         return models.loop()",
    );
    let run = loop_scenario(prompt).offer("echo", echo_tool()).into_run();
    let call_1 = ToolCall::from_parts("call_0", "echo", json!({ "value": "one" })).expect("call 1");
    let signature = ProviderReplayData {
        provider: "gemini".into(),
        format: "thought_signature.v1".into(),
        payload: json!("c2lnXzA="),
    };
    let call_2 = ToolCall::from_parts("call_1", "echo", json!({ "value": "two" })).expect("call 2");
    let model = |name: &str| {
        Box::new(ModelDescriptor::new(
            ModelId::new("test", name).expect("static id"),
            "test",
            None,
            None,
        ))
    };
    let mut answers = vec![
        EffectAnswer::Chat(Ok((
            Box::new(
                InferenceResponse::new(
                    "gemini",
                    vec![SharedItem::new(
                        MessageRole::Assistant,
                        vec![
                            MessageBlock::tool_call(call_1).with_replay(signature.clone()),
                            MessageBlock::tool_call(call_2),
                        ],
                    )],
                    InferenceStopReason::ToolCalls,
                )
                .expect("round 1"),
            ),
            model("gemini"),
        ))),
        EffectAnswer::Chat(Ok((
            Box::new(InferenceResponse::text("gemini", "done").expect("round 2")),
            model("gemini"),
        ))),
    ]
    .into_iter();
    let mut chat_messages = Vec::new();
    let (result, _) = drive(run, |_, effect| match effect {
        Effect::Chat { messages, .. } => {
            chat_messages.push(messages.clone());
            answers.next().expect("scripted round")
        }
        Effect::Render { .. } => pass_through(effect),
        Effect::Models(query) => EffectAnswer::Models(match query {
            crate::execute::ModelQuery::List { .. } => {
                crate::execute::ModelQueryAnswer::List(vec![*model("gemini")])
            }
            crate::execute::ModelQuery::Resolve { .. } => {
                crate::execute::ModelQueryAnswer::Resolved(Some(Box::new(*model("gemini"))))
            }
        }),
        Effect::ToolCall { .. } => EffectAnswer::ToolCall(Ok(ToolOutput::trusted("echoed"))),
        other => panic!("unexpected effect: {other:?}"),
    });
    assert_eq!(text_of(result), "done");
    assert_eq!(chat_messages.len(), 2);
    let round2_calls = &chat_messages[1][1].blocks;
    assert_eq!(round2_calls[0].replay.as_ref(), Some(&signature));
    assert!(round2_calls[1].replay.is_none());
}

fn signed_turn() -> InferenceResponse {
    serde_json::from_str(include_str!(
        "../../../../../crates/runvil-types/tests/fixtures/signed-turn.json"
    ))
    .expect("valid signed turn")
}

#[test]
fn signed_turns_keep_both_item_order_and_provider_ids_across_loops() {
    let mut output = signed_turn().output().to_vec();
    let more = SharedItem::new(
        MessageRole::Assistant,
        vec![
            MessageBlock::new(BlockContent::Reasoning {
                text: Some("checking".into()),
            }),
            MessageBlock::tool_call(
                ToolCall::from_parts("remote", "provider_search", json!({}))
                    .expect("valid call")
                    .with_executor(ToolExecutor::Provider),
            ),
            MessageBlock::text(" Next."),
            MessageBlock::tool_call(
                ToolCall::from_parts("another", "read_file", json!({"path":"README"}))
                    .expect("valid call"),
            ),
        ],
    )
    .with_replay(ProviderReplayData {
        provider: "anthropic".into(),
        format: "item.v1".into(),
        payload: json!("private-item"),
    });
    output.push(more);
    let metrics = InferenceMetrics::new().with_usage(Some(TokenUsage::new(33, 11, 44)));
    let turn = InferenceResponse::new("claude", output.clone(), InferenceStopReason::Stop)
        .expect("mixed turn")
        .with_metrics(metrics.clone());
    assert_eq!(
        EffectAnswer::Chat(Ok((
            Box::new(turn.clone()),
            Box::new(ModelDescriptor::new(
                ModelId::new("test", "claude").expect("static id"),
                "test",
                None,
                None,
            )),
        )))
        .record(),
        json!({"Chat":{"Ok":{
            "model":"claude", "finish_reason":"stop",
            "reply":"I'll check VERSION. Next.", "tool_calls":["read_file","read_file"]
        }}})
    );
    let scripted = ScriptedChat::new(vec![
        ScriptedReply::Turn(Box::new(turn.clone())),
        ScriptedReply::Turn(Box::new(turn)),
        text("finished"),
        text("done"),
    ]);
    let source = one_section(
        r"
        local ran = 0
        tools.offer(tools.adhoc({name='read_file',description='read',parameters={path='string'}}, function(args)
            ran = ran + 1
            return args.path
        end))
        context:user('go')
        assert(models.loop() == 'finished' and ran == 4)
        context:user('next')
        return models.loop()
    ",
    );
    let run = loop_scenario(source).into_run();
    let (result, events) = drive(run, |_, effect| match effect {
        Effect::Chat {
            messages,
            binding,
            tools,
            ..
        } => {
            InferenceRequest::from_binding(binding, messages.clone(), tools)
                .expect("valid request");
            EffectAnswer::Chat(
                scripted
                    .infer_now(messages, tools, binding)
                    .map(|r| (Box::new(r), Box::new(binding.render_info()))),
            )
        }
        Effect::Models(query) => EffectAnswer::Models(match query {
            crate::execute::ModelQuery::List { .. } => {
                crate::execute::ModelQueryAnswer::List(vec![
                    crate::test_support::scenario::test_model("m"),
                ])
            }
            crate::execute::ModelQuery::Resolve { .. } => {
                crate::execute::ModelQueryAnswer::Resolved(Some(Box::new(
                    crate::test_support::scenario::test_model("m"),
                )))
            }
        }),
        other => panic!("only adhoc tools: {other:?}"),
    });
    assert_eq!(text_of(result), "done");
    let requests = scripted.requests();
    assert_eq!(requests.len(), 4);
    let mut expected = vec![SharedItem::user("go")];
    for request in &requests[1..3] {
        expected.extend_from_slice(&output);
        expected.extend([
            SharedItem::tool("toolu_7", "VERSION"),
            SharedItem::tool("another", "README"),
        ]);
        assert_eq!(request.messages, expected);
    }
    expected.push(SharedItem::assistant("finished"));
    expected.push(SharedItem::user("next"));
    assert_eq!(requests[3].messages, expected);
    let mixed_replies: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::AssistantReply {
                text,
                metrics: Some(observed),
                ..
            } => Some((text.as_str(), observed)),
            _ => None,
        })
        .collect();
    assert_eq!(mixed_replies, [("I'll check VERSION. Next.", &metrics); 2]);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::Thinking {text, ..} if text == "checking"))
            .count(),
        2
    );
}

#[test]
fn provider_only_turns_are_replayed_without_local_dispatch() {
    let remote = ToolCall::from_parts("r", "provider_only", json!({}))
        .expect("valid call")
        .with_executor(ToolExecutor::Provider);
    let response = InferenceResponse::tool_calls("m", vec![remote]).expect("provider turn");
    let original = response.output()[0].clone();
    let scripted = ScriptedChat::new(vec![ScriptedReply::Turn(Box::new(response)), text("done")]);
    let source = one_section(
        "context:user('go')
         models.loop()
         context:user('again')
         return models.loop()",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "done");
    assert_eq!(
        scripted.requests()[1].messages,
        [SharedItem::user("go"), original, SharedItem::user("again")]
    );
}

#[test]
fn interrupted_batches_never_reach_the_handler_or_the_list() {
    for reason in [
        InferenceStopReason::Length,
        InferenceStopReason::ContentFilter,
    ] {
        let source = one_section(
            "local ran = false
             tools.offer(tools.adhoc({name='read_file',description='read'}, function() ran = true end))
             context:user('go')
             local ok = pcall(models.loop)
             assert(not ok and not ran)
             return 'refused'",
        );
        let mut answer = Some(InferenceResponse::new(
            "claude",
            signed_turn().output().to_vec(),
            reason,
        ));
        let (result, events) = drive(loop_scenario(source).into_run(), |_, effect| match effect {
            Effect::Chat { binding, .. } => EffectAnswer::Chat(
                answer
                    .take()
                    .expect("one round")
                    .map(|r| (Box::new(r), Box::new(binding.render_info()))),
            ),
            Effect::Models(query) => EffectAnswer::Models(match query {
                crate::execute::ModelQuery::List { .. } => {
                    crate::execute::ModelQueryAnswer::List(vec![
                        crate::test_support::scenario::test_model("m"),
                    ])
                }
                crate::execute::ModelQuery::Resolve { .. } => {
                    crate::execute::ModelQueryAnswer::Resolved(Some(Box::new(
                        crate::test_support::scenario::test_model("m"),
                    )))
                }
            }),
            other => panic!("an interrupted round issued {other:?}"),
        });
        assert_eq!(text_of(result), "refused");
        assert!(answer.is_none());
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::AssistantToolCalls { .. }))
        );
    }
}

#[test]
fn a_rogue_call_in_the_last_item_refuses_the_entire_mixed_turn() {
    let mut output = signed_turn().output().to_vec();
    let rogue = ToolCall::from_parts("late", "unoffered", json!({})).expect("valid call");
    output.push(SharedItem::new(
        MessageRole::Assistant,
        vec![MessageBlock::tool_call(rogue)],
    ));
    let response = InferenceResponse::new("model", output, InferenceStopReason::ToolCalls)
        .expect("valid batch");
    let scripted = ScriptedChat::new(vec![ScriptedReply::Turn(Box::new(response))]);
    let source = one_section(
        "local ran = false
         tools.offer(tools.adhoc({name='read_file',description='read'}, function() ran = true end))
         context:user('go')
         local ok, err = pcall(models.loop)
         assert(not ok and not ran)
         return err.kind",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "out_of_scope_tool");
}

#[test]
fn failed_tool_results_keep_the_error_flag_across_loops() {
    let scripted = ScriptedChat::new(vec![
        ScriptedReply::Turn(Box::new(signed_turn())),
        text("done"),
        text("again"),
    ]);
    let source = one_section(
        r"
        tools.offer(tools.adhoc({name='read_file',description='read',parameters={path='number'}}, function() error('invalid arguments must not run') end))
        context:user('go')
        models.loop()
        context:user('again')
        return models.loop()
    ",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "again");
    let requests = scripted.requests();
    let detail = requests[1].messages[2].content();
    assert!(detail.contains("Invalid arguments"), "{detail}");
    let turn = signed_turn();
    let expected = SharedItem::tool_reply(ToolReply::error(turn.pending_calls()[0], detail));
    for request in &scripted.requests()[1..] {
        assert_eq!(request.messages[2], expected);
    }
}
