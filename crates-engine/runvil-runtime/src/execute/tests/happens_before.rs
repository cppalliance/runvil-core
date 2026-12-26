//! The happens-before trace tests: each trace is driven under the serial
//! driver (three answer batchings) and on the rig with a seeded
//! effect-completion shuffle, asserting that the store verdicts and
//! contents never change with the interleaving.

use runvil_prompt::test_support::one_section;
use runvil_types::Error;
use runvil_vfs::Store;

use crate::test_support::rig::{Rig, RigTrace};
use crate::test_support::scenario::{Batching, drive_batched, fresh_store_view};
use crate::test_support::seeded::Seeded;

use super::scheduler::{asks, scheduler_scenario};
use super::*;

const SEVEN_PARTS: &str = "part a\n\npart b\n\npart c\n\npart d\n\npart e\n\npart f\n\npart g";

const BATCHINGS: [Batching; 3] = [
    Batching::OnePerStep,
    Batching::AllAtOnce,
    Batching::Reversed,
];

const SEEDS: [u64; 3] = [1, 2, 3];

#[track_caller]
fn serial_results(
    scenario: impl Fn() -> Scenario,
) -> Vec<(Batching, Result<String, Error>, Store)> {
    let mut results = Vec::new();
    for batching in BATCHINGS {
        let run = scenario().into_run();
        let store = run.store_for_test();
        results.push((batching, drive_batched(run, batching).result, store));
    }
    results
}

#[track_caller]
fn shuffled_results(scenario: impl Fn() -> Scenario) -> Vec<(Seeded, RigTrace)> {
    let mut results = Vec::new();
    for seed in SEEDS {
        results.push((Seeded::new(seed), Rig::shuffled(scenario(), seed)));
    }
    results
}

fn ok_text(result: &Result<String, Error>) -> Option<&str> {
    result.as_ref().ok().map(String::as_str)
}

fn is_determinism(result: &Result<String, Error>) -> bool {
    matches!(
        result,
        Err(error) if error.code == ErrorCode::Determinism
            && error.located_message().starts_with("store determinism violation: ")
    )
}

#[track_caller]
fn assert_every_interleaving_reads(scenario: impl Fn() -> Scenario, expected: &str) {
    assert_every_interleaving_leaves(scenario, expected, None);
}

#[track_caller]
fn assert_every_interleaving_leaves(
    scenario: impl Fn() -> Scenario,
    expected: &str,
    file: Option<(&str, &str)>,
) {
    for (batching, result, store) in serial_results(&scenario) {
        assert_eq!(
            ok_text(&result),
            Some(expected),
            "under {batching:?}: {result:?}"
        );
        if let Some((path, contents)) = file {
            let left =
                fresh_store_view(&store, "after the run").and_then(|view| view.read_string(path));
            assert_eq!(
                left.as_deref().ok(),
                Some(contents),
                "{path} under {batching:?}: {left:?}"
            );
        }
    }
    for (seeded, rig) in shuffled_results(&scenario) {
        let result = rig.trace().result();
        seeded.check_eq(&ok_text(result), &Some(expected), format!("{result:?}"));
        if let Some((path, contents)) = file {
            let left = rig.trace().read(path);
            seeded.check_eq(
                &left.as_deref().ok(),
                &Some(contents),
                format!("{path}: {left:?}"),
            );
        }
    }
}

#[track_caller]
fn assert_every_interleaving_conflicts(scenario: impl Fn() -> Scenario) {
    for (batching, result, _) in serial_results(&scenario) {
        assert!(
            is_determinism(&result),
            "under {batching:?}, expected determinism, got {result:?}"
        );
    }
    for (seeded, rig) in shuffled_results(&scenario) {
        let result = rig.trace().result();
        seeded.check(
            is_determinism(result),
            format!("expected determinism, got {result:?}"),
        );
    }
}

#[test]
fn a_seven_arm_fanout_merges_its_partitions_in_every_interleaving() {
    let md = sections_prompt(&[
        (
            "Parent",
            "local topics = { 'a', 'b', 'c', 'd', 'e', 'f', 'g' }\n\
             local results = tasks.fanout('Worker', topics)\n\
             local parts = {}\n\
             for i = 1, #results do parts[i] = store.read('research/' .. i .. '.md') end\n\
             store.write('research.md', table.concat(parts, '\\n\\n'))\n\
             return store.read('research.md')",
        ),
        (
            "### Worker",
            "store.write('research/' .. sys.index .. '.md', 'part ' .. item)\n\
             return 'ok'",
        ),
    ]);
    let fanout = || scheduler_scenario(&md);
    assert_every_interleaving_leaves(fanout, SEVEN_PARTS, Some(("research.md", SEVEN_PARTS)));
    assert!(
        shuffled_results(fanout).iter().any(|(_, rig)| {
            rig.trace()
                .effects()
                .iter()
                .map(|(effect, _)| effect)
                .ne(rig.issued())
        }),
        "no seed in {SEEDS:?} answered the arms' effects out of issue order"
    );
}

#[test]
fn the_freeform_pattern_merges_by_index_in_every_interleaving() {
    let md = sections_prompt(&[
        (
            "Parent",
            "local topics = { 'a', 'b', 'c', 'd', 'e', 'f', 'g' }\n\
             local set = {}\n\
             for i, topic in ipairs(topics) do\n\
               set[i] = tasks.spawn('Worker', { item = topic, index = i })\n\
             end\n\
             tasks.join(set)\n\
             local parts = {}\n\
             for i = 1, #set do parts[i] = store.read('research/' .. i .. '.md') end\n\
             store.write('research.md', table.concat(parts, '\\n\\n'))\n\
             return store.read('research.md')",
        ),
        (
            "### Worker",
            "store.write('research/' .. sys.index .. '.md', 'part ' .. item)\n\
             return 'ok'",
        ),
    ]);
    assert_every_interleaving_leaves(
        || scheduler_scenario(&md),
        SEVEN_PARTS,
        Some(("research.md", SEVEN_PARTS)),
    );
}

#[test]
fn the_pipeline_pattern_orders_the_summary_after_the_gather_in_every_interleaving() {
    let md = sections_prompt(&[
        (
            "Parent",
            "local g = tasks.spawn('Gather')\n\
             tasks.join({ g })\n\
             local s = tasks.spawn('Summarize')\n\
             tasks.join({ s })\n\
             return store.read('summary.md')",
        ),
        (
            "### Gather",
            "store.write('gathered.md', 'gathered content')\n\
             return 'done'",
        ),
        (
            "### Summarize",
            "local content = store.read('gathered.md')\n\
             store.write('summary.md', 'summary of: ' .. content)\n\
             return 'done'",
        ),
    ]);
    assert_every_interleaving_reads(|| scheduler_scenario(&md), "summary of: gathered content");
}

#[test]
fn join_any_joins_the_task_it_returns_and_only_that_task() {
    let arm_lua = "store.write(item .. '.txt', 'written by ' .. item)\n\
                   return models.infer('arm ' .. item)";
    let pass_md = sections_prompt(&[
        (
            "Main",
            "local a = tasks.spawn('../Arm', { item = 'a' })\n\
             local b = tasks.spawn('../Arm', { item = 'b' })\n\
             local first, ok, result = tasks.join_any({ a, b })\n\
             assert(ok, tostring(result))\n\
             if first.task == a.task then return store.read('a.txt') end\n\
             return store.read('b.txt')",
        ),
        ("Arm", arm_lua),
    ]);
    let fail_md = sections_prompt(&[
        (
            "Main",
            "local a = tasks.spawn('../Arm', { item = 'a' })\n\
             local b = tasks.spawn('../Arm', { item = 'b' })\n\
             local first, ok, result = tasks.join_any({ a, b })\n\
             assert(ok, tostring(result))\n\
             if first.task == a.task then return store.read('b.txt') end\n\
             return store.read('a.txt')",
        ),
        ("Arm", arm_lua),
    ]);
    let script = || ScriptedChat::new(vec![text("ra"), text("rb")]);
    let pass = || scheduler_scenario(&pass_md).chat(&script());
    let legal = |result: &Result<String, Error>| {
        matches!(ok_text(result), Some("written by a" | "written by b"))
    };
    for (batching, result, _) in serial_results(pass) {
        assert!(legal(&result), "under {batching:?}: {result:?}");
    }
    for (seeded, rig) in shuffled_results(pass) {
        let result = rig.trace().result();
        seeded.check(legal(result), format!("{result:?}"));
    }
    assert_every_interleaving_conflicts(|| scheduler_scenario(&fail_md).chat(&script()));
}

#[test]
fn one_root_identity_spans_the_preamble_and_the_section_after_it() {
    let md = sections_prompt(&[
        (
            "",
            "store.write('config.md', 'configured')\n\
             var.t = tasks.spawn('../Task')",
        ),
        (
            "Result",
            "local cfg = store.read('config.md')\n\
             assert(cfg == 'configured', cfg)\n\
             local _, ok, result = tasks.join_any({ var.t })\n\
             assert(ok and result == 'task done', tostring(result))\n\
             return cfg .. '/' .. store.read('t.txt')",
        ),
        (
            "Task",
            "store.write('t.txt', 'task wrote')\n\
             return 'task done'",
        ),
    ]);
    assert_every_interleaving_reads(|| scheduler_scenario(&md), "configured/task wrote");
}

#[test]
fn a_timed_join_joins_the_members_it_delivers_and_a_later_join_the_rest() {
    let pass_md = sections_prompt(&[
        (
            "Main",
            "local b = tasks.spawn('../Quick')\n\
             local _, ok, result = tasks.join_any({ b })\n\
             assert(ok and result == 'quick arm', tostring(result))\n\
             local btext = store.read('b.txt')\n\
             local a = tasks.spawn('../Slow')\n\
             tasks.join({ a }, { timeout = 0.05 })\n\
             local ok2 = pcall(tasks.join_any, { a })\n\
             local atext = store.read('a.txt')\n\
             return btext .. '|' .. atext",
        ),
        (
            "Slow",
            "store.write('a.txt', 'slow arm')\nreturn 'slow arm'",
        ),
        (
            "Quick",
            "store.write('b.txt', 'quick arm')\nreturn 'quick arm'",
        ),
    ]);
    assert_every_interleaving_reads(|| scheduler_scenario(&pass_md), "quick arm|slow arm");

    let fail_md = sections_prompt(&[
        (
            "Main",
            "local a = tasks.spawn('../Slow')\n\
             tasks.join({ a }, { timeout = 0.05 })\n\
             return store.read('a.txt')",
        ),
        (
            "Slow",
            "store.write('a.txt', 'slow arm')\n\
             return models.infer('slow')",
        ),
    ]);
    assert_every_interleaving_conflicts(|| scheduler_scenario(&fail_md).hold(asks("slow")));
}

#[test]
fn a_canceled_tasks_partial_write_is_readable_after_the_join() {
    let flat = sections_prompt(&[
        (
            "Main",
            "local a = tasks.spawn('../Task')\n\
             store.exists('p1')\n\
             store.exists('p2')\n\
             tasks.cancel(a)\n\
             tasks.join_any({ a })\n\
             return store.read('partial.txt')",
        ),
        (
            "Task",
            "store.write('partial.txt', 'partial')\n\
             return models.infer('slow')",
        ),
    ]);
    let nested = sections_prompt(&[
        (
            "Main",
            "local arm = tasks.spawn('../Arm')\n\
             local _, ok, result = tasks.join_any({ arm })\n\
             assert(ok and result == 'arm done', tostring(result))\n\
             return store.read('partial.txt')",
        ),
        (
            "Arm",
            "local a = tasks.spawn('../Task')\n\
             store.exists('p1')\n\
             store.exists('p2')\n\
             tasks.cancel(a)\n\
             return 'arm done'",
        ),
        (
            "Task",
            "store.write('partial.txt', 'partial')\n\
             return models.infer('slow')",
        ),
    ]);
    assert_every_interleaving_reads(|| scheduler_scenario(&flat).hold(asks("slow")), "partial");
    assert_every_interleaving_reads(|| scheduler_scenario(&nested).hold(asks("slow")), "partial");
}

#[test]
fn every_interleaving_starts_from_an_empty_store() {
    let md = one_section(
        "local seen = store.exists('left.txt')\n\
         store.write('left.txt', 'x')\n\
         if seen then return 'present' end\n\
         return 'absent'",
    );
    assert_every_interleaving_reads(|| scheduler_scenario(&md), "absent");
}

#[test]
fn a_tasks_write_after_tasks_reply_conflicts_even_when_delivered_late() {
    let md = sections_prompt(&[
        (
            "Main",
            "local w = tasks.spawn('../Worker')\n\
             tasks.send(w, 'second')\n\
             store.exists('p1')\n\
             store.exists('p2')\n\
             local _, ok, reply = tasks.join_any({ w })\n\
             assert(ok and reply == 'first', tostring(reply))\n\
             assert(store.read('first.txt') == '1')\n\
             local _ = store.exists('second.txt')\n\
             tasks.send(w, 'stop')\n\
             local _, ok2, done = tasks.join_any({ w })\n\
             assert(ok2, tostring(done))\n\
             return done",
        ),
        (
            "Worker",
            "store.write('first.txt', '1')\n\
             local msg = tasks.reply('first')\n\
             assert(msg == 'second')\n\
             store.write('second.txt', '2')\n\
             local stop = tasks.receive()\n\
             assert(stop == 'stop')\n\
             return 'done'",
        ),
    ]);
    assert_every_interleaving_conflicts(|| scheduler_scenario(&md));
}

#[path = "happens_before-concurrency.rs"]
mod concurrency;
