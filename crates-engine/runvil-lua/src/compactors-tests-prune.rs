//! Tests for `binding_output_reserve`, `CompactionBudget`, `WindowTier`,
//! deterministic pruning (`prune_discard`, `elide_completed_tool_args`,
//! `clip_old_tool_outputs`), stepped `CompactionPlan::Rewrite`, and
//! `near_limit`.

use std::sync::Arc;

use runvil_types::{ModelBinding, ModelId, ModelInvocation};
use serde_json::json;

use super::super::{
    CLIP_OUTPUT_HEAD_BYTES, CLIP_OUTPUT_MIN_BYTES, CLIP_OUTPUT_TAIL_BYTES, CompactionBudget,
    CompactionPlan, ELIDE_ARG_MIN_BYTES, WindowTier, binding_output_reserve, clip_old_tool_outputs,
    elide_completed_tool_args, flatten_units, group_units, near_limit_records,
    plan_compaction_with_budget,
};
use super::{tool_batch, window, with_meta};
use crate::projection::project_messages;
use crate::protocol::MessageContent;
use crate::tests::{assistant, system, user};

#[test]
fn binding_output_reserve_uses_max_output_when_present_and_clamps_to_caps() {
    // When max_tokens is None and max_output is None, falls back to window / 8 capped at 8,192.
    assert_eq!(binding_output_reserve(window(4_096), None, None), 512);
    assert_eq!(binding_output_reserve(window(200_000), None, None), 8_192);

    // When max_output is smaller than 8,192 (e.g. 4,096 on a 128k model), reserves 4,096.
    assert_eq!(
        binding_output_reserve(window(128_000), None, Some(window(4_096))),
        4_096
    );

    // When max_output is large (e.g. 64,000 or 128,000 on a 200k model), caps at 20,000.
    assert_eq!(
        binding_output_reserve(window(200_000), None, Some(window(64_000))),
        20_000
    );
    assert_eq!(
        binding_output_reserve(window(200_000), None, Some(window(128_000))),
        20_000
    );

    // When both max_tokens and max_output are set, clamps max_tokens to max_output.
    assert_eq!(
        binding_output_reserve(window(128_000), Some(window(16_000)), Some(window(4_096))),
        4_096
    );
    assert_eq!(
        binding_output_reserve(window(128_000), Some(window(2_048)), Some(window(16_000))),
        2_048
    );

    // Never exceeds half the window.
    assert_eq!(
        binding_output_reserve(window(8_192), None, Some(window(8_192))),
        4_096
    );
}

#[test]
fn compaction_budget_classifies_small_and_large_window_tiers() {
    let small_binding = ModelBinding::new(
        "small",
        "16k local model",
        ModelId::gateway("qwen3-16k").expect("valid id"),
        ModelInvocation::new(),
        window(16_384),
    )
    .with_max_output(window(4_096));
    let small = CompactionBudget::from_binding(Some(&small_binding));
    assert_eq!(small.tier(), WindowTier::Small);
    assert_eq!(small.keep_recent_batches(), 2);
    assert_eq!(small.usable_input(), Some(16_384 - 4_096));

    let boundary = CompactionBudget::new(Some(window(32_768)), 4_096);
    assert_eq!(boundary.tier(), WindowTier::Small);

    let large = CompactionBudget::new(Some(window(32_769)), 4_096);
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

    let units = group_units(&records);
    let (elided, changed) = elide_completed_tool_args(&units, 2);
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
fn signed_output_and_its_results_compact_as_one_unit() {
    use runvil_types::{Block, InferenceResponse, Message, Role, ToolCall};
    let turn: InferenceResponse = serde_json::from_str(include_str!(
        "../../../crates/runvil-types/tests/fixtures/signed-turn.json"
    ))
    .expect("signed turn");
    let args = json!({"body":"x".repeat(ELIDE_ARG_MIN_BYTES + 1)});
    let call = ToolCall::from_parts("toolu_7", "read_file", args.clone()).expect("valid call");
    let mut signed = turn.output()[0].clone();
    signed.blocks[2] = Block::tool_call(call);
    let result = "y".repeat(CLIP_OUTPUT_MIN_BYTES + 500);
    let mut records = tool_batch("toolu_7", "read_file", args, &result);
    let assistant = Arc::make_mut(&mut records[0]);
    assistant.output = vec![signed.clone(), Message::assistant("also")];
    assistant.content = MessageContent::Text("I'll check VERSION.also".into());
    let units = group_units(&records);
    let (elided, changed) = elide_completed_tool_args(&units, 0);
    assert!(!changed);
    let (clipped, changed) = clip_old_tool_outputs(&elided, 0);
    assert!(!changed);
    let kept = project_messages(&flatten_units(clipped)).expect("whole exchange");
    assert_eq!(
        kept,
        [
            signed,
            Message::assistant("also"),
            Message::tool("toolu_7", result)
        ]
    );
    assert_eq!(kept[0].role, Role::Assistant);
    Arc::make_mut(&mut records[1]).meta = Some(json!({"compact":"discard"}));
    assert!(super::super::prune_discard(&records).is_empty());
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

    let units = group_units(&records);
    let (clipped, changed) = clip_old_tool_outputs(&units, 1);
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
    let budget = CompactionBudget::new(Some(window(4_096)), 512);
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
    let context = window(4_096);
    let reserve = 512;
    // Usable = 3,584 tokens; 85% = 3,046 tokens.
    // Case 1: A single uncompactable prompt at ~3,200 tokens (~89% of usable) -> false.
    let single_turn = vec![Arc::new(user(&"x".repeat(12_800)))];
    let projected_single = project_messages(&single_turn).expect("projects");
    assert!(
        !near_limit_records(&single_turn, &projected_single, context, reserve, None),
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
    assert!(
        near_limit_records(&multi_turn, &projected_multi, context, reserve, None),
        "a multi-turn conversation above 85% with >= 512 summarizable tokens triggers near_limit"
    );
}
