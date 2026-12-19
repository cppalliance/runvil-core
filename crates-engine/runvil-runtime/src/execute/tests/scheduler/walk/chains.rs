//! Contained chains: a `return` or `jump` inside a `call` or child walk
//! stays inside its chain, a `return` that gives no value ends its chain
//! with no text, the outer walk never moves meanwhile, a jump
//! descent consumes no call depth, and a chain started past index 0 names
//! its start section before its first entry.

use runvil_prompt::test_support::PromptSource;

use super::*;
use crate::test_support::rig::Rig;

#[test]
fn a_return_inside_a_child_walk_ends_the_whole_chain() {
    let md = sections(&[
        ("A", "jump('X')"),
        ("### X", "return 'x-value'"),
        (
            "B",
            "error('the return must end the chain before the parent resumes')",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "x-value");
}

#[test]
fn a_return_with_no_value_inside_a_child_walk_ends_the_whole_chain() {
    let md = sections(&[
        ("A", "jump('X')"),
        ("### X", "store.append('order.txt', 'X\\n')\nreturn"),
        (
            "### Y",
            "error('the return must end the chain before the child level goes on')",
        ),
        (
            "B",
            "error('the return must end the chain before the parent resumes')",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "done");
    assert_eq!(rig.trace().read("order.txt").expect("order log"), "X\n");
}

#[test]
fn a_return_with_no_value_inside_a_chain_ends_the_chain_and_its_call_returns_nil() {
    let md = PromptSource::new()
        .section(
            "A",
            "local r = call('../Sub')\n\
             store.append('order.txt', 'A:' .. tostring(r) .. '\\n')",
        )
        .section(
            "B",
            "store.append('order.txt', 'B\\n')\n\
             return store.read('order.txt')",
        )
        .prose(
            "Sub",
            "```lua\nstore.append('order.txt', 'Sub\\n')\nreturn nil\n```\n\n\
             ```lua\nerror('a return must end the chain before the next block')\n```",
        )
        .section(
            "After",
            "error('a return must end the chain before fall-through')",
        )
        .build();
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "Sub\nA:nil\nB\n");
}

#[test]
fn a_return_with_no_value_inside_a_called_child_walk_returns_to_the_caller() {
    let md = sections(&[
        ("Main", "return 'main:' .. tostring(call('../Sub'))"),
        ("Sub", "jump('S1')"),
        ("### S1", "if true then return end"),
        (
            "### S2",
            "error('the return must end the chain before the child level goes on')",
        ),
        (
            "After",
            "error('the return must end the chain before the parent resumes')",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "main:nil");
}

#[test]
fn a_called_chain_with_no_text_gives_its_call_nil_and_an_empty_text_gives_a_string() {
    let md = sections(&[
        (
            "Main",
            "local quiet, bare, empty = call('Quiet'), call('Bare'), call('Empty')\n\
             return type(quiet) .. '|' .. type(bare) .. '|' .. type(empty) .. ':[' .. empty .. ']'",
        ),
        ("### Empty", "return ''"),
        ("### Bare", "return"),
        ("### Quiet", "var.ran = true"),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "nil|nil|string:[]");
}

#[test]
fn a_call_with_no_text_reads_as_false_and_takes_a_fallback() {
    let md = sections(&[
        (
            "Main",
            "local seen = 'no text'\n\
             if call('Quiet') then seen = 'text' end\n\
             return seen .. '|' .. (call('Quiet') or 'fallback') .. '|' .. (call('Loud') or 'fallback')",
        ),
        ("### Loud", "return 'loud'"),
        ("### Quiet", "var.ran = true"),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "no text|fallback|loud");
}

#[test]
fn returning_a_call_with_no_text_ends_the_chain_with_no_text() {
    let md = PromptSource::new()
        .prose(
            "Main",
            "```lua\nstore.write('seen.txt', tostring(call('Middle')))\nreturn call('Middle')\n```\n\n\
             ```lua\nerror('a return must end the chain before the next block')\n```",
        )
        .prose(
            "### Middle",
            "```lua\nreturn call('../Quiet')\n```\n\n\
             ```lua\nerror('a return must end the chain before the next block')\n```",
        )
        .section("### Quiet", "var.ran = true")
        .section(
            "After",
            "error('a return must end the chain before fall-through')",
        )
        .build();
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "done");
    assert_eq!(rig.trace().read("seen.txt").expect("the note"), "nil");
}

#[test]
fn concatenating_a_call_with_no_text_fails_on_the_callers_line() {
    let md = sections(&[
        (
            "Main",
            "local prefix = 'got: '\n\
             return prefix .. call('Quiet')",
        ),
        ("### Quiet", "var.ran = true"),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    let error = rig.trace().error();
    assert_eq!(
        error.code,
        runvil_engine_types::error::ErrorCode::LuaRuntime
    );
    assert!(
        error
            .to_string()
            .contains("attempt to concatenate a nil value")
    );
    assert_eq!(error.at, crate::test_support::at_line(11));
}

#[test]
fn a_task_and_an_arm_that_return_a_call_with_no_text_or_no_value_have_empty_text() {
    for worker_body in [
        "assert(call('../Quiet') == nil, 'the call returns nil inside a worker')\n\
         return call('../Quiet')",
        "local ready = false\n\
         if not ready then return end",
    ] {
        let md = PromptSource::new()
            .section(
                "Main",
                "local results = tasks.join({ tasks.spawn('Worker') })\n\
                 assert(results[1].ok == true, 'the task succeeded')\n\
                 assert(results[1].result == '', 'a task with no text has the empty string')\n\
                 local r = tasks.fanout('Worker', {'a', 'b'})\n\
                 assert(r[1].ok and r[2].ok, 'both arms succeeded')\n\
                 assert(r[1].text == '' and r[2].text == '', 'an arm with no text has the empty string')\n\
                 return 'three workers returned'",
            )
            .prose(
                "### Worker",
                &format!(
                    "```lua\n{worker_body}\n```\n\n\
                     ```lua\nerror('a return must end the chain before the next block')\n```"
                ),
            )
            .section("### Quiet", "var.ran = true")
            .build();
        let rig = Rig::run(scheduler_scenario(md));
        assert_eq!(rig.trace().text(), "three workers returned");
    }
}

#[test]
fn jump_inside_a_call_chain_is_contained_and_moves_within_the_chain() {
    let md = sections(&[
        ("Main", "return 'main:' .. call('../Sub')"),
        ("Sub", "jump('../Peer')"),
        ("Skipped", "error('the chain jump must move past me')"),
        ("Peer", "return 'peer-ran'"),
    ]);
    assert_eq!(scheduler_scenario(md).run().text(), "main:peer-ran");

    let md = sections(&[
        ("A", "return 'A:' .. call('../Sub')"),
        ("Sub", "jump('../Peer')"),
        ("Peer", "store.append('order.txt', 'Peer\\n')"),
        (
            "Tail",
            "store.append('order.txt', 'Tail\\n')\n\
             return 'tail-reply'",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "A:tail-reply");
    assert_eq!(
        rig.trace().read("order.txt").expect("order log"),
        "Peer\nTail\n"
    );
}

#[test]
fn call_chain_jumps_to_a_child_and_returns_the_chain_result() {
    let md = sections(&[
        (
            "A",
            "store.append('order.txt', 'A1\\n')\n\
             local r = call('../Sub')\n\
             assert(r == 's2-result', 'the chain final text returns to A')\n\
             store.append('order.txt', 'A2\\n')",
        ),
        (
            "B",
            "store.append('order.txt', 'B\\n')\n\
             return store.read('order.txt')",
        ),
        (
            "Sub",
            "store.append('order.txt', 'Sub\\n')\n\
             jump('S1')",
        ),
        ("### S1", "store.append('order.txt', 'S1\\n')"),
        (
            "### S2",
            "store.append('order.txt', 'S2\\n')\n\
             return 's2-result'",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "A1\nSub\nS1\nS2\nA2\nB\n");
}

#[test]
fn the_outer_walk_never_moves_during_a_contained_chain() {
    let md = sections(&[
        (
            "A",
            "call('../Sub')\n\
             store.append('order.txt', 'A-done\\n')",
        ),
        (
            "B",
            "store.append('order.txt', 'B\\n')\n\
             return store.read('order.txt')",
        ),
        ("Sub", "jump('../Peer')"),
        (
            "Peer",
            "store.append('order.txt', 'Peer\\n')\n\
             return 'p'",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "Peer\nA-done\nB\n");
}

#[test]
fn a_return_inside_a_chain_ends_the_chain_not_the_run() {
    let md = sections(&[
        (
            "A",
            "local r = call('../Sub')\n\
             store.append('order.txt', 'A:' .. r .. '\\n')",
        ),
        (
            "B",
            "store.append('order.txt', 'B\\n')\n\
             return store.read('order.txt')",
        ),
        ("Sub", "return 'sub-reply'"),
        (
            "After",
            "error('a return must end the chain before fall-through')",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "A:sub-reply\nB\n");
}

#[test]
fn call_to_a_child_starts_a_contained_chain() {
    let md = sections(&[
        (
            "Main",
            "local r = call('Sub')\n\
             return 'got:' .. r",
        ),
        ("### Sub", "store.append('order.txt', 'Sub\\n')"),
        (
            "### After",
            "store.append('order.txt', 'After\\n')\n\
             return 'after-reply'",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "got:after-reply");
    assert_eq!(
        rig.trace().read("order.txt").expect("order log"),
        "Sub\nAfter\n"
    );
}

#[test]
fn a_jump_descent_does_not_consume_call_depth() {
    let md = sections(&[
        ("Main", "jump('X')"),
        (
            "### X",
            "store.append('depth.txt', 'x\\n')\n\
             return call('../Y')",
        ),
        (
            "### Y",
            "store.append('depth.txt', 'y\\n')\n\
             return call('../X')",
        ),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    let error = rig.trace().error();
    assert_eq!(
        error,
        &crate::test_support::with_author_prose(
            crate::error::make_call_depth_exceeded_error(8),
            17
        )
    );
    assert_eq!(
        rig.trace().read("depth.txt").expect("depth log"),
        "x\ny\nx\ny\nx\ny\nx\ny\nx\n"
    );
}

#[test]
fn a_chain_started_past_index_0_names_its_start_section_before_its_first_entry() {
    let md = sections(&[("A", "return 'a'"), ("B", "return 'b'")]);
    let mut rig = Rig::start(scheduler_scenario(md));
    let scheduler = rig.scheduler_for_test();

    assert_eq!(
        scheduler
            .name_before_first_entry_for_test(1)
            .expect("the chain starts"),
        "B"
    );
    assert_eq!(
        scheduler
            .name_before_first_entry_for_test(2)
            .expect("the chain starts"),
        "t"
    );
}
