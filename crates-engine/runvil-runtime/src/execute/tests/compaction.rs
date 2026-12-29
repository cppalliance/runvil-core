//! Automatic summary, retry and rollback behavior.

use runvil_prompt::test_support::{one_section, prompt};
use runvil_types::ErrorCode;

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
fn hard_overflow_reports_failure_then_retries() {
    let scripted = ScriptedChat::new(vec![text("short"), text("done")]);
    let source = one_section(
        "context:user(string.rep('x', 100000))
         context:assistant('a1')
         context:user('q2')
         context:assistant('a2')
         context:user('q3')
         return models.loop()",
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
    assert_eq!(trace.text(), "done");
    assert_eq!(
        scripted.call_count(),
        2,
        "the summary infer and the retried round"
    );
}

#[test]
fn the_built_in_compactor_lets_the_retried_round_succeed_under_a_cap_of_one() {
    let scripted = ScriptedChat::new(vec![text("short summary"), text("done")]);
    let lua = "context:system('be brief')
         context:user(string.rep('x', 100000))
         context:assistant('a1')
         context:user('q2')
         context:assistant('a2')
         context:user('q3')
         return models.loop()";
    let source = prompt("max_tool_iterations: 1", &[("Only", lua)]);
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "done");
    let bodies = scripted.requests();
    assert_eq!(bodies[1].messages[0].content(), "be brief");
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
        .filter(|message| message.role() == MessageRole::User)
        .map(SharedItem::content)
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
        "context:user('a prompt long enough to shrink')
         context:assistant('a1')
         context:user('q2')
         context:assistant('a2')
         context:user('q3')
         local ok, err = pcall(models.loop)
         return table.concat({
           tostring(ok), err.kind, err.reason, models.loop(),
         }, '|')",
    );
    let count = Arc::clone(&rounds);
    let trace = loop_scenario(source)
        .chat_with(move |effect| {
            let n = count.fetch_add(1, Ordering::SeqCst);
            if n == 3 {
                let Effect::Chat { messages, .. } = effect else {
                    panic!("expected chat")
                };
                assert_eq!(messages[0].content(), "a prompt long enough to shrink");
                assert_eq!(messages.len(), 5);
                return crate::test_support::scenario::chat_answer(&text("restored"));
            }
            if n == 1 {
                // Answer the summary infer round so the retry runs and overflows again.
                crate::test_support::scenario::chat_answer(&text("short"))
            } else {
                overflowing(&Arc::new(AtomicUsize::new(0)))(effect)
            }
        })
        .run();
    assert_eq!(trace.text(), "false|context_exhausted|provider|restored");
    assert_eq!(
        rounds.load(Ordering::SeqCst),
        4,
        "the round, the summary infer, and retry and restored round"
    );
}

#[test]
fn compaction_and_retry_leave_the_rendered_tool_list_attached() {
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
         context:user('a prompt long enough to shrink')
         context:assistant('a1')
         context:user('q2')
         context:assistant('a2')
         context:user('q3')
         local answer = models.loop()
         local offered, refusal = pcall(tools.offer, tools.adhoc({ name = 'grab', description = 'Local grab' }, function()
           return ''
         end))
         return table.concat({
           answer, tostring(offered), tostring(refusal),
         }, '|')",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(
        trace.text(),
        format!(
            "done|false|{}",
            refused(17, &format!("tools.offer: {FIXED}"))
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
fn proactive_near_limit_compacts_above_85_percent_before_hitting_the_model() {
    // On the 4,096-token window (usable = 3,584, 85% = 3,046 tokens), a 3-turn
    // conversation totaling ~3,200 tokens (~89% of usable, below the 3,584 hard
    // precheck wall) triggers proactive compaction before the first round leaves.
    let scripted = ScriptedChat::new(vec![text("condensed"), text("answered")]);
    let source = one_section(
        "context:user(string.rep('x', 9600))
         context:assistant('a1')
         context:user('q2')
         context:assistant('a2')
         context:user(string.rep('y', 3200))
         return models.loop()",
    );
    let trace = loop_scenario(source).chat(&scripted).run();
    assert_eq!(trace.text(), "answered");
    assert!(
        scripted.requests()[1].messages[0]
            .content()
            .starts_with("Summary of the earlier conversation: condensed")
    );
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
         context:user('run three echoes')
         return models.loop()",
    );
    let trace = loop_scenario(source)
        .offer("echo", echo_tool())
        .chat(&scripted)
        .run();
    assert_eq!(trace.text(), "all three echoed");
    assert_eq!(
        scripted.requests()[5].messages[0].content(),
        "Summary of the earlier conversation: Goal: echo three values"
    );
}
