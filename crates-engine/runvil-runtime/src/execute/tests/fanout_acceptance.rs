//! Checkpoint acceptance tests for the shim-driven fanout over the task
//! protocol.

use std::collections::BTreeMap;

use runvil_engine_types::ids::TaskId;

use super::context::task;
use super::fixtures::{echo_tool, task_lifecycle, terminals_per_started_task};
use super::models_loop::loop_scenario;
use super::scheduler::{asks, ceiling, issued_prompts, scheduler_scenario};
use super::*;
use crate::test_support::rig::Rig;
use crate::test_support::scenario::{chat_answer, infer_prompt};

fn capitals(effect: &Effect) -> EffectAnswer {
    chat_answer(&text(&infer_prompt(effect).to_uppercase().replace(':', "")))
}

#[test]
fn a_queued_arm_is_admitted_when_any_arm_frees_its_slot() {
    let md = sections_prompt(&[
        (
            "Parent",
            "local r = tasks.fanout('Worker', {'a', 'b', 'c'})\n\
             return r[1].text .. '|' .. r[2].text .. '|' .. r[3].text",
        ),
        (
            "### Worker",
            "local first = models.infer(item .. ':1')\n\
             if item == 'a' then return first .. models.infer('a:2') end\n\
             return first",
        ),
    ]);
    let mut rig = Rig::start(
        scheduler_scenario(md)
            .limits(ceiling(2))
            .chat_with(capitals)
            .hold(asks("a:1")),
    );
    rig.settle();
    rig.release(asks("a:1"));
    let rig = rig.finish();

    assert_eq!(rig.trace().text(), "A1A2|B1|C1");
    assert_eq!(issued_prompts(&rig), vec!["a:1", "b:1", "c:1", "a:2"]);
    let records = rig.trace().observations();
    assert_eq!(
        terminals_per_started_task(&records),
        BTreeMap::from([
            (task("0.0"), vec!["succeeded"]),
            (task("0.1"), vec!["succeeded"]),
            (task("0.2"), vec!["succeeded"]),
        ])
    );
}

#[test]
fn a_fatal_arm_gives_every_started_arm_exactly_one_terminal() {
    let scripted = ScriptedChat::new(vec![text("boom-answer")]);
    let md = sections_prompt(&[
        (
            "Parent",
            "tasks.fanout('Worker', {'boom', 'slow', 'queued'})",
        ),
        (
            "### Worker",
            "local a = models.infer(item .. ':1')\n\
             if item == 'boom' then error('fatal arm error') end\n\
             return a",
        ),
    ]);
    let rig = Rig::run(
        scheduler_scenario(md)
            .limits(ceiling(2))
            .chat(&scripted)
            .hold(asks("slow:1")),
    );
    let error = rig.trace().error();

    assert!(
        error.to_string().contains("fatal arm error"),
        "the arm's own error surfaces: {error}"
    );
    assert_eq!(issued_prompts(&rig), vec!["boom:1", "slow:1"]);
    let records = rig.trace().observations();
    assert_eq!(
        terminals_per_started_task(&records),
        BTreeMap::from([
            (task("0.0"), vec!["failed"]),
            (task("0.1"), vec!["canceled"]),
        ]),
        "{:?}",
        task_lifecycle(&records)
    );
}

#[test]
fn an_arm_that_replies_hands_the_call_its_reply_and_ends_canceled() {
    let md = sections_prompt(&[
        (
            "Parent",
            "local r = tasks.fanout('Worker', {'reply', 'return'})\n\
             return r[1].text .. '|' .. tostring(r[1].ok) .. '|' .. r[2].text .. '|' .. #tasks.pending()",
        ),
        (
            "### Worker",
            "if item == 'reply' then\n\
               tasks.reply('replied')\n\
               return 'unreachable'\n\
             end\n\
             return 'returned'",
        ),
    ]);
    let trace = scheduler_scenario(md).run();

    assert_eq!(trace.text(), "replied|true|returned|0");
    let records = trace.observations();
    assert_eq!(
        terminals_per_started_task(&records),
        BTreeMap::from([
            (task("0.0"), vec!["canceled"]),
            (task("0.1"), vec!["succeeded"]),
        ])
    );
}

#[test]
fn a_nested_fanout_nests_its_arm_ids_under_the_outer_arm() {
    let md = sections_prompt(&[
        (
            "Parent",
            "local r = tasks.fanout('Outer', {'a', 'b'})\n\
             return r[1].text .. '|' .. r[2].text",
        ),
        (
            "### Outer",
            "local r = tasks.fanout('../Inner', {'x', 'y'})\n\
             return sys.id .. '(' .. r[1].text .. ',' .. r[2].text .. ')'",
        ),
        ("### Inner", "return sys.id .. ':' .. item .. sys.index"),
    ]);
    let rig = Rig::run(scheduler_scenario(md));

    assert_eq!(
        rig.trace().text(),
        "0.0.0(0.0.0.0:x1,0.0.1.0:y2)|0.1.0(0.1.0.0:x1,0.1.1.0:y2)"
    );
    let records = rig.trace().observations();
    assert_eq!(
        terminals_per_started_task(&records),
        BTreeMap::from([
            (task("0.0"), vec!["succeeded"]),
            (task("0.0.0"), vec!["succeeded"]),
            (task("0.0.1"), vec!["succeeded"]),
            (task("0.1"), vec!["succeeded"]),
            (task("0.1.0"), vec!["succeeded"]),
            (task("0.1.1"), vec!["succeeded"]),
        ])
    );
}

#[test]
fn ids_are_identical_across_runs_whose_arms_finish_in_different_orders() {
    let identity = sections_prompt(&[
        (
            "Main",
            "local r = tasks.fanout('../Worker', {'a', 'b'})\n\
             local sub = call('../Sub')\n\
             return r[1].text .. '|' .. r[2].text .. '|' .. sub .. '|' .. sys.id",
        ),
        (
            "Worker",
            "local first = models.infer(item .. ':1')\n\
             local second = models.infer(item .. ':2')\n\
             return sys.id .. '=' .. first .. second",
        ),
        ("Sub", "return sys.id"),
    ]);
    let parked_on = |round: &str| {
        let mut rig = Rig::start(
            scheduler_scenario(&identity)
                .chat_with(capitals)
                .hold(asks(round)),
        );
        rig.settle();
        rig.release(asks(round));
        let rig = rig.finish();
        let succeeded: Vec<TaskId> = task_lifecycle(&rig.trace().observations())
            .into_iter()
            .filter(|(label, _)| *label == "succeeded")
            .map(|(_, task)| task)
            .collect();
        (
            rig.trace().text().to_owned(),
            issued_prompts(&rig),
            succeeded,
        )
    };
    let (first_out, first_requests, first_succeeded) = parked_on("a:1");
    let (second_out, second_requests, second_succeeded) = parked_on("b:1");

    assert_eq!(first_requests, vec!["a:1", "b:1", "b:2", "a:2"]);
    assert_eq!(second_requests, vec!["a:1", "b:1", "a:2", "b:2"]);
    assert_eq!(first_succeeded, vec![task("0.1"), task("0.0")]);
    assert_eq!(second_succeeded, vec![task("0.0"), task("0.1")]);
    assert_eq!(first_out, second_out);
    assert_eq!(first_out, "0.0.0=A1A2|0.1.0=B1B2|0.2.0|0.0");
}

#[test]
fn three_arms_running_models_loop_hold_three_model_rounds_in_flight_at_once() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_a", "echo", "{\"value\":\"a\"}")]),
        calls(&[("call_b", "echo", "{\"value\":\"b\"}")]),
        calls(&[("call_c", "echo", "{\"value\":\"c\"}")]),
        text("final"),
        text("final"),
        text("final"),
    ]);
    let md = sections_prompt(&[
        (
            "Parent",
            "local r = tasks.fanout('Worker', {'a', 'b', 'c'})\n\
             return r[1].text .. '|' .. r[2].text .. '|' .. r[3].text",
        ),
        (
            "### Worker",
            "tools.offer('tools/echo')\n\
             messages:user(item)\n\
             models.loop()\n\
             assert(#messages == 4, 'user, the tool call, its result, and the terminal reply')\n\
             return messages[#messages].content",
        ),
    ]);
    let rig = Rig::run(loop_scenario(md).offer("echo", echo_tool()).chat(&scripted));

    assert_eq!(rig.trace().text(), "final|final|final");
    let bodies = scripted.requests();
    let message_counts: Vec<usize> = bodies.iter().map(|body| body.messages.len()).collect();
    assert_eq!(message_counts, vec![1, 1, 1, 3, 3, 3]);
    let mut first_round_prompts = scripted.user_prompts()[..3].to_vec();
    first_round_prompts.sort_unstable();
    assert_eq!(first_round_prompts, vec!["a", "b", "c"]);
    for body in &bodies[3..] {
        let roles: Vec<MessageRole> = body.messages.iter().map(Message::role).collect();
        assert_eq!(
            roles,
            vec![MessageRole::User, MessageRole::Assistant, MessageRole::Tool]
        );
    }
    let records = rig.trace().observations();
    assert_eq!(
        terminals_per_started_task(&records),
        BTreeMap::from([
            (task("0.0"), vec!["succeeded"]),
            (task("0.1"), vec!["succeeded"]),
            (task("0.2"), vec!["succeeded"]),
        ])
    );
}
