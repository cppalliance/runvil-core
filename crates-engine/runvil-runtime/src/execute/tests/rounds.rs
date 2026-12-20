//! Round ids: the run numbers its model rounds from 0 in dispatch order,
//! a section's chat rounds and its nested `models.infer` rounds alike, and
//! every content event a round's answer reports - its thinking, its reply,
//! its tool-call batch - holds the id its `Chat` effect held.

use runvil_engine_types::event::{Event, ReplyOrigin};
use runvil_engine_types::ids::RoundId;
use runvil_prompt::test_support::one_section;
use runvil_types::{Completion, CompletionResult, ToolCall};

use super::fixtures::echo_tool;
use super::models_loop::loop_scenario;
use super::*;
use crate::execute::run::{Effect, EffectAnswer, Round};
use crate::test_support::drive;
use crate::test_support::rig::Rig;
use crate::test_support::scenario::{pass_through, text_of};

/// Offers `echo`, infers once, then loops over one tool round and its
/// closing reply.
const INFER_THEN_LOOP: &str = "tools.offer('tools/echo')\n\
    local first = models.infer('first')\n\
    messages:user('second')\n\
    models.loop()\n\
    return first .. '|' .. messages[#messages].content";

/// The round numbered `id`, dispatched with `origin`.
fn round(id: u64, origin: ReplyOrigin) -> Round {
    Round {
        id: RoundId::new(id),
        origin,
    }
}

/// A round's answer from the test model: `result`, with `thought` as its
/// reasoning side channel.
fn thinking(result: CompletionResult, thought: &str) -> EffectAnswer {
    let completion = Completion::from_result(result, "test-model")
        .expect("a scripted result is accepted")
        .with_reasoning_content(thought);
    EffectAnswer::Chat(Ok(Box::new(completion)))
}

#[test]
fn round_ids_increase_in_dispatch_order_across_chat_and_nested_infer_rounds() {
    let gateway = ScriptedChat::new(vec![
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
            .chat(&gateway),
    );
    assert_eq!(rig.trace().text(), "a|b|c");
    assert_eq!(
        rig.rounds(),
        vec![
            round(0, ReplyOrigin::Infer),
            round(1, ReplyOrigin::Chat),
            round(2, ReplyOrigin::Chat),
            round(3, ReplyOrigin::Infer),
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
        thinking(CompletionResult::Text("a".to_owned()), "infer thought"),
        thinking(CompletionResult::ToolCalls(vec![call]), "call thought"),
        thinking(CompletionResult::Text("b".to_owned()), "reply thought"),
    ]
    .into_iter();
    let mut issued = Vec::new();
    let (result, events) = drive(run, |_, effect| match effect {
        Effect::Chat { round, .. } => {
            issued.push(*round);
            answers.next().expect("the script covers every round")
        }
        Effect::Render { .. } => pass_through(effect),
        Effect::ToolCall { .. } => EffectAnswer::ToolCall(Ok(ToolOutput::trusted("echoed"))),
        other => panic!("only rounds, the loop's render, and the echo call are issued: {other:?}"),
    });
    assert_eq!(text_of(result), "a|b");
    assert_eq!(
        issued,
        vec![
            round(0, ReplyOrigin::Infer),
            round(1, ReplyOrigin::Chat),
            round(2, ReplyOrigin::Chat),
        ],
        "the nested round has the infer origin and the loop's rounds the chat origin"
    );
    let content: Vec<(&str, RoundId)> = events
        .iter()
        .filter_map(|event| match event {
            Event::Thinking { round, .. } => Some(("thinking", *round)),
            Event::AssistantReply { round, origin, .. } if *origin == ReplyOrigin::Infer => {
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
            ("thinking", RoundId::new(0)),
            ("infer reply", RoundId::new(0)),
            ("thinking", RoundId::new(1)),
            ("tool calls", RoundId::new(1)),
            ("thinking", RoundId::new(2)),
            ("chat reply", RoundId::new(2)),
        ],
        "each content event holds the id of the round that produced it"
    );
}

#[test]
fn models_loop_preserves_tool_call_thought_signature_into_round_two_messages() {
    let prompt = one_section(
        "tools.offer('tools/echo')\n\
         messages:user('go')\n\
         models.loop()\n\
         local seen = json.encode(messages[2].tool_calls)\n\
         return seen .. '|' .. messages[#messages].content",
    );
    let run = loop_scenario(prompt).offer("echo", echo_tool()).into_run();
    let call_1 = ToolCall::from_parts("call_0", "echo", json!({ "value": "one" }))
        .expect("call 1")
        .with_thought_signature("c2lnXzA=");
    let call_2 = ToolCall::from_parts("call_1", "echo", json!({ "value": "two" })).expect("call 2");
    let mut answers = vec![
        EffectAnswer::Chat(Ok(Box::new(
            Completion::from_result(CompletionResult::ToolCalls(vec![call_1, call_2]), "gemini")
                .expect("round 1"),
        ))),
        EffectAnswer::Chat(Ok(Box::new(
            Completion::from_result(CompletionResult::Text("done".to_owned()), "gemini")
                .expect("round 2"),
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
        Effect::ToolCall { .. } => EffectAnswer::ToolCall(Ok(ToolOutput::trusted("echoed"))),
        other => panic!("unexpected effect: {other:?}"),
    });
    let output = text_of(result);
    assert!(
        !output.contains("thought_signature") && !output.contains("c2lnXzA="),
        "Lua messages[i].tool_calls view must not leak wire thought_signature: {output}"
    );
    assert!(output.ends_with("|done"), "unexpected output: {output}");
    assert_eq!(chat_messages.len(), 2);
    let round2_calls = chat_messages[1][1]
        .tool_calls
        .as_ref()
        .expect("assistant tool_calls in round 2");
    assert_eq!(round2_calls[0]["thought_signature"], "c2lnXzA=");
    assert!(round2_calls[1].get("thought_signature").is_none());
}
