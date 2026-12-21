//! The task arena and `tasks.spawn`: a spawn returns to its caller before
//! the child chain runs, a finished child moves its entry to `Done` and
//! reports its terminal task observation, `TaskStarted` reports the spawn
//! seeds the child then sees (`args`, `item`, `sys.index`, `var`, its own
//! `sys.taskid`), and spawn shares `call`'s target resolution and depth cap.
//! The chain-end rules sit in `chain_end`.

use runvil_engine_types::ids::{AbandonReason, TaskId};
use runvil_prompt::test_support::PromptSource;

use super::context::task;
use super::scheduler::scheduler_scenario;
use super::*;
use crate::execute::scheduler::test_hooks::TaskState;
use crate::test_support::rig::Rig;

/// Asserts that `task`, which reports under `section`, ended with the
/// stop of the task that owned it: it started, then reported one
/// terminal, an abandonment naming its owner's abort, before
/// `owner_terminal`, which its owner reported under `owner_section`.
#[track_caller]
pub(super) fn assert_aborted_with_its_owner(
    trace: &Trace,
    task: &TaskId,
    section: &str,
    owner_section: &str,
    owner_terminal: &Observation,
) {
    let aborted = Observation::TaskAbandoned {
        task: task.clone(),
        reason: AbandonReason::OwnerAborted,
    };
    let observations = trace.task_observations(task);
    assert!(
        matches!(
            observations.as_slice(),
            [Observation::TaskStarted { .. }, terminal] if *terminal == aborted
        ),
        "task {task} started, then its one terminal names its owner's abort: {observations:?}"
    );
    assert!(
        trace.observation_position(section, &aborted)
            < trace.observation_position(owner_section, owner_terminal),
        "task {task} reports its terminal before its owner's own: {:?}",
        trace.observations()
    );
}

#[test]
fn spawn_returns_to_its_caller_before_the_child_runs() {
    let md = sections_prompt(&[
        (
            "Spawner",
            "local t = tasks.spawn('../Child')\n\
             log('spawned ' .. t.task)\n\
             store.write('park', 'x')\n\
             return 'done'",
        ),
        ("Child", "log('child ran')"),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    let trace = rig.trace();
    assert_eq!(trace.text(), "done", "the spawner's return ends the run");

    let spawned =
        trace.observation_position("Spawner", &Observation::Lua("spawned 0.0".to_owned()));
    let child_ran = trace.observation_position("Child", &Observation::Lua("child ran".to_owned()));
    assert!(
        spawned < child_ran,
        "the spawner continues past `spawn` before the child's first block runs: {:?}",
        trace.observations()
    );
    let child_started = trace.observation_position("Child", &detail::SECTION_STARTED);
    assert!(
        spawned < child_started,
        "the child's section is not even entered until the spawner suspends: {:?}",
        trace.observations()
    );
}

#[test]
fn a_finished_child_moves_its_entry_to_done_and_reports_task_succeeded() {
    let md = sections_prompt(&[
        (
            "Spawner",
            "tasks.spawn('../Child')\n\
             store.write('park', 'x')\n\
             return 'done'",
        ),
        ("Child", "return 'child result'"),
    ]);
    let mut rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "done", "the run completes");
    assert_eq!(
        rig.task_state_for_test(&task("0.0")),
        Some(TaskState::Done { ok: true }),
        "the child's completion moves its entry to Done"
    );
    let trace = rig.trace();
    let started = trace.observation_position(
        "Spawner",
        &Observation::TaskStarted {
            task: task("0.0"),
            target: "Child".to_owned(),
            args: None,
            item: None,
            index: None,
            var: json!({}),
        },
    );
    let succeeded =
        trace.observation_position("Child", &Observation::TaskSucceeded { task: task("0.0") });
    assert!(started < succeeded, "started precedes succeeded");
    let resumed = trace.observation_position("Spawner", &detail::LUA_CHUNK_SUCCEEDED);
    assert!(
        succeeded < resumed,
        "the child ran to completion while the spawner was parked: {:?}",
        trace.observations()
    );
}

#[test]
fn a_failed_child_moves_its_entry_to_done_and_reports_task_failed() {
    let md = sections_prompt(&[
        (
            "Spawner",
            "tasks.spawn('../Child')\n\
             store.write('park', 'x')\n\
             return 'done'",
        ),
        ("Child", "error('child boom')"),
    ]);
    let mut rig = Rig::run(scheduler_scenario(md));
    assert_eq!(
        rig.trace().text(),
        "done",
        "a task's failure is the task's outcome, not the run's"
    );
    assert_eq!(
        rig.task_state_for_test(&task("0.0")),
        Some(TaskState::Done { ok: false }),
        "a failed child's entry is Done with a failed outcome"
    );
    let trace = rig.trace();
    trace.observation_position("Child", &Observation::TaskFailed { task: task("0.0") });
    let records = trace.observations();
    assert!(
        !records
            .iter()
            .any(|(_, event)| matches!(event, Observation::TaskSucceeded { .. })),
        "a failed task never reports success: {records:?}"
    );
}

#[test]
fn task_started_includes_the_spawn_seeds_and_the_child_sees_them() {
    let md = sections_prompt(&[
        (
            "Spawner",
            "var.k = 1\n\
             log('root taskid=' .. sys.taskid)\n\
             tasks.spawn('../Child', { args = { topic = 'child args' }, item = { name = 'alpha' }, index = 7 })\n\
             store.write('park', 'x')\n\
             return 'done'",
        ),
        (
            "Child",
            "log('taskid=' .. sys.taskid .. ' id=' .. sys.id .. ' index=' .. sys.index\n\
               .. ' item=' .. item.name .. ' topic=' .. args.topic .. ' k=' .. tostring(var.k))",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    let trace = rig.trace();
    assert_eq!(trace.text(), "done", "the run completes");

    trace.observation_position(
        "Spawner",
        &Observation::TaskStarted {
            task: task("0.0"),
            target: "Child".to_owned(),
            args: Some(json!({ "topic": "child args" })),
            item: Some(json!({ "name": "alpha" })),
            index: Some(7),
            var: json!({ "k": 1 }),
        },
    );
    assert_eq!(trace.lua_logs("Spawner"), ["root taskid=0"]);
    assert_eq!(
        trace.lua_logs("Child"),
        ["taskid=0.0 id=0.0.0 index=7 item=alpha topic=child args k=1"]
    );
}

#[test]
fn spawned_task_persists_item_and_sys_index_across_fallthrough_and_jump() {
    let md = PromptSource::new()
        .section(
            "Spawner",
            "local t = tasks.spawn('StepOne', { item = { name = 'alpha', meta = { tag = 'v2' } }, index = 7 })\n\
             local _, ok, res = tasks.join_any({ t })\n\
             assert(ok, tostring(res))\n\
             return res",
        )
        .prose(
            "### StepOne",
            "S1:{{ item.name }}/{{ item.meta.tag }}@{{ sys.index }}\n\n\
             ```lua\n\
             var.seen = prose .. '[' .. item.name .. ':' .. sys.index .. ']'\n\
             ```",
        )
        .prose(
            "### StepTwo",
            "S2:{{ item.name }}@{{ sys.index }}\n\n\
             ```lua\n\
             var.seen = var.seen .. '->' .. prose\n\
             jump('../StepThree')\n\
             ```",
        )
        .section("### Unused", "error('jump must skip Unused')")
        .prose(
            "### StepThree",
            "S3:{{ item.meta.tag }}@{{ sys.index }}\n\n\
             ```lua\n\
             return var.seen .. '->' .. prose .. '[' .. item.meta.tag .. ':' .. sys.index .. ']'\n\
             ```",
        )
        .build();
    let rig = Rig::run(scheduler_scenario(&md));
    assert_eq!(
        rig.trace().text(),
        "S1:alpha/v2@7[alpha:7]->S2:alpha@7->S3:v2@7[v2:7]"
    );
}

#[test]
fn spawn_shares_calls_target_resolution_and_raises_at_the_call_site() {
    let md = sections_prompt(&[
        (
            "Spawner",
            "local ok_s, err_s = pcall(tasks.spawn, '../Missing'); \
             local ok_c, err_c = pcall(call, '../Missing')\n\
             assert(not ok_s and not ok_c, 'both resolutions fail')\n\
             assert(err_s.kind == 'lua', err_s.kind)\n\
             assert(tostring(err_s) == tostring(err_c), tostring(err_s) .. ' vs ' .. tostring(err_c))\n\
             return tostring(err_s)",
        ),
        ("Child", "return 'unused'"),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    let out = rig.trace().text();
    assert!(
        out.contains("section `../Missing` not found: `/Spawner` has no sibling `Missing`"),
        "unexpected message: {out}"
    );
}

#[test]
fn spawn_shares_calls_depth_cap() {
    let md = sections_prompt(&[
        (
            "Alpha",
            "local ok, err = pcall(tasks.spawn, '../Beta')\n\
             if not ok then log(tostring(err)) end\n\
             store.write('park-' .. sys.id, 'x')\n\
             return 'done'",
        ),
        (
            "Beta",
            "local ok, err = pcall(tasks.spawn, '../Alpha')\n\
             if not ok then log(tostring(err)) end\n\
             store.write('park-' .. sys.id, 'x')\n\
             return 'done'",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    let result = rig.trace().result();
    assert!(
        result.is_ok() || rig.trace().error().code == ErrorCode::TasksLive,
        "unexpected result: {result:?}"
    );

    let records = rig.trace().observations();
    let logged = format!(
        "prompt:10: {}",
        authored(ErrorCode::CallDepthExceeded, "recursion exceeded cap of 8")
    );
    let refusals = records
        .iter()
        .filter(|(_, event)| *event == Observation::Lua(logged.clone()))
        .count();
    assert_eq!(refusals, 1, "exactly one spawn is refused: {records:?}");
    let starts = records
        .iter()
        .filter(|(_, event)| matches!(event, Observation::TaskStarted { .. }))
        .count();
    assert_eq!(starts, 8, "depths 1 through 8 start; depth 9 is refused");
}

#[path = "tasks-chain-end.rs"]
mod chain_end;
