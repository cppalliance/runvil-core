//! In-place compaction after an overflow: the built-in Rust compactor
//! drops `meta.compact = "discard"` records, keeps the leading system
//! block, the last two user turns, and `meta.compact = "pin"` records, and
//! summarizes the remaining window through an `infer` round into one user
//! record marked `meta.summary = true`. The loop validates the result and
//! retries the round once without counting it, and every failure puts the
//! records back as they were. Cross-record `replace` validation sits in
//! `rules`; `models.compact` outside a loop sits in `models_compact`.

use runvil_engine_types::error::ErrorCode;
use runvil_prompt::test_support::{one_section, prompt};

use super::fixtures::echo_tool;
use super::models_loop::loop_scenario;
use super::scripted::overflowing;
use super::*;

#[path = "compaction-rules.rs"]
mod rules;

/// The tail of every offer function's refusal after the render.
const FIXED: &str = "the section's tool list is fixed at its first models.loop round; make \
                     every offer before the first loop, or offer in another section";

#[test]
fn a_compaction_keeps_the_lists_identity_and_old_views_read_their_own_records() {
    let scripted = ScriptedChat::new(vec![text("short"), text("done")]);
    let source = one_section(
        "messages:user(string.rep('x', 100000))
         messages:assistant('a1')
         messages:user('q2')
         messages:assistant('a2')
         messages:user('q3')
         local before, view = messages, messages[1]
         models.loop()
         return table.concat({
           tostring(before == messages), before[1].content, #view.content,
           #messages, messages[#messages].content,
         }, '|')",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(
        trace
            .loop_details()
            .iter()
            .filter(|item| **item == detail::MODEL_TURN_FAILED.to_string())
            .count(),
        1,
        "hard overflow reports a failed turn before compaction"
    );
    assert_eq!(
        trace.text(),
        "true|Summary of the earlier conversation: short|100000|5|done"
    );
    assert_eq!(
        scripted.call_count(),
        2,
        "the summary infer and the retried round"
    );
}

#[test]
fn the_built_in_compactor_lets_the_retried_round_succeed_under_a_cap_of_one() {
    let scripted = ScriptedChat::new(vec![text("short summary"), text("done")]);
    let lua = "messages:system('be brief')
         messages:user(string.rep('x', 100000))
         messages:assistant('a1')
         messages:user('q2')
         messages:assistant('a2')
         messages:user('q3')
         models.loop()
         return table.concat({
           #messages, messages[2].content, tostring(messages[2].meta.summary),
           messages[#messages].content,
         }, '|')";
    let source = prompt("max_tool_iterations: 1", &[("Only", lua)]);
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(
        trace.text(),
        "6|Summary of the earlier conversation: short summary|true|done"
    );
    let bodies = scripted.requests();
    assert_eq!(
        bodies.len(),
        2,
        "the summary's infer, then the retried round"
    );
    assert!(
        bodies[0].messages[0]
            .content()
            .starts_with("Summarize this conversation:\nuser: \"xxx"),
        "the infer prompt holds the old turns"
    );
    let users: Vec<&str> = bodies[1]
        .messages
        .iter()
        .filter(|message| message.role() == Role::User)
        .map(Message::content)
        .collect();
    assert_eq!(
        users,
        [
            "Summary of the earlier conversation: short summary\n\nq2",
            "q3"
        ],
        "the retry sends the compacted records"
    );
}

#[test]
fn a_retry_that_overflows_again_restores_the_records_and_raises_context_exhaustion() {
    let rounds = Arc::new(AtomicUsize::new(0));
    let source = one_section(
        "messages:user('a prompt long enough to shrink')
         messages:assistant('a1')
         messages:user('q2')
         messages:assistant('a2')
         messages:user('q3')
         local ok, err = pcall(models.loop)
         return table.concat({
           tostring(ok), err.kind, err.reason, #messages, messages[1].content,
         }, '|')",
    );
    let count = Arc::clone(&rounds);
    let trace = loop_scenario(source)
        .chat_with(move |effect| {
            let n = count.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                // Answer the summary infer round so the retry runs and overflows again.
                crate::test_support::scenario::chat_answer(&text("short"))
            } else {
                overflowing(&Arc::new(AtomicUsize::new(0)))(effect)
            }
        })
        .run();
    assert_eq!(
        trace.text(),
        "false|context_exhausted|provider|5|a prompt long enough to shrink"
    );
    assert_eq!(
        rounds.load(Ordering::SeqCst),
        3,
        "the round, the summary infer, and the one retry"
    );
}

#[test]
fn discard_and_pin_hints_steer_overflow_compaction() {
    // Pass 1: discarding an oversized record in the window satisfies the
    // precheck without an `infer` call.
    let scripted = ScriptedChat::new(vec![text("done")]);
    let discard_only = one_section(
        "messages:user(string.rep('d', 100000), { compact = 'discard' })
         messages:user('q1')
         messages:assistant('a1')
         messages:user('q2')
         models.loop()
         return #messages .. '|' .. messages[1].content .. '|' .. messages[#messages].content",
    );
    let trace = loop_scenario(discard_only).chat(&scripted).run();
    assert_eq!(trace.text(), "4|q1|done");
    assert_eq!(scripted.call_count(), 1, "no summary infer was needed");

    // Pass 2: pinned records stay verbatim after the summary record.
    let scripted = ScriptedChat::new(vec![text("summarized"), text("answered")]);
    let with_pin = one_section(
        "messages:system('rules')
         messages:user(string.rep('x', 100000))
         messages:assistant('a1')
         messages:user('pinned note', { compact = 'pin' })
         messages:user('q2')
         messages:assistant('a2')
         messages:user('q3')
         models.loop()
         return table.concat({
           #messages, messages[2].content, messages[3].content, messages[#messages].content,
         }, '|')",
    );
    let trace = loop_scenario(with_pin).chat(&scripted).run();
    assert_eq!(
        trace.text(),
        "7|Summary of the earlier conversation: summarized|pinned note|answered"
    );
}

#[test]
fn a_compaction_a_restore_and_a_clear_leave_the_rendered_tool_list_attached() {
    let scripted = ScriptedChat::new(vec![
        fail(
            ErrorCode::ContextOverflow,
            400,
            "This model's maximum context length is 4096 tokens.",
        ),
        text("short"),
        text("done"),
    ]);
    let source = one_section(
        "tools.offer('tools/echo')
         messages:user('a prompt long enough to shrink')
         messages:assistant('a1')
         messages:user('q2')
         messages:assistant('a2')
         messages:user('q3')
         models.loop()
         local kept = #messages
         messages:clear()
         local offered, refusal = pcall(tools.offer, tools.adhoc({ name = 'grab', description = 'Local grab' }, function()
           return ''
         end))
         return table.concat({
           kept, #messages, tostring(offered), tostring(refusal),
         }, '|')",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(
        trace.text(),
        format!(
            "5|0|false|{}",
            refused(19, &format!("tools.offer: {FIXED}"))
        )
    );
    let bodies = scripted.requests();
    assert_eq!(
        bodies.len(),
        3,
        "the overflowed round, the summary infer, and its retry"
    );
    assert_eq!(bodies[2].tool_names(), ["echo"]);
    let first_tools = bodies[0].tools_json();
    let retry_tools = bodies[2].tools_json();
    assert_eq!(
        first_tools, retry_tools,
        "the retry sends the same tool bytes"
    );
}

#[test]
fn stepped_deterministic_clipping_rewrites_old_tool_outputs_without_an_infer_call() {
    // On the 4,096-token window (usable = 3,584, 75% target = 2,688), an older
    // tool batch with a 12,000-byte result (~3,000 tokens) plus two recent tool
    // batches overflows; clipping the old tool output drops the conversation well
    // below 2,688 tokens, so the loop rewrites `messages` in place and completes
    // in a single model call with zero `infer` summary calls.
    let scripted = ScriptedChat::new(vec![text("done")]);
    let source = one_section(
        "messages:user('q1')
         messages:assistant('', { { id = 'c1', name = 'read', arguments = { path = 'a.rs' } } })
         messages:tool(string.rep('x', 12000), 'c1')
         messages:assistant('a1')
         messages:user('q2')
         messages:assistant('', { { id = 'c2', name = 'read', arguments = { path = 'b.rs' } } })
         messages:tool('short2', 'c2')
         messages:assistant('', { { id = 'c3', name = 'read', arguments = { path = 'c.rs' } } })
         messages:tool('short3', 'c3')
         messages:assistant('a2')
         messages:user('q3')
         models.loop()
         return #messages .. '|' .. tostring(string.find(messages[3].content, 'truncated') ~= nil) \
                .. '|' .. messages[#messages].content",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "12|true|done");
    assert_eq!(
        scripted.call_count(),
        1,
        "deterministic clipping avoided the summary infer round"
    );
}

#[test]
fn proactive_near_limit_compacts_above_85_percent_before_hitting_the_model() {
    // On the 4,096-token window (usable = 3,584, 85% = 3,046 tokens), a 3-turn
    // conversation totaling ~3,200 tokens (~89% of usable, below the 3,584 hard
    // precheck wall) triggers proactive compaction before the first round leaves.
    let scripted = ScriptedChat::new(vec![text("condensed"), text("answered")]);
    let source = one_section(
        "messages:user(string.rep('x', 9600))
         messages:assistant('a1')
         messages:user('q2')
         messages:assistant('a2')
         messages:user(string.rep('y', 3200))
         models.loop()
         return #messages .. '|' .. tostring(messages[1].meta.summary) .. '|' .. messages[#messages].content",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "5|true|answered");
    assert!(
        !trace
            .loop_details()
            .contains(&detail::MODEL_TURN_FAILED.to_string())
    );
    assert_eq!(
        scripted.call_count(),
        2,
        "proactive summary infer followed by the compacted chat round"
    );
}

#[test]
fn compaction_strips_think_tags_and_compacts_single_turn_multi_tool_loops() {
    // A single user prompt followed by 3 tool rounds on the 4,096-token window:
    // when the 4th round overflows at the provider, `select_cut_point` cuts
    // mid-turn before the newest 2 tool batches, summarizes the prompt + batch 1,
    // and strips `<think>...</think>` from the summary infer reply.
    let scripted = ScriptedChat::new(vec![
        calls(&[("c1", "echo", r#"{"value":"one"}"#)]),
        calls(&[("c2", "echo", r#"{"value":"two"}"#)]),
        calls(&[("c3", "echo", r#"{"value":"three"}"#)]),
        fail(
            ErrorCode::ContextOverflow,
            400,
            "This model's maximum context length is 4096 tokens.",
        ),
        text("<think>internal scratchpad</think>\nGoal: echo three values"),
        text("all three echoed"),
    ]);
    let source = one_section(
        "tools.offer('tools/echo')
         messages:user('run three echoes')
         models.loop()
         return #messages .. '|' .. messages[1].content .. '|' .. messages[#messages].content",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(
        trace.text(),
        "6|Summary of the earlier conversation: Goal: echo three values|all three echoed"
    );
}
