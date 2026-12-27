//! Fanout failure, cancel, and script tool-arm cases for the scheduler. The
//! script `tools.call` dispatch cases sit in `script_tools`.

use runvil_prompt::test_support::{PromptSource, one_section};

use super::*;
use crate::execute::scheduler::test_hooks::TaskState;
use crate::execute::tests::context::task;
use crate::test_support::rig::Rig;

#[test]
fn two_arms_appending_one_path_boom_without_any_other_suspension() {
    let md = sections(&[
        (
            "Parent",
            "local r = tasks.fanout('Worker', {'alpha', 'beta'})\n\
             return table.concat(r, ',')",
        ),
        (
            "### Worker",
            "store.append('log.txt', item .. ';')\n\
             return item",
        ),
    ]);
    let trace = scheduler_scenario(md).run();

    let error = trace.error();
    assert_eq!(error.code, ErrorCode::Determinism);
    assert!(error.message.contains("log.txt"));
    let log = trace.read("log.txt").expect("one arm appended");
    assert!(log == "alpha;" || log == "beta;", "{log:?}");
}

#[test]
fn an_arm_rewriting_its_own_path_and_sequential_fanouts_succeed() {
    let rewrite = sections(&[
        (
            "Parent",
            "local r = tasks.fanout('Worker', {'only'})\n\
             return r[1].text",
        ),
        (
            "### Worker",
            "store.write('own.txt', 'first')\n\
             store.write('own.txt', 'second')\n\
             return item",
        ),
    ]);
    let trace = scheduler_scenario(rewrite).run();
    assert_eq!(trace.text(), "only");
    assert_eq!(trace.read("own.txt").expect("the arm wrote"), "second");

    let sequential = sections(&[
        (
            "Parent",
            "local a = tasks.fanout('Worker', {'one'})\n\
             local b = tasks.fanout('Worker', {'two'})\n\
             return b[1].text",
        ),
        ("### Worker", "store.write('seq.txt', item)\nreturn item"),
    ]);
    let trace = scheduler_scenario(sequential).run();
    assert_eq!(trace.text(), "two");
    assert_eq!(trace.read("seq.txt").expect("both fanouts wrote"), "two");
}

#[test]
fn fatal_arm_aborts_queued_siblings() {
    let md = sections(&[
        (
            "Parent",
            "tasks.fanout('Worker', {'boom', 'beta', 'gamma'})",
        ),
        (
            "### Worker",
            "store.append('log.txt', item .. '\\n')\n\
             if item == 'boom' then error('fatal arm error') end\n\
             return item",
        ),
    ]);
    let trace = scheduler_scenario(md).limits(ceiling(1)).run();

    assert_ne!(trace.error().code, ErrorCode::Canceled);
    assert_eq!(
        trace.read("log.txt").expect("the fatal arm wrote"),
        "boom\n"
    );
    assert_eq!(terminal_count(&trace, task_started), 1);
    assert_eq!(terminal_count(&trace, task_failed), 1);
    assert_eq!(terminal_count(&trace, task_succeeded), 0);
}

#[test]
fn fatal_arm_aborts_an_in_flight_sibling() {
    let scripted = ScriptedChat::new(vec![text("boom-answer")]);
    let md = sections(&[
        ("Parent", "tasks.fanout('Worker', {'boom', 'slow'})"),
        (
            "### Worker",
            "local a = models.infer(item .. ':1')\n\
             if item == 'boom' then error('fatal arm error') end\n\
             return a",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md).chat(&scripted).hold(asks("slow:1")));
    let error = rig.trace().error();

    assert_ne!(error.code, ErrorCode::Canceled);
    assert!(error.to_string().contains("fatal arm error"));
    assert_eq!(terminal_count(rig.trace(), task_failed), 1);
    assert_eq!(terminal_count(rig.trace(), make_task_canceled_error), 1);
    assert_eq!(terminal_count(rig.trace(), task_succeeded), 0);
    let events = rig.trace().events();
    let canceled_at = events
        .iter()
        .position(make_task_canceled_error)
        .expect("the sibling's canceled event fired");
    let parent_failed_at = events
        .iter()
        .position(|event| {
            matches!(event, Event::LuaChunkFailed { .. }) && event.section() == "Parent"
        })
        .expect("the parent's chunk failed on the fanout error");
    assert!(canceled_at < parent_failed_at);
}

#[test]
fn a_caught_fanout_failure_lets_the_caller_continue() {
    let scripted = ScriptedChat::new(vec![
        text("boom-answer"),
        text("slow-answer"),
        text("after-answer"),
    ]);
    let md = sections(&[
        (
            "Parent",
            "local ok, err = pcall(tasks.fanout, 'Worker', {'boom', 'slow'})\n\
             assert(not ok, 'the fatal arm error reaches the caller')\n\
             local a = models.infer('after')\n\
             return 'caught:' .. a",
        ),
        (
            "### Worker",
            "local a = models.infer(item .. ':1')\n\
             if item == 'boom' then error('fatal arm error') end\n\
             return a",
        ),
    ]);
    let trace = scheduler_scenario(md).chat(&scripted).run();

    assert_eq!(trace.text(), "caught:after-answer");
    assert_eq!(
        request_prompts(&scripted),
        vec!["boom:1", "slow:1", "after"]
    );
}

#[test]
fn a_caught_fanout_failure_joins_canceled_arms_before_later_store_access() {
    let scripted = ScriptedChat::new(vec![text("boom-answer")]);
    let md = sections(&[
        (
            "Parent",
            "local ok, err = pcall(tasks.fanout, 'Worker', {'slow', 'boom'})\n\
             assert(not ok, 'the fatal arm error reaches the caller')\n\
             local seen = store.read('shared.txt')\n\
             store.write('shared.txt', seen .. ':after')\n\
             return store.read('shared.txt')",
        ),
        (
            "### Worker",
            "if item == 'slow' then store.write('shared.txt', 'from-slow') end\n\
             local _ = models.infer(item .. ':1')\n\
             if item == 'boom' then error('fatal arm error') end\n\
             return 'slow'",
        ),
    ]);
    let mut rig = Rig::start(
        scheduler_scenario(md)
            .chat(&scripted)
            .hold(|effect| matches!(effect, Effect::Chat { .. })),
    );
    rig.settle();
    rig.release(asks("boom:1"));
    let rig = rig.finish();

    assert_eq!(rig.trace().text(), "from-slow:after");
}

#[test]
fn cancellation_while_suspended_in_a_fanout_arm_cancels_the_run() {
    let md = sections(&[
        (
            "Parent",
            "local r = tasks.fanout('Worker', {'one', 'two'})\n\
             return r[1].text",
        ),
        ("### Worker", "return models.infer('hang ' .. item)"),
    ]);
    let mut rig =
        Rig::start(scheduler_scenario(md).hold(|effect| matches!(effect, Effect::Chat { .. })));
    rig.settle();
    rig.cancel();
    let rig = rig.finish();

    assert!(rig.trace().error().is_canceled());
    assert_eq!(issued_prompts(&rig), vec!["hang one", "hang two"]);
    assert_eq!(terminal_count(rig.trace(), task_started), 2);
    assert_eq!(
        terminal_count(rig.trace(), make_task_canceled_error)
            + terminal_count(rig.trace(), task_failed)
            + terminal_count(rig.trace(), task_succeeded),
        0
    );
    assert_eq!(terminal_count(rig.trace(), task_abandoned_by_run_end), 2);
}

#[test]
fn a_spawn_failure_mid_fanout_cancels_the_queued_arms() {
    let scripted = ScriptedChat::new(vec![text("after-answer")]);
    let md = sections(&[
        (
            "Parent",
            "local ok, err = pcall(tasks.fanout, 'Worker', {'one', 'two', 'three'})\n\
             assert(not ok, 'the spawn failure reaches the caller')\n\
             return 'caught:' .. models.infer('after')",
        ),
        ("### Worker", "return 'worked:' .. item"),
    ]);
    let mut rig = Rig::start(scheduler_scenario(md).chat(&scripted));
    rig.scheduler_for_test().set_max_chains_for_test(2);
    let mut rig = rig.finish();

    assert_eq!(rig.trace().text(), "caught:after-answer");
    assert_eq!(request_prompts(&scripted), vec!["after"]);
    assert_eq!(
        rig.task_state_for_test(&task("0.0")),
        Some(TaskState::Canceled)
    );
    assert_eq!(
        terminal_count(rig.trace(), task_started)
            + terminal_count(rig.trace(), make_task_canceled_error)
            + terminal_count(rig.trace(), task_succeeded),
        0
    );
    assert!(
        !rig.trace()
            .records()
            .iter()
            .any(|record| record.section == "Worker"
                && record.detail == detail::LUA_CHUNK_STARTED.to_string())
    );
}

#[test]
fn unknown_effect_ids_and_invalid_deliveries_fail_with_internal_errors() {
    let ask_md = one_section("return models.infer('ask')");
    let mut rig = Rig::start(scheduler_scenario(&ask_md).chat(&ScriptedChat::new(vec![])));
    rig.run_for_test()
        .resume(EffectId(u64::MAX), EffectAnswer::Timer);
    let rig = rig.finish();
    assert!(
        rig.trace().error().code == ErrorCode::Internal
            && rig.trace().error().message.contains("did not issue")
    );

    let mut rig = Rig::start(scheduler_scenario(&ask_md).chat(&ScriptedChat::new(vec![])));
    let phantom = EffectId(u64::MAX);
    rig.scheduler_for_test().abort_effect_for_test(phantom);
    assert!(!rig.scheduler_for_test().orphaned_for_test(phantom));
    rig.run_for_test().resume(phantom, EffectAnswer::Timer);
    let rig = rig.finish();
    assert!(
        rig.trace().error().code == ErrorCode::Internal
            && rig.trace().error().message.contains("did not issue")
    );

    let mut rig = Rig::start(scheduler_scenario(one_section("return 'done'")));
    for delivery in rig
        .scheduler_for_test()
        .answer_unsuspended_for_test()
        .expect("the chain starts")
    {
        assert!(
            matches!(&delivery, Err(error) if error.code == ErrorCode::Internal && error.message.contains("suspended block"))
        );
    }

    let mut rig = Rig::start(
        scheduler_scenario(&ask_md).hold(|effect| matches!(effect, Effect::Chat { .. })),
    );
    rig.settle();
    let ([first, second], holds_first) = rig.scheduler_for_test().deliver_twice_for_test();
    assert!(first.is_ok());
    assert!(matches!(&second, Err(error) if error.code == ErrorCode::Internal));
    assert!(holds_first);
}

#[test]
fn fanout_arm_failing_with_substitution_while_sibling_is_live_preserves_code_and_child_location() {
    let md = PromptSource::new()
        .name("fanout-subst-fail")
        .section("Main", "return tasks.fanout('Worker', {'slow', 'fail'})")
        .prose(
            "### Worker",
            "```lua\nif item == 'slow' then\n  return models.infer('wait')\nend\n```\n\n\
             Bad: {{ghost}}\n\n\
             ```lua\nreturn prose\n```",
        )
        .build();
    let trace = scheduler_scenario(md).run();
    let err = trace.error();
    assert_eq!(err.code, ErrorCode::Substitution);
    assert_eq!(err.at.as_ref().map(|loc| loc.start_line.get()), Some(21));
}

#[path = "failures-script-tools.rs"]
mod script_tools;
