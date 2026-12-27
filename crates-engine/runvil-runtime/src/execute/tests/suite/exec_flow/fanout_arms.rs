//! Control flow inside a fanout arm: the `prompt` reads, `call`, nested
//! `fanout`, and `jump` over the worker's visible set, the depth cap
//! across the arm boundary, and an arm's text when it replies nothing.

use runvil_types::ErrorCode;

use super::*;
use crate::execute::tests::context::arm_fanout;
use crate::test_support::at_line;

#[test]
fn sys_index_distinguishes_missing_from_spawn_zero_and_fanout_one() {
    let source = PromptSource::new()
        .section(
            "Parent",
            r#"
            local ok, err = pcall(function() return sys.index or 0 end)
            assert(not ok and tostring(err):find("unknown sys field 'index'", 1, true))
            local t = tasks.spawn("Worker", {index = 0})
            local _, joined, first = tasks.join_any({t})
            assert(joined, tostring(first))
            local results = tasks.fanout("Worker", {"item"})
            return first .. "|" .. results[1].text
            "#,
        )
        .section(
            "### Worker",
            r#"return string.format("arms/%d.md", sys.index)"#,
        );
    assert_eq!(
        Scenario::new(source.build()).run().text(),
        "arms/0.md|arms/1.md"
    );
}

/// A `prompt` read inside a fanout arm reads the items of a sibling's
/// list: the arm resolves like any section (the worker's siblings minus
/// the worker, plus its children).
#[test]
fn a_prompt_read_inside_a_fanout_arm_reads_a_siblings_list() {
    let source = arm_fanout()
        .section(
            "### Worker",
            "
            local items = prompt.section('../Items', 'list').items
            return item .. ':' .. table.concat(items, ',')",
        )
        .prose("### Items", "- x\n- y");
    assert_eq!(Scenario::new(source.build()).run().text(), "alpha:x,y");
}

/// `call` inside a fanout arm runs a contained chain over the worker's
/// visible set: the chain is the arm's child (`0.0.0` under arm `0.0`), runs
/// as plain
/// sections (no `item` seed), and its final reply is the call's return value.
/// The arm and the contained chain also see the run's `sys.section_count`.
/// The run's limit is 1 and the contained chain fans out: while the chain
/// waits on its arms it gives back the slot its arm holds, so its arms can
/// run instead of queueing behind that slot forever. The driver fails a
/// stalled run, and nextest's timeout fails a hung one.
#[test]
fn call_inside_a_fanout_arm_runs_a_contained_chain() {
    let source = prompt(
        "",
        &[
            (
                "Parent",
                "
                tasks.concurrency(1)
                local r = tasks.fanout('Worker', {'alpha'})
                return r[1].text",
            ),
            (
                "### Worker",
                "
                assert(sys.section_count == 1, 'the arm sees the run top-level section count')
                local got = call('../Sub')
                return 'worker:' .. got .. ':' .. item",
            ),
            (
                "### Sub",
                "
                assert(sys.id == '0.0.0.0', 'a contained chain is the arm chain child and starts at entry 0')
                assert(item == nil, 'a contained chain runs as a plain section')
                assert(sys.section_count == 1, 'a contained chain sees the run section count')
                local leaves = tasks.fanout('Leaf', {'x', 'y'})
                var.leaves = leaves[1].text .. leaves[2].text",
            ),
            ("#### Leaf", "return item .. '!'"),
            ("### Tail", "return 'tail-reply:' .. var.leaves"),
        ],
    );
    let trace = Scenario::new(source).run();
    assert_eq!(trace.text(), "worker:tail-reply:x!y!:alpha");
}

/// `fanout` inside a fanout arm maps over a collection: the nested worker
/// resolves over the outer worker's visible set, and the nested structured
/// results come back to the outer arm.
#[test]
fn fanout_inside_a_fanout_arm_maps_over_a_collection() {
    let source = prompt(
        "",
        &[
            (
                "Parent",
                "
                local r = tasks.fanout('Outer', {'a', 'b'})
                return table.concat({r[1].text, r[2].text}, ';')",
            ),
            (
                "### Outer",
                "
                local inner = tasks.fanout('../Inner', {item .. '1', item .. '2'})
                assert(inner[1].ok and inner[2].ok)
                return item .. ':' .. inner[1].text .. ',' .. inner[2].text",
            ),
            (
                "### Inner",
                "
                assert(tostring(sys.index) == string.sub(item, -1), 'a nested fanout restarts sys.index at 1')
                return item .. '!'",
            ),
        ],
    );
    assert_eq!(Scenario::new(source).run().text(), "a:a1!,a2!;b:b1!,b2!");
}

/// A jump inside a fanout arm transfers control: the arm's remaining blocks
/// are skipped, a child walk runs from the target under the Engine's
/// chain-slice rule (continuing the arm chain's `sys.id` sequence, falling
/// through to the
/// target's following siblings), and the child walk's reply becomes the arm's
/// text.
#[test]
fn jump_inside_a_fanout_arm_drives_a_child_walk() {
    let source = arm_fanout()
        .section(
            "### Worker",
            "
            jump('../Target')
            error('the arm remaining blocks are skipped')",
        )
        .section(
            "### Target",
            "
            assert(sys.id == '0.0.1', 'the child walk continues the arm chain sys.id sequence')
            store.append('order.txt', 'Target\\n')",
        )
        .section(
            "### Tail",
            "
            store.append('order.txt', 'Tail\\n')
            return 'tail-reply'",
        );
    let trace = Scenario::new(source.build()).run();
    assert_eq!(trace.text(), "tail-reply");
    assert_eq!(
        trace.read("order.txt").expect("order log"),
        "Target\nTail\n",
        "the child walk runs the target and falls through to its siblings"
    );
}

/// A jump from an arm into one of the worker's own children drives the
/// child-level walk over the worker's child slice: the target takes the arm
/// chain's next `sys.id` and keeps the arm chain's `item` and `sys.index`,
/// and the walk falls through to the target's child siblings.
#[test]
fn jump_inside_a_fanout_arm_to_a_worker_child_walks_the_child_slice() {
    let source = arm_fanout()
        .section(
            "### Worker",
            "
            jump('Child')
            error('the arm remaining blocks are skipped')",
        )
        .section(
            "#### Child",
            "
            assert(sys.id == '0.0.1', 'the child walk continues the arm chain sys.id sequence')
            assert(item == 'alpha' and sys.index == 1, 'the child walk keeps the arm chain seed')
            store.append('order.txt', 'Child:' .. item .. ':' .. sys.index .. '\\n')",
        )
        .section(
            "#### ChildTail",
            "
            assert(item == 'alpha' and sys.index == 1, 'fall-through on the child walk keeps the arm chain seed')
            store.append('order.txt', 'ChildTail:' .. item .. ':' .. sys.index .. '\\n')
            return 'child-tail-reply'",
        );
    let trace = Scenario::new(source.build()).run();
    assert_eq!(trace.text(), "child-tail-reply");
    assert_eq!(
        trace.read("order.txt").expect("order log"),
        "Child:alpha:1\nChildTail:alpha:1\n",
        "the child walk runs the target and falls through to its child siblings"
    );
}

/// Across a fanout arm's entry section, fall-through section, and jumped
/// target section, `item`, `{{ item.name }}`, nested `{{ item.user.role }}`,
/// `sys.index`, and `{{ sys.index }}` stay intact on the task chain.
#[test]
fn fanout_arm_persists_item_and_sys_index_across_fallthrough_and_jump() {
    let source = PromptSource::new()
        .section(
            "Parent",
            "
            local r = tasks.fanout('SectionA', {
              { name = 'alpha', user = { role = 'lead' } },
              { name = 'beta', user = { role = 'peer' } },
            })
            return r[1].text .. '|' .. r[2].text",
        )
        .prose(
            "### SectionA",
            "
            A={{item.name}}/{{item.user.role}}#{{sys.index}}

            ```lua
            var.trace = prose .. '(' .. item.name .. ':' .. sys.index .. ')'
            ```",
        )
        .prose(
            "### SectionB",
            "
            B={{item.name}}/{{item.user.role}}#{{sys.index}}

            ```lua
            var.trace = var.trace .. '->' .. prose .. '(' .. item.user.role .. ':' .. sys.index .. ')'
            jump('../SectionC')
            ```",
        )
        .section("### Skipped", "error('jump must skip Skipped')")
        .prose(
            "### SectionC",
            "
            C={{item.name}}#{{sys.index}}:{{item}}

            ```lua
            return var.trace .. '->' .. prose .. '(' .. item.name .. ':' .. sys.index .. ')'
            ```",
        );
    let trace = Scenario::new(source.build()).run();
    assert_eq!(
        trace.text(),
        concat!(
            r#"A=alpha/lead#1(alpha:1)->B=alpha/lead#1(lead:1)->C=alpha#1:{"name":"alpha","user":{"role":"lead"}}(alpha:1)"#,
            "|",
            r#"A=beta/peer#2(beta:2)->B=beta/peer#2(peer:2)->C=beta#2:{"name":"beta","user":{"role":"peer"}}(beta:2)"#,
        )
    );
}

/// `call`, `execute`, and an unseeded `tasks.spawn` inside a fanout arm start
/// with `item == nil` and no `sys.index`, while the parent task chain keeps
/// its own `item` and `sys.index` after returning and falling through.
#[test]
fn call_execute_and_unseeded_spawn_do_not_inherit_item_or_sys_index_and_parent_task_keeps_them() {
    let child_prompt = PromptSource::new()
        .name("child")
        .prose(
            "Only",
            "
            Exec {{item.name}}

            ```lua
            assert(item == nil, 'executed prompt sees nil item')
            local ok_idx = pcall(function() return sys.index end)
            assert(not ok_idx, 'executed prompt has no sys.index')
            local ok_prose, err_prose = pcall(function() return prose end)
            assert(not ok_prose and tostring(err_prose):find('{{item.name}} is nil', 1, true), tostring(err_prose))
            return 'exec-clean'
            ```",
        )
        .build();
    let main_prompt = PromptSource::new()
        .front("prompts: [child.md]")
        .section(
            "Parent",
            "
            local r = tasks.fanout('Evaluate', { { name = 'diag-1' } })
            return r[1].text",
        )
        .section(
            "### Evaluate",
            "
            assert(item.name == 'diag-1' and sys.index == 1)
            local sub = call('../Helper')
            local exec = execute('child.md')
            local t = tasks.spawn('../PlainTask')
            local _, ok_t, plain = tasks.join_any({ t })
            assert(ok_t, tostring(plain))
            assert(item.name == 'diag-1' and sys.index == 1, 'Evaluate still sees item and sys.index after call/execute/spawn')
            var.checks = sub .. '+' .. exec .. '+' .. plain",
        )
        .prose(
            "### Challenge",
            "
            Challenge {{item.name}} #{{sys.index}}

            ```lua
            return var.checks .. '|' .. prose .. '|' .. item.name .. ':' .. sys.index
            ```",
        )
        .prose(
            "### Helper",
            "
            Helper {{item}} / {{sys.index}}

            ```lua
            assert(item == nil, 'call child sees nil item')
            local ok_idx, err_idx = pcall(function() return sys.index end)
            assert(not ok_idx and tostring(err_idx):find(\"unknown sys field 'index'\", 1, true), tostring(err_idx))
            local ok_prose, err_prose = pcall(function() return prose end)
            assert(not ok_prose and tostring(err_prose):find('{{item}} is nil', 1, true), tostring(err_prose))
            return 'call-clean'
            ```",
        )
        .section(
            "### PlainTask",
            "
            assert(item == nil, 'unseeded spawn sees nil item')
            local ok_idx = pcall(function() return sys.index end)
            assert(not ok_idx, 'unseeded spawn has no sys.index')
            return 'spawn-clean'",
        )
        .build();
    let trace = Scenario::new(main_prompt)
        .prompt("child.md", child_prompt)
        .run();
    assert_eq!(
        trace.text(),
        "call-clean+exec-clean+spawn-clean|Challenge diag-1 #1|diag-1:1"
    );
}

/// `item` in a fanout arm and in a spawned task is sealed read-only at every
/// depth while indexing, `#`, `pairs`, `ipairs`, and `json.encode` read its
/// data.
#[test]
fn item_is_sealed_read_only_while_behaving_as_its_table() {
    let source = prompt(
        "",
        &[
            (
                "Parent",
                "
                local r = tasks.fanout('Worker', { { x = 'alpha', tags = { 'p', 'q' }, nested = { k = 3 } } })
                local task = tasks.spawn('Failing', { item = { x = 'beta' } })
                local _, ok, err = tasks.join_any({ task })
                assert(not ok, 'uncaught write to item fails the task')
                return r[1].text .. '|' .. err.kind .. ':' .. tostring(err)",
            ),
            (
                "### Worker",
                "
                local function refused(write)
                  local ok, err = pcall(write)
                  assert(not ok, 'write to item must raise')
                  return tostring(err)
                end
                local r1 = refused(function() item = 'other' end)
                local r2 = refused(function() item.x = 1 end)
                local r3 = refused(function() item.nested.k = 9 end)
                local r4 = refused(function() item.tags[1] = 'z' end)
                local keys = {}
                for k in pairs(item) do keys[#keys + 1] = k end
                local list = {}
                for i, v in ipairs(item.tags) do list[#list + 1] = i .. '=' .. v end
                return table.concat({
                  tostring(r1:find('item is read-only: assign to `var`', 1, true) ~= nil),
                  tostring(r2:find(\"item is read-only: cannot set field 'x'\", 1, true) ~= nil),
                  tostring(r3:find(\"item is read-only: cannot set field 'k'\", 1, true) ~= nil),
                  tostring(r4:find('item is read-only: cannot set field 1', 1, true) ~= nil),
                  item.x, tostring(#item.tags), table.concat(keys, ','),
                  table.concat(list, ','), json.encode(item),
                }, ';')",
            ),
            ("### Failing", "item.x = 'mutated'\nreturn 'unreachable'"),
        ],
    );
    let trace = Scenario::new(source).run();
    assert_eq!(
        trace.text(),
        concat!(
            r#"true;true;true;true;alpha;2;nested,tags,x;1=p,2=q;{"nested":{"k":3},"tags":["p","q"],"x":"alpha"}"#,
            "|",
            "lua:prompt:46: item is read-only: cannot set field 'x'. The Lua code failed at runtime. Fix the code at this location.",
        )
    );
}

/// A jump-started child walk that produces no return and no reply exhausts:
/// the arm's text is the empty string.
#[test]
fn jump_inside_a_fanout_arm_to_a_silent_chain_returns_empty_text() {
    let source = arm_fanout()
        .section("### Worker", "jump('../Target')")
        .section("### Target", "store.append('order.txt', 'Target\\n')");
    let trace = Scenario::new(source.build()).run();
    assert_eq!(
        trace.text(),
        "",
        "an exhausted child walk with no reply maps to empty text"
    );
    assert_eq!(trace.read("order.txt").expect("order log"), "Target\n");
}

/// A relative path in an arm starts at the worker, so the worker's parent
/// is no neighbor: a jump that names it as a sibling is not found, and
/// the error names the worker as the section it searched.
#[test]
fn jump_inside_a_fanout_arm_to_the_workers_parent_errors() {
    let source = arm_fanout()
        .section("### Worker", "jump('../Parent')")
        .prose("### Items", "- x");
    let trace = Scenario::new(source.build()).run();
    let error = trace.error();
    assert_eq!(
        error.code,
        ErrorCode::LuaRuntime,
        "the jump raises in Lua: {error}"
    );
    let rendered = error.to_string();
    assert!(
        rendered.contains(
            "section `../Parent` not found: `/Parent/Worker` has no sibling `Parent`; available: `Items`"
        ),
        "the error says where it looked and lists available siblings: {rendered}"
    );
}

/// `call` and a `prompt` read inside an arm naming the worker's parent as
/// a neighbor both miss: `call` errors not-found, which the arm catches
/// with `pcall` and asserts on, and `prompt.section_or` reads `nil`. A
/// path from the top reads the parent.
#[test]
fn call_raises_and_a_read_misses_for_the_workers_parent_in_a_fanout_arm() {
    let source = arm_fanout()
        .section(
            "### Worker",
            "
            for _, path in ipairs({ '../Parent', 'Parent' }) do
              local ok_call, err_call = pcall(call, path)
              assert(not ok_call, 'call of the parent must fail')
              assert(tostring(err_call):find('not found', 1, true), 'call error must be not-found: ' .. tostring(err_call))
              assert(prompt.section_or(path, 'list') == nil, 'a read of the parent must read nil')
            end
            assert(prompt.section('/Parent') ~= nil, 'a path from the top reads the parent')
            assert(prompt.section('../Items', 'list').items[1] == 'x', 'a sibling reads')
            return item .. ':rejected'",
        )
        .prose("### Items", "- x");
    assert_eq!(Scenario::new(source.build()).run().text(), "alpha:rejected");
}

/// Recursion depth accumulates across a fanout boundary: a section at the
/// call cap cannot fan out, because its arms would run one level deeper
/// still. Mutual `call` recursion drives the depth to the cap (a worker's
/// visible set never contains the worker, so only a call chain can reach
/// the cap); the store counter switches the last recursion step to `fanout`,
/// which must trip the same cap at the boundary rather than resetting.
#[test]
fn fanout_recursion_across_the_boundary_trips_the_depth_cap() {
    // A runs at depths 0, 2, 4, 6, 8 (its 5th run); the fanout there would
    // spawn arms at depth 9, past MAX_CALL_DEPTH (8).
    let source = PromptSource::new()
        .section(
            "A",
            "
            local ok, v = pcall(store.read, 'n.txt')
            local n = tonumber(ok and v or '0') + 1
            store.write('n.txt', tostring(n))
            if n >= 5 then
              return tasks.fanout('../W', {'x'})
            end
            return call('../B')",
        )
        .section("B", "return call('../A')")
        .prose("W", "---\n\n```lua\nreturn item\n```");
    let trace = Scenario::new(source.build()).run();
    let error = trace.error();
    assert_eq!(
        error.code,
        ErrorCode::CallDepthExceeded,
        "the cap keeps its own code: {error}"
    );
    let rendered = error.to_string();
    assert!(
        rendered.contains("recursion exceeded cap of 8"),
        "expected the recursion-cap error, got: {rendered}"
    );
    assert_eq!(
        error.at,
        at_line(14),
        "the cap trips on A's `tasks.fanout` line: {error:?}"
    );
}

/// An arm runs one call level deeper than its fanout caller: an arm
/// spawned at the cap's edge trips MAX_CALL_DEPTH on its OWN `call`.
/// Dropping the `+ 1` in `CallDepth::deeper`, which every spawn applies,
/// must fail this test.
#[test]
fn call_inside_an_arm_spawned_near_the_cap_trips_the_depth_cap() {
    // B runs at depths 1, 3, 5, 7 (its 4th run); the fanout there spawns arms
    // at depth 8, and the arm's own `call` would need depth 9 - past
    // MAX_CALL_DEPTH (8).
    let source = PromptSource::new()
        .section("A", "return call('../B')")
        .section(
            "B",
            "
            local ok, v = pcall(store.read, 'n.txt')
            local n = tonumber(ok and v or '0') + 1
            store.write('n.txt', tostring(n))
            if n >= 4 then
              local r = tasks.fanout('../W', {'x'})
              return r[1].text
            end
            return call('../A')",
        )
        .prose("W", "---\n\n```lua\nreturn call('../C')\n```")
        .prose("C", "---\n\n```lua\nreturn 'c-reply'\n```");
    let trace = Scenario::new(source.build()).run();
    let error = trace.error();
    assert_eq!(
        error.code,
        ErrorCode::CallDepthExceeded,
        "the cap keeps its own code: {error}"
    );
    let rendered = error.to_string();
    assert!(
        rendered.contains("recursion exceeded cap of 8"),
        "expected the recursion-cap error, got: {rendered}"
    );
    assert_eq!(
        error.at,
        at_line(31),
        "the cap trips on the arm's own `call` line: {error:?}"
    );
}

/// A worker that produces no output yields an honest empty
/// text - "done" would be a lie - and the arm still reports ok.
#[test]
fn fanout_arm_without_output_and_no_incoming_reply_yields_empty_text() {
    let source = prompt(
        "",
        &[
            (
                "Parent",
                "
                local r = tasks.fanout('Worker', {'alpha'})
                assert(r[1].ok, 'the arm succeeded')
                assert(r[1].text == '', 'a no-reply arm yields empty text')
                return 'ok'",
            ),
            ("### Worker", "assert(item == 'alpha')"),
        ],
    );
    assert_eq!(Scenario::new(source).run().text(), "ok");
}
