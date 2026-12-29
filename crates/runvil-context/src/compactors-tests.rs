//! Tests for the context-window precheck, usage anchor, and built-in Rust
//! compaction planner.

use std::num::NonZeroU32;

use super::{
    CHARS_PER_TOKEN, MESSAGE_OVERHEAD_TOKENS, OverflowReason, Plan, UsageAnchor,
    estimate_records_tokens, estimate_tokens, plan_compaction, record_chars,
};
use crate::projection::project_records;
use crate::{
    Authored, ContentPart, Conversation, MessageContent, Projection, Record, SharedItem,
    TokenBudget, output_reserve,
};
use runvil_types::{
    MessageBlock, MessageRole, ModelDescriptor, ModelId, ProviderReplayData, TokenUsage, ToolCall,
};
use serde_json::{Value, json};

#[path = "compactors-tests-prompt.rs"]
mod prompt;

#[path = "compactors-tests-prune.rs"]
mod prune;

fn user(text: &str) -> Record {
    Record::authored(Authored::User(MessageContent::Text(text.to_owned()))).unwrap()
}
fn system(text: &str) -> Record {
    Record::authored(Authored::System(MessageContent::Text(text.to_owned()))).unwrap()
}
fn assistant(text: &str) -> Record {
    Record::authored(Authored::Assistant(MessageContent::Text(text.to_owned()))).unwrap()
}
fn tool_result(id: &str, text: &str) -> Record {
    Record::exact(SharedItem::tool(id, text)).unwrap()
}
fn tool_batch(id: &str, name: &str, args: Value, result: &str) -> Vec<Record> {
    let call = ToolCall::from_parts(id, name, args).unwrap();
    vec![
        Record::exact(SharedItem::new(
            MessageRole::Assistant,
            vec![MessageBlock::tool_call(call)],
        ))
        .unwrap(),
        tool_result(id, result),
    ]
}

fn deployment() -> ModelId {
    ModelId::new("test", "test").unwrap()
}
fn precheck(
    items: &[SharedItem],
    limit: u32,
    anchor: Option<&UsageAnchor>,
) -> Result<(), OverflowReason> {
    Projection::from(items.to_vec()).precheck(
        &deployment(),
        TokenBudget::from_input_limit(Some(limit)),
        anchor,
    )
}
fn projected(records: Vec<Record>) -> Projection {
    let mut history = Conversation::default();
    for record in records {
        history.push(record).unwrap();
    }
    history.project().unwrap()
}

#[test]
fn record_estimate_matches_projected_turns_calls_and_replay() {
    let replay = ProviderReplayData {
        provider: "test".into(),
        format: "item.v1".into(),
        payload: json!({"private": "signature"}),
    };
    let item = SharedItem::new(
        MessageRole::Assistant,
        vec![MessageBlock::text("visible").with_replay(replay.clone())],
    )
    .with_replay(replay);
    for pad in ["", "a", "ab", "abc"] {
        let parts = MessageContent::Parts(vec![
            ContentPart::ImageUrl("ignored image bytes".into()),
            ContentPart::Text("café".into()),
        ]);
        let mut records = vec![
            system(pad),
            system(""),
            system("rules"),
            user(""),
            user("before"),
            user(""),
            user("after"),
            Record::authored(Authored::User(parts)).unwrap(),
            user(""),
            user("last"),
            assistant("stream"),
            assistant("ing"),
        ];
        records.extend(tool_batch(
            "call",
            "read",
            json!({"path":["a","é"]}),
            "done",
        ));
        records.push(Record::output(
            vec![item.clone(), SharedItem::assistant("another item")],
            Vec::new(),
        ));
        let projected = project_records(&records, None).unwrap();
        assert_eq!(
            estimate_records_tokens(&records),
            estimate_tokens(&projected)
        );
    }
}

#[test]
fn record_estimate_falls_back_on_invalid_lists_and_invalid_call_fields() {
    for records in [
        vec![assistant("prefix"), assistant("continued"), system("late")],
        vec![assistant("prefix"), tool_result("a", "orphan")],
    ] {
        assert!(project_records(&records, None).is_err());
        let chars: u64 = records.iter().map(record_chars).sum();
        assert_eq!(
            estimate_records_tokens(&records),
            chars / CHARS_PER_TOKEN + MESSAGE_OVERHEAD_TOKENS * records.len() as u64
        );
    }
    for (id, name, args) in [
        ("a", "read", json!([])),
        (" ", "read", json!({})),
        ("a", " ", json!({})),
    ] {
        assert!(ToolCall::from_parts(id, name, args).is_err());
    }
}

#[test]
fn plan_compaction_keeps_system_and_last_two_user_turns_and_summarizes_earlier_turns() {
    let records = vec![
        system("be brief"),
        user("q1"),
        assistant("a1"),
        user("q2"),
        assistant("a2"),
        user("q3"),
    ];
    let Plan::Summarize(plan) = plan_compaction(&records) else {
        panic!("expected a summarization plan");
    };
    assert_eq!(
        plan.prompt,
        "Summarize this conversation:\nuser: \"q1\"\nassistant: \"a1\""
    );
    let compacted = plan.build_records("condensed");
    let summary_expected = Record::summary("Summary of the earlier conversation: condensed".into());
    assert_eq!(
        compacted,
        vec![
            system("be brief"),
            summary_expected,
            user("q2"),
            assistant("a2"),
            user("q3"),
        ]
    );

    let with_tools = vec![
        user("set safe mode"),
        tool_batch("c1", "set_config", json!({"mode":"safe"}), "ok").remove(0),
        tool_result("c1", "ok"),
        assistant("configured"),
        user("q2"),
        user("q3"),
    ];
    let Plan::Summarize(tool_plan) = plan_compaction(&with_tools) else {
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
fn plan_compaction_truncates_long_records_on_char_boundaries() {
    let long = "é".repeat(2_000);
    let records = vec![
        system("rules"),
        user(&long),
        assistant("a1"),
        user("q2"),
        assistant("a2"),
        user("q3"),
    ];
    let Plan::Summarize(plan) = plan_compaction(&records) else {
        panic!("expected Summarize");
    };
    for line in plan.prompt.lines().skip(1) {
        assert!(
            line.chars().count() <= 1_515,
            "each record excerpt is truncated at 1,500 chars: {}",
            line.len()
        );
    }
    let out = plan.build_records("sum");
    assert_eq!(out.len(), 5);
    assert_eq!(out[0], system("rules"));
    assert_eq!(
        out[1].items()[0].content(),
        "Summary of the earlier conversation: sum"
    );
    assert_eq!(out[2], user("q2"));
    assert_eq!(out[3], assistant("a2"));
    assert_eq!(out[4], user("q3"));
}

#[test]
fn plan_compaction_returns_unchanged_when_nothing_is_summarizable() {
    let only_two_turns = vec![user("q1"), assistant("a1"), user("q2")];
    assert_eq!(plan_compaction(&only_two_turns), Plan::Unchanged);

    // 1,000 forty-character user records plus two kept user turns: the
    // complete prompt (prefix and newline separators included) must never
    // exceed `SUMMARY_ROOM_BYTES` (48,000 bytes).
    let mut many: Vec<Record> = (0..1_000).map(|_| user(&"a".repeat(40))).collect();
    many.push(user("q_prev"));
    many.push(user("q_last"));
    let Plan::Summarize(plan) = plan_compaction(&many) else {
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
    let messages = vec![SharedItem::user("a short prompt")];
    precheck(&messages, 4096 - reserve(4096, None), None).expect("a small request fits the window");
}

#[test]
fn precheck_overflows_a_request_past_the_window() {
    let messages = vec![SharedItem::user("x".repeat(4096))];
    let reason =
        precheck(&messages, 16, None).expect_err("a huge request cannot fit a tiny window");
    assert_eq!(reason, OverflowReason::Precheck);
}

#[test]
fn precheck_boundary_admits_an_exact_fit() {
    // One message of 396 characters estimates to 396/4 + 4 overhead = 103
    // tokens. A `max_tokens` of 20 reserves 20, so a 123-token window
    // admits it exactly and 122 refuses it.
    let messages = vec![SharedItem::user("x".repeat(396))];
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
    let messages = vec![SharedItem::user("x".repeat(396))];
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
    let small = vec![SharedItem::user("hi")];
    precheck(&small, 100 - reserve(100, Some(99)), None)
        .expect_err("even a short message needs space for framing");
}

/// The request a served round carried: one 396-character user message,
/// estimated at 103 tokens.
fn sent_request() -> Vec<SharedItem> {
    vec![SharedItem::user("x".repeat(396))]
}

/// The reply a served round produced (`reply_chars` characters).
fn reply_of(reply_chars: usize) -> SharedItem {
    SharedItem::assistant("y".repeat(reply_chars))
}

/// The next round's request: the sent message, the reply the model gave
/// (`reply_chars` characters), and a new user message of `tail_chars`.
fn next_request(reply_chars: usize, tail_chars: usize) -> Vec<SharedItem> {
    vec![
        SharedItem::user("x".repeat(396)),
        reply_of(reply_chars),
        SharedItem::user("z".repeat(tail_chars)),
    ]
}

fn usage(prompt: u32, completion: u32, reasoning: Option<u32>) -> TokenUsage {
    TokenUsage::new(prompt, completion, prompt + completion).with_reasoning_tokens(reasoning)
}

/// Whether `messages` fit `context` with no reserve beside `anchor`.
fn admits(messages: &[SharedItem], context: u32, anchor: Option<&UsageAnchor>) -> bool {
    precheck(messages, context, anchor).is_ok()
}

#[test]
fn admission_measures_the_anchor_once() {
    use super::{ANCHOR_CHECKS, ContextAdmission};

    let messages = projected(vec![
        user(&"x".repeat(2600)),
        assistant("a1"),
        user("q2"),
        assistant("a2"),
        user("q3"),
    ]);

    for (tokens, expected) in [
        (850, ContextAdmission::Fit),
        (851, ContextAdmission::Soft),
        (1000, ContextAdmission::Soft),
        (1001, ContextAdmission::Hard),
    ] {
        let anchor = UsageAnchor::new(
            &deployment(),
            messages.clone(),
            &[],
            &usage(tokens, 0, None),
        );
        ANCHOR_CHECKS.set(0);
        assert_eq!(
            messages.admission(
                &deployment(),
                TokenBudget::from_input_limit(Some(1000)),
                Some(&anchor)
            ),
            expected
        );
        assert_eq!(ANCHOR_CHECKS.get(), 1);
    }
    let exact = projected(vec![user(&"x".repeat(3984))]);
    assert_eq!(
        exact.admission(
            &deployment(),
            TokenBudget::from_input_limit(Some(1000)),
            None
        ),
        ContextAdmission::Fit
    );
    assert_eq!(
        exact.admission(
            &deployment(),
            TokenBudget::from_input_limit(Some(999)),
            None
        ),
        ContextAdmission::Hard
    );
}

#[test]
fn the_anchor_counts_the_reported_total_and_not_the_reply_twice() {
    // The provider counted 1000 prompt and 50 completion tokens, so the
    // anchor is 1050 and already covers the 4000-character reply. The
    // 40-character tail adds 10 + 4, so the count is 1064; counting the
    // reply again would add 1004 and refuse the 1064-token window.
    let anchor = UsageAnchor::new(
        &deployment(),
        sent_request().into(),
        &[reply_of(4000)],
        &usage(1000, 50, None),
    );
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
    let anchor = UsageAnchor::new(
        &deployment(),
        sent_request().into(),
        &[reply_of(4000)],
        &usage(1000, 50, None),
    );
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
    let anchor = UsageAnchor::new(
        &deployment(),
        sent_request().into(),
        &[reply_of(40)],
        &cached,
    );
    let next = next_request(40, 40);
    assert!(admits(&next, 1064, Some(&anchor)));
    assert!(!admits(&next, 1063, Some(&anchor)));
}

#[test]
fn reported_reasoning_tokens_come_off_the_anchor() {
    // This reply omits reasoning, so 30 of the 50 completion
    // tokens do not count: 1000 + 50 - 30 = 1020, and the count is 1034.
    let anchor = UsageAnchor::new(
        &deployment(),
        sent_request().into(),
        &[reply_of(4000)],
        &usage(1000, 50, Some(30)),
    );
    assert_eq!(anchor.tokens(), 1020);
    let next = next_request(4000, 40);
    assert!(admits(&next, 1034, Some(&anchor)));
    assert!(!admits(&next, 1033, Some(&anchor)));
    let more_than_all = UsageAnchor::new(
        &deployment(),
        sent_request().into(),
        &[reply_of(4000)],
        &usage(5, 5, Some(100)),
    );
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
    let anchor = UsageAnchor::new(
        &deployment(),
        sent_request().into(),
        &[reply_of(4000)],
        &usage(10, 5, None),
    );
    let next = next_request(4000, 40);
    assert!(admits(&next, 200, Some(&anchor)));
    assert!(!admits(&next, 200, None));
}

#[test]
fn a_different_prefix_falls_back_to_the_full_estimate() {
    let anchor = UsageAnchor::new(
        &deployment(),
        sent_request().into(),
        &[reply_of(4000)],
        &usage(10, 5, None),
    );
    let matching = next_request(4000, 40);
    assert!(admits(&matching, 200, Some(&anchor)), "the control anchors");

    // A rewritten first message.
    let mut rewritten = next_request(4000, 40);
    rewritten[0] = SharedItem::user("w".repeat(396));
    assert!(!admits(&rewritten, 200, Some(&anchor)));
    // The same text under another role.
    let mut other_role = next_request(4000, 40);
    other_role[0] = SharedItem::assistant("x".repeat(396));
    assert!(!admits(&other_role, 200, Some(&anchor)));
    // A compacted history: a summary replaced the sent message, and the
    // reply still sits at index `n`.
    let mut compacted = next_request(4000, 40);
    compacted[0] = SharedItem::user("summary");
    assert!(!admits(&compacted, 200, Some(&anchor)));
    // A modified or coalesced assistant reply at index `n`.
    let mut modified_reply = next_request(4000, 40);
    modified_reply[1] = SharedItem::assistant(format!("{}\n\nextra", "y".repeat(4000)));
    assert!(!admits(&modified_reply, 200, Some(&anchor)));
    // A merged history: the projection folded the reply into the sent
    // message, so the first message is no longer the one that was sent.
    let merged = vec![
        SharedItem::user(format!("{}{}", "x".repeat(396), "y".repeat(4000))),
        SharedItem::user("z".repeat(40)),
        SharedItem::assistant("a"),
    ];
    assert!(!admits(&merged, 200, Some(&anchor)));
}

#[test]
fn a_request_with_no_reply_after_the_prefix_falls_back_to_the_full_estimate() {
    let anchor = UsageAnchor::new(
        &deployment(),
        sent_request().into(),
        &[reply_of(4000)],
        &usage(10, 5, None),
    );
    // Exactly the sent request again: nothing follows the prefix, so
    // message `n` does not exist. Its estimate of 103 tokens is refused by
    // a 100-token window, while the anchor alone (15) would pass.
    assert!(!admits(&sent_request(), 100, Some(&anchor)));
    // Fewer messages than were sent: the anchor covers three messages,
    // the request holds one.
    let longer = UsageAnchor::new(
        &deployment(),
        next_request(4000, 40).into(),
        &[SharedItem::assistant("ok")],
        &usage(10, 5, None),
    );
    assert!(!admits(&sent_request(), 100, Some(&longer)));
}

#[test]
fn a_message_after_the_prefix_that_is_not_the_assistants_reply_falls_back() {
    let anchor = UsageAnchor::new(
        &deployment(),
        sent_request().into(),
        &[reply_of(4000)],
        &usage(10, 5, None),
    );
    let user_after = vec![
        SharedItem::user("x".repeat(396)),
        SharedItem::user("y".repeat(4000)),
        SharedItem::user("z".repeat(40)),
    ];
    assert!(!admits(&user_after, 200, Some(&anchor)));
    let tool_after = vec![
        SharedItem::user("x".repeat(396)),
        SharedItem::tool("call_1", "y".repeat(4000)),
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
    let calls = vec![SharedItem::new(
        MessageRole::Assistant,
        vec![MessageBlock::tool_call(call)],
    )];
    let reason =
        precheck(&calls, context, None).expect_err("tool-call arguments count toward the estimate");
    assert_eq!(reason, OverflowReason::Precheck);
    // A multimodal parts array contributes its text parts.
    let parts = vec![SharedItem::new(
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
    let first = SharedItem::assistant("checking");
    let second = SharedItem::new(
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
    let anchor = UsageAnchor::new(
        &deployment(),
        sent_request().into(),
        &reply,
        &usage(10, 5, None),
    );
    let mut next = sent_request();
    next.push(reply[0].clone());
    assert_eq!(anchor.count(&deployment(), &next), None);
    next.push(reply[1].clone());
    assert_eq!(anchor.count(&deployment(), &next), Some(15));
    next.push(SharedItem::user("more"));
    assert_eq!(anchor.count(&deployment(), &next), Some(20));
    next[2] = SharedItem::assistant("x".repeat(4096));
    assert_eq!(anchor.count(&deployment(), &next), None);
    assert!(!admits(&next, 200, Some(&anchor)));
}
