//! The wait, status, note, and cancel arms: `tasks.join_any` is the one
//! scheduler wait primitive and `tasks.join` is Lua over it (reporting
//! a failed member without raising); `tasks.status` reads a parked and a
//! finished task; `tasks.ready`, `tasks.pending`, `tasks.note`, and
//! `tasks.cancel` round-trip; ownership is enforced (`make_task_not_owned_error`,
//! with the self exception for `status` and `note`); a delivered task's
//! second wait raises the `task_consumed` code; cancel is idempotent and reports
//! `TaskCanceled` exactly once.

use runvil_engine_types::event::Event;
use runvil_vfs::VfsOp;

use super::context::task;
use super::scheduler::{asks, is_timer, scheduler_scenario};
use super::tasks::assert_aborted_with_its_owner;
use super::*;
use crate::VfsRequest;
use crate::execute::scheduler::test_hooks::TaskState;
use crate::test_support::rig::Rig;

/// A prompt whose first section `Main` drives the tasks it spawns over the
/// remaining `sections`.
pub(super) fn main_with_tasks(main: &str, sections: &[(&str, &str)]) -> Scenario {
    let mut all = vec![("Main", main)];
    all.extend_from_slice(sections);
    scheduler_scenario(sections_prompt(&all))
}

#[test]
fn join_reports_a_failed_member_without_raising() {
    let scenario = main_with_tasks(
        "local a = tasks.spawn('../Alpha')\n\
         local b = tasks.spawn('../Beta')\n\
         local results = tasks.join({ b, a })\n\
         assert(#results == 2, 'two results')\n\
         assert(results[1].task == b.task, 'input order: beta first')\n\
         assert(results[1].ok == false, 'beta failed')\n\
         assert(results[1].result.kind == 'lua', results[1].result.kind)\n\
         assert(tostring(results[1].result):find('beta boom', 1, true), tostring(results[1].result))\n\
         assert(results[2].task == a.task, 'input order: alpha second')\n\
         assert(results[2].ok == true, 'alpha succeeded')\n\
         assert(results[2].result == 'alpha text', results[2].result)\n\
         return 'done'",
        &[
            ("Alpha", "return 'alpha text'"),
            ("Beta", "error('beta boom')"),
        ],
    );
    assert_eq!(
        scenario.run().text(),
        "done",
        "join never raises for a member"
    );
}

#[test]
fn join_fills_every_position_of_a_member_named_twice() {
    let scenario = main_with_tasks(
        "local a = tasks.spawn('../Alpha')\n\
         local b = tasks.spawn('../Beta')\n\
         local results = tasks.join({ a, b, a })\n\
         assert(#results == 3, 'three positions, got ' .. #results)\n\
         local count = 0\n\
         for _ in ipairs(results) do count = count + 1 end\n\
         assert(count == 3, 'ipairs walks every position, got ' .. count)\n\
         assert(results[1].task == a.task and results[3].task == a.task, 'alpha at both ends')\n\
         assert(results[1].ok and results[1].result == 'alpha', tostring(results[1].result))\n\
         assert(results[3].ok and results[3].result == 'alpha', tostring(results[3].result))\n\
         assert(results[1] ~= results[3], 'each position is its own handle')\n\
         assert(results[2].task == b.task and results[2].result == 'beta', tostring(results[2].result))\n\
         return 'done'",
        &[("Alpha", "return 'alpha'"), ("Beta", "return 'beta'")],
    );
    assert_eq!(
        scenario.run().text(),
        "done",
        "a duplicated member is waited on once"
    );
}

#[test]
fn join_matches_padded_decimal_task_ids_to_their_canonical_delivery() {
    let scenario = main_with_tasks(
        "local a = tasks.spawn('../Alpha')\n\
         local b = tasks.spawn('../Beta')\n\
         local invalid = '00.0004294967296'\n\
         local ok, err = pcall(tasks.join, { invalid }, { timeout = 30 })\n\
         assert(not ok and tostring(err):find(invalid, 1, true), tostring(err))\n\
         local results, expired = tasks.join({ '000.00', a, { task = '00.000' } }, { timeout = 30 })\n\
         assert(not expired and #results == 3)\n\
         for _, entry in ipairs(results) do\n\
           assert(entry.task == a.task and entry.ok and entry.result == 'alpha')\n\
         end\n\
         assert(results[1] ~= results[2] and results[2] ~= results[3])\n\
         local rest = tasks.join({ '00.001' })\n\
         assert(rest[1].task == b.task and rest[1].result == 'beta')\n\
         return 'done'",
        &[("Alpha", "return 'alpha'"), ("Beta", "return 'beta'")],
    );
    let rig = Rig::run(scenario.hold(is_timer));
    assert_eq!(rig.trace().text(), "done");
}

#[test]
fn join_any_returns_the_first_finished_member_and_the_rest_keep_running() {
    let scenario = main_with_tasks(
        "local a = tasks.spawn('../Alpha')\n\
         local b = tasks.spawn('../Beta')\n\
         local first, ok, result = tasks.join_any({ a, b })\n\
         assert(first.task == a.task, 'alpha finishes first, got ' .. first.task)\n\
         assert(ok and result == 'alpha', tostring(result))\n\
         assert(tasks.ready(a), 'alpha is ready')\n\
         local second, ok2, result2 = tasks.join_any({ b })\n\
         assert(second.task == b.task and ok2 and result2 == 'beta', tostring(result2))\n\
         local c = tasks.spawn('../Alpha')\n\
         local d = tasks.spawn('../Alpha')\n\
         store.exists('park')\n\
         assert(tasks.ready(c) and tasks.ready(d), 'both have finished')\n\
         local third = tasks.join_any({ d, c })\n\
         assert(third.task == d.task, 'the first in set order, got ' .. third.task)\n\
         return 'done'",
        &[
            ("Alpha", "return 'alpha'"),
            ("Beta", "store.write('park', 'x')\nreturn 'beta'"),
        ],
    );
    assert_eq!(scenario.run().text(), "done");
}

#[test]
fn status_reads_a_queued_a_parked_and_a_finished_task() {
    let scripted = ScriptedChat::new(vec![text("slow answer")]);
    let scenario = main_with_tasks(
        "local function sorted_keys(tbl)\n\
           local keys = {}\n\
           for k in pairs(tbl) do keys[#keys + 1] = k end\n\
           table.sort(keys)\n\
           return table.concat(keys, ',')\n\
         end\n\
         local t = tasks.spawn('../Child')\n\
         local fresh = tasks.status(t)\n\
         log('fresh state=' .. fresh.state .. ' section=' .. tostring(fresh.section)\n\
           .. ' blocked=' .. tostring(fresh.blocked))\n\
         store.write('park', 'x')\n\
         local parked = tasks.status(t)\n\
         log('parked target=' .. parked.target .. ' state=' .. parked.state\n\
           .. ' ok=' .. tostring(parked.ok) .. ' section=' .. tostring(parked.section)\n\
           .. ' blocked=' .. tostring(parked.blocked) .. ' turns=' .. parked.turns\n\
           .. ' tasks=' .. #parked.tasks .. ' depth=' .. parked.depth\n\
           .. ' note=' .. tostring(parked.note))\n\
         log('parked keys=' .. sorted_keys(parked))\n\
         local _, ok, result = tasks.join_any({ t })\n\
         assert(ok and result == 'slow answer', tostring(result))\n\
         local done = tasks.status(t)\n\
         log('done state=' .. done.state .. ' ok=' .. tostring(done.ok)\n\
           .. ' section=' .. tostring(done.section) .. ' blocked=' .. tostring(done.blocked)\n\
           .. ' turns=' .. done.turns .. ' note=' .. tostring(done.note))\n\
         log('done keys=' .. sorted_keys(done))\n\
         local nested = call('../Caller')\n\
         log('nested depth=' .. nested)\n\
         return 'done'",
        &[
            (
                "Child",
                "tasks.note('first note')\n\
                 tasks.note('working')\n\
                 return models.infer('slow please')",
            ),
            (
                "Caller",
                "local t = tasks.spawn('../Leaf')\n\
                 tasks.join({ t })\n\
                 return tasks.status(t).depth",
            ),
            ("Leaf", "return 'leaf'"),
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
            "fresh state=running section=nil blocked=queued",
            "parked target=Child state=running ok=nil section=Child blocked=chat \
             turns=0 tasks=0 depth=1 note=working",
            "parked keys=blocked,depth,note,section,state,target,tasks,turns",
            "done state=done ok=true section=nil blocked=nil turns=1 note=working",
            "done keys=depth,note,ok,state,target,tasks,turns",
            "nested depth=2",
        ]
    );
}

#[test]
fn status_reports_no_block_for_a_task_whose_answer_arrived() {
    let scripted = ScriptedChat::new(vec![text("slow answer")]);
    let scenario = main_with_tasks(
        "local t = tasks.spawn('../Child')\n\
         local first = tasks.join_any({ t }, { timeout = 30 })\n\
         assert(first == nil, 'the timer fires first')\n\
         local s = tasks.status(t)\n\
         log('state=' .. s.state .. ' section=' .. tostring(s.section)\n\
           .. ' blocked=' .. tostring(s.blocked) .. ' turns=' .. s.turns)\n\
         local _, ok, result = tasks.join_any({ t })\n\
         assert(ok and result == 'slow answer', tostring(result))\n\
         return 'done'",
        &[("Child", "return models.infer('slow please')")],
    );
    let slow = asks("slow please");
    let mut rig = Rig::start(
        scenario
            .chat(&scripted)
            .hold(move |effect| is_timer(effect) || slow(effect)),
    );
    rig.settle();
    rig.release(is_timer);
    rig.release(asks("slow please"));
    let rig = rig.finish();
    assert_eq!(rig.trace().text(), "done");
    assert_eq!(
        rig.trace().lua_logs("Main"),
        ["state=running section=Child blocked=nil turns=1"]
    );
}

#[test]
fn a_non_owner_is_refused_with_task_not_owned() {
    let scenario = main_with_tasks(
        "local t = tasks.spawn('../Child')\n\
         local sibling = tasks.spawn('../Sibling')\n\
         assert(sibling.task == '0.1', sibling.task)\n\
         local ok, err = pcall(tasks.cancel, '9.9')\n\
         assert(not ok and err.kind == 'task_not_owned', tostring(err))\n\
         assert(err.task == '9.9', tostring(err.task))\n\
         local _, ok2, result = tasks.join_any({ t })\n\
         assert(ok2, tostring(result))\n\
         tasks.join_any({ sibling })\n\
         return result",
        &[
            (
                "Child",
                "local me = sys.taskid\n\
                 tasks.note('hello from ' .. me)\n\
                 local s = tasks.status(me)\n\
                 assert(s.note == 'hello from ' .. me, tostring(s.note))\n\
                 local ok, err = pcall(tasks.cancel, me)\n\
                 assert(not ok and err.kind == 'task_not_owned', tostring(err))\n\
                 local ok2, err2 = pcall(tasks.join_any, { me })\n\
                 assert(not ok2 and err2.kind == 'task_not_owned', tostring(err2))\n\
                 local ok3, err3 = pcall(tasks.ready, me)\n\
                 assert(not ok3 and err3.kind == 'task_not_owned', tostring(err3))\n\
                 for _, check in ipairs({ { 'ready', tasks.ready }, { 'status', tasks.status } }) do\n\
                   local ok4, err4 = pcall(check[2], '0.1')\n\
                   assert(not ok4 and err4.kind == 'task_not_owned', check[1] .. ': ' .. tostring(err4))\n\
                   assert(err4.task == '0.1', check[1] .. ': ' .. tostring(err4.task))\n\
                 end\n\
                 return 'refused:' .. tostring(err) .. '|' .. tostring(err2)",
            ),
            ("Sibling", "return 'sibling'"),
        ],
    );
    let trace = scenario.run();
    let out = trace.text();
    assert!(out.starts_with("refused:"), "{out}");
    assert!(out.contains("0.0"), "{out}");
}

#[test]
fn waiting_on_a_delivered_task_raises_task_consumed() {
    let scenario = main_with_tasks(
        "local t = tasks.spawn('../Child')\n\
         local _, ok, result = tasks.join_any({ t })\n\
         assert(ok and result == 'once', tostring(result))\n\
         assert(tasks.ready(t), 'a delivered task is ready')\n\
         local ok2, err = pcall(tasks.join_any, { t })\n\
         assert(not ok2, 'the second wait fails')\n\
         return err.kind .. '|' .. err.task .. '|' .. tostring(err)",
        &[("Child", "return 'once'")],
    );
    let trace = scenario.run();
    let (kind, rest) = trace.text().split_once('|').expect("kind|task|message");
    let (task_field, message) = rest.split_once('|').expect("task|message");
    assert_eq!(kind, "task_consumed");
    assert_eq!(task_field, "0.0");
    assert!(message.contains("0.0"), "{message}");
}

#[test]
fn cancel_ends_a_parked_task_idempotently_and_reports_task_canceled_once() {
    let parked_write = |effect: &Effect| {
        matches!(
            effect,
            Effect::Vfs(VfsRequest { op: VfsOp::Write { path, .. }, .. })
                if path == "child-park" || path == "grandchild-park"
        )
    };
    let scenario = main_with_tasks(
        "local t = tasks.spawn('../Child')\n\
         store.exists('park')\n\
         tasks.cancel(t)\n\
         tasks.cancel(t)\n\
         store.exists('park')\n\
         local s = tasks.status(t)\n\
         log('state=' .. s.state .. ' ok=' .. tostring(s.ok))\n\
         assert(tasks.ready(t), 'a canceled task is ready')\n\
         local _, ok, err = tasks.join_any({ t })\n\
         assert(not ok and err.kind == 'canceled', tostring(err))\n\
         assert(err.task == t.task, tostring(err.task))\n\
         assert(err.reason == nil, 'a canceled delivery leaves reason nil')\n\
         assert(#tasks.pending() == 0, 'nothing is pending')\n\
         return 'done'",
        &[
            (
                "Child",
                "tasks.spawn('../Grandchild')\nstore.write('child-park', 'x')\nreturn 'never'",
            ),
            (
                "Grandchild",
                "store.write('grandchild-park', 'x')\nreturn 'never'",
            ),
        ],
    );
    let mut rig = Rig::start(scenario.hold(parked_write));
    while !rig
        .events()
        .iter()
        .any(|event| matches!(event, Event::TaskCanceled { .. }))
    {
        assert!(rig.step(), "the run stopped before the child's cancel");
    }
    let mut rig = rig.finish();
    assert_eq!(rig.trace().text(), "done");
    let effects = rig.trace().effects();
    for parked in ["child-park", "grandchild-park"] {
        assert!(
            effects.iter().any(|(effect, answer)| matches!(
                effect,
                EffectRecord::Vfs { op: VfsOp::Write { path, .. }, .. } if path == parked
            ) && *answer == AnswerRecord::Dropped),
            "the cancel withdrew the held write of {parked}: {effects:?}"
        );
    }
    assert_eq!(
        rig.task_state_for_test(&task("0.0")),
        Some(TaskState::Canceled)
    );
    assert_eq!(
        rig.task_state_for_test(&task("0.0.0")),
        Some(TaskState::Abandoned)
    );
    let trace = rig.trace();
    assert_eq!(trace.lua_logs("Main"), ["state=canceled ok=false"]);
    let records = trace.observations();
    assert_eq!(
        records
            .iter()
            .filter(|(section, event)| {
                section == "Child" && *event == Observation::TaskCanceled { task: task("0.0") }
            })
            .count(),
        1,
        "the cancellation reports exactly once under the target: {records:?}"
    );
    let canceled = Observation::TaskCanceled { task: task("0.0") };
    let observations = trace.task_observations(&task("0.0"));
    assert!(
        matches!(
            observations.as_slice(),
            [Observation::TaskStarted { .. }, terminal] if *terminal == canceled
        ),
        "a canceled task reports no other terminal event: {observations:?}"
    );
    assert_aborted_with_its_owner(trace, &task("0.0.0"), "Grandchild", "Child", &canceled);
}

#[test]
fn pending_lists_the_callers_live_tasks_in_spawn_order() {
    let scenario = main_with_tasks(
        "local a = tasks.spawn('../Parked')\n\
         local b = tasks.spawn('../Quick')\n\
         local c = tasks.spawn('../Parked')\n\
         tasks.join_any({ b })\n\
         local live = tasks.pending()\n\
         assert(#live == 2, 'two live tasks, got ' .. #live)\n\
         assert(live[1].task == a.task and live[2].task == c.task, live[1].task .. ',' .. live[2].task)\n\
         local ok1, e1 = pcall(tasks.pending, {})\n\
         assert(not ok1 and e1.kind == 'lua', tostring(e1))\n\
         local ok2, e2 = pcall(tasks.pending, { origin = 'author' })\n\
         assert(not ok2 and e2.kind == 'lua', tostring(e2))\n\
         local ok3, e3 = pcall(tasks.pending, nil, {})\n\
         assert(not ok3 and e3.kind == 'lua', tostring(e3))\n\
         for _, t in ipairs(live) do tasks.cancel(t) end\n\
         return tostring(e1) .. '|' .. tostring(e2) .. '|' .. tostring(e3)",
        &[
            (
                "Parked",
                "store.write('park-' .. sys.id, 'x')\nreturn 'never'",
            ),
            ("Quick", "return 'quick'"),
        ],
    );
    assert_eq!(
        scenario.run().text(),
        "tasks.pending takes no arguments, got table|tasks.pending takes no arguments, got table|\
         tasks.pending takes no arguments, got table"
    );
}

#[test]
fn the_waits_old_names_are_not_defined() {
    let scenario = main_with_tasks(
        "local a = tasks.spawn('../Child')\n\
         local b = tasks.spawn('../Child')\n\
         local ok1, e1 = pcall(tasks.when_any, { a })\n\
         local ok2, e2 = pcall(tasks.when_all, { b })\n\
         tasks.cancel(a)\n\
         tasks.cancel(b)\n\
         return tostring(ok1) .. '|' .. tostring(ok2) .. '|' .. type(e1) .. '|' .. type(e2)",
        &[("Child", "return 'child'")],
    );
    assert_eq!(scenario.run().text(), "false|false|string|string");
}

#[test]
fn the_wait_shims_validate_their_arguments_at_the_call_site() {
    let scenario = main_with_tasks(
        "local ok1, e1 = pcall(tasks.join_any, {})\n\
         assert(not ok1 and e1.kind == 'lua', tostring(e1))\n\
         local ok2, e2 = pcall(tasks.join_any, 'nope')\n\
         assert(not ok2 and e2.kind == 'lua', tostring(e2))\n\
         local ok3, e3 = pcall(tasks.cancel, 42)\n\
         assert(not ok3 and e3.kind == 'lua', tostring(e3))\n\
         local ok4, e4 = pcall(tasks.status, 'not-an-id')\n\
         assert(not ok4 and e4.kind == 'lua', tostring(e4))\n\
         local ok5, e5 = pcall(tasks.note, 7)\n\
         assert(not ok5 and e5.kind == 'lua', tostring(e5))\n\
         local ok6, e6 = pcall(tasks.pending, { origin = 'robot' })\n\
         assert(not ok6 and e6.kind == 'lua', tostring(e6))\n\
         return tostring(e1) .. '|' .. tostring(e2) .. '|' .. tostring(e3) .. '|' .. tostring(e4)\n\
           .. '|' .. tostring(e5) .. '|' .. tostring(e6)",
        &[],
    );
    let trace = scenario.run();
    let out = trace.text();
    let parts: Vec<&str> = out.split('|').collect();
    assert_eq!(parts.len(), 6, "{out}");
    assert!(parts[0].contains("at least one task"), "{out}");
    assert!(parts[1].contains("set of tasks"), "{out}");
    assert!(parts[2].contains("Task handle or task id"), "{out}");
    assert!(parts[3].contains("not-an-id"), "{out}");
    assert!(parts[4].contains("must be a string"), "{out}");
    assert_eq!(
        parts[5], "tasks.pending takes no arguments, got table",
        "{out}"
    );
}
