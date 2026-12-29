//! Infer-round reporting: a handle-form `models.infer` round reports
//! `model_turn_completed`, then `thinking` when the backend supplied
//! reasoning, then one `assistant_reply` with `origin = Infer`.

use runvil_context::{InferenceResponse, SharedItem};
use runvil_engine_types::event::Event;
use runvil_prompt::test_support::PromptSource;
use runvil_types::{
    BlockContent, InferenceRoundOrigin, InferenceStopReason, MessageBlock, MessageRole,
};

use super::*;

#[track_caller]
fn run_infer_round(reply: ScriptedReply) -> (String, Vec<Event>) {
    let scripted = ScriptedChat::new(vec![reply]);
    let source = PromptSource::new()
        .section(
            "Only",
            "return models.infer(models.get('default'), 'say hello')",
        )
        .build();
    let trace = Scenario::new(source).bound().chat(&scripted).run();
    (trace.text().to_owned(), trace.events().to_vec())
}

fn text_with_reasoning(content: &str, reasoning: &str) -> ScriptedReply {
    ScriptedReply::Text {
        model: MOCK_MODEL.to_owned(),
        content: content.to_owned(),
        finish_reason: None,
        reasoning: Some(reasoning.to_owned()),
        metrics: None,
    }
}

#[test]
fn infer_debug_preserves_reasoning_while_only_nonempty_text_gets_a_thinking_event() {
    for reasoning in ["", "one completed block"] {
        // The scripted text shortcut discards empty blocks. Keep this one explicit.
        let blocks = vec![
            MessageBlock::new(BlockContent::Reasoning {
                text: Some(reasoning.to_owned()),
            }),
            MessageBlock::text("pong"),
        ];
        let turn = InferenceResponse::new(
            MOCK_MODEL,
            vec![SharedItem::new(MessageRole::Assistant, blocks)],
            InferenceStopReason::Stop,
        )
        .expect("a valid model turn");
        let scripted = ScriptedChat::new(vec![ScriptedReply::Turn(Box::new(turn))]);
        let trace = debugged(ask_the_model()).chat(&scripted).run();
        assert_eq!(trace.text(), "pong");
        let captures = trace.captures();
        assert!(matches!(
            &captures[1].event,
            DebugEvent::Response {
                finish_reason: Some(reason),
                reasoning_content: Some(content),
                ..
            } if reason == "stop" && content == reasoning
        ));
        let mut blocks = trace.events().iter().filter_map(|event| match event {
            Event::Thinking { text, .. } => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(blocks.next(), (!reasoning.is_empty()).then_some(reasoning));
        assert_eq!(blocks.next(), None);
    }
}

#[test]
fn infer_round_reports_model_turn_completed_then_an_infer_origin_assistant_reply() {
    let (out, events) = run_infer_round(text("pong"));
    assert_eq!(out, "pong");

    let completed = events
        .iter()
        .position(|event| matches!(event, Event::ModelTurnCompleted { .. }))
        .expect("model_turn_completed fired");
    assert!(
        matches!(
            &events[completed + 1],
            Event::AssistantReply {
                section,
                turn: 1,
                text,
                origin: InferenceRoundOrigin::Infer,
                ..
            } if section == "Only" && text == "pong"
        ),
        "the infer reply must immediately follow the completed turn: {events:#?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Thinking { .. })),
        "a reply with no reasoning must not report a thinking block: {events:#?}"
    );
}

#[test]
fn infer_round_reports_thinking_between_the_completed_turn_and_the_reply() {
    let (out, events) = run_infer_round(text_with_reasoning("pong", "let me think"));
    assert_eq!(out, "pong");

    let completed = events
        .iter()
        .position(|event| matches!(event, Event::ModelTurnCompleted { .. }))
        .expect("model_turn_completed fired");
    assert!(
        matches!(
            &events[completed + 1],
            Event::Thinking {
                section,
                turn: 1,
                text,
                ..
            } if section == "Only" && text == "let me think"
        ),
        "thinking must follow the completed turn: {events:#?}"
    );
    assert!(
        matches!(
            &events[completed + 2],
            Event::AssistantReply {
                section,
                turn: 1,
                text,
                origin: InferenceRoundOrigin::Infer,
                ..
            } if section == "Only" && text == "pong"
        ),
        "the infer reply must follow the thinking block: {events:#?}"
    );
}
