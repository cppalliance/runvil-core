//! Tests for `select_cut_point`, `partition_window`, fixed-tail futility,
//! 5-level `serialize_for_summary`, `SummaryProfile` (`Compact` vs
//! `Detailed`), `<previous_summary>` / `<standing_instructions>` /
//! `<file_activity>` extraction, and `sanitize_summary`.

use std::sync::Arc;

use serde_json::json;

use super::super::{
    CompactionBudget, CompactionPlan, SUMMARY_RECORD_PREFIX, ShrinkLevel, SummaryProfile,
    build_handover_prompt, encode_record_at_level, encode_summary_record, extract_file_activity,
    extract_standing_instructions, group_units, partition_window, plan_compaction_with_budget,
    sanitize_summary, select_cut_point, serialize_for_summary, summary_prompt_budget,
};
use super::{tool_batch, with_meta};
use crate::tests::{assistant, system, user};

#[test]
fn select_cut_point_cuts_at_oversized_second_to_last_turn_or_mid_turn_tool_batches() {
    let budget = CompactionBudget::new(Some(3_584));
    // Usable = 3,584 tokens; small keep_recent_tokens = 716 tokens.
    // 1. When turn 2 ('q2' + 'a2') is huge (~1,000 tokens > 716), cut lands on turn 3 ('q3')
    //    so turn 2 is summarized along with turn 1.
    let oversized_prev = vec![
        Arc::new(user("q1")),
        Arc::new(assistant("a1")),
        Arc::new(user(&"m".repeat(4_000))),
        Arc::new(assistant("a2")),
        Arc::new(user("q3")),
    ];
    let units = group_units(&oversized_prev);
    let cut = select_cut_point(&units, budget, Some(716), 2);
    assert_eq!(
        cut, 4,
        "cuts at the final user turn when turn 2 exceeds keep_recent_tokens"
    );

    // 2. When a single user prompt is followed by 4 tool batches (> recent_tool_batches = 2),
    //    cuts mid-turn before the newest 2 tool batches.
    let mut single_turn_tools = vec![Arc::new(user("investigate"))];
    for idx in 1..=4 {
        single_turn_tools.extend(tool_batch(
            &format!("c{idx}"),
            "read",
            json!({ "path": format!("f{idx}.rs") }),
            "content",
        ));
    }
    let tool_units = group_units(&single_turn_tools);
    let mid_cut = select_cut_point(&tool_units, budget, Some(716), 2);
    assert_eq!(
        mid_cut, 3,
        "cuts before the newest 2 tool batches (index 3 of 5 units: 1 user + 4 batches)"
    );
}

#[test]
fn partition_window_is_idempotent_on_a_lone_summary_and_extracts_previous_summary_when_new_turns_join()
 {
    let summary_record = with_meta(
        user(&format!("{SUMMARY_RECORD_PREFIX}earlier state")),
        json!({ "summary": true }),
    );
    let lone = group_units(&[Arc::clone(&summary_record)]);
    let partitioned_lone = partition_window(&lone);
    assert!(
        partitioned_lone.summarizable.is_empty(),
        "a window holding only an existing summary record does not re-summarize itself"
    );

    let with_new = group_units(&[
        summary_record,
        Arc::new(user("new question")),
        Arc::new(assistant("new answer")),
    ]);
    let partitioned_new = partition_window(&with_new);
    assert_eq!(partitioned_new.summarizable.len(), 3);
    assert_eq!(
        partitioned_new.previous_summary.as_deref(),
        Some("earlier state")
    );
}

#[test]
fn fixed_tail_futility_guard_returns_unchanged_when_non_summarizable_records_exceed_usable_input() {
    let budget = CompactionBudget::new(Some(3_584));
    // Usable = 3,584 tokens; system record alone is 16,000 bytes (~4,004 tokens > 3,584).
    let records = vec![
        Arc::new(system(&"p".repeat(16_000))),
        Arc::new(user("q1")),
        Arc::new(assistant("a1")),
        Arc::new(user("q2")),
        Arc::new(assistant("a2")),
        Arc::new(user("q3")),
    ];
    assert_eq!(
        plan_compaction_with_budget(&records, budget),
        CompactionPlan::Unchanged,
        "when system + tail already exceeds usable_input, summarizing q1/a1 is futile"
    );
}

#[test]
fn a_tiny_input_allowance_cannot_fit_the_summary_instructions() {
    let records = vec![
        Arc::new(user("q1")),
        Arc::new(assistant("a1")),
        Arc::new(user("q2")),
        Arc::new(assistant("a2")),
        Arc::new(user("q3")),
    ];
    let budget = CompactionBudget::new(Some(32));
    assert_eq!(summary_prompt_budget(budget), (32 - 4) * 4);
    assert_eq!(
        plan_compaction_with_budget(&records, budget),
        CompactionPlan::Unchanged
    );
}

#[test]
fn summary_encoding_stops_storing_bytes_at_the_last_complete_character() {
    use super::super::SUMMARY_RECORD_MAX_BYTES;

    for padding in 1_494..=1_500 {
        let text = format!(
            "{}🦀{}",
            "x".repeat(padding),
            "🦀".repeat(1_000)
        );
        let full = serde_json::to_string(&text).expect("text encodes");
        let excerpt = encode_summary_record(&user(&text));
        assert_eq!(
            excerpt,
            &full[..full.floor_char_boundary(SUMMARY_RECORD_MAX_BYTES)]
        );
    }

    let batch = tool_batch(
        "c1",
        "read",
        json!({ "path": "🦀".repeat(2_000) }),
        &"雪".repeat(2_000),
    );
    let call = encode_summary_record(&batch[0]);
    let result = encode_summary_record(&batch[1]);
    let arguments = json!({ "path": "🦀".repeat(2_000) });
    let full_call =
        format!(r#"{{"tool_calls":[{{"id":"c1","name":"read","arguments":{arguments}}}]}}"#);
    let full_result = format!(
        r#"{{"tool_call_id":"c1","content":"{}"}}"#,
        "雪".repeat(2_000)
    );
    assert_eq!(
        call,
        &full_call[..full_call.floor_char_boundary(SUMMARY_RECORD_MAX_BYTES)]
    );
    assert_eq!(
        result,
        &full_result[..full_result.floor_char_boundary(SUMMARY_RECORD_MAX_BYTES)]
    );
    let removed = encode_record_at_level(&batch[0], ShrinkLevel::OutputsRemoved);
    assert_eq!(removed, &call[..call.floor_char_boundary(400)]);
}

#[test]
fn progressive_shrink_measures_only_changed_units_and_stops_at_the_first_fit() {
    use super::super::prompt::shrink_levels;
    use ShrinkLevel::{Full, OutputsClipped, OutputsRemoved, UserOnly};

    // Costs include the final newline. Clipping the first unit initially
    // increases its length, and omitting a batch contributes no separator.
    let costs = [[12, 14, 5, 0], [20, 10, 8, 0], [9, 9, 9, 0]];
    for (budget, expected, calls) in [
        (40, [Full; 3], 3),
        (39, [OutputsClipped, OutputsClipped, Full], 5),
        (32, [OutputsClipped, OutputsClipped, Full], 5),
        (31, [OutputsRemoved, OutputsClipped, OutputsClipped], 7),
        (21, [OutputsRemoved, OutputsRemoved, OutputsClipped], 8),
        (16, [UserOnly, OutputsRemoved, OutputsRemoved], 10),
        (15, [UserOnly, UserOnly, OutputsRemoved], 11),
        (0, [UserOnly, UserOnly, OutputsRemoved], 11),
    ] {
        let mut levels = [Full; 3];
        let mut measured = 0;
        shrink_levels(&mut levels, budget, |index, level| {
            measured += 1;
            costs[index][level as usize]
        });
        assert_eq!(levels, expected, "budget {budget}");
        assert_eq!(measured, calls, "budget {budget}");
    }
}

#[test]
fn five_level_progressive_shrink_degrades_old_tool_outputs_before_dropping_units() {
    let mut records = vec![
        Arc::new(user("first goal")),
        Arc::new(assistant("starting")),
    ];
    records.extend(tool_batch(
        "c1",
        "read",
        json!({ "path": "src/lib.rs" }),
        &"x".repeat(1_400),
    ));
    records.push(Arc::new(user("second goal")));
    records.push(Arc::new(assistant("done")));

    let units = group_units(&records);
    let full_tool = encode_summary_record(&records[3]);
    let clipped_tool = encode_record_at_level(&records[3], ShrinkLevel::OutputsClipped);
    let omitted_tool = encode_record_at_level(&records[3], ShrinkLevel::OutputsRemoved);
    assert!(clipped_tool.len() < full_tool.len());
    assert!(omitted_tool.contains("[tool output omitted]"));

    // With a 400-byte transcript budget and progressive = true, the tool batch is degraded
    // so both "first goal" and "second goal" survive in the serialized transcript.
    let serialized = serialize_for_summary(&units, 400, true);
    assert!(serialized.contains("first goal"), "got: {serialized}");
    assert!(serialized.contains("second goal"), "got: {serialized}");
}

#[test]
fn small_and_large_drivers_emit_tiered_handover_prompts_with_standing_instructions_and_file_activity()
 {
    let instruction =
        "Always preserve exact error codes and never remove existing unit tests when refactoring.";
    let mut records = vec![
        Arc::new(system("system rules")),
        Arc::new(user(instruction)),
    ];
    records.extend(tool_batch(
        "c1",
        "store_read",
        json!({ "path": "src/compactors.rs" }),
        "contents",
    ));
    records.extend(tool_batch(
        "c2",
        "store_write",
        json!({ "path": "src/compactors/prune.rs", "contents": "fn x() {}" }),
        "ok",
    ));
    records.push(Arc::new(assistant("refactored")));
    records.push(Arc::new(user("q2")));
    records.push(Arc::new(assistant("a2")));
    records.push(Arc::new(user("q3")));

    let units = group_units(&records[1..6]);
    assert_eq!(
        extract_standing_instructions(&units, 600).as_deref(),
        Some(format!("- {instruction}").as_str())
    );
    assert_eq!(
        extract_file_activity(&units).as_deref(),
        Some("modified: src/compactors/prune.rs\nread: src/compactors.rs")
    );

    // Small window driver (16k window): uses Compact profile and <standing_instructions>.
    let small_budget = CompactionBudget::new(Some(16_384 - 2_048));
    assert!(summary_prompt_budget(small_budget) < 48_000);
    let CompactionPlan::Summarize(small_plan) = plan_compaction_with_budget(&records, small_budget)
    else {
        panic!("expected small Summarize plan");
    };
    assert!(small_plan.prompt.contains("<standing_instructions>"));
    assert!(small_plan.prompt.contains("- Open items"));

    // Large window driver (128k window): uses Detailed profile and <file_activity>.
    let large_budget = CompactionBudget::new(Some(131_072 - 8_192));
    let CompactionPlan::Summarize(large_plan) = plan_compaction_with_budget(&records, large_budget)
    else {
        panic!("expected large Summarize plan");
    };
    assert!(large_plan.prompt.contains("<file_activity>"));
    assert!(
        large_plan
            .prompt
            .contains("modified: src/compactors/prune.rs")
    );
    assert!(
        large_plan
            .prompt
            .contains("- Progress (Done, In progress, Blocked)")
    );

    // Explicit build_handover_prompt with previous_summary includes <previous_summary>.
    let with_prev = build_handover_prompt(
        &units,
        8_000,
        Some(SummaryProfile::Detailed),
        Some("prior checkpoint"),
        None,
        None,
    )
    .expect("the transcript fits");
    assert!(with_prev.contains("<previous_summary>\nprior checkpoint\n</previous_summary>"));
}

#[test]
fn nested_summary_tags_hide_everything_until_the_outer_block_closes() {
    for raw in [
        "before<think>outer<think>inner</think>tail</think>after",
        "before<analysis>outer<analysis>inner</analysis>tail</analysis>after",
        "before<analysis>outer<think>inner</think>tail</analysis>after",
        "before<think>outer<analysis>inner</think>tail</analysis>after",
    ] {
        assert_eq!(sanitize_summary(raw).as_deref(), Some("beforeafter"));
    }
    assert_eq!(sanitize_summary("<think>a<think>b</think>c"), None);
    assert_eq!(
        sanitize_summary("  visible <analysis>a<think>b</think>c").as_deref(),
        Some("visible")
    );
    let plain = "  2 < 3 and <other> stays  ";
    assert_eq!(sanitize_summary(plain).as_deref(), Some(plain));
}

#[test]
fn sanitize_summary_strips_think_and_analysis_blocks_and_rejects_empty_output() {
    assert_eq!(
        sanitize_summary("<think>\ninternal reasoning\n</think>\n\nActual summary."),
        Some("Actual summary.".to_owned())
    );
    assert_eq!(
        sanitize_summary("<analysis>scratchpad</analysis>\nGoal: ship it"),
        Some("Goal: ship it".to_owned())
    );
    assert_eq!(sanitize_summary("<think>only thinking</think>   "), None);
    assert_eq!(sanitize_summary("<think>unclosed thinking"), None);
    assert_eq!(sanitize_summary("   \n\t  "), None);
}
