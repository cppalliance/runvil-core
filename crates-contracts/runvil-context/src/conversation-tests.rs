//! Snapshot isolation and shared payloads through dispatch and compaction.

use runvil_types::{
    BlockContent, ImageSource, InferenceMetrics, InferenceStopReason, MessageBlock, MessageRole,
    ModelId, TokenUsage, ToolCall, ToolReply, ToolReplyPart,
};
use serde_json::json;

use super::*;
use crate::{Authored, Compaction, ContextAdmission, MessageContent, TokenBudget};

fn authored(text: &str) -> Record {
    Record::authored(Authored::User(MessageContent::Text(text.into()))).unwrap()
}

#[test]
fn snapshots_share_completed_groups_and_recompose_only_the_boundary() {
    let mut history = Conversation::default();
    history.push(Record::user("one")).unwrap();
    history.push(Record::user("two")).unwrap();
    history.push(authored("three")).unwrap();
    let fork = history.clone();
    let before = history.project().unwrap();
    assert_eq!(before.len(), 3);
    assert_eq!(before.as_ptr(), fork.project().unwrap().as_ptr());
    assert_eq!(history.records().as_ptr(), fork.records().as_ptr());
    history.push(authored("four")).unwrap();
    let after = history.project().unwrap();
    assert_eq!(after.len(), 3);
    assert_eq!(after[2].content(), "three\n\nfour");
    assert_eq!(before[2].content(), "three");
    assert!(std::ptr::eq(&raw const *after[0], &raw const *before[0]));
    history.push(Record::user("five")).unwrap();
    let sent = history.project().unwrap();
    assert!(std::ptr::eq(&raw const *sent[2], &raw const *after[2]));
    let late = Record::exact(SharedItem::system("late")).unwrap();
    assert!(history.push(late).is_err());
    assert_eq!(history.project().unwrap().as_ptr(), sent.as_ptr());
}

#[test]
fn exchange_is_atomic_orders_results_and_keeps_local_ids_off_the_wire() {
    let mut history = Conversation::default();
    history.push(Record::user("start")).unwrap();
    let reply = InferenceResponse::tool_calls(
        "test",
        ["a", "b"]
            .map(|id| ToolCall::from_parts(id, "read", json!({})).unwrap())
            .into(),
    )
    .unwrap();
    let calls = reply.pending_calls();
    let first = ToolReply::text(calls[0], "ok");
    let second = ToolReply {
        call_id: "b".into(),
        content: vec![
            ToolReplyPart::Text {
                text: "oops".into(),
            },
            ToolReplyPart::Image(ImageSource {
                url: "data:image/png;base64,AA".into(),
            }),
        ],
        is_error: true,
    };
    let before = history.project().unwrap();
    for invalid in [
        vec![],
        vec![first.clone()],
        vec![first.clone(), first.clone()],
    ] {
        assert!(history.append_exchange(&reply, invalid).is_err());
        assert_eq!(history.project().unwrap().as_ptr(), before.as_ptr());
    }
    for _ in 0..2 {
        history
            .append_exchange(&reply, vec![second.clone(), first.clone()])
            .unwrap();
    }
    let sent = history.project().unwrap();
    for index in [1, 4] {
        assert!(std::ptr::eq(
            &raw const *sent[index],
            &raw const *reply.output()[0]
        ));
        assert_eq!(sent[index + 1], SharedItem::tool_reply(first.clone()));
        assert_eq!(sent[index + 2], SharedItem::tool_reply(second.clone()));
    }
    assert_eq!(history.records()[5].local_reply_id(), Some("a_2"));
    assert_eq!(history.records()[6].local_reply_id(), Some("b_2"));
    assert!(!serde_json::to_string(&sent).unwrap().contains("a_2"));
}

#[test]
fn anchor_requires_the_deployment_and_rechecks_the_last_authored_group() {
    let deployment = ModelId::new("local", "test").unwrap();
    let other = ModelId::new("remote", "test").unwrap();
    let mut history = Conversation::default();
    history.push(authored("ask")).unwrap();
    let sent = history.project().unwrap();
    let reply = InferenceResponse::new(
        "test",
        vec![SharedItem::new(
            MessageRole::Assistant,
            vec![
                MessageBlock::new(BlockContent::Reasoning {
                    text: Some("x".repeat(1000)),
                }),
                MessageBlock::text("answer"),
            ],
        )],
        InferenceStopReason::Stop,
    )
    .unwrap();
    assert!(sent.anchor(&deployment, &reply).is_none());
    let reply = reply.with_metrics(InferenceMetrics::new().with_usage(Some(
        TokenUsage::new(5, 10, 15).with_reasoning_tokens(Some(8)),
    )));
    let anchor = sent.anchor(&deployment, &reply).unwrap();
    assert_eq!(anchor.tokens(), 15);
    let budget = TokenBudget::from_input_limit(Some(15));
    let mut steered = history.clone();
    history.append_exchange(&reply, vec![]).unwrap();
    let next = history.project().unwrap();
    assert!(next.precheck(&deployment, budget, Some(&anchor)).is_ok());
    assert!(next.precheck(&other, budget, Some(&anchor)).is_err());
    steered.push(authored("steer")).unwrap();
    steered.append_exchange(&reply, vec![]).unwrap();
    assert!(
        steered
            .project()
            .unwrap()
            .precheck(&deployment, budget, Some(&anchor))
            .is_err()
    );
}

#[test]
fn summary_is_cached_sanitized_and_tied_to_one_source() {
    let mut history = Conversation::default();
    for text in ["x".repeat(2750), "recent".into(), "last".into()] {
        history.push(Record::user(text)).unwrap();
    }
    let sent = history.project().unwrap();
    let budget = TokenBudget::from_input_limit(Some(800));
    let model = ModelId::new("local", "test").unwrap();
    assert_eq!(sent.admission(&model, budget, None), ContextAdmission::Soft);
    let plan = || match history.project().unwrap().compact(budget) {
        Compaction::Summarize(plan) => plan,
        other => panic!("expected summary, got {other:?}"),
    };
    let first = plan();
    assert_eq!(first.prompt().as_ptr(), plan().prompt().as_ptr());
    assert!(first.finish("<think>hidden</think>").is_err());
    assert_eq!(sent, history.project().unwrap());
    let mut fork = history.clone();
    fork.push(Record::user("change")).unwrap();
    assert_eq!(
        fork.apply(plan().finish("short").unwrap()),
        Err(StaleRewrite)
    );
    assert_eq!(fork.records().len(), 4);
    let rewrite = plan()
        .finish("<analysis>private</analysis> visible")
        .unwrap();
    history.apply(rewrite).unwrap();
    assert!(history.records()[0].is_summary());
    assert_eq!(
        history.records()[0].items()[0].content(),
        "Summary of the earlier conversation: visible"
    );
    assert!(std::ptr::eq(
        &raw const *sent[2],
        &raw const *history.project().unwrap()[2]
    ));
}
