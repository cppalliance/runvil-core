//! Tests for `binding_output_reserve`, `CompactionBudget`, `WindowTier`,
//! deterministic pruning (`prune_discard`, `elide_completed_tool_args`,
//! `clip_old_tool_outputs`), stepped `CompactionPlan::Rewrite`, and
//! `near_limit`.

use std::sync::Arc;

use runvil_types::{ModelBinding, ModelBindingOptions, ModelId};
use serde_json::json;

use super::super::{
    CLIP_OUTPUT_HEAD_BYTES, CLIP_OUTPUT_MIN_BYTES, CLIP_OUTPUT_TAIL_BYTES, CompactionBudget,
    CompactionPlan, ELIDE_ARG_MIN_BYTES, WindowTier, binding_output_reserve, clip_old_tool_outputs,
    elide_completed_tool_args, flatten_units, group_units, near_limit, plan_compaction_with_budget,
};
use super::{tool_batch, window, with_meta};
use crate::projection::project_messages;
use crate::protocol::MessageContent;
use crate::tests::{assistant, system, user};

#[test]
fn discarding_borrows_original_units_and_preserves_regrouping() {
    use super::super::prune::{prune_discard, pruned_units};
    let mut retained = tool_batch("a", "read", json!({}), "kept");
    Arc::make_mut(&mut retained[0]).meta = Some(json!({"compact":"discard"}));
    Arc::make_mut(&mut retained[1]).meta = Some(json!({"compact":"pin"}));
    let mut removed = tool_batch("b", "read", json!({}), "gone");
    Arc::make_mut(&mut removed[1]).meta = Some(json!({"compact":"discard"}));
    let mut records = retained;
    records.extend(removed);
    records.push(with_meta(user("separator"), json!({"compact":"discard"})));
    records.push(Arc::new(crate::tests::tool_result("orphan", "trailing")));
    let (units, changed) = pruned_units(&records);
    assert!(changed);
    assert_eq!(units.len(), 1);
    assert!(units[0].is_tool_batch());
    assert_eq!(units[0].records().len(), 3);
    for (i, record) in records.iter().enumerate() {
        let kept = matches!(i, 0 | 1 | 5);
        assert_eq!(Arc::strong_count(record), 1 + usize::from(kept));
    }
    let flat = prune_discard(&records);
    assert_eq!(units, group_units(&flat));
    for (record, index) in flat.iter().zip([0, 1, 5]) {
        assert!(Arc::ptr_eq(record, &records[index]));
    }
    assert!(!pruned_units(&flat).1);
}

#[test]
fn only_estimated_reserves_are_clamped() {
    for (context, cap, max_output, expected) in [
        (4_096, None, None, 512),
        (200_000, None, None, 8_192),
        (128_000, None, Some(4_096), 4_096),
        (200_000, None, Some(64_000), 20_000),
        (200_000, Some(128_000), Some(128_000), 128_000),
        (128_000, Some(2_048), Some(16_000), 2_048),
        (8_192, None, Some(8_192), 4_096),
    ] {
        let binding = ModelBinding::new(
            "default",
            "test",
            ModelId::new("test", "test").expect("valid id"),
            ModelBindingOptions::new().with_max_tokens(cap.map(window)),
            window(context),
        )
        .with_max_output(max_output.map(window));
        assert_eq!(binding_output_reserve(&binding), expected);
        assert_eq!(
            CompactionBudget::from_binding(Some(&binding)).usable_input(),
            Some(u64::from(context - expected))
        );
    }
}

#[test]
fn compaction_budget_classifies_small_and_large_window_tiers() {
    let small_binding = ModelBinding::new(
        "small",
        "16k local model",
        ModelId::new("test", "qwen3-16k").expect("valid id"),
        ModelBindingOptions::new(),
        window(16_384),
    )
    .with_max_output(window(4_096));
    let small = CompactionBudget::from_binding(Some(&small_binding));
    assert_eq!(small.tier(), WindowTier::Small);
    assert_eq!(small.keep_recent_batches(), 2);
    assert_eq!(small.usable_input(), Some(16_384 - 4_096));

    let boundary = CompactionBudget::new(Some(32_768));
    assert_eq!(boundary.tier(), WindowTier::Small);

    let large = CompactionBudget::new(Some(32_769));
    assert_eq!(large.tier(), WindowTier::Large);
    assert_eq!(large.keep_recent_batches(), 5);

    let unbounded = CompactionBudget::default();
    assert_eq!(unbounded.tier(), WindowTier::Large);
    assert_eq!(unbounded.usable_input(), None);
}

#[test]
fn elide_completed_tool_args_replaces_large_leaves_and_preserves_path_keys_and_recent_batches() {
    let large_body = "a".repeat(ELIDE_ARG_MIN_BYTES + 200);
    let mut records = Vec::new();
    records.extend(tool_batch(
        "c1",
        "store_write",
        json!({
            "path": "src/main.rs",
            "contents": large_body,
            "nested": { "file_path": "keep.rs", "blob": large_body }
        }),
        "written",
    ));
    records.extend(tool_batch(
        "c2",
        "store_write",
        json!({ "path": "src/lib.rs", "contents": large_body }),
        "written",
    ));
    records.extend(tool_batch(
        "c3",
        "store_write",
        json!({ "path": "src/recent.rs", "contents": large_body }),
        "written",
    ));

    let mut elided = group_units(&records);
    let changed = elide_completed_tool_args(&mut elided, 2);
    assert!(
        changed,
        "the oldest batch beyond keep_recent_batches = 2 is elided"
    );
    let flat = flatten_units(elided);
    let first_args = &flat[0].tool_calls[0].arguments;
    assert_eq!(first_args["path"], "src/main.rs");
    assert_eq!(
        first_args["contents"],
        format!("[elided {} bytes]", large_body.len())
    );
    assert_eq!(first_args["nested"]["file_path"], "keep.rs");
    assert_eq!(
        first_args["nested"]["blob"],
        format!("[elided {} bytes]", large_body.len())
    );
    // Batches 2 and 3 (the newest 2 batches) remain untouched.
    assert_eq!(flat[2].tool_calls[0].arguments["contents"], large_body);
    assert_eq!(flat[4].tool_calls[0].arguments["contents"], large_body);
}

#[test]
fn elision_keeps_protected_subtrees_and_checks_nested_values_by_byte_length() {
    let large = "é".repeat(ELIDE_ARG_MIN_BYTES / 2);
    let short = &large[2..];
    let kept = json!({ "path": [{"payload": large}], "nested": [short] });
    let records = tool_batch("a", "read", kept.clone(), "done");
    let mut same = group_units(&records);
    let changed = elide_completed_tool_args(&mut same, 0);
    assert!(!changed);
    assert!(Arc::ptr_eq(&flatten_units(same)[0], &records[0]));

    let args = json!({ "kept": kept, "other": [0, { "blob": large }] });
    let records = tool_batch("b", "read", args.clone(), "done");
    let mut edited = group_units(&records);
    let changed = elide_completed_tool_args(&mut edited, 0);
    assert!(changed);
    let flat = flatten_units(edited);
    let actual = &flat[0].tool_calls[0].arguments;
    assert_eq!(actual["kept"], kept);
    assert_eq!(
        actual["other"],
        json!([0, { "blob": "[elided 1024 bytes]" }])
    );
    assert_eq!(records[0].tool_calls[0].arguments, args);
}

#[test]
fn elided_calls_update_client_blocks_across_messages_without_changing_provider_calls() {
    use runvil_types::{Message, MessageBlock, ToolCall, ToolExecutor};
    let a = json!({"blob": "a".repeat(1_024)});
    let b = json!({"blob": "b".repeat(2_048)});
    let mut records = tool_batch("a", "read", a.clone(), "done");
    let first = ToolCall::from_parts("a", "read", a).expect("first");
    let second = ToolCall::from_parts("b", "read", b).expect("second");
    let mut provider = first.clone();
    provider.executor = ToolExecutor::Provider;
    provider.id = "remote".into();
    let mut messages = vec![
        Message::assistant("explanation"),
        Message::assistant("more"),
    ];
    messages[0].blocks.push(MessageBlock::tool_call(first));
    messages[0].blocks.push(MessageBlock::tool_call(provider));
    messages[1]
        .blocks
        .push(MessageBlock::tool_call(second.clone()));
    let source = Arc::make_mut(&mut records[0]);
    source.tool_calls.push((&second).into());
    source.output = messages.clone();
    let mut edited = group_units(&records);
    let changed = elide_completed_tool_args(&mut edited, 0);
    assert!(changed);
    let flat = flatten_units(edited);
    assert_eq!(records[0].output, messages);
    for (i, bytes) in [1_024, 2_048].into_iter().enumerate() {
        let mut expected = if i == 0 {
            ToolCall::from_parts("a", "read", json!({})).expect("first")
        } else {
            second.clone()
        };
        expected
            .arguments
            .insert("blob".into(), json!(format!("[elided {bytes} bytes]")));
        messages[i].blocks[1] = MessageBlock::tool_call(expected.clone());
        assert_eq!(flat[0].tool_calls[i], (&expected).into());
    }
    assert_eq!(flat[0].output, messages);
}

#[test]
fn trimming_reuses_the_batch_slices_and_applies_all_changes_before_the_recent_tail() {
    let long = "z".repeat(CLIP_OUTPUT_MIN_BYTES + 1);
    let mut records = Vec::new();
    for id in ["a", "b", "c"] {
        records.extend(tool_batch(id, "read", json!({"blob": long}), &long));
    }
    let mut units = group_units(&records);
    let storage = units
        .iter()
        .map(|u| u.records().as_ptr())
        .collect::<Vec<_>>();
    assert!(elide_completed_tool_args(&mut units, 1));
    assert!(clip_old_tool_outputs(&mut units, 1));
    for (index, unit) in units.iter().enumerate() {
        assert_eq!(unit.records().as_ptr(), storage[index]);
        for (offset, record) in unit.records().iter().enumerate() {
            assert_eq!(
                Arc::ptr_eq(record, &records[2 * index + offset]),
                index == 2
            );
        }
    }
    assert!(!elide_completed_tool_args(&mut units, 1));
    assert!(!clip_old_tool_outputs(&mut units, 1));
}

#[test]
fn signed_output_and_its_results_compact_as_one_unit() {
    use runvil_types::{InferenceResponse, Message, MessageBlock, MessageRole, ToolCall};
    let turn: InferenceResponse = serde_json::from_str(include_str!(
        "../../../crates/runvil-types/tests/fixtures/signed-turn.json"
    ))
    .expect("signed turn");
    let args = json!({"body":"x".repeat(ELIDE_ARG_MIN_BYTES + 1)});
    let call = ToolCall::from_parts("toolu_7", "read_file", args.clone()).expect("valid call");
    let mut signed = turn.output()[0].clone();
    signed.blocks[2] = MessageBlock::tool_call(call);
    let result = "y".repeat(CLIP_OUTPUT_MIN_BYTES + 500);
    let mut records = tool_batch("toolu_7", "read_file", args, &result);
    let assistant = Arc::make_mut(&mut records[0]);
    assistant.output = vec![signed.clone(), Message::assistant("also")];
    assistant.content = MessageContent::Text("I'll check VERSION.also".into());
    let mut elided = group_units(&records);
    let changed = elide_completed_tool_args(&mut elided, 0);
    assert!(!changed);
    let changed = clip_old_tool_outputs(&mut elided, 0);
    assert!(!changed);
    let kept = project_messages(&flatten_units(elided)).expect("whole exchange");
    assert_eq!(
        kept,
        [
            signed,
            Message::assistant("also"),
            Message::tool("toolu_7", result)
        ]
    );
    assert_eq!(kept[0].role, MessageRole::Assistant);
    Arc::make_mut(&mut records[1]).meta = Some(json!({"compact":"discard"}));
    assert!(super::super::prune_discard(&records).is_empty());
}

#[test]
fn clipping_preserves_the_result_envelope_and_counts_whole_utf8_bytes() {
    let text = "€".repeat(1_000);
    let mut records = tool_batch("c1", "read", json!({}), &text);
    let result = Arc::make_mut(&mut records[1]);
    result.is_error = true;
    result.meta = Some(json!({"source": "remote"}));
    let mut expected = result.clone();
    expected.content = MessageContent::Text(format!(
        "{}\n...[truncated 1803 bytes]...\n{}",
        "€".repeat(266),
        "€".repeat(133)
    ));
    let mut clipped = group_units(&records);
    let changed = clip_old_tool_outputs(&mut clipped, 0);
    assert!(changed);
    let flat = flatten_units(clipped);
    assert!(Arc::ptr_eq(&flat[0], &records[0]));
    assert_eq!(*flat[1], expected);
    assert_eq!(records[1].content, MessageContent::Text(text));
}

#[test]
fn clip_old_tool_outputs_clips_on_utf8_boundaries_and_respects_pin_hints() {
    let multibyte = "é".repeat(CLIP_OUTPUT_MIN_BYTES);
    let mut records = Vec::new();
    records.extend(tool_batch("c1", "read", json!({}), &multibyte));
    let mut pinned = tool_batch("c2", "read", json!({}), &multibyte);
    pinned[1] = with_meta((*pinned[1]).clone(), json!({ "compact": "pin" }));
    records.extend(pinned);
    records.extend(tool_batch("c3", "read", json!({}), &multibyte));

    let mut clipped = group_units(&records);
    let changed = clip_old_tool_outputs(&mut clipped, 1);
    assert!(changed);
    let flat = flatten_units(clipped);
    let MessageContent::Text(first_out) = &flat[1].content else {
        panic!("expected text tool output");
    };
    assert!(
        first_out.contains("...[truncated "),
        "batch 1 tool output was clipped: {first_out}"
    );
    assert!(
        first_out.len() < CLIP_OUTPUT_HEAD_BYTES + CLIP_OUTPUT_TAIL_BYTES + 64,
        "clipped length is bounded: {}",
        first_out.len()
    );
    // Batch 2 has a pinned tool result so it stays intact.
    assert_eq!(flat[3].content, MessageContent::Text(multibyte.clone()));
    // Batch 3 is within keep_recent_batches = 1 so it stays intact.
    assert_eq!(flat[5].content, MessageContent::Text(multibyte));
}

#[test]
fn stepped_deterministic_ladder_returns_rewrite_and_skips_infer_when_pruning_fits_target() {
    // On a 4,096-token window with reserve 512 (usable = 3,584, 75% target = 2,688),
    // an older tool batch holding a 10,000-byte tool output (~2,500 tokens) plus
    // two recent short batches overflows or nears the limit; clipping the old tool
    // output drops the total well below 2,688 tokens and returns `Rewrite` without `infer`.
    let budget = CompactionBudget::new(Some(3_584));
    let mut records = vec![Arc::new(system("rules")), Arc::new(user("q1"))];
    records.extend(tool_batch("c1", "read", json!({}), &"x".repeat(10_000)));
    records.push(Arc::new(assistant("a1")));
    records.push(Arc::new(user("q2")));
    records.extend(tool_batch("c2", "read", json!({}), "short2"));
    records.extend(tool_batch("c3", "read", json!({}), "short3"));
    records.push(Arc::new(assistant("a2")));
    records.push(Arc::new(user("q3")));

    let plan = plan_compaction_with_budget(&records, budget);
    let CompactionPlan::Rewrite(rewritten) = plan else {
        panic!("expected deterministic Rewrite without infer, got {plan:?}");
    };
    assert_eq!(rewritten.len(), records.len());
    let MessageContent::Text(clipped) = &rewritten[3].content else {
        panic!("expected text");
    };
    assert!(clipped.contains("...[truncated "));
}

#[test]
fn near_limit_triggers_above_85_percent_only_when_compactable_work_exists() {
    let limit = 3_584;
    // Usable = 3,584 tokens; 85% = 3,046 tokens.
    // Case 1: A single uncompactable prompt at ~3,200 tokens (~89% of usable) -> false.
    let single_turn = vec![Arc::new(user(&"x".repeat(12_800)))];
    let projected_single = project_messages(&single_turn).expect("projects");
    let list = crate::MessageList::new(Arc::default());
    list.set_records(single_turn);
    assert!(
        !near_limit(&list, &projected_single, limit, None),
        "an uncompactable single turn between 85% and 100% must not trigger near_limit"
    );

    // Case 2: Three user turns where turn 1 holds ~2,400 tokens and turn 3 brings total to ~3,200 tokens -> true.
    let multi_turn = vec![
        Arc::new(user(&"x".repeat(9_600))),
        Arc::new(assistant("a1")),
        Arc::new(user("q2")),
        Arc::new(assistant("a2")),
        Arc::new(user(&"y".repeat(3_200))),
    ];
    let projected_multi = project_messages(&multi_turn).expect("projects");
    list.set_records(multi_turn);
    assert!(
        near_limit(&list, &projected_multi, limit, None),
        "a multi-turn conversation above 85% with >= 512 summarizable tokens triggers near_limit"
    );
}
