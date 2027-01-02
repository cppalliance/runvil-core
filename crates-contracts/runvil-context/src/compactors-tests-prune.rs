//! Token budgets, deterministic pruning and the proactive admission gate.

use runvil_types::{ModelBinding, ModelBindingOptions, ModelId, ModelRole, ModelTarget};
use serde_json::json;

use super::super::{
    CLIP_OUTPUT_HEAD_BYTES, CLIP_OUTPUT_MIN_BYTES, CLIP_OUTPUT_TAIL_BYTES, ELIDE_ARG_MIN_BYTES,
    Plan, TokenBudget, WindowTier, clip_old_tool_outputs, elide_completed_tool_args, flatten_units,
    group_units, plan_compaction_with_budget,
};
use super::{assistant, deployment, projected, system, tool_batch, user, window};
use crate::projection::project_records;
use crate::{ContextAdmission, Record, SharedItem};

fn budget(binding: &ModelBinding) -> TokenBudget {
    TokenBudget::new(&binding.render_info(), binding.invocation().max_tokens)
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
            ModelTarget::role(ModelRole::default_role()),
            "test",
            ModelId::new("test", "test").expect("valid id"),
            ModelBindingOptions::new().with_max_tokens(cap.map(window)),
            window(context),
        )
        .with_max_output(max_output.map(window));
        assert_eq!(budget(&binding).output_reserve(), expected);
        assert_eq!(
            budget(&binding).usable_input(),
            Some(u64::from(context - expected))
        );
    }
}

#[test]
fn compaction_budget_classifies_small_and_large_window_tiers() {
    let small_binding = ModelBinding::new(
        ModelTarget::role(ModelRole::new("small").expect("valid role")),
        "16k local model",
        ModelId::new("test", "qwen3-16k").expect("valid id"),
        ModelBindingOptions::new(),
        window(16_384),
    )
    .with_max_output(window(4_096));
    let small = budget(&small_binding);
    assert_eq!(small.tier(), WindowTier::Small);
    assert_eq!(small.keep_recent_batches(), 2);
    assert_eq!(small.usable_input(), Some(16_384 - 4_096));

    let boundary = TokenBudget::from_input_limit(Some(32_768));
    assert_eq!(boundary.tier(), WindowTier::Small);

    let large = TokenBudget::from_input_limit(Some(32_769));
    assert_eq!(large.tier(), WindowTier::Large);
    assert_eq!(large.keep_recent_batches(), 5);

    let unbounded = TokenBudget::from_input_limit(None);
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
    let first_args = &flat[0].local_calls().next().unwrap().1.arguments;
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
    assert_eq!(
        flat[2].local_calls().next().unwrap().1.arguments["contents"],
        large_body
    );
    assert_eq!(
        flat[4].local_calls().next().unwrap().1.arguments["contents"],
        large_body
    );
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
    assert!(std::ptr::eq(
        &raw const *flatten_units(same)[0].items()[0],
        &raw const *records[0].items()[0]
    ));

    let args = json!({ "kept": kept, "other": [0, { "blob": large }] });
    let records = tool_batch("b", "read", args.clone(), "done");
    let mut edited = group_units(&records);
    let changed = elide_completed_tool_args(&mut edited, 0);
    assert!(changed);
    let flat = flatten_units(edited);
    let actual = &flat[0].local_calls().next().unwrap().1.arguments;
    assert_eq!(actual["kept"], kept);
    assert_eq!(
        actual["other"],
        json!([0, { "blob": "[elided 1024 bytes]" }])
    );
    assert_eq!(
        &records[0].local_calls().next().unwrap().1.arguments,
        args.as_object().unwrap()
    );
}

#[test]
fn elided_calls_update_client_blocks_across_messages_without_changing_provider_calls() {
    use runvil_types::{MessageBlock, MessageRole, ToolCall, ToolExecutor};
    let a = json!({"blob": "a".repeat(1_024)});
    let b = json!({"blob": "b".repeat(2_048)});
    let mut records = tool_batch("a", "read", a.clone(), "done");
    let first = ToolCall::from_parts("a", "read", a).expect("first");
    let second = ToolCall::from_parts("b", "read", b).expect("second");
    let mut provider = first.clone();
    provider.executor = ToolExecutor::Provider;
    provider.id = "remote".into();
    let messages = vec![
        SharedItem::new(
            MessageRole::Assistant,
            vec![
                MessageBlock::text("explanation"),
                MessageBlock::tool_call(first),
                MessageBlock::tool_call(provider.clone()),
            ],
        ),
        SharedItem::new(
            MessageRole::Assistant,
            vec![MessageBlock::text("more"), MessageBlock::tool_call(second)],
        ),
        SharedItem::assistant("kept"),
    ];
    records[0] = Record::output(messages.clone(), Vec::new());
    records.push(super::tool_result("b", "done"));
    let mut edited = group_units(&records);
    let changed = elide_completed_tool_args(&mut edited, 0);
    assert!(changed);
    let flat = flatten_units(edited);
    assert_eq!(records[0].items(), messages);
    for (i, bytes) in [1_024, 2_048].into_iter().enumerate() {
        let (_, call) = flat[0].local_calls().nth(i).unwrap();
        assert_eq!(call.arguments["blob"], format!("[elided {bytes} bytes]"));
    }
    assert_eq!(flat[0].items()[0].tool_calls().nth(1), Some(&provider));
    for i in [0, 2] {
        assert!(std::sync::Arc::ptr_eq(
            &flat[0].items()[0].blocks[i],
            &messages[0].blocks[i]
        ));
    }
    assert!(std::ptr::eq(
        &raw const *flat[0].items()[2],
        &raw const *messages[2]
    ));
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
                std::ptr::eq(
                    &raw const *record.items()[0],
                    &raw const *records[2 * index + offset].items()[0]
                ),
                index == 2
            );
        }
    }
    assert!(!elide_completed_tool_args(&mut units, 1));
    assert!(!clip_old_tool_outputs(&mut units, 1));
}

#[test]
fn signed_output_and_its_results_compact_as_one_unit() {
    use crate::InferenceResponse;
    use runvil_types::{MessageBlock, MessageRole, ToolCall};
    let turn: InferenceResponse = serde_json::from_str(include_str!(
        "../../../crates/runvil-types/tests/fixtures/signed-turn.json"
    ))
    .expect("signed turn");
    let args = json!({"body":"x".repeat(ELIDE_ARG_MIN_BYTES + 1)});
    let call = ToolCall::from_parts("toolu_7", "read_file", args.clone()).expect("valid call");
    let item = &turn.output()[0];
    let mut blocks = item.blocks.clone();
    blocks[2] = MessageBlock::tool_call(call).into();
    let signed = SharedItem::from_blocks(item.role, blocks).with_replay(item.replay.clone());
    let result = "y".repeat(CLIP_OUTPUT_MIN_BYTES + 500);
    let mut records = tool_batch("toolu_7", "read_file", args, &result);
    records[0] = Record::output(
        vec![signed.clone(), SharedItem::assistant("also")],
        Vec::new(),
    );
    let mut elided = group_units(&records);
    let changed = elide_completed_tool_args(&mut elided, 0);
    assert!(!changed);
    let changed = clip_old_tool_outputs(&mut elided, 0);
    assert!(!changed);
    let kept = project_records(&flatten_units(elided), None).expect("whole exchange");
    assert_eq!(
        kept,
        [
            signed,
            SharedItem::assistant("also"),
            SharedItem::tool("toolu_7", result)
        ]
    );
    assert_eq!(kept[0].role, MessageRole::Assistant);
}

#[test]
fn a_signed_exact_item_protects_following_calls_in_the_same_turn() {
    use runvil_types::ProviderReplayData;
    let signed = SharedItem::assistant("checking").with_replay(ProviderReplayData {
        provider: "test".into(),
        format: "signature".into(),
        payload: json!("private"),
    });
    let mut records = vec![Record::exact(signed).unwrap()];
    records.extend(tool_batch(
        "one",
        "read",
        json!({"contents": "x".repeat(ELIDE_ARG_MIN_BYTES)}),
        &"y".repeat(CLIP_OUTPUT_MIN_BYTES + 1),
    ));
    let mut units = group_units(&records);
    assert_eq!(units.len(), 1);
    assert!(!elide_completed_tool_args(&mut units, 0));
    assert!(!clip_old_tool_outputs(&mut units, 0));
    assert_eq!(flatten_units(units), records);
}

#[test]
fn clipping_preserves_the_result_envelope_and_counts_whole_utf8_bytes() {
    let text = "€".repeat(1_000);
    let mut records = tool_batch("c1", "read", json!({}), &text);
    let mut result = records[1].result().unwrap().clone();
    result.is_error = true;
    records[1] = Record::exact(SharedItem::tool_reply(result)).unwrap();
    let expected = format!(
        "{}\n...[truncated 1803 bytes]...\n{}",
        "€".repeat(266),
        "€".repeat(133)
    );
    let mut clipped = group_units(&records);
    let changed = clip_old_tool_outputs(&mut clipped, 0);
    assert!(changed);
    let flat = flatten_units(clipped);
    assert!(std::ptr::eq(
        &raw const *flat[0].items()[0],
        &raw const *records[0].items()[0]
    ));
    assert_eq!(flat[1].items()[0].content(), expected);
    assert!(flat[1].result().unwrap().is_error);
    assert_eq!(records[1].items()[0].content(), text);
}

#[test]
fn clip_old_tool_outputs_clips_on_utf8_boundaries_and_keeps_recent_batches() {
    let multibyte = "é".repeat(CLIP_OUTPUT_MIN_BYTES);
    let mut records = Vec::new();
    records.extend(tool_batch("c1", "read", json!({}), &multibyte));
    records.extend(tool_batch("c3", "read", json!({}), &multibyte));

    let mut clipped = group_units(&records);
    let changed = clip_old_tool_outputs(&mut clipped, 1);
    assert!(changed);
    let flat = flatten_units(clipped);
    let first_out = flat[1].items()[0].content();
    assert!(
        first_out.contains("...[truncated "),
        "batch 1 tool output was clipped: {first_out}"
    );
    assert!(
        first_out.len() < CLIP_OUTPUT_HEAD_BYTES + CLIP_OUTPUT_TAIL_BYTES + 64,
        "clipped length is bounded: {}",
        first_out.len()
    );
    assert_eq!(flat[3].items()[0].content(), multibyte);
}

#[test]
fn stepped_deterministic_ladder_returns_rewrite_and_skips_infer_when_pruning_fits_target() {
    // On a 4,096-token window with reserve 512 (usable = 3,584, 75% target = 2,688),
    // an older tool batch holding a 10,000-byte tool output (~2,500 tokens) plus
    // two recent short batches overflows or nears the limit; clipping the old tool
    // output drops the total well below 2,688 tokens and returns `Rewrite` without `infer`.
    let budget = TokenBudget::from_input_limit(Some(3_584));
    let mut records = vec![system("rules"), user("q1")];
    records.extend(tool_batch("c1", "read", json!({}), &"x".repeat(10_000)));
    records.push(assistant("a1"));
    records.push(user("q2"));
    records.extend(tool_batch("c2", "read", json!({}), "short2"));
    records.extend(tool_batch("c3", "read", json!({}), "short3"));
    records.push(assistant("a2"));
    records.push(user("q3"));

    let plan = plan_compaction_with_budget(&records, budget);
    let Plan::Rewrite(rewritten) = plan else {
        panic!("expected deterministic Rewrite without infer, got {plan:?}");
    };
    assert_eq!(rewritten.len(), records.len());
    let clipped = rewritten[3].items()[0].content();
    assert!(clipped.contains("...[truncated "));
}

#[test]
fn near_limit_triggers_above_85_percent_only_when_compactable_work_exists() {
    let limit = 3_584;
    // Usable = 3,584 tokens; 85% = 3,046 tokens.
    // Case 1: A single uncompactable prompt at ~3,200 tokens (~89% of usable) -> false.
    let single_turn = vec![user(&"x".repeat(12_800))];
    let budget = TokenBudget::from_input_limit(Some(limit));
    assert!(
        projected(single_turn).admission(&deployment(), budget, None) == ContextAdmission::Fit,
        "an uncompactable single turn between 85% and 100% must not trigger near_limit"
    );

    // Case 2: Three user turns where turn 1 holds ~2,400 tokens and turn 3 brings total to ~3,200 tokens -> true.
    let multi_turn = vec![
        user(&"x".repeat(9_600)),
        assistant("a1"),
        user("q2"),
        assistant("a2"),
        user(&"y".repeat(3_200)),
    ];
    assert!(
        projected(multi_turn).admission(&deployment(), budget, None) == ContextAdmission::Soft,
        "a multi-turn conversation above 85% with >= 512 summarizable tokens triggers near_limit"
    );
}
