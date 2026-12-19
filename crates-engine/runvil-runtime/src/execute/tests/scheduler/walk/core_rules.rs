//! The core walk rules: fall-through order, the generic result, `sys.id`
//! per section entry, `call` chains over off-walk siblings, `var` across
//! fall-through and into calls, the section boundaries fall-through
//! fires, and the root start's own enqueue.

use super::*;
use crate::execute::tests::context::sequence;

#[test]
fn the_root_start_runs_the_first_section_exactly_once_in_fall_through_order() {
    let md = sections(&[
        ("First", "store.append('order.txt', 'First\\n')"),
        (
            "Second",
            "store.append('order.txt', 'Second\\n')\n\
             return store.read('order.txt')",
        ),
    ]);
    let trace = scheduler_scenario(md).run();

    assert_eq!(trace.text(), "First\nSecond\n");
    let chunk_started = detail::LUA_CHUNK_STARTED.to_string();
    let started: Vec<String> = sequence(&trace)
        .into_iter()
        .filter(|(_, event)| *event == chunk_started)
        .map(|(section, _)| section)
        .collect();
    assert_eq!(started, ["First", "Second"]);
}

#[test]
fn generic_result_and_sys_id_increment_per_section() {
    assert_eq!(
        scheduler_scenario(sections(&[("Only", "local x = 1")]))
            .run()
            .text(),
        "done"
    );

    let md = sections(&[
        ("First", "local x = 1"),
        ("Second", "return tostring(sys.id)"),
    ]);
    assert_eq!(scheduler_scenario(md).run().text(), "0.1");
}

#[test]
fn call_chain_over_off_walk_siblings_returns_to_the_caller() {
    let md = sections(&[
        (
            "A",
            "local r = call('../S1')\n\
             store.append('order.txt', 'A:' .. r .. '\\n')",
        ),
        (
            "B",
            "store.append('order.txt', 'B\\n')\n\
             return store.read('order.txt')",
        ),
        ("S1", "store.append('order.txt', 'S1\\n')"),
        (
            "S2",
            "store.append('order.txt', 'S2\\n')\n\
             return 's2-reply'",
        ),
    ]);
    assert_eq!(
        scheduler_scenario(md).run().text(),
        "S1\nS2\nA:s2-reply\nB\n"
    );
}

#[test]
fn var_persists_across_sections_in_fall_through() {
    let md = sections(&[
        ("A", "var.from_a = 'a'"),
        (
            "B",
            "assert(var.from_a == 'a', 'fall-through keeps the walk var')\n\
             var.from_b = 'b'",
        ),
        ("C", "return var.from_a .. var.from_b"),
    ]);
    assert_eq!(scheduler_scenario(md).run().text(), "ab");
}

#[test]
fn call_clones_var_in_and_discards_child_writes() {
    let md = sections(&[
        (
            "Main",
            "var.shared = 'caller'\n\
             local r = call('../Sub')\n\
             assert(r == 'sub saw caller', 'the child reads the cloned var')\n\
             assert(var.child_write == nil, 'child writes must not reach the caller')\n\
             return 'ok'",
        ),
        (
            "Sub",
            "var.child_write = 'sub'\n\
             return 'sub saw ' .. var.shared",
        ),
    ]);
    assert_eq!(scheduler_scenario(md).run().text(), "ok");
}

#[test]
fn a_call_chain_counts_its_own_entries_and_the_outer_walk_resumes_its_own_sequence() {
    let md = sections(&[
        (
            "Main",
            "assert(sys.id == '0.0', 'the first section takes entry 0 of the root chain')\n\
             local r = call('../Sub')\n\
             store.append('order.txt', r .. '\\n')",
        ),
        (
            "B",
            "assert(sys.id == '0.1', 'the outer walk resumes its own sequence')\n\
             return store.read('order.txt')",
        ),
        (
            "Sub",
            "assert(sys.id == '0.0.0', 'the contained chain is child 0 and starts at entry 0')",
        ),
        (
            "Tail",
            "assert(sys.id == '0.0.1', 'the chain fall-through takes its next entry')\n\
             return 'tail-reply'",
        ),
    ]);
    assert_eq!(scheduler_scenario(md).run().text(), "tail-reply\n");
}

#[test]
fn entering_the_same_section_twice_takes_two_ids() {
    let md = sections(&[
        (
            "Main",
            "local a = call('../Sub')\n\
             local b = call('../Sub')\n\
             return a .. ',' .. b",
        ),
        ("Sub", "return tostring(sys.id)"),
    ]);
    assert_eq!(scheduler_scenario(md).run().text(), "0.0.0,0.1.0");
}

#[test]
fn a_return_with_no_value_fires_section_finished_for_the_section_it_ends() {
    let md = sections(&[
        ("One", "return"),
        (
            "Two",
            "error('a return must end the chain before fall-through')",
        ),
    ]);
    let trace = scheduler_scenario(md).run();

    assert_eq!(trace.text(), "done");
    let started = detail::SECTION_STARTED.to_string();
    let finished = detail::SECTION_FINISHED.to_string();
    let succeeded = detail::LUA_CHUNK_SUCCEEDED.to_string();
    let reported: Vec<(String, String)> = sequence(&trace)
        .into_iter()
        .filter(|(_, event)| [&started, &finished, &succeeded].contains(&event))
        .collect();
    assert_eq!(
        reported,
        vec![
            ("One".to_owned(), started),
            ("One".to_owned(), succeeded),
            ("One".to_owned(), finished),
        ]
    );
}

#[test]
fn fall_through_fires_section_finished_before_the_next_section_starts() {
    let md = sections(&[("One", "local x = 1"), ("Two", "return 'two-ran'")]);
    let trace = scheduler_scenario(md).run();

    assert_eq!(trace.text(), "two-ran");
    let started = detail::SECTION_STARTED.to_string();
    let finished = detail::SECTION_FINISHED.to_string();
    let boundaries: Vec<(String, String)> = sequence(&trace)
        .into_iter()
        .filter(|(_, event)| event == &started || event == &finished)
        .collect();
    assert_eq!(
        boundaries,
        vec![
            ("One".to_owned(), started.clone()),
            ("One".to_owned(), finished.clone()),
            ("Two".to_owned(), started),
            ("Two".to_owned(), finished),
        ]
    );
}
