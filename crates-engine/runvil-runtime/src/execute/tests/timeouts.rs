//! Timeouts on the wait shims: `opts.timeout` on `tasks.join_any` returns
//! `nil` when the internal timer wins and the members keep running; on
//! `tasks.join` it returns `results, timed_out` with the unfinished members
//! absent.

use std::num::NonZeroUsize;

use super::context::task;
use super::scheduler::{asks, ceiling, is_timer, issued_prompts};
use super::waits::main_with_tasks;
use super::*;
use crate::execute::scheduler::test_hooks::TaskState;
use crate::test_support::rig::Rig;

#[test]
fn join_any_returns_nil_when_the_timer_wins_and_the_member_keeps_running() {
    let scripted = ScriptedChat::new(vec![text("slow answer")]);
    let scenario = main_with_tasks(
        "local t = tasks.spawn('../Child')\n\
         local first, ok, result = tasks.join_any({ t }, { timeout = 0.05 })\n\
         log('timed out first=' .. tostring(first) .. ' ok=' .. tostring(ok) .. ' result=' .. tostring(result))\n\
         local s = tasks.status(t)\n\
         log('after state=' .. s.state .. ' blocked=' .. tostring(s.blocked))\n\
         assert(#tasks.pending() == 1, 'the child is the only pending task')\n\
         local second, ok2, result2 = tasks.join_any({ t })\n\
         assert(second.task == t.task and ok2 and result2 == 'slow answer', tostring(result2))\n\
         return 'done'",
        &[("Child", "return models.infer('slow please')")],
    );
    let mut rig = Rig::start(scenario.chat(&scripted).hold(asks("slow please")));
    rig.settle();
    rig.release(asks("slow please"));
    let mut rig = rig.finish();
    assert_eq!(rig.trace().text(), "done", "a timed-out wait leaks nothing");
    assert_eq!(
        rig.trace().lua_logs("Main"),
        [
            "timed out first=nil ok=nil result=nil",
            "after state=running blocked=chat",
        ]
    );
    assert_eq!(
        rig.task_state_for_test(&task("0.1")),
        Some(TaskState::Delivered { ok: true })
    );
    assert!(rig.trace().task_observations(&task("0.1")).is_empty());
}

#[test]
fn join_any_cancels_the_timer_when_a_member_wins() {
    let scenario = main_with_tasks(
        "local t = tasks.spawn('../Child')\n\
         local first, ok, result = tasks.join_any({ t }, { timeout = 30 })\n\
         assert(first.task == t.task and ok and result == 'quick', tostring(result))\n\
         assert(#tasks.pending() == 0, 'nothing is pending')\n\
         return 'done'",
        &[("Child", "return 'quick'")],
    );
    let mut rig = Rig::run(scenario.hold(is_timer));
    assert_eq!(rig.trace().text(), "done");
    assert_eq!(
        rig.task_state_for_test(&task("0.1")),
        Some(TaskState::Canceled)
    );
    assert!(rig.trace().task_observations(&task("0.1")).is_empty());
}

#[test]
fn a_send_to_the_internal_timer_of_a_timed_join_any_raises_task_not_owned() {
    let send = "local ok, err = pcall(tasks.send, '0.1', 'x')\n";
    let scenario = main_with_tasks(
        &format!(
            "local t = tasks.spawn('../Child')\n\
             tasks.join_any({{ t }}, {{ timeout = 30 }})\n\
             {send}\
             return tostring(ok) .. ' ' .. err.kind"
        ),
        &[("Child", "return 'quick'")],
    );
    let mut rig = Rig::run(scenario.hold(is_timer));
    assert_eq!(rig.trace().text(), "false task_not_owned");
    assert_eq!(
        rig.task_state_for_test(&task("0.1")),
        Some(TaskState::Canceled)
    );

    let scripted = ScriptedChat::new(vec![text("slow answer")]);
    let scenario = main_with_tasks(
        &format!(
            "local t = tasks.spawn('../Child')\n\
             tasks.join_any({{ t }}, {{ timeout = 0.05 }})\n\
             {send}\
             tasks.join_any({{ t }})\n\
             return tostring(ok) .. ' ' .. err.kind"
        ),
        &[("Child", "return models.infer('slow please')")],
    );
    let mut rig = Rig::start(scenario.chat(&scripted).hold(asks("slow please")));
    rig.settle();
    rig.release(asks("slow please"));
    let mut rig = rig.finish();
    assert_eq!(rig.trace().text(), "false task_not_owned");
    assert_eq!(
        rig.task_state_for_test(&task("0.1")),
        Some(TaskState::Delivered { ok: true })
    );
}

#[test]
fn author_task_operations_reject_an_internal_timer_id_with_task_not_owned() {
    let scenario = main_with_tasks(
        "local t = tasks.spawn('../Child')\n\
         tasks.join_any({ t }, { timeout = 30 })\n\
         local checks = {\n\
           { 'status', function() return tasks.status('0.1') end },\n\
           { 'ready', function() return tasks.ready('0.1') end },\n\
           { 'cancel', function() return tasks.cancel('0.1') end },\n\
           { 'join_any', function() return tasks.join_any({ '0.1' }) end },\n\
           { 'join', function() return tasks.join({ '0.1' }) end },\n\
           { 'join_timeout', function() return tasks.join({ '0.1' }, { timeout = 30 }) end },\n\
         }\n\
         local out = {}\n\
         for _, check in ipairs(checks) do\n\
           local ok, err = pcall(check[2])\n\
           assert(not ok and err.kind == 'task_not_owned', check[1] .. ': ' .. tostring(err))\n\
           out[#out + 1] = check[1] .. '=' .. err.kind\n\
         end\n\
         return table.concat(out, ' ')",
        &[("Child", "return 'quick'")],
    );
    let mut rig = Rig::run(scenario.hold(is_timer));
    assert_eq!(
        rig.trace().text(),
        "status=task_not_owned ready=task_not_owned cancel=task_not_owned \
         join_any=task_not_owned join=task_not_owned join_timeout=task_not_owned"
    );
    assert_eq!(
        rig.task_state_for_test(&task("0.1")),
        Some(TaskState::Canceled)
    );
    assert_eq!(
        rig.task_state_for_test(&task("0.2")),
        None,
        "tasks.join({{ '0.1' }}, {{ timeout = 30 }}) validated remaining before starting a timer"
    );
}

#[test]
fn join_returns_timed_out_with_the_unfinished_members_absent() {
    let scripted = ScriptedChat::new(vec![text("slow answer")]);
    let scenario = main_with_tasks(
        "local q = tasks.spawn('../Quick')\n\
         local s = tasks.spawn('../Slow')\n\
         local results, timed_out = tasks.join({ q, s }, { timeout = 0.05 })\n\
         log('timed_out=' .. tostring(timed_out) .. ' n=' .. #results\n\
           .. ' quick=' .. tostring(results[1] and results[1].result)\n\
           .. ' slow=' .. tostring(results[2]))\n\
         assert(tasks.status(s).state == 'running', 'slow keeps running')\n\
         local rest, timed_out2 = tasks.join({ s })\n\
         log('rest timed_out=' .. tostring(timed_out2) .. ' slow=' .. tostring(rest[1].result))\n\
         return 'done'",
        &[
            ("Quick", "return 'quick'"),
            ("Slow", "return models.infer('slow please')"),
        ],
    );
    let mut rig = Rig::start(scenario.chat(&scripted).hold(asks("slow please")));
    rig.settle();
    rig.release(asks("slow please"));
    let rig = rig.finish();
    assert_eq!(rig.trace().text(), "done");
    assert_eq!(
        rig.trace().lua_logs("Main"),
        [
            "timed_out=true n=1 quick=quick slow=nil",
            "rest timed_out=false slow=slow answer",
        ]
    );
}

#[test]
fn join_cancels_the_timer_when_every_member_finishes() {
    let scenario = main_with_tasks(
        "local a = tasks.spawn('../Alpha')\n\
         local b = tasks.spawn('../Beta')\n\
         local results, timed_out = tasks.join({ a, b }, { timeout = 30 })\n\
         assert(timed_out == false, 'no timeout')\n\
         assert(#results == 2 and results[1].result == 'alpha' and results[2].result == 'beta')\n\
         assert(#tasks.pending() == 0, 'nothing is pending')\n\
         return 'done'",
        &[("Alpha", "return 'alpha'"), ("Beta", "return 'beta'")],
    );
    let mut rig = Rig::run(scenario.hold(is_timer));
    assert_eq!(rig.trace().text(), "done");
    assert_eq!(
        rig.task_state_for_test(&task("0.2")),
        Some(TaskState::Canceled)
    );
}

#[test]
fn the_timer_is_invisible_to_pending_and_to_a_status_tasks_list() {
    let scripted = ScriptedChat::new(vec![text("slow answer")]);
    let scenario = main_with_tasks(
        "local c = tasks.spawn('../Child')\n\
         store.write('park', 'x')\n\
         local s = tasks.status(c)\n\
         log('child blocked=' .. tostring(s.blocked) .. ' tasks=' .. #s.tasks .. ' first=' .. tostring(s.tasks[1]))\n\
         local _, ok, result = tasks.join_any({ c })\n\
         assert(ok, tostring(result))\n\
         return result",
        &[
            (
                "Child",
                "local g = tasks.spawn('../Grandchild')\n\
                 local first = tasks.join_any({ g }, { timeout = 30 })\n\
                 assert(first.task == g.task, 'the grandchild wins')\n\
                 return 'child done'",
            ),
            ("Grandchild", "return models.infer('slow please')"),
        ],
    );
    let slow = asks("slow please");
    let mut rig = Rig::start(
        scenario
            .chat(&scripted)
            .hold(move |effect| is_timer(effect) || slow(effect)),
    );
    rig.settle();
    rig.release(asks("slow please"));
    let rig = rig.finish();
    assert_eq!(rig.trace().text(), "child done");
    assert_eq!(
        rig.trace().lua_logs("Main"),
        ["child blocked=tasks tasks=1 first=0.0.0"]
    );
}

#[test]
fn the_timeout_option_is_validated_at_the_call_site() {
    let scenario = main_with_tasks(
        "local t = tasks.spawn('../Child')\n\
         local ok1, e1 = pcall(tasks.join_any, { t }, { timeout = 'soon' })\n\
         assert(not ok1 and e1.kind == 'lua', tostring(e1))\n\
         local ok2, e2 = pcall(tasks.join, { t }, { timeout = -1 })\n\
         assert(not ok2 and e2.kind == 'lua', tostring(e2))\n\
         local ok3, e3 = pcall(tasks.join_any, { t }, 'opts')\n\
         assert(not ok3 and e3.kind == 'lua', tostring(e3))\n\
         local ok4, e4 = pcall(tasks.join_any, { t }, { timeout = 0/0 })\n\
         assert(not ok4 and e4.kind == 'lua', tostring(e4))\n\
         local _, ok, result = tasks.join_any({ t })\n\
         assert(ok and result == 'quick', tostring(result))\n\
         return tostring(e1) .. '|' .. tostring(e2) .. '|' .. tostring(e3) .. '|' .. tostring(e4)",
        &[("Child", "return 'quick'")],
    );
    let mut rig = Rig::run(scenario);
    let out = rig.trace().text();
    let parts: Vec<&str> = out.split('|').collect();
    assert_eq!(parts.len(), 4, "{out}");
    assert!(parts[0].contains("timeout must be a number"), "{out}");
    assert!(parts[1].contains("-1"), "{out}");
    assert!(parts[2].contains("opts must be a table"), "{out}");
    assert!(parts[3].contains("timeout"), "{out}");
    assert_eq!(rig.task_state_for_test(&task("0.1")), None);
}

#[test]
fn a_wait_with_an_option_it_does_not_take_is_refused_and_starts_no_timer() {
    let scenario = main_with_tasks(
        "local t = tasks.spawn('../Child')\n\
         local ok1, e1 = pcall(tasks.join_any, { t }, { timout = 5 })\n\
         assert(not ok1 and e1.kind == 'lua', tostring(e1))\n\
         local ok2, e2 = pcall(tasks.join, { t }, { timeout = 5, mode = 'all' })\n\
         assert(not ok2 and e2.kind == 'lua', tostring(e2))\n\
         local _, ok, result = tasks.join_any({ t })\n\
         assert(ok and result == 'quick', tostring(result))\n\
         return tostring(e1) .. '|' .. tostring(e2)",
        &[("Child", "return 'quick'")],
    );
    let mut rig = Rig::run(scenario);
    let out = rig.trace().text();
    let parts: Vec<&str> = out.split('|').collect();
    assert_eq!(parts.len(), 2, "{out}");
    assert!(
        parts[0].contains("tasks.join_any: unknown key \"timout\"; the accepted key is timeout"),
        "{out}"
    );
    assert!(
        parts[1].contains("tasks.join: unknown key \"mode\"; the accepted key is timeout"),
        "{out}"
    );
    assert_eq!(rig.task_state_for_test(&task("0.1")), None);
}

#[test]
fn timed_wait_inside_a_task_under_concurrency_one_wakes_and_cancels_slow_child() {
    let scripted = ScriptedChat::new(vec![]);
    let scenario = main_with_tasks(
        "local outer = tasks.spawn('../Outer')\n\
         local _, ok, result = tasks.join_any({ outer })\n\
         assert(ok, tostring(result))\n\
         return result",
        &[
            (
                "Outer",
                "local slow = tasks.spawn('../Slow')\n\
                 local winner = tasks.join_any({ slow }, { timeout = 0.05 })\n\
                 assert(winner == nil, 'timer must win over blocked child')\n\
                 tasks.cancel(slow)\n\
                 local _, ok, err = tasks.join_any({ slow })\n\
                 assert(not ok and err.kind == 'canceled', tostring(err))\n\
                 return 'timed-out-and-canceled'",
            ),
            ("Slow", "return models.infer('slow child')"),
        ],
    );
    let limits = RunLimits {
        max_concurrency: NonZeroUsize::MIN,
        ..RunLimits::default()
    };
    let mut rig = Rig::start(
        scenario
            .limits(limits)
            .chat(&scripted)
            .hold(|effect| asks("slow child")(effect) || is_timer(effect)),
    );
    rig.settle();
    assert_eq!(
        rig.scheduler_for_test().task_state_for_test(&task("0.0.0")),
        Some(TaskState::Running)
    );
    rig.release(is_timer);
    rig.settle();
    assert_eq!(
        rig.scheduler_for_test().task_state_for_test(&task("0.0.0")),
        Some(TaskState::Canceled)
    );
    assert_eq!(rig.finish().trace().text(), "timed-out-and-canceled");
}

#[test]
fn fired_timer_recovery_waits_for_the_childs_slot_before_starting_another_round() {
    assert_recovery_waits_for_slot(false);
}

#[test]
fn dropped_timer_recovery_waits_for_the_childs_slot_before_starting_another_round() {
    assert_recovery_waits_for_slot(true);
}

fn assert_recovery_waits_for_slot(dropped: bool) {
    let scripted = ScriptedChat::new(vec![text("child"), text("second"), text("fresh")]);
    let scenario = main_with_tasks(
        "local outer = tasks.spawn('../Outer')\n\
             local fresh = tasks.spawn('../Fresh')\n\
             local results = tasks.join({ outer, fresh })\n\
             assert(results[1].ok, tostring(results[1].result))\n\
             return results[1].result .. ':' .. results[2].result",
        &[
            (
                "Outer",
                &format!(
                    "local slow = tasks.spawn('../Slow')\n\
                         local ok, result = pcall(tasks.join_any, {{ slow }}, {{ timeout = 1 }})\n\
                         assert(ok == {fired})\n\
                         if ok then assert(result == nil) else assert(result.kind == 'canceled') end\n\
                         assert(tasks.status(slow).blocked == 'chat')\n\
                         local next = models.infer('second')\n\
                         local _, done, answer = tasks.join_any({{ slow }})\n\
                         assert(done, tostring(answer))\n\
                         return answer .. ':' .. next",
                    fired = !dropped,
                ),
            ),
            ("Slow", "return models.infer('child')"),
            ("Fresh", "return models.infer('fresh')"),
        ],
    );
    let mut rig = Rig::start(
        scenario
            .limits(ceiling(1))
            .chat(&scripted)
            .hold(|effect| asks("child")(effect) || is_timer(effect)),
    );
    rig.settle();
    if dropped {
        rig.drop_held(is_timer);
    } else {
        rig.release(is_timer);
    }
    rig.settle();
    assert!(
        scripted.requests().is_empty(),
        "the only slot belongs to the child"
    );
    rig.release(asks("child"));
    let rig = rig.finish();
    assert_eq!(issued_prompts(&rig), ["child", "second", "fresh"]);
    assert_eq!(rig.trace().text(), "child:second:fresh");
}

#[test]
fn a_nested_timeout_can_cancel_and_return_before_its_caller_needs_the_slot() {
    let scripted = ScriptedChat::new(vec![text("held"), text("next")]);
    let scenario = main_with_tasks(
        "local outer = tasks.spawn('../Outer')\n\
         local other = tasks.spawn('../Other')\n\
         local results = tasks.join({ outer, other })\n\
         assert(results[1].ok, tostring(results[1].result))\n\
         return results[1].result",
        &[
            ("Outer", "return call('../Middle')"),
            (
                "Middle",
                "assert(call('../Inner') == 'recovered')\n\
                 return models.infer('next')",
            ),
            (
                "Inner",
                "local slow = tasks.spawn('../Slow')\n\
                 assert(tasks.join_any({ slow }, { timeout = 1 }) == nil)\n\
                 tasks.cancel(slow)\n\
                 local _, ok, err = tasks.join_any({ slow })\n\
                 assert(not ok and err.kind == 'canceled')\n\
                 return 'recovered'",
            ),
            ("Slow", "return tasks.receive()"),
            ("Other", "return models.infer('held')"),
        ],
    );
    let mut rig = Rig::start(
        scenario
            .limits(ceiling(1))
            .chat(&scripted)
            .hold(|effect| asks("held")(effect) || is_timer(effect)),
    );
    rig.settle();
    rig.release(is_timer);
    rig.settle();
    assert_eq!(
        rig.scheduler_for_test()
            .task_state_for_test(&task("0.0.0.0.0")),
        Some(TaskState::Canceled)
    );
    assert!(scripted.requests().is_empty());
    rig.release(asks("held"));
    let rig = rig.finish();
    assert_eq!(issued_prompts(&rig), ["held", "next"]);
    assert_eq!(rig.trace().text(), "next");
}

#[test]
fn aborting_recovery_discards_the_queued_request() {
    let scripted = ScriptedChat::new(vec![text("go")]);
    let scenario = main_with_tasks(
        "local outer = tasks.spawn('../Outer')\n\
         models.infer('gate')\n\
         local status = tasks.status(outer)\n\
         assert(status.note == 'recovered' and status.blocked == 'queued')\n\
         tasks.cancel(outer)\n\
         return 'canceled'",
        &[
            (
                "Outer",
                "local slow = tasks.spawn('../Slow')\n\
                 tasks.join_any({ slow }, { timeout = 1 })\n\
                 tasks.note('recovered')\n\
                 store.write('deferred', 'text')\n\
                 return models.infer('unexpected')",
            ),
            ("Slow", "return models.infer('child')"),
        ],
    );
    let mut rig = Rig::start(
        scenario
            .limits(ceiling(1))
            .chat(&scripted)
            .hold(|effect| asks("child")(effect) || asks("gate")(effect) || is_timer(effect)),
    );
    rig.settle();
    rig.release(is_timer);
    rig.settle();
    rig.release(asks("gate"));
    let rig = rig.finish();
    assert_eq!(rig.trace().text(), "canceled");
    assert_eq!(rig.issued().len(), 3, "only the gate, timer and child");
}

#[test]
fn dropped_timer_while_owner_is_queued_between_join_rounds_raises_canceled() {
    assert_timer_between_join_rounds(true);
}

#[test]
fn fired_timer_between_join_rounds_preserves_the_delivered_result() {
    assert_timer_between_join_rounds(false);
}

fn assert_timer_between_join_rounds(dropped: bool) {
    let scripted = ScriptedChat::new(vec![text("go"), text("fast-done"), text("watcher-done")]);
    let scenario = main_with_tasks(
        "local watcher = tasks.spawn('../Watcher')\n\
         local outer = tasks.spawn('../Outer')\n\
         models.infer('ready_to_send')\n\
         tasks.send(watcher, 'wake')\n\
         local _, ok, err = tasks.join_any({ outer })\n\
         local _, wok, wres = tasks.join_any({ watcher })\n\
         assert(wok and wres == 'watcher-done', tostring(wres))\n\
         return tostring(ok) .. ':' .. (ok and tostring(err) or err.kind)",
        &[
            ("Watcher", "tasks.receive()\nreturn models.infer('watcher')"),
            (
                "Outer",
                "local fast = tasks.spawn('../Fast')\n\
                 local slow = tasks.spawn('../Slow')\n\
                 local results, timed_out = tasks.join({ fast, slow }, { timeout = 30 })\n\
                 tasks.cancel(slow)\n\
                 tasks.join_any({ slow })\n\
                 return 'returned:' .. tostring(timed_out) .. ':' .. tostring(results[1].result)",
            ),
            ("Fast", "return models.infer('fast')"),
            ("Slow", "return models.infer('slow')"),
        ],
    );
    let limits = RunLimits {
        max_concurrency: NonZeroUsize::MIN,
        ..RunLimits::default()
    };
    let mut rig = Rig::start(scenario.limits(limits).chat(&scripted).hold(|effect| {
        asks("ready_to_send")(effect)
            || asks("fast")(effect)
            || asks("watcher")(effect)
            || is_timer(effect)
    }));
    rig.settle();
    rig.release(asks("ready_to_send"));
    rig.settle();
    rig.release(asks("fast"));
    rig.settle();
    if dropped {
        rig.drop_held(is_timer);
    } else {
        rig.release(is_timer);
    }
    rig.settle();
    assert_eq!(
        rig.scheduler_for_test().task_state_for_test(&task("0.1")),
        Some(TaskState::Delivered { ok: !dropped })
    );
    rig.release(asks("watcher"));
    let expected = if dropped {
        "false:canceled"
    } else {
        "true:returned:true:fast-done"
    };
    assert_eq!(rig.finish().trace().text(), expected);
}
