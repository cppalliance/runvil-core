//! Child-level walks: a jump into a child level starts that level's walk,
//! down to H4, and its exhaustion resumes the parent after the jumper in
//! every kind of chain, even when the jumper was its slice's last section;
//! a running child addresses only its own siblings and children; child
//! levels and call children take nested `sys.id` values, the same on every
//! run; and the fall-through walk never descends.

use super::*;
use crate::execute::tests::context::sequence;
use crate::test_support::rig::Rig;

#[test]
fn jump_to_a_child_starts_the_child_level_walk_and_recurses_to_h4() {
    let h3 = sections(&[
        ("A", "store.append('order.txt', 'A\\n')\njump('X')"),
        ("### X", "store.append('order.txt', 'X\\n')"),
        ("### Y", "store.append('order.txt', 'Y\\n')"),
        (
            "B",
            "store.append('order.txt', 'B\\n')\n\
             return store.read('order.txt')",
        ),
    ]);
    assert_eq!(scheduler_scenario(h3).run().text(), "A\nX\nY\nB\n");

    let h4 = sections(&[
        ("A", "store.append('order.txt', 'A\\n')\njump('X')"),
        ("### X", "store.append('order.txt', 'X\\n')\njump('P')"),
        ("#### P", "store.append('order.txt', 'P\\n')"),
        ("#### Q", "store.append('order.txt', 'Q\\n')"),
        ("### Y", "store.append('order.txt', 'Y\\n')"),
        (
            "B",
            "store.append('order.txt', 'B\\n')\n\
             return store.read('order.txt')",
        ),
    ]);
    assert_eq!(scheduler_scenario(h4).run().text(), "A\nX\nP\nQ\nY\nB\n");
}

#[test]
fn a_child_level_that_runs_out_inside_a_call_or_task_chain_resumes_after_the_jumper() {
    let call_md = sections(&[
        ("Main", "return 'main:' .. call('../Sub')"),
        ("Sub", "var.order = 'Sub'\njump('S1')"),
        ("### S1", "var.order = var.order .. ',S1'"),
        ("### S2", "var.order = var.order .. ',S2'"),
        ("After", "return var.order .. ',After'"),
    ]);
    assert_eq!(
        scheduler_scenario(call_md).run().text(),
        "main:Sub,S1,S2,After"
    );

    let task_md = sections(&[
        (
            "Main",
            "local results = tasks.join({ tasks.spawn('../Worker') })\n\
             return 'main:' .. results[1].result",
        ),
        ("Worker", "var.order = 'Worker'\njump('W1')"),
        ("### W1", "var.order = var.order .. ',W1'"),
        ("After", "return var.order .. ',After'"),
    ]);
    assert_eq!(
        scheduler_scenario(task_md).run().text(),
        "main:Worker,W1,After"
    );
}

#[test]
fn a_child_level_whose_jumper_was_last_in_its_slice_unwinds_through_a_second_pop() {
    let md = sections(&[
        ("A", "var.order = 'A'\njump('X')"),
        ("### X", "var.order = var.order .. ',X'"),
        ("### Y", "var.order = var.order .. ',Y'\njump('P')"),
        ("#### P", "var.order = var.order .. ',P'"),
        ("B", "return var.order .. ',B'"),
    ]);
    assert_eq!(scheduler_scenario(md).run().text(), "A,X,Y,P,B");
}

#[test]
fn a_child_level_whose_jumper_was_last_at_the_root_ends_the_chain() {
    let md = sections(&[
        ("First", "store.append('order.txt', 'First\\n')"),
        ("Last", "store.append('order.txt', 'Last\\n')\njump('C')"),
        ("### C", "store.append('order.txt', 'C\\n')"),
    ]);
    let rig = Rig::run(scheduler_scenario(md));
    assert_eq!(rig.trace().text(), "done");
    assert_eq!(
        rig.trace().read("order.txt").expect("order log"),
        "First\nLast\nC\n"
    );
}

#[test]
fn the_chain_reports_the_section_it_resumes_in_after_a_pop() {
    let md = sections(&[
        ("A", "jump('X')"),
        ("### X", "var.x = 1"),
        ("B", "return 'b-ran'"),
    ]);
    let trace = scheduler_scenario(md).run();
    assert_eq!(trace.text(), "b-ran");
    let chunk_started = detail::LUA_CHUNK_STARTED.to_string();
    let reported: Vec<String> = sequence(&trace)
        .into_iter()
        .filter(|(_, event)| *event == chunk_started)
        .map(|(section, _)| section)
        .collect();
    assert_eq!(reported, ["A", "X", "B"]);
}

#[test]
fn jump_to_an_off_walk_child_runs_it_and_addresses_its_own_siblings_and_children() {
    let off = sections(&[
        ("A", "jump('Off')"),
        ("### X", "store.append('order.txt', 'X\\n')"),
        ("### Off", "store.append('order.txt', 'Off\\n')"),
        ("### Y", "store.append('order.txt', 'Y\\n')"),
        ("B", "return store.read('order.txt')"),
    ]);
    assert_eq!(scheduler_scenario(off).run().text(), "Off\nY\n");

    let grandchildren = sections(&[
        ("A", "jump('X')"),
        (
            "### X",
            "local r = call('Grand')\n\
             store.append('order.txt', 'X:' .. r .. '\\n')\n\
             jump('../Y')",
        ),
        ("#### Grand", "return 'grand-ran'"),
        ("### Y", "store.append('order.txt', 'Y\\n')"),
        ("B", "return store.read('order.txt')"),
    ]);
    assert_eq!(
        scheduler_scenario(grandchildren).run().text(),
        "X:grand-ran\nY\n"
    );
}

#[test]
fn a_running_child_cannot_jump_to_its_parents_sibling_or_a_niece() {
    let parent_sibling = sections(&[
        ("A", "jump('X')"),
        ("### X", "jump('../B')"),
        ("B", "return 'b-ran'"),
    ]);
    let rendered = scheduler_scenario(parent_sibling).run().error().to_string();
    assert!(rendered.contains("section `../B` not found: `/A/X` has no sibling `B`"));

    let niece = sections(&[
        ("A", "jump('Niece')"),
        ("B", "return 'b'"),
        ("### Niece", "return 'niece-ran'"),
    ]);
    assert!(
        scheduler_scenario(niece)
            .run()
            .error()
            .to_string()
            .contains("not found")
    );
}

#[test]
fn sys_id_counts_the_sections_one_chain_enters_across_a_jump_into_a_child_level() {
    let md = sections(&[
        (
            "A",
            "store.append('ids.txt', tostring(sys.id) .. '\\n')\n\
             jump('X')",
        ),
        (
            "### X",
            "store.append('ids.txt', tostring(sys.id) .. '\\n')",
        ),
        (
            "### Y",
            "store.append('ids.txt', tostring(sys.id) .. '\\n')",
        ),
        (
            "B",
            "store.append('ids.txt', tostring(sys.id) .. '\\n')\n\
             return store.read('ids.txt')",
        ),
    ]);
    assert_eq!(scheduler_scenario(md).run().text(), "0.0\n0.1\n0.2\n0.3\n");
}

#[test]
fn a_call_child_takes_ids_nested_under_its_own_chain_distinct_from_the_parent() {
    let md = sections(&[
        (
            "Main",
            "store.append('ids.txt', 'main:' .. sys.id .. '\\n')\n\
             call('../Sub')\n\
             store.append('ids.txt', 'after:' .. sys.id .. '\\n')\n\
             return store.read('ids.txt')",
        ),
        (
            "Sub",
            "store.append('ids.txt', 'sub:' .. sys.id .. '\\n')\n\
             local r = tasks.fanout('../Worker', {'a', 'b'})\n\
             store.append('ids.txt', r[1].text .. '\\n' .. r[2].text .. '\\n')\n\
             return 'sub-done'",
        ),
        ("Worker", "return 'arm' .. sys.index .. ':' .. sys.id"),
    ]);
    assert_eq!(
        scheduler_scenario(md).run().text(),
        "main:0.0\nsub:0.0.0\narm1:0.0.0.0\narm2:0.0.1.0\nafter:0.0\n"
    );
}

#[test]
fn two_runs_of_the_same_prompt_produce_identical_ids() {
    let md = sections(&[
        (
            "Main",
            "local ids = { sys.id }\n\
             ids[#ids + 1] = call('../Sub')\n\
             local r = tasks.fanout('../Worker', {'x', 'y', 'z'})\n\
             for i = 1, #r do ids[#ids + 1] = r[i].text end\n\
             ids[#ids + 1] = call('../Sub')\n\
             var.ids = table.concat(ids, ',')",
        ),
        ("Last", "return var.ids .. ',' .. sys.id"),
        ("Sub", "return sys.id"),
        ("Worker", "return sys.id"),
    ]);
    let outputs: Vec<String> = (0..2)
        .map(|_| scheduler_scenario(&md).run().text().to_owned())
        .collect();

    assert_eq!(outputs[0], outputs[1]);
    assert_eq!(outputs[0], "0.0,0.0.0,0.1.0,0.2.0,0.3.0,0.4.0,0.1");
}

#[test]
fn walk_never_descends_into_children() {
    let md = sections(&[
        ("A", "store.append('order.txt', 'A\\n')"),
        ("### Child", "error('a child must not run by fall-through')"),
        (
            "B",
            "store.append('order.txt', 'B\\n')\n\
             return store.read('order.txt')",
        ),
    ]);
    assert_eq!(scheduler_scenario(md).run().text(), "A\nB\n");
}
