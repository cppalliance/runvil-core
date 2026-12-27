//! Tests for the context-window precheck, usage anchor, and built-in Rust
//! compaction planner.

use std::num::NonZeroU32;
use std::sync::Arc;

use runvil_types::{
    ErrorCode, ErrorFact, Message, MessageBlock, MessageRole, ModelDescriptor, ModelId,
    ProviderReplayData, TokenUsage, ToolCall,
};
use serde_json::{Value, json};

use super::{
    CHARS_PER_TOKEN, CompactionPlan, MESSAGE_OVERHEAD_TOKENS, OverflowReason, UsageAnchor,
    estimate_records_tokens, estimate_tokens, exhaustion_detail, output_reserve, plan_compaction,
    precheck, record_chars,
};
use crate::error::make_context_exhausted_error;
use crate::projection::project_messages;
use crate::protocol::{ContentPart, MessageContent, MessageRecord, NonEmpty, ToolCallRecord};
use crate::tests::{assistant, system, tool_result, user};

#[path = "compactors-tests-prompt.rs"]
mod prompt;

#[path = "compactors-tests-prune.rs"]
mod prune;

fn with_meta(mut record: MessageRecord, meta: Value) -> Arc<MessageRecord> {
    record.meta = Some(meta);
    Arc::new(record)
}

fn tool_batch(call_id: &str, name: &str, args: Value, result: &str) -> Vec<Arc<MessageRecord>> {
    vec![
        Arc::new(MessageRecord {
            tool_calls: vec![ToolCallRecord::new(call_id, name, args)],
            ..assistant("")
        }),
        Arc::new(tool_result(call_id, result)),
    ]
}

#[test]
fn record_estimate_matches_projected_turns_calls_and_replay() {
    let parts = MessageContent::Parts(NonEmpty::new(
        ContentPart::ImageUrl("ignored image bytes".into()),
        vec![ContentPart::Text("café".into())],
    ));
    let replay = ProviderReplayData {
        provider: "test".into(),
        format: "item.v1".into(),
        payload: json!({"private": "signature"}),
    };
    let mut item = Message::assistant("visible");
    item.replay = Some(replay.clone());
    item.blocks[0].replay = Some(replay);
    // Shift the total through each rounding boundary so even one lost byte matters.
    for pad in ["", "a", "ab", "abc"] {
        let id = "call\"\\\n";
        let records = [
            system(pad),
            system(""),
            system("rules"),
            user(""),
            user("before"),
            user(""),
            user("after"),
            MessageRecord {
                content: parts.clone(),
                ..user("")
            },
            user(""),
            user("last"),
            assistant("stream"),
            MessageRecord {
                tool_calls: vec![
                    ToolCallRecord::new(id, "read\t\"", json!({"path": ["a\\b", "\n", "é"]})),
                    ToolCallRecord::new("two", "list", json!({})),
                ],
                ..assistant("ing")
            },
            tool_result("two", "done"),
            MessageRecord {
                content: parts.clone(),
                ..tool_result(id, "")
            },
            assistant("before replay"),
            MessageRecord {
                output: vec![item.clone(), Message::assistant("another item")],
                ..assistant("local text only")
            },
        ]
        .map(Arc::new);
        let projected = project_messages(&records).expect("valid records");
        assert_eq!(
            estimate_records_tokens(&records),
            estimate_tokens(&projected)
        );
    }
}

#[test]
fn record_estimate_falls_back_on_invalid_lists_and_invalid_call_fields() {
    for mut records in [
        vec![Arc::new(assistant("continued")), Arc::new(system("late"))],
        tool_batch("c", "read", json!([]), "ok"),
        tool_batch(" ", "read", json!({}), "ok"),
        tool_batch("c", "\t", json!({}), "ok"),
    ] {
        records.insert(0, Arc::new(assistant("prefix")));
        assert!(project_messages(&records).is_err());
        let chars: u64 = records.iter().map(|record| record_chars(record)).sum();
        assert_eq!(
            estimate_records_tokens(&records),
            chars / CHARS_PER_TOKEN + MESSAGE_OVERHEAD_TOKENS * records.len() as u64
        );
    }
}

#[test]
fn exhaustion_detail_formats_overflow_reasons() {
    for reason in [OverflowReason::Precheck, OverflowReason::Provider] {
        let error = make_context_exhausted_error(reason.tag());
        assert_eq!(error.code, ErrorCode::ContextExhausted);
        assert_eq!(
            error.facts.get(&ErrorFact::Reason),
            Some(&Value::from(reason.tag()))
        );
        assert_eq!(exhaustion_detail(reason.tag()), reason.to_string());
    }
    assert_eq!(exhaustion_detail("manual"), "manual");
    assert_eq!(exhaustion_detail("provider "), "provider ");
    for (reason, expected) in [
        (
            "precheck",
            "context exhausted: the request precheck overflowed the model's context window",
        ),
        (
            "provider",
            "context exhausted: the provider rejected the request as exceeding the model's context window",
        ),
        ("manual", "context exhausted: manual"),
        ("Precheck", "context exhausted: Precheck"),
    ] {
        assert_eq!(make_context_exhausted_error(reason).message, expected);
    }
}

#[test]
fn plan_compaction_keeps_system_and_last_two_user_turns_and_summarizes_earlier_turns() {
    let records = vec![
        Arc::new(system("be brief")),
        Arc::new(user("q1")),
        Arc::new(assistant("a1")),
        Arc::new(user("q2")),
        Arc::new(assistant("a2")),
        Arc::new(user("q3")),
    ];
    let CompactionPlan::Summarize(plan) = plan_compaction(&records) else {
        panic!("expected a summarization plan");
    };
    assert_eq!(
        plan.prompt,
        "Summarize this conversation:\nuser: \"q1\"\nassistant: \"a1\""
    );
    let compacted = plan.into_records("condensed");
    let summary_expected = MessageRecord {
        role: MessageRole::User,
        content: MessageContent::Text("Summary of the earlier conversation: condensed".to_owned()),
        tool_calls: Vec::new(),
        tool_call_id: None,
        meta: Some(json!({ "summary": true })),
        output: Vec::new(),
        is_error: false,
    };
    assert_eq!(
        compacted.iter().map(|r| (**r).clone()).collect::<Vec<_>>(),
        vec![
            system("be brief"),
            summary_expected,
            user("q2"),
            assistant("a2"),
            user("q3"),
        ]
    );

    let with_tools = vec![
        Arc::new(user("set safe mode")),
        Arc::new(MessageRecord {
            tool_calls: vec![ToolCallRecord::new(
                "c1",
                "set_config",
                json!({ "mode": "safe" }),
            )],
            ..assistant("")
        }),
        Arc::new(tool_result("c1", "ok")),
        Arc::new(assistant("configured")),
        Arc::new(user("q2")),
        Arc::new(user("q3")),
    ];
    let CompactionPlan::Summarize(tool_plan) = plan_compaction(&with_tools) else {
        panic!("expected a summarization plan for tool-call turn");
    };
    assert_eq!(
        tool_plan.prompt,
        concat!(
            "Summarize this conversation:\n",
            "user: \"set safe mode\"\n",
            "assistant: {\"tool_calls\":[{\"id\":\"c1\",\"name\":\"set_config\",\"arguments\":{\"mode\":\"safe\"}}]}\n",
            "tool: {\"tool_call_id\":\"c1\",\"content\":\"ok\"}\n",
            "assistant: \"configured\"",
        )
    );
}

#[test]
fn plan_compaction_honors_pin_and_discard_hints_and_truncates_long_records_on_char_boundaries() {
    let long = "é".repeat(2_000);
    let records = vec![
        Arc::new(system("rules")),
        with_meta(user("ephemeral"), json!({ "compact": "discard" })),
        with_meta(user("pinned fact"), json!({ "compact": "pin" })),
        Arc::new(user(&long)),
        Arc::new(assistant("a1")),
        Arc::new(user("q2")),
        Arc::new(assistant("a2")),
        Arc::new(user("q3")),
    ];
    let CompactionPlan::Summarize(plan) = plan_compaction(&records) else {
        panic!("expected Summarize");
    };
    assert!(
        !plan.prompt.contains("ephemeral"),
        "discarded records stay out of the summary prompt"
    );
    assert!(
        !plan.prompt.contains("pinned fact"),
        "pinned records stay out of the summary prompt"
    );
    for line in plan.prompt.lines().skip(1) {
        assert!(
            line.chars().count() <= 1_515,
            "each record excerpt is truncated at 1,500 chars: {}",
            line.len()
        );
    }
    let out = plan.into_records("sum");
    assert_eq!(out.len(), 6);
    assert_eq!(out[0].as_ref(), &system("rules"));
    assert_eq!(
        out[1].content,
        MessageContent::Text("Summary of the earlier conversation: sum".to_owned())
    );
    assert_eq!(
        out[2].as_ref(),
        with_meta(user("pinned fact"), json!({ "compact": "pin" })).as_ref()
    );
    assert_eq!(out[3].as_ref(), &user("q2"));
    assert_eq!(out[4].as_ref(), &assistant("a2"));
    assert_eq!(out[5].as_ref(), &user("q3"));
}

#[test]
fn plan_compaction_returns_discard_only_or_unchanged_when_nothing_is_summarizable() {
    let only_two_turns = vec![
        Arc::new(user("q1")),
        Arc::new(assistant("a1")),
        Arc::new(user("q2")),
    ];
    assert_eq!(plan_compaction(&only_two_turns), CompactionPlan::Unchanged);

    let all_pinned = vec![
        with_meta(user("q1"), json!({ "compact": "pin" })),
        with_meta(
            MessageRecord {
                tool_calls: vec![ToolCallRecord::new("c1", "echo", json!({}))],
                ..assistant("")
            },
            json!({ "compact": "pin" }),
        ),
        Arc::new(tool_result("c1", "r1")),
        Arc::new(user("q2")),
        Arc::new(user("q3")),
    ];
    assert_eq!(plan_compaction(&all_pinned), CompactionPlan::Unchanged);

    let discard_only = vec![
        with_meta(user("drop"), json!({ "compact": "discard" })),
        Arc::new(user("q1")),
        Arc::new(user("q2")),
    ];
    assert_eq!(
        plan_compaction(&discard_only),
        CompactionPlan::Rewrite(vec![Arc::new(user("q1")), Arc::new(user("q2"))])
    );

    // 1,000 forty-character user records plus two kept user turns: the
    // complete prompt (prefix and newline separators included) must never
    // exceed `SUMMARY_ROOM_BYTES` (48,000 bytes).
    let mut many: Vec<Arc<MessageRecord>> = (0..1_000)
        .map(|_| Arc::new(user(&"a".repeat(40))))
        .collect();
    many.push(Arc::new(user("q_prev")));
    many.push(Arc::new(user("q_last")));
    let CompactionPlan::Summarize(plan) = plan_compaction(&many) else {
        panic!("expected Summarize");
    };
    assert!(
        plan.prompt.len() <= super::SUMMARY_ROOM_BYTES,
        "summary prompt length {} exceeded {}",
        plan.prompt.len(),
        super::SUMMARY_ROOM_BYTES
    );
}

fn window(tokens: u32) -> NonZeroU32 {
    NonZeroU32::new(tokens).expect("a test window is non-zero")
}

/// The reserve for a `context`-token window whose binding sets `max_tokens`.
fn reserve(context: u32, max_tokens: Option<u32>) -> u32 {
    let info = ModelDescriptor::new(
        ModelId::new("test", "test").expect("valid id"),
        "test",
        window(context),
        None,
    );
    output_reserve(&info, max_tokens.map(window))
}

#[test]
fn precheck_passes_a_request_within_the_window() {
    let messages = vec![Message::user("a short prompt")];
    precheck(&messages, 4096 - reserve(4096, None), None).expect("a small request fits the window");
}

#[test]
fn precheck_overflows_a_request_past_the_window() {
    let messages = vec![Message::user("x".repeat(4096))];
    let reason =
        precheck(&messages, 16, None).expect_err("a huge request cannot fit a tiny window");
    assert_eq!(reason, OverflowReason::Precheck);
}

#[test]
fn precheck_boundary_admits_an_exact_fit() {
    // One message of 396 characters estimates to 396/4 + 4 overhead = 103
    // tokens. A `max_tokens` of 20 reserves 20, so a 123-token window
    // admits it exactly and 122 refuses it.
    let messages = vec![Message::user("x".repeat(396))];
    precheck(&messages, 123 - reserve(123, Some(20)), None)
        .expect("a count plus reserve equal to the window is admitted");
    let reason = precheck(&messages, 122 - reserve(122, Some(20)), None)
        .expect_err("one token under the count plus reserve refuses");
    assert_eq!(reason, OverflowReason::Precheck);
    // With no reserve the boundary is the estimate alone: 103 admits, 102 refuses.
    precheck(&messages, 103, None).expect("an exact-fit estimate is admitted");
    precheck(&messages, 102, None).expect_err("one token under the estimate refuses");
}

#[test]
fn the_default_reserve_moves_the_boundary_by_an_eighth_of_the_window() {
    // A 117-token window reserves 117 / 8 = 14 tokens, so the 103-token
    // estimate plus the reserve fits it exactly; 116 reserves the same 14
    // and falls one short.
    let messages = vec![Message::user("x".repeat(396))];
    precheck(&messages, 117 - reserve(117, None), None)
        .expect("count plus the default reserve equal to the window is admitted");
    let reason = precheck(&messages, 116 - reserve(116, None), None)
        .expect_err("one token under the count plus the default reserve refuses");
    assert_eq!(reason, OverflowReason::Precheck);
}

#[test]
fn output_reserve_estimates_an_eighth_capped_at_8192_or_uses_the_full_explicit_cap() {
    for (context, max_tokens, expected) in [
        (4096, Some(300), 300),
        (4096, Some(2048), 2048),
        (131_072, Some(20_000), 20_000),
        (4096, None, 512),
        (8192, None, 1024),
        (65_535, None, 8191),
        (65_536, None, 8192),
        (131_072, None, 8192),
        (1_000_000, None, 8192),
        (7, None, 0),
        (100, Some(50), 50),
        (100, Some(51), 51),
        (100, Some(99), 99),
    ] {
        assert_eq!(
            reserve(context, max_tokens),
            expected,
            "{context} {max_tokens:?}"
        );
    }
    let small = vec![Message::user("hi")];
    precheck(&small, 100 - reserve(100, Some(99)), None)
        .expect_err("even a short message needs space for framing");
}

/// The request a served round carried: one 396-character user message,
/// estimated at 103 tokens.
fn sent_request() -> Vec<Message> {
    vec![Message::user("x".repeat(396))]
}

/// The reply a served round produced (`reply_chars` characters).
fn reply_of(reply_chars: usize) -> Message {
    Message::assistant("y".repeat(reply_chars))
}

/// The next round's request: the sent message, the reply the model gave
/// (`reply_chars` characters), and a new user message of `tail_chars`.
fn next_request(reply_chars: usize, tail_chars: usize) -> Vec<Message> {
    vec![
        Message::user("x".repeat(396)),
        reply_of(reply_chars),
        Message::user("z".repeat(tail_chars)),
    ]
}

fn usage(prompt: u32, completion: u32, reasoning: Option<u32>) -> TokenUsage {
    TokenUsage::new(prompt, completion, prompt + completion).with_reasoning_tokens(reasoning)
}

/// Whether `messages` fit `context` with no reserve beside `anchor`.
fn admits(messages: &[Message], context: u32, anchor: Option<&UsageAnchor>) -> bool {
    precheck(messages, context, anchor).is_ok()
}

#[test]
fn admission_measures_the_anchor_once() {
    use super::{ANCHOR_CHECKS, ContextAdmission, context_admission};

    let list = crate::MessageList::new(Arc::default());
    list.set_records(vec![
        Arc::new(user(&"x".repeat(2600))),
        Arc::new(assistant("a1")),
        Arc::new(user("q2")),
        Arc::new(assistant("a2")),
        Arc::new(user("q3")),
    ]);
    let messages = list.project().expect("valid history");
    for (tokens, expected) in [
        (850, ContextAdmission::Fit),
        (851, ContextAdmission::Soft),
        (1000, ContextAdmission::Soft),
        (1001, ContextAdmission::Hard),
    ] {
        let anchor = UsageAnchor::new(messages.clone(), &[], &usage(tokens, 0, None));
        ANCHOR_CHECKS.set(0);
        assert_eq!(
            context_admission(&list, &messages, 1000, Some(&anchor)),
            expected
        );
        assert_eq!(ANCHOR_CHECKS.get(), 1);
    }
    list.set_records(vec![Arc::new(user(&"x".repeat(3984)))]);
    let exact = list.project().expect("single turn");
    assert_eq!(
        context_admission(&list, &exact, 1000, None),
        ContextAdmission::Fit
    );
    assert_eq!(
        context_admission(&list, &exact, 999, None),
        ContextAdmission::Hard
    );
}

#[test]
fn the_anchor_counts_the_reported_total_and_not_the_reply_twice() {
    // The provider counted 1000 prompt and 50 completion tokens, so the
    // anchor is 1050 and already covers the 4000-character reply. The
    // 40-character tail adds 10 + 4, so the count is 1064; counting the
    // reply again would add 1004 and refuse the 1064-token window.
    let anchor = UsageAnchor::new(sent_request(), &[reply_of(4000)], &usage(1000, 50, None));
    assert_eq!(anchor.tokens(), 1050);
    let next = next_request(4000, 40);
    assert!(admits(&next, 1064, Some(&anchor)));
    assert!(!admits(&next, 1063, Some(&anchor)));
    assert!(
        !admits(&next, 1064, None),
        "the full estimate of the same request is 1121 tokens"
    );
    assert!(admits(&next, 1121, None));
}

#[test]
fn the_anchor_leaves_the_reserve_on_top_of_its_count() {
    let anchor = UsageAnchor::new(sent_request(), &[reply_of(4000)], &usage(1000, 50, None));
    let next = next_request(4000, 40);
    precheck(&next, 1164 - 100, Some(&anchor))
        .expect("an anchored count plus the reserve equal to the window is admitted");
    let reason = precheck(&next, 1163 - 100, Some(&anchor))
        .expect_err("one token under the anchored count plus the reserve refuses");
    assert_eq!(reason, OverflowReason::Precheck);
}

#[test]
fn cached_input_occupies_context_exactly_once() {
    let cached = usage(1000, 50, None).with_cached_tokens(Some(900));
    let anchor = UsageAnchor::new(sent_request(), &[reply_of(40)], &cached);
    let next = next_request(40, 40);
    assert!(admits(&next, 1064, Some(&anchor)));
    assert!(!admits(&next, 1063, Some(&anchor)));
}

#[test]
fn reported_reasoning_tokens_come_off_the_anchor() {
    // This reply omits reasoning, so 30 of the 50 completion
    // tokens do not count: 1000 + 50 - 30 = 1020, and the count is 1034.
    let anchor = UsageAnchor::new(
        sent_request(),
        &[reply_of(4000)],
        &usage(1000, 50, Some(30)),
    );
    assert_eq!(anchor.tokens(), 1020);
    let next = next_request(4000, 40);
    assert!(admits(&next, 1034, Some(&anchor)));
    assert!(!admits(&next, 1033, Some(&anchor)));
    let more_than_all =
        UsageAnchor::new(sent_request(), &[reply_of(4000)], &usage(5, 5, Some(100)));
    assert_eq!(
        more_than_all.tokens(),
        5,
        "reasoning above completion clamps completion to zero without eroding prompt tokens"
    );
}

#[test]
fn an_anchor_fits_a_request_the_full_estimate_would_refuse() {
    // A provider that counts far fewer tokens than chars/4 lets a long
    // conversation through: the tiny anchor admits where the estimate
    // of 1121 tokens refuses a 200-token window.
    let anchor = UsageAnchor::new(sent_request(), &[reply_of(4000)], &usage(10, 5, None));
    let next = next_request(4000, 40);
    assert!(admits(&next, 200, Some(&anchor)));
    assert!(!admits(&next, 200, None));
}

#[test]
fn a_different_prefix_falls_back_to_the_full_estimate() {
    let anchor = UsageAnchor::new(sent_request(), &[reply_of(4000)], &usage(10, 5, None));
    let matching = next_request(4000, 40);
    assert!(admits(&matching, 200, Some(&anchor)), "the control anchors");

    // A rewritten first message.
    let mut rewritten = next_request(4000, 40);
    rewritten[0] = Message::user("w".repeat(396));
    assert!(!admits(&rewritten, 200, Some(&anchor)));
    // The same text under another role.
    let mut other_role = next_request(4000, 40);
    other_role[0] = Message::assistant("x".repeat(396));
    assert!(!admits(&other_role, 200, Some(&anchor)));
    // A compacted history: a summary replaced the sent message, and the
    // reply still sits at index `n`.
    let mut compacted = next_request(4000, 40);
    compacted[0] = Message::user("summary");
    assert!(!admits(&compacted, 200, Some(&anchor)));
    // A modified or coalesced assistant reply at index `n`.
    let mut modified_reply = next_request(4000, 40);
    modified_reply[1] = Message::assistant(format!("{}\n\nextra", "y".repeat(4000)));
    assert!(!admits(&modified_reply, 200, Some(&anchor)));
    // A merged history: the projection folded the reply into the sent
    // message, so the first message is no longer the one that was sent.
    let merged = vec![
        Message::user(format!("{}{}", "x".repeat(396), "y".repeat(4000))),
        Message::user("z".repeat(40)),
        Message::assistant("a"),
    ];
    assert!(!admits(&merged, 200, Some(&anchor)));
}

#[test]
fn a_request_with_no_reply_after_the_prefix_falls_back_to_the_full_estimate() {
    let anchor = UsageAnchor::new(sent_request(), &[reply_of(4000)], &usage(10, 5, None));
    // Exactly the sent request again: nothing follows the prefix, so
    // message `n` does not exist. Its estimate of 103 tokens is refused by
    // a 100-token window, while the anchor alone (15) would pass.
    assert!(!admits(&sent_request(), 100, Some(&anchor)));
    // Fewer messages than were sent: the anchor covers three messages,
    // the request holds one.
    let longer = UsageAnchor::new(
        next_request(4000, 40),
        &[Message::assistant("ok")],
        &usage(10, 5, None),
    );
    assert!(!admits(&sent_request(), 100, Some(&longer)));
}

#[test]
fn a_message_after_the_prefix_that_is_not_the_assistants_reply_falls_back() {
    let anchor = UsageAnchor::new(sent_request(), &[reply_of(4000)], &usage(10, 5, None));
    let user_after = vec![
        Message::user("x".repeat(396)),
        Message::user("y".repeat(4000)),
        Message::user("z".repeat(40)),
    ];
    assert!(!admits(&user_after, 200, Some(&anchor)));
    let tool_after = vec![
        Message::user("x".repeat(396)),
        Message::tool("call_1", "y".repeat(4000)),
    ];
    assert!(!admits(&tool_after, 200, Some(&anchor)));
}

#[test]
fn precheck_counts_tool_call_arguments_and_part_text() {
    let context = 16;
    // An assistant tool-call turn whose visible text is empty still sends
    // its arguments onto the wire; the estimate must count them.
    let call = ToolCall::from_parts("call_1", "echo", json!({"text":"x".repeat(4096)}))
        .expect("valid call");
    let calls = vec![Message::new(
        MessageRole::Assistant,
        vec![MessageBlock::tool_call(call)],
    )];
    let reason =
        precheck(&calls, context, None).expect_err("tool-call arguments count toward the estimate");
    assert_eq!(reason, OverflowReason::Precheck);
    // A multimodal parts array contributes its text parts.
    let parts = vec![Message::new(
        MessageRole::User,
        vec![
            MessageBlock::text("x".repeat(4096)),
            MessageBlock::text("more"),
        ],
    )];
    let reason = precheck(&parts, context, None).expect_err("part text counts toward the estimate");
    assert_eq!(reason, OverflowReason::Precheck);
}

#[test]
fn usage_requires_the_complete_ordered_reply_including_its_replay_data() {
    let first = Message::assistant("checking");
    let second = Message::new(
        MessageRole::Assistant,
        vec![
            MessageBlock::text("x".repeat(4096)).with_replay(ProviderReplayData {
                provider: "test".into(),
                format: "item.v1".into(),
                payload: json!("private"),
            }),
        ],
    );
    let reply = vec![first, second];
    let anchor = UsageAnchor::new(sent_request(), &reply, &usage(10, 5, None));
    let mut next = sent_request();
    next.push(reply[0].clone());
    assert_eq!(anchor.count(&next), None);
    next.push(reply[1].clone());
    assert_eq!(anchor.count(&next), Some(15));
    next.push(Message::user("more"));
    assert_eq!(anchor.count(&next), Some(20));
    next[2].blocks[0].replay = None;
    assert_eq!(anchor.count(&next), None);
    assert!(!admits(&next, 200, Some(&anchor)));
}
