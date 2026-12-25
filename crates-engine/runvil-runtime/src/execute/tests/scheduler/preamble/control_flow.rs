//! Control flow out of the preamble.

use super::*;

#[test]
fn call_from_the_preamble_runs_a_top_level_section_as_a_contained_chain() {
    let md = sections(&[
        ("", "var.answer = call('../Answer')"),
        ("Result", "return var.answer"),
        ("Answer", "return 'called from the preamble'"),
    ]);
    assert_eq!(
        preamble_scenario(&md).run().text(),
        "called from the preamble"
    );
}

#[test]
fn a_call_from_the_preamble_and_a_call_from_the_next_section_take_consecutive_child_ids() {
    let md = sections(&[
        ("", "var.first = call('../Answer')"),
        (
            "Result",
            "assert(sys.id == '0.1', 'the section after the preamble takes root entry 1')\n\
             return var.first .. ',' .. call('../Answer')",
        ),
        ("Answer", "return sys.id"),
    ]);
    assert_eq!(preamble_scenario(&md).run().text(), "0.0.0,0.1.0");
}

#[test]
fn a_call_from_the_preamble_by_a_child_path_misses_and_pcall_catches_it() {
    let md = sections(&[
        (
            "",
            "local ok, err = pcall(call, 'Answer')\n\
             return tostring(ok) .. ':' .. tostring(err)",
        ),
        (
            "Answer",
            "return 'a child path does not reach this section'",
        ),
    ]);
    let trace = preamble_scenario(&md).run();
    let out = trace.text();
    assert!(
        out.starts_with("false:")
            && out.contains("section `Answer` not found: the preamble has no child `Answer`")
    );
}

#[test]
fn a_jump_from_the_preamble_moves_the_walk_to_a_top_level_section() {
    let md = sections(&[
        ("", "jump('../Target')"),
        ("Skipped", "error('the jump must skip this section')"),
        ("Target", "return 'jumped:' .. sys.id"),
    ]);
    assert_eq!(preamble_scenario(&md).run().text(), "jumped:0.1");
}

#[test]
fn a_jump_from_the_preamble_to_a_missing_sibling_fails_on_the_jump_line() {
    let md = sections(&[
        ("", "var.before = true\njump('../Missing')"),
        ("Result", "return 'unexpected'"),
    ]);
    let trace = preamble_scenario(&md).run();
    let error = trace.error();
    assert_eq!(error.code, ErrorCode::LuaRuntime);
    assert!(
        error
            .to_string()
            .contains("section `../Missing` not found: the preamble has no sibling `Missing`")
    );
    assert_eq!(error.at, at_line(9));
}

#[test]
fn fanout_from_the_preamble_runs_a_top_level_worker_over_the_collection() {
    let md = sections(&[
        (
            "",
            "local r = tasks.fanout('../Worker', {'a', 'b'})\n\
             var.answer = r[1].text .. '|' .. r[2].text",
        ),
        ("Result", "return var.answer"),
        ("Worker", "return 'item:' .. item"),
    ]);
    assert_eq!(preamble_scenario(&md).run().text(), "item:a|item:b");
}

#[test]
fn the_decision_tool_idiom_runs_in_the_preamble() {
    let scripted = ScriptedChat::new(vec![
        calls(&[("call_1", "decide", "{\"choice\":\"use_mcp\"}")]),
        text("decided"),
    ]);
    let md = sections(&[
        (
            "",
            "tools.offer(tools.adhoc({ name = 'decide', description = 'Record the verdict', parameters = { choice = 'string' } }, function(args)\n\
               var.verdict = args.choice\n\
               return 'recorded'\n\
             end))\n\
             messages:user('interpret the guidance')\n\
             models.loop()",
        ),
        ("Result", "return var.verdict"),
    ]);
    let trace = preamble_scenario(&md).chat(&scripted).run();
    assert_eq!(trace.text(), "use_mcp");
    assert_eq!(scripted.call_count(), 2);
}

#[test]
fn a_parent_section_above_deeper_sections_ends_the_run_without_running_them() {
    let md = sections(&[
        ("## A", "store.append('order.txt', 'A\\n')"),
        ("### B", "error('a child must not run by fall-through')"),
    ]);
    let trace = scheduler_scenario(md).run();
    assert_eq!(trace.text(), "done");
    assert_eq!(trace.read("order.txt").expect("order log"), "A\n");
}

#[test]
fn a_parent_section_runs_its_child_when_it_calls_or_jumps_to_it() {
    for (lua, expected) in [
        ("return 'called:' .. call('B')", "called:b-ran"),
        ("jump('B')", "b-ran"),
    ] {
        let md = sections(&[("## A", lua), ("### B", "return 'b-ran'")]);
        let trace = scheduler_scenario(md).run();
        assert_eq!(trace.text(), expected, "{lua}");
    }
}

#[test]
fn a_leading_h1_title_is_ignored_and_runs_preamble_then_h2_sections() {
    let md = "---\nname: titled\ndescription: d\nrunvil: 0\n---\n\n# My Prompt\n\nHello.\n\n```lua\nvar.seen = prose\n```\n\n## Second\n\n```lua\nreturn var.seen .. ':' .. sys.section_count\n```\n";
    let trace = scheduler_scenario(md.to_owned()).run();
    assert_eq!(trace.text(), "Hello.:2");
}
