//! The chain-end rules: a chain ending with live tasks fails as
//! the `tasks_live` code naming the leaked ids (as the run's error at the root, as
//! the call's answer for a `call` chain), the leaked tasks are abandoned;
//! a running task's terminal names how its owner ended (returned, failed,
//! or exhausted its tool loop); a task spawned in the preamble belongs to
//! the root chain; an aborted chain's owned tasks abort with it.

use runvil_engine_types::ids::AbandonReason;
use runvil_prompt::test_support::prompt;

use super::*;
use crate::execute::tests::context::task;
use crate::execute::tests::fixtures::echo_tool;
use crate::execute::tests::models_loop::LOOP_TO_TEXT;
use crate::execute::tests::scheduler::asks;
use crate::test_support::rig::RigTrace;

const CHILD_PARKED_ON_STORE_WRITE: &str = "store.write('park-' .. sys.id, 'x')\nreturn 'never'";

fn no_task_reports(records: &[(String, Observation)]) -> bool {
    !records.iter().any(|(_, event)| {
        matches!(
            event,
            Observation::TaskStarted { .. }
                | Observation::TaskSucceeded { .. }
                | Observation::TaskFailed { .. }
                | Observation::TaskCanceled { .. }
                | Observation::TaskAbandoned { .. }
        )
    })
}

#[test]
fn a_chain_ending_with_live_author_tasks_fails_as_tasks_live_naming_the_ids() {
    let md = sections_prompt(&[
        (
            "Spawner",
            "tasks.spawn('../Child')\n\
             tasks.spawn('../Child')\n\
             return 'done'",
        ),
        ("Child", CHILD_PARKED_ON_STORE_WRITE),
    ]);
    let mut rig = Rig::run(scheduler_scenario(md));
    let error = rig.trace().error();

    assert_eq!(
        error,
        &crate::test_support::placed(
            crate::error::make_tasks_live_error(&[task("0.0"), task("0.1")]),
            10
        ),
        "leaked ids in spawn order, on the line that spawned the first"
    );
    let text = error.to_string();
    assert!(
        text.contains("0.0, 0.1"),
        "the message names the leaked ids: {text}"
    );
    for id in ["0.0", "0.1"] {
        assert_eq!(
            rig.task_state_for_test(&task(id)),
            Some(TaskState::Abandoned),
            "a leaked task's entry is Abandoned, not Done or Canceled"
        );
    }
    let records = rig.trace().observations();
    assert!(
        no_task_reports(&records),
        "a task that never ran reports no start and no terminal: {records:?}"
    );
}

#[test]
fn a_chain_failing_with_a_live_task_keeps_its_own_error_and_abandons_the_task() {
    let md = sections_prompt(&[
        (
            "Spawner",
            "tasks.spawn('../Child')\n\
             error('spawner boom')",
        ),
        ("Child", CHILD_PARKED_ON_STORE_WRITE),
    ]);
    let mut rig = Rig::run(scheduler_scenario(md));
    let error = rig.trace().error();

    assert!(
        error.code != ErrorCode::TasksLive,
        "a failing owner keeps its own error over the leak: {error:?}"
    );
    assert!(
        error.to_string().contains("spawner boom"),
        "the run's error is the spawner's: {error}"
    );
    assert_eq!(
        rig.task_state_for_test(&task("0.0")),
        Some(TaskState::Abandoned),
        "the task ended with its failed owner"
    );
    let records = rig.trace().observations();
    assert!(
        no_task_reports(&records),
        "a task that never ran reports no start and no terminal: {records:?}"
    );
}

const CHILD_PARKED_ON_HELD_ROUND: &str = "return models.infer('park')";

#[track_caller]
fn run_abandoning_a_running_task(scenario: Scenario, reason: AbandonReason) -> RigTrace {
    let mut rig = Rig::run(scenario.hold(asks("park")));
    assert_eq!(
        rig.task_state_for_test(&task("0.0")),
        Some(TaskState::Abandoned),
        "the running task ended with its owner"
    );
    let trace = rig.trace();
    let observations = trace.task_observations(&task("0.0"));
    assert!(
        matches!(
            observations.as_slice(),
            [Observation::TaskStarted { .. }, Observation::TaskAbandoned { reason: seen, .. }]
                if *seen == reason
        ),
        "the task started, then its one terminal names {reason:?}: {observations:?}"
    );
    let abandoned = Observation::TaskAbandoned {
        task: task("0.0"),
        reason,
    };
    trace.observation_position("Child", &abandoned);
    rig
}

#[test]
fn a_returning_owner_abandons_its_running_task_as_owner_returned() {
    let child = format!("tasks.spawn('../Grandchild')\n{CHILD_PARKED_ON_HELD_ROUND}");
    let md = sections_prompt(&[
        (
            "Spawner",
            "tasks.spawn('../Child')\n\
             store.write('own', 'x')\n\
             return 'done'",
        ),
        ("Child", &child),
        ("Grandchild", CHILD_PARKED_ON_HELD_ROUND),
    ]);
    let mut rig =
        run_abandoning_a_running_task(scheduler_scenario(md), AbandonReason::OwnerReturned);
    assert_eq!(
        rig.trace().error(),
        &crate::test_support::placed(crate::error::make_tasks_live_error(&[task("0.0")]), 10)
    );
    assert_eq!(
        rig.task_state_for_test(&task("0.0.0")),
        Some(TaskState::Abandoned),
        "the task under the abandoned task ended with it"
    );
    let returned = Observation::TaskAbandoned {
        task: task("0.0"),
        reason: AbandonReason::OwnerReturned,
    };
    assert_aborted_with_its_owner(
        rig.trace(),
        &task("0.0.0"),
        "Grandchild",
        "Child",
        &returned,
    );
}

#[test]
fn a_failing_owner_abandons_its_running_task_as_owner_failed() {
    let md = sections_prompt(&[
        (
            "Spawner",
            "tasks.spawn('../Child')\n\
             store.write('own', 'x')\n\
             error('spawner boom')",
        ),
        ("Child", CHILD_PARKED_ON_HELD_ROUND),
    ]);
    let rig = run_abandoning_a_running_task(scheduler_scenario(md), AbandonReason::OwnerFailed);
    let error = rig.trace().error();
    assert!(
        error.to_string().contains("spawner boom"),
        "the owner keeps its own error over the leak: {error}"
    );
}

#[test]
fn a_failed_owner_still_settles_all_its_running_children() {
    let md = sections_prompt(&[
        (
            "Spawner",
            "tasks.concurrency(2)\n\
             tasks.spawn('../Child')\n\
             tasks.spawn('../Child')\n\
             store.write('own', 'x')\n\
             error('owner failure')",
        ),
        ("Child", CHILD_PARKED_ON_HELD_ROUND),
    ]);
    let mut rig = Rig::run(scheduler_scenario(md).hold(asks("park")));
    assert!(rig.trace().error().to_string().contains("owner failure"));
    for id in ["0.0", "0.1"] {
        let child = task(id);
        assert_eq!(rig.task_state_for_test(&child), Some(TaskState::Abandoned));
        let events = rig.trace().task_observations(&child);
        assert!(
            matches!(
                events.as_slice(),
                [
                    Observation::TaskStarted { .. },
                    Observation::TaskAbandoned {
                        reason: AbandonReason::OwnerFailed,
                        ..
                    }
                ]
            ),
            "{id}: {events:?}"
        );
    }
}

#[test]
fn an_exhausted_tool_loop_abandons_its_running_task_as_tool_loop_exhausted() {
    let scripted = ScriptedChat::new(vec![calls(&[("call_0", "echo", "{\"value\":\"x\"}")])]);
    let owner = format!(
        "tasks.spawn('../Child')\n\
         store.write('own', 'x')\n\
         tools.offer('tools/echo')\n\
         {LOOP_TO_TEXT}"
    );
    let md = prompt(
        "max_tool_iterations: 1",
        &[("Spawner", &owner), ("Child", CHILD_PARKED_ON_HELD_ROUND)],
    );
    let scenario = scheduler_scenario(md)
        .offer("echo", echo_tool())
        .chat(&scripted);
    let rig = run_abandoning_a_running_task(scenario, AbandonReason::ToolLoopExhausted);
    let error = rig.trace().error();
    assert!(
        error == &crate::test_support::placed(runvil_lua::make_tool_loop_exhausted_error(), 15),
        "the owner's own error stands, on its loop's line: {error:?}"
    );
}

fn moving_spawner_prompt(movement: &str) -> String {
    let spawner = format!("tasks.spawn('../Child')\n{movement}");
    sections_prompt(&[
        ("Spawner", &spawner),
        ("Sibling", "return 'done'"),
        ("Child", CHILD_PARKED_ON_STORE_WRITE),
    ])
}

#[track_caller]
fn assert_task_outlives_movement(md: String) {
    let mut rig = Rig::run(scheduler_scenario(md));

    assert_eq!(
        rig.trace().error(),
        &crate::test_support::placed(crate::error::make_tasks_live_error(&[task("0.0")]), 10),
        "the walk still owns the task when the sibling returns, spawned on the spawner's line"
    );
    assert_eq!(
        rig.task_state_for_test(&task("0.0")),
        Some(TaskState::Abandoned),
        "the task ended with the chain, not with the section that spawned it"
    );
    let records = rig.trace().observations();
    assert!(
        no_task_reports(&records),
        "a task that never ran reports no start and no terminal: {records:?}"
    );
    rig.trace()
        .observation_position("Sibling", &detail::SECTION_STARTED);
}

#[test]
fn a_task_survives_its_spawning_sections_fall_through() {
    assert_task_outlives_movement(moving_spawner_prompt(""));
}

#[test]
fn a_task_survives_its_spawning_sections_jump() {
    assert_task_outlives_movement(moving_spawner_prompt("jump('../Sibling')"));
}

#[test]
fn a_call_chain_ending_with_a_live_task_answers_tasks_live_to_its_caller() {
    let md = sections_prompt(&[
        (
            "Main",
            "local ok, err = pcall(call, '../Leaky')\n\
             assert(not ok, 'the leaky call fails')\n\
             return err.kind .. '|' .. err.tasks .. '|' .. tostring(err)",
        ),
        ("Leaky", "tasks.spawn('../Child')\nreturn 'leaked'"),
        ("Child", "store.write('park', 'x')\nreturn 'never'"),
    ]);
    let mut rig = Rig::run(scheduler_scenario(md));
    let out = rig.trace().text();

    let (kind, rest) = out.split_once('|').expect("kind|tasks|message");
    let (tasks, message) = rest.split_once('|').expect("tasks|message");
    assert_eq!(kind, "tasks_live");
    assert_eq!(tasks, "0.0.0", "the call chain's spawn is its first child");
    assert!(
        message.contains("0.0.0"),
        "the message names the leaked id: {message}"
    );
    assert_eq!(
        rig.task_state_for_test(&task("0.0.0")),
        Some(TaskState::Abandoned),
        "the task ended with its owner's call chain"
    );
}

#[test]
fn a_fanout_arm_leaking_a_task_fails_on_the_arms_own_spawn_line() {
    let md = sections_prompt(&[
        ("Main", "return tasks.fanout('../Worker', {'only'})[1].text"),
        (
            "Worker",
            "local note = item\n\
             tasks.spawn('../Child')\n\
             return note",
        ),
        ("Child", "store.write('park', 'x')\nreturn 'never'"),
    ]);
    let trace = scheduler_scenario(md).run();

    let error = trace.error();
    assert_eq!(error.code, ErrorCode::TasksLive, "{error:?}");
    assert_eq!(
        error.at,
        at_line(17),
        "the Worker's `tasks.spawn` line, not Main's fanout line: {error:?}"
    );
    let message = error.located_message();
    assert!(
        message.ends_with(" (at prompt:17)"),
        "the located message ends with where it failed: {message}"
    );
}

#[test]
fn a_task_spawned_in_the_preamble_belongs_to_the_root_chain() {
    let md = sections_prompt(&[
        ("", "tasks.spawn('../Child')"),
        ("Main", "return 'done'"),
        ("Child", "store.write('park', 'x')\nreturn 'never'"),
    ]);
    let mut rig = Rig::run(scheduler_scenario(md));

    assert_eq!(
        rig.trace().error(),
        &crate::test_support::placed(crate::error::make_tasks_live_error(&[task("0.0")]), 8),
        "the chain owns the preamble's task and leaks it, placed on the preamble's spawn"
    );
    assert_eq!(
        rig.task_state_for_test(&task("0.0")),
        Some(TaskState::Abandoned)
    );
    let records = rig.trace().observations();
    assert!(
        no_task_reports(&records),
        "a task that never ran reports no start and no terminal: {records:?}"
    );
}

#[test]
fn aborting_a_chain_abandons_the_tasks_it_owns() {
    let md = sections_prompt(&[
        (
            "Main",
            "local ok, err = pcall(tasks.fanout, '../Worker', {'spawner', 'boom'})\n\
             assert(not ok, 'the fatal arm fails the fanout')\n\
             return tostring(err)",
        ),
        (
            "Worker",
            "if item == 'spawner' then\n\
               tasks.spawn('../Child')\n\
               store.write('park-' .. sys.id, 'x')\n\
               return 'never'\n\
             end\n\
             error('boom')",
        ),
        ("Child", "store.write('child-park', 'x')\nreturn 'never'"),
    ]);
    let mut rig = Rig::run(scheduler_scenario(md));
    let out = rig.trace().text();
    assert!(
        out.contains("boom"),
        "the caught fanout failure ends the run with the fatal arm's error: {out}"
    );

    assert_eq!(
        rig.task_state_for_test(&task("0.0.0")),
        Some(TaskState::Abandoned),
        "the aborted arm's task is Abandoned"
    );
    let records = rig.trace().observations();
    assert!(
        !records.iter().any(|(section, event)| section == "Child"
            && matches!(
                event,
                Observation::TaskStarted { .. }
                    | Observation::TaskSucceeded { .. }
                    | Observation::TaskFailed { .. }
                    | Observation::TaskCanceled { .. }
                    | Observation::TaskAbandoned { .. }
            )),
        "the abandoned task never ran, so it reports nothing: {records:?}"
    );
    assert!(
        !records
            .iter()
            .any(|(section, event)| section == "Child" && *event == detail::LUA_CHUNK_STARTED),
        "the abandoned task's chain never ran its block: {records:?}"
    );
    assert_eq!(
        records
            .iter()
            .filter(|(_, event)| *event == Observation::TaskCanceled { task: task("0.0") })
            .count(),
        1,
        "the fanout shim cancels the spawning arm exactly once: {records:?}"
    );
}
