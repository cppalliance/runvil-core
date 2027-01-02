//! The sandboxed global environment: no direct output, the safe standard
//! library without the dangerous globals, `setmetatable`'s refusals, and
//! the `untrusted` global.

use mlua::{HookTriggers, VmState};

use super::*;
use crate::error::{author_prose, root_text};
use crate::test_vm::for_each_vm_seed;

#[test]
fn sandbox_exposes_safe_stdlib_and_utf8_without_direct_output_or_dangerous_globals() {
    let library = program("assert(print == nil); assert(warn == nil); log('library load')");
    let library_vm = TestVm::new().build();
    run_scalar(&library_vm, &library, &null_emitter(), "Section")
        .expect("library VM must not expose direct output");
    library_vm.teardown();

    let vm = TestVm::new()
        .tools(fixture_set(&[("search", "search the web")]))
        .build();
    for _ in ["prologue", "epilog"] {
        run_scalar(
            &vm,
            &program("assert(print == nil); assert(warn == nil)"),
            &null_emitter(),
            "Section",
        )
        .expect("section VM must not expose direct output");
    }
    vm.teardown();

    let out = run(
        "return table.concat({\n\
           tostring(print) .. ':' .. tostring(warn),\n\
           string.upper(args.text),\n\
           utf8.len('café') .. '|' .. ('café'):sub(1, utf8.offset('café', 0, 5) - 1) .. '|' .. utf8.char(233),\n\
           tostring(io) .. ',' .. tostring(os) .. ',' .. tostring(require) .. ',' .. tostring(load) .. ',' .. tostring(package),\n\
         }, '/')",
        &json!({ "text": "hi" }),
    )
    .expect("compatibility VM must run");
    assert_eq!(
        out.returned.as_deref(),
        Some("nil:nil/HI/4|caf|é/nil,nil,nil,nil,nil")
    );
}

#[test]
fn math_random_draws_only_from_the_seed_the_vm_was_given() {
    let vm = SectionVm::new(&test_nonce(), &null_emitter(), "Test").expect("VM must build");
    let eval = |source: &str| {
        vm.uninjected_lua()
            .load(source)
            .eval::<String>()
            .expect("the chunk runs")
    };
    // Every expected draw below was computed outside this crate with a
    // reference xoshiro256**. `math.random(0)` is one whole 64-bit draw.
    // A VM nothing seeded draws from the fixed seed (0, 0).
    let two_draws = "return math.random(0) .. ' ' .. math.random(0)";
    assert_eq!(eval(two_draws), "4554719557422691265 4331835599999590920");
    vm.seed_random([-3_572_835_231_721_551_567, -8_962_037_305_301_457_989])
        .expect("the seed installs");
    assert_eq!(eval(two_draws), "-2538964283181059592 -1382995782422572602");
    // With no argument the new seed is the generator's next two draws,
    // which it returns, and the draw after it follows from them.
    assert_eq!(
        eval("local n1, n2 = math.randomseed() return n1 .. ' ' .. n2 .. ' ' .. math.random(0)"),
        "-2860266774601705052 7099798641931708825 532391193148689082"
    );
}

#[test]
fn table_sort_keeps_elements_that_compare_equal_in_their_order() {
    // Stock Lua picks a pivot from the clock and an address once a
    // partition comes out unbalanced, which this list makes happen: three
    // small keys at the ends and the middle of 597 equal ones. The equal
    // elements then end in an order that differs from one run to the next.
    let sorted = run(
        "local list = {}\n\
         for i = 1, 600 do list[i] = { key = 1000, id = i } end\n\
         list[1].key, list[300].key, list[600].key = 1, 2, 3\n\
         table.sort(list, function(a, b) return a.key < b.key end)\n\
         local ids = {}\n\
         for i, element in ipairs(list) do ids[i] = element.id end\n\
         return table.concat(ids, ',')",
        &json!({}),
    )
    .expect("the block runs");
    // The stable order, from the definition and not from the sort: the
    // three small keys, then every other element where it was.
    let stable = [1, 300, 600]
        .into_iter()
        .chain((2..600).filter(|id| *id != 300))
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(sorted.returned.as_deref(), Some(stable.as_str()));
    // The sort merges by `__lt` and by a plain `a < b` in loops of their
    // own. Items with the same key keep their order under `__lt`, and so
    // do an integer and a float of one value.
    let sorted = run(
        "local meta = { __lt = function(a, b) return a.key < b.key end }\n\
         local list = {}\n\
         for i = 1, 9 do list[i] = setmetatable({ key = i % 2, id = i }, meta) end\n\
         table.sort(list)\n\
         local ids = {}\n\
         for i, element in ipairs(list) do ids[i] = element.id end\n\
         local numbers = { 2, 1.0, 1, 1.0, 1 }\n\
         table.sort(numbers)\n\
         for i, number in ipairs(numbers) do numbers[i] = math.type(number) end\n\
         return table.concat(ids, ',') .. '|' .. table.concat(numbers, ',')",
        &json!({}),
    )
    .expect("the block runs");
    assert_eq!(
        sorted.returned.as_deref(),
        Some("2,4,6,8,1,3,5,7,9|float,integer,float,integer,integer")
    );
}

#[test]
fn table_sort_orders_by_less_than_or_by_the_comparison_function() {
    // `var.list` is a view, so the last sort reads and writes through
    // `__index` and `__newindex`.
    let sorted = run(
        "local numbers = { 3, 1.5, -2, 10, 1 }\n\
         table.sort(numbers)\n\
         local words = { 'pear', 'Apple', 'fig', 'apple' }\n\
         table.sort(words, function(a, b) return a > b end)\n\
         var.list = { 'c', 'a', 'b' }\n\
         table.sort(var.list)\n\
         table.sort({})\n\
         table.sort({ 1 }, 'no comparison is made')\n\
         store.write('order.txt', 'descending')\n\
         local waited = { 2, 3, 1 }\n\
         table.sort(waited, function(a, b)\n\
           if store.read('order.txt') == 'descending' then return a > b end\n\
           return a < b\n\
         end)\n\
         return table.concat(numbers, ' ') .. '|' .. table.concat(words, ' ')\n\
           .. '|' .. table.concat(var.list, ' ') .. '|' .. table.concat(waited, ' ')",
        &json!({}),
    )
    .expect("the block runs");
    // The last comparison function waits on the store at each call, which
    // stock Lua's C `table.sort` cannot yield across.
    assert_eq!(
        sorted.returned.as_deref(),
        Some("-2 1 1.5 3 10|pear fig apple Apple|a b c|3 2 1")
    );
}

#[test]
fn table_sort_and_table_concat_fail_on_the_callers_line_in_stock_luas_words() {
    for (call, reason) in [
        (
            "table.sort({ 1, 'x' })",
            "attempt to compare string with number",
        ),
        // A list of three or more items of mixed types is refused for the
        // pair that the merge compares first, where stock Lua's quicksort
        // compares another pair and says `string with number`.
        (
            "table.sort({ 1, {}, 'x' })",
            "attempt to compare table with number",
        ),
        (
            "table.sort(nil)",
            "bad argument #1 to 'sort' (table expected, got nil)",
        ),
        (
            "table.sort({ 2, 1 }, 5)",
            "bad argument #2 to 'sort' (function expected, got number)",
        ),
        // A refused list is named as stock Lua names it, by the `__name`
        // of its metatable. The context has no `__len`.
        (
            "table.sort(context)",
            "bad argument #1 to 'sort' (table expected, got MessageList)",
        ),
        // A `__len` that cannot be called fails where the sort takes the
        // list's length. One that is a userdata is named by the `__name`
        // of its metatable.
        (
            "table.sort(setmetatable({}, { __len = false }))",
            "attempt to call a boolean value",
        ),
        (
            "table.concat(setmetatable({}, { __len = context }))",
            "attempt to call a MessageList value",
        ),
        // A failure Lua raises in the sort's own read of the list, which a
        // comparison function does not put under a protected call.
        (
            "table.sort(setmetatable({}, { __len = function() return 3 end, __index = 5 }), \
             function(a, b) return a < b end)",
            "attempt to index a number value",
        ),
        (
            "table.concat(5)",
            "bad argument #1 to 'concat' (table expected, got number)",
        ),
        (
            "table.concat({}, '', {})",
            "bad argument #3 to 'concat' (number expected, got table)",
        ),
        (
            "table.concat({ 1, {} })",
            "invalid value (table) at index 2 in table for 'concat'",
        ),
        (
            "table.concat(setmetatable({}, { __len = function() return 1 end, __index = 5 }))",
            "attempt to index a number value",
        ),
    ] {
        let error =
            run(&format!("local first_line\n{call}"), &json!({})).expect_err("the call fails");
        assert_eq!(error.prose, refused(reason), "{call}");
        assert_eq!(error.at.map(|at| at.start_line.get()), Some(2), "{call}");
    }
    // A failure the comparison function raises stays on its own line.
    let error = run(
        "table.sort({ 2, 1 }, function(a, b)\n  error('boom')\nend)",
        &json!({}),
    )
    .expect_err("the comparison fails");
    assert_eq!(error.prose, refused("boom"));
    assert_eq!(error.at.map(|at| at.start_line.get()), Some(2));
    // The list is written once, after the last comparison, so a sort whose
    // comparison fails leaves it as it was.
    let kept = run(
        "local list = { 3, 1, 'x', 2 }\n\
         pcall(table.sort, list)\n\
         return table.concat(list, ' ')",
        &json!({}),
    )
    .expect("the block runs");
    assert_eq!(kept.returned.as_deref(), Some("3 1 x 2"));
}

#[test]
fn tostring_and_string_format_print_no_address() {
    let shown = run(
        "local named = setmetatable({}, { __name = 'Named' })\n\
         local rendered = setmetatable({}, { __tostring = function() return 'rendered' end })\n\
         return table.concat({\n\
           tostring({}), tostring(log), tostring(json.null), tostring(context),\n\
           tostring(named), tostring(rendered), tostring(nil), tostring(1.5),\n\
           string.format('%s %8s %-4s| %d%%', {}, log, rendered, 7),\n\
           ('%s'):format(named),\n\
           string.format('%s %%p %s %% p', rendered, {}),\n\
         }, '|')",
        &json!({}),
    )
    .expect("the block runs");
    assert_eq!(
        shown.returned.as_deref(),
        Some(
            "table|function|userdata|MessageList|Named|rendered|nil|1.5\
             |table function rendered| 7%|Named|rendered %p table % p"
        )
    );
    // Stock Lua prints a `__name` as a C string, up to its first zero byte.
    // The whole name would fail a `%s` with a width, which takes no zero.
    let cut = run(
        "return string.format('%4s|', setmetatable({}, { __name = 'a\\0b\\0c' }))",
        &json!({}),
    )
    .expect("the block runs");
    assert_eq!(cut.returned.as_deref(), Some("   a|"));
    let error = run("return string.format('%5p', {})", &json!({})).expect_err("%p is refused");
    assert_eq!(
        error.prose,
        refused("string.format: conversion '%p' is not available, it prints a memory address")
    );
    // The refusal is raised from the line of the call, as an argument
    // error of the stock function is.
    let caught = run(
        "local _, failure = pcall(function()\n\
           local text = string.format('%p', {})\n\
           return text\n\
         end)\n\
         return failure",
        &json!({}),
    )
    .expect("the block runs");
    assert_eq!(
        caught.returned.as_deref(),
        Some(
            "[string \"line 1\"]:2: string.format: conversion '%p' is not available, it prints \
             a memory address"
        )
    );
    // A `%p` behind a `%s` is refused before the `__tostring` of that
    // argument runs, and before the stock function gets the part in front
    // of the `%s`, whose `%d` it would refuse. The look for it starts at
    // the byte behind the `%s` and goes on past a conversion that is no
    // `%p`. A string is such an argument while the metatable of strings
    // has a `__tostring`.
    let early = run(
        "local ran = false\n\
         local shown = setmetatable({}, { __tostring = function() ran = true return 'x' end })\n\
         local _, a = pcall(string.format, '%s %5p', shown, {})\n\
         local _, b = pcall(string.format, '%d %s %5p', 'x', shown, {})\n\
         local _, c = pcall(string.format, '%s%p', shown, {})\n\
         local _, d = pcall(string.format, '%s%d%p', shown, 1, {})\n\
         getmetatable('').__tostring = function(text) ran = true return text end\n\
         local _, e = pcall(string.format, '%s %p', 'abc', {})\n\
         getmetatable('').__tostring = nil\n\
         return tostring(ran) .. '|' .. a .. '|' .. b .. '|' .. c .. '|' .. d .. '|' .. e",
        &json!({}),
    )
    .expect("the block runs");
    let refusal = "|string.format: conversion '%p' is not available, it prints a memory address";
    assert_eq!(early.returned, Some(format!("false{}", refusal.repeat(5))));
    // The stock function's own refusals keep its name and the caller's line.
    let error = run(
        "local first_line\nreturn string.format('%d', {})",
        &json!({}),
    )
    .expect_err("the argument is refused");
    assert_eq!(
        error.prose,
        refused("bad argument #2 to 'format' (number expected, got table)")
    );
    assert_eq!(error.at.map(|at| at.start_line.get()), Some(2));
    // A failure a `__tostring` metamethod raises under `%s` is the
    // metamethod's: a string keeps its line and a table stays the table.
    let error = run(
        "local raising = setmetatable({}, { __tostring = function()\n\
           error('boom')\n\
         end })\n\
         return string.format('%s', raising)",
        &json!({}),
    )
    .expect_err("the metamethod fails");
    assert_eq!(error.prose, refused("boom"));
    assert_eq!(error.at.map(|at| at.start_line.get()), Some(2));
    let caught = run(
        "local raising = setmetatable({}, { __tostring = function() error({ code = 7 }) end })\n\
         local _, failure = pcall(string.format, '%s', raising)\n\
         return tostring(failure.code)",
        &json!({}),
    )
    .expect("the block runs");
    assert_eq!(caught.returned.as_deref(), Some("7"));
}

#[test]
fn a_name_is_copied_where_stock_lua_makes_the_text_of_the_value() {
    // The Engine prints a `__name` that holds a zero byte up to that
    // byte, which takes a copy of the name. The memory limit leaves room
    // for half of that copy here, so a `%s` of the value alone fails with
    // `not enough memory`. The copy is made when the stock function
    // reaches the conversion, and a join makes none of a table with no
    // `__tostring`. So what is refused with no copy is refused all the
    // same: a `%p` behind the `%s`, a `%d` in front of it that takes no
    // string, and the table in a join.
    const NAME: usize = 1 << 20;
    let vm = TestVm::new().build();
    vm.exec(&format!(
        "named = setmetatable({{}}, {{ __name = string.rep('n', {NAME}) .. '\\0' }})"
    ));
    let lua = vm.lua();
    lua.gc_collect().expect("the collector runs");
    lua.set_memory_limit(lua.used_memory() + NAME / 2)
        .expect("the limit is set");
    let failures = vm.eval::<String>(
        "local _, alone = pcall(string.format, '%s', named)\n\
         local _, behind = pcall(string.format, '%s %p', named, {})\n\
         local _, front = pcall(string.format, '%d %s', 'x', named)\n\
         local _, joined = pcall(table.concat, { 'a', named })\n\
         return table.concat({ tostring(alone), behind, front, joined }, '|')",
    );
    let no_memory = author_prose("memory error: not enough memory", ErrorCode::LuaRuntime);
    assert_eq!(
        failures,
        format!(
            "{no_memory}|string.format: conversion '%p' is not available, it prints a memory \
             address|bad argument #2 to 'string.format' (number expected, got string)|invalid \
             value (table) at index 2 in table for 'concat'"
        )
    );
}

#[test]
fn string_format_looks_through_the_rest_of_a_format_once() {
    // The hook counts the instructions of one call. Each `%s` has an
    // argument with a `__tostring`, and the `%%p` behind it makes the
    // look for a `%p` walk the conversions that follow. With one look for
    // a call, each four arguments more cost the same count of
    // instructions. With a look at each argument, they cost more the
    // longer the format is. A `p` in the text makes the look search the
    // rest of the format once more than a `q` does, which is the same
    // count more for four arguments and for eight.
    //
    // A table with no metatable has no `__tostring`, and neither has a
    // table whose `__name` holds a zero byte, whose text the Engine makes.
    // No look is made at either. A look walks the conversions that follow
    // its argument, so it would cost more for eight such arguments in
    // front of eight `%%p` than for the same behind them.
    let vm = TestVm::new().build();
    let run = Arc::new(AtomicUsize::new(0));
    vm.lua()
        .set_hook(HookTriggers::new().every_nth_instruction(1), {
            let run = run.clone();
            move |_lua, _debug| {
                run.fetch_add(1, Ordering::Relaxed);
                Ok(VmState::Continue)
            }
        })
        .expect("the hook installs");
    vm.exec(
        "shown = setmetatable({}, { __tostring = function() return 'x' end })\n\
         plain = {}\n\
         named = setmetatable({}, { __name = 'a\\0b' })\n\
         function formatted(front, behind, count, value)\n\
           local arguments = {}\n\
           for k = 1, count do arguments[k] = value end\n\
           local format = string.rep(front, count) .. string.rep(behind, count)\n\
           return string.format(format, table.unpack(arguments))\n\
         end",
    );
    let instructions = |front: &str, behind: &str, count: usize, value: &str| {
        run.store(0, Ordering::Relaxed);
        vm.exec(&format!(
            "formatted('{front}', '{behind}', {count}, {value})"
        ));
        run.load(Ordering::Relaxed)
    };
    let walked = |count| instructions("%s %%p ", "", count, "shown");
    assert_eq!(walked(12) - walked(8), walked(8) - walked(4));
    let more = |count| {
        instructions("%s p ", "", count, "shown") - instructions("%s q ", "", count, "shown")
    };
    assert_ne!(more(4), 0);
    assert_eq!(more(8), more(4));
    for value in ["plain", "named"] {
        assert_eq!(
            instructions("%s ", "%%p ", 8, value),
            instructions("%%p ", "%s ", 8, value),
            "{value}"
        );
    }
}

#[test]
fn the_replacements_answer_as_stock_lua_does() {
    // Each case runs in a section VM and in a stock Lua, and the two must
    // give the same result or the same failure text. Two things are made
    // equal before the comparison. The address a stock Lua prints after
    // the name of a table or a function is cut. The position of the
    // case's own chunk in front of a failure reads as the line of the
    // case, which is not the same line of the two chunks. A position
    // stays one, so a failure with a position in one Lua and none in the
    // other is a mismatch, and so is one that names the Engine's own
    // chunk.
    for case in CASES {
        assert_eq!(
            in_a_section(case).as_deref(),
            Some(in_stock_lua(case).as_str()),
            "{case}"
        );
    }
}

const DIFF_FAILURES: &[(&str, &str, &str)] = &[
    (
        "local order = table.sort return order(5)",
        "bad argument #1 to 'sort' (table expected, got number)",
        "line 1: bad argument #1 to 'order' (table expected, got number)",
    ),
    (
        "setmetatable(_G, { __index = string.format }) return undefined_name",
        "line 1: bad argument #1 to 'format' (string expected, got table)",
        "line 1: bad argument #1 to 'index' (string expected, got table)",
    ),
    (
        "local _, failure = xpcall(function() error({}) end, string.format) error(failure, 0)",
        "bad argument #1 to 'format' (string expected, got table)",
        "bad argument #1 to 'string.format' (string expected, got table)",
    ),
    (
        "local callee = setmetatable({ 2, 1 }, { __call = table.sort }) callee(5)",
        "line 1: bad argument #2 to 'callee' (function expected, got number)",
        "line 1: bad argument #1 to 'callee' (function expected, got number)",
    ),
    (
        "local joined = table.concat(setmetatable({}, { __index = string.rep, \
         __len = function() return 1 end })) return joined",
        "bad argument #1 to 'index' (string expected, got table)",
        "bad argument #1 to 'string.rep' (string expected, got table)",
    ),
    (
        "local low = { __lt = string.rep } \
         table.sort({ setmetatable({}, low), setmetatable({}, low) })",
        "bad argument #1 to 'lt' (string expected, got table)",
        "bad argument #1 to 'string.rep' (string expected, got table)",
    ),
    (
        "setmetatable(_G, { __index = string.rep }) local value = undefined_name return value",
        "bad argument #1 to 'string.rep' (string expected, got table)",
        "line 1: bad argument #1 to 'index' (string expected, got table)",
    ),
    (
        "setmetatable(_G, { __index = 5 }) return undefined_name",
        "attempt to index a number value",
        "line 1: attempt to index a number value",
    ),
    (
        "setmetatable(_G, { __newindex = true }) undefined_name = 1",
        "attempt to index a boolean value",
        "line 1: attempt to index a boolean value",
    ),
    (
        "setmetatable(_G, { __newindex = setmetatable({}, { __newindex = string.format }) }) \
         undefined_name = 1",
        "bad argument #1 to 'newindex' (string expected, got table)",
        "line 1: bad argument #1 to 'newindex' (string expected, got table)",
    ),
    (
        "setmetatable(_G, { __index = setmetatable({}, { __index = string.rep }) }) \
         return undefined_name",
        "bad argument #1 to 'index' (string expected, got table)",
        "line 1: bad argument #1 to 'index' (string expected, got table)",
    ),
    (
        "setmetatable(_G, { __index = setmetatable({}, { __index = string.format }) }) \
         return undefined_name",
        "bad argument #1 to 'index' (string expected, got table)",
        "line 1: bad argument #1 to 'index' (string expected, got table)",
    ),
];

const METAMETHOD_LEVELS: &[(&str, &str, bool)] = &[
    ("__tostring", "tostring(value)", true),
    ("__tostring", "string.format('%d %s', 1, value)", true),
    ("__tostring", "table.concat({ value })", false),
    ("__len", "table.concat(value)", true),
    ("__index", "table.concat(value)", true),
    ("__len", "table.sort(value)", true),
    ("__index", "table.sort(value)", true),
    ("__newindex", "table.sort(value)", true),
    ("__lt", "table.sort({ value, value })", true),
    ("comparison", "table.sort({ 2, 1 }, meta.comparison)", true),
];

#[test]
fn failures_under_engine_lua_functions_and_tail_calls_differ_from_stock_lua_as_stated() {
    for (case, ours, stock) in DIFF_FAILURES {
        assert_eq!(
            in_a_section(case),
            Some(format!("failed string {ours}")),
            "{case}"
        );
        assert_eq!(
            in_stock_lua(case),
            format!("failed string {stock}"),
            "{case}"
        );
    }
    for (call, refusal) in [
        ("pcall()", "bad argument #1 to 'pcall' (value expected)"),
        (
            "xpcall(type, 5)",
            "bad argument #2 to 'xpcall' (function expected, got number)",
        ),
    ] {
        let case =
            format!("return (select(2, pcall(function() local taken = {call} return taken end)))");
        assert_eq!(
            in_a_section(&case),
            Some(format!("returned string [string \"line 1\"]:2: {refusal}")),
            "{call}"
        );
        assert_eq!(
            in_stock_lua(&case),
            format!("returned string stock:3: {refusal}"),
            "{call}"
        );
    }
}

#[test]
fn a_replacement_stands_under_no_protected_call_and_adds_one_positionless_frame() {
    for &(event, call, stock_takes_it) in &METAMETHOD_LEVELS[..9] {
        let call = if event == "__newindex" {
            "table.sort(value, function() return true end)"
        } else {
            call
        };
        let case = held_open(event, call);
        assert_eq!(
            in_a_section(&case).as_deref(),
            Some("returned string open"),
            "{event} {call}"
        );
        if stock_takes_it {
            assert_eq!(
                in_stock_lua(&case).as_str(),
                "returned string open",
                "{event} {call}"
            );
        }
    }
    for (case, want) in [
        (
            "return (table.concat({ setmetatable({}, { __tostring = function() return {} end }) }))",
            "failed string line 1: '__tostring' must return a string",
        ),
        (
            "return (table.concat({ 'x', 'a', 5, setmetatable({}, { \
               __metatable = 'sealed', __tostring = function() return 'b' end }), 'c' }, '-', 2))",
            "returned string a-5-b-c",
        ),
        (
            "local list = {} \
             list[1] = setmetatable({}, { __tostring = function() \
               setmetatable(list, { __index = 5 }) \
               return 'first' \
             end }) \
             return (table.concat(list, ' ', 1, 2))",
            "failed string attempt to index a number value",
        ),
    ] {
        assert_eq!(in_a_section(case).as_deref(), Some(want), "{case}");
    }
    for (event, call) in [
        ("__tostring", "tostring(value)"),
        ("__tostring", "string.format('%s', value)"),
        ("__tostring", "table.concat({ value })"),
        ("__lt", "table.sort({ value, value })"),
        ("__len", "table.sort(value)"),
        ("__index", "table.sort(value)"),
    ] {
        for (raised, reason) in [
            ("error('boom', 0)", "boom"),
            ("error('boom', 2)", "boom"),
            ("error({})", "error object is a table value"),
            ("error()", "<no error object>"),
        ] {
            let block = format!(
                "local meta = {{ __len = function() return 2 end }}\n\
                 meta.{event} = function()\n\
                   {raised}\n\
                 end\n\
                 local value = setmetatable({{}}, meta)\n\
                 return {call}"
            );
            let error = run(&block, &json!({})).expect_err("the metamethod fails");
            assert_eq!(error.prose, refused(reason), "{event} {call} {raised}");
            assert_eq!(
                error.at.map(|at| at.start_line.get()),
                Some(3),
                "{event} {call} {raised}"
            );
        }
    }
    let error = run("local held = 1\nerror()", &json!({})).expect_err("the block fails");
    assert_eq!(error.prose, refused("<no error object>"));
    assert_eq!(error.at.map(|at| at.start_line.get()), Some(2));

    let expected_levels = [
        r#"[string "line 1"]:2: boom"#,
        "boom",
        r#"[string "line 1"]:5: boom"#,
        "boom",
    ];
    for &(event, call, stock_takes_it) in METAMETHOD_LEVELS {
        for (level, expected) in (1..).zip(expected_levels) {
            let block = format!(
                "local meta = {{ __len = function() return 2 end, __index = function(_, key) return 3 - key end }}\n\
                 meta.{event} = function() error('boom', {level}) end\n\
                 local value = setmetatable({{}}, meta)\n\
                 local _, failure = pcall(function()\n\
                   local result = {call}\n\
                   return result\n\
                 end)\n\
                 return failure"
            );
            let ours = run(&block, &json!({})).expect("the block runs").returned;
            assert_eq!(ours.as_deref(), Some(expected), "{event} {call} {level}");
            if stock_takes_it {
                let stock = Lua::new()
                    .load(&block)
                    .set_name("line 1")
                    .eval::<String>()
                    .expect("the stock Lua runs");
                assert_eq!(stock, expected, "stock {event} {call} {level}");
            }
        }
    }
    let late = "local list = { 2, 1 }\n\
                local _, failure = pcall(function()\n\
                  table.sort(list, function(a, b)\n\
                    list[1], list[2] = nil, nil\n\
                    setmetatable(list, { __newindex = function() error('boom', 3) end })\n\
                    return a < b\n\
                  end)\n\
                end)\n\
                return failure";
    let ours = run(late, &json!({})).expect("the block runs").returned;
    let stock = Lua::new()
        .load(late)
        .set_name("line 1")
        .eval::<String>()
        .expect("the stock Lua runs");
    assert_eq!(
        (ours.as_deref(), stock.as_str()),
        (
            Some(r#"[string "line 1"]:3: boom"#),
            r#"[string "line 1"]:3: boom"#
        )
    );
}

#[test]
fn a_metamethod_waits_where_a_replacement_calls_it_from_lua() {
    let waited = run(
        "store.write('text.txt', 'stored')\n\
         local value = setmetatable({ 'b', 'a' }, {\n\
           __tostring = function() return store.read('text.txt') end,\n\
           __len = function() return #store.read('text.txt') - 4 end,\n\
           __lt = function() return store.read('text.txt') ~= 'stored' end,\n\
         })\n\
         local read = setmetatable({}, {\n\
           __len = function() return 2 end,\n\
           __index = function() return store.read('text.txt') end,\n\
         })\n\
         local texts = { tostring(value), string.format('%s', value), table.concat({ value, value }, ','),\n\
           table.concat(read, '+') }\n\
         table.sort(value)\n\
         table.sort({ value, value })\n\
         local held = { 'd', 'c' }\n\
         table.sort(setmetatable({}, {\n\
           __len = function() return 2 end,\n\
           __index = function(_, key) return store.read('text.txt') and held[key] end,\n\
           __newindex = function(_, key, item) held[key] = store.read('text.txt') and item end,\n\
         }))\n\
         return table.concat(texts, '|') .. '|' .. table.concat(value) .. '|' .. table.concat(held)",
        &json!({}),
    )
    .expect("the block runs");
    assert_eq!(
        waited.returned.as_deref(),
        Some("stored|stored|stored,stored|stored+stored|ab|cd")
    );
}

#[test]
fn a_close_handler_reads_a_failure_under_a_replacement_as_lua_raised_it() {
    for (meta, call, raised, caught) in [
        (
            "__tostring = function() error('boom', 2) end",
            "tostring(value)",
            "boom",
            "boom",
        ),
        (
            "__len = function() return 1 end, __index = 5",
            "table.concat(value)",
            "?:?: attempt to index a number value",
            "attempt to index a number value",
        ),
    ] {
        for (protected, handled, closing) in [
            ("pcall(function()", "end)", raised),
            (
                "xpcall(function()",
                "end, function(text) return text end)",
                caught,
            ),
        ] {
            let seen = run(
                &format!(
                    "local value = setmetatable({{}}, {{ {meta} }})\n\
                     local seen\n\
                     local _, failure = {protected}\n\
                       local closing <close> = setmetatable({{}}, {{\n\
                         __close = function(_, raised) seen = raised end }})\n\
                       return {call}\n\
                     {handled}\n\
                     return seen .. '|' .. failure"
                ),
                &json!({}),
            )
            .expect("the block runs");
            assert_eq!(
                seen.returned,
                Some(format!("{closing}|{caught}")),
                "{protected} {call}"
            );
        }
    }
}

#[test]
fn a_raised_value_with_no_text_fails_the_block_without_its_address() {
    // A number in the shape this platform prints an address in: the C
    // runtime of Windows pads uppercase digits to the pointer's width and
    // puts no `0x` in front.
    let number = if cfg!(windows) {
        format!("{:0width$X}", 0x1f, width = 2 * size_of::<usize>())
    } else {
        "0x1f".to_owned()
    };
    let address_like = format!("error('size: {number}')");
    for (block, reason) in [
        ("error({})", "error object is a table value"),
        ("error(log)", "error object is a function value"),
        // The address of `json.null` is the null pointer, which a C
        // library prints in a shape of its own.
        ("error(json.null)", "error object is a userdata value"),
        (
            "error(setmetatable({}, { __name = 'My Thing' }))",
            "error object is a My Thing value",
        ),
        (
            "error(setmetatable({}, { __tostring = function() return 'rendered' end }))",
            "rendered",
        ),
        // Rust runs each metamethod below, so `mlua` has rendered the
        // raised table, address and all, before the Engine sees it. The
        // address is a real one, in the shape this platform prints.
        (
            "error(setmetatable({}, { __tostring = function() error({}) end }))",
            "error object is a table value",
        ),
        (
            "pairs(setmetatable({}, { __pairs = function() error({}) end }))",
            "error object is a table value",
        ),
        (
            "tools.offer(setmetatable({}, { __len = function() error({}) end }))",
            "error object is a table value",
        ),
        // A `__name` is any string. One that is empty or holds a `: ` stays
        // as it is, and only the address goes.
        ("error(setmetatable({}, { __name = '' }))", ": (address)"),
        (
            "pairs(setmetatable({}, { __pairs = function()\n\
               error(setmetatable({}, { __name = 'a: b' }))\n\
             end }))",
            "a: b: (address)",
        ),
        // A name that starts as `mlua`'s label for a failure of Lua does is
        // a name with a `: ` like any other.
        (
            "error(setmetatable({}, { __name = 'runtime error: Thing' }))",
            "runtime error: Thing: (address)",
        ),
        // A string that ends as such a value does reads the same to the
        // Engine, and loses its number.
        (address_like.as_str(), "size: (address)"),
    ] {
        let error = run(block, &json!({})).expect_err("the block fails");
        assert_eq!(error.prose, refused(reason), "{block}");
    }
    let caught = run(
        "local ok, failure = pcall(pairs, setmetatable({}, { __pairs = function() error({}) end }))\n\
         return failure.message",
        &json!({}),
    )
    .expect("the block catches the failure")
    .returned;
    assert_eq!(
        caught,
        Some(format!(
            "prompt:1: {}",
            refused("error object is a table value")
        ))
    );
    // A `__close` handler gets the failure as `mlua` raised it, before the
    // `pcall` around it returns. It prints as the message `pcall` gives,
    // and a refusal names its type as `type` does.
    let closed = run(
        "local seen\n\
         local _, failure = pcall(function()\n\
           local closing <close> = setmetatable({}, { __close = function(_, raised)\n\
             seen = { tostring(raised), string.format('%s', raised), table.concat({ raised }) }\n\
             seen[4] = select(2, pcall(table.concat, raised))\n\
           end })\n\
           tools.offer(setmetatable({}, { __len = function() error({}) end }))\n\
         end)\n\
         return table.concat({ failure.message, seen[1], seen[2], seen[3], seen[4] }, '\\n')",
        &json!({}),
    )
    .expect("the block catches the failure")
    .returned;
    let message = format!("prompt:7: {}", refused("error object is a table value"));
    let not_a_list = "bad argument #1 to 'table.concat' (table expected, got userdata)";
    assert_eq!(
        closed,
        Some(format!(
            "{}\n{not_a_list}",
            [message.as_str(); 4].join("\n")
        ))
    );
}

#[test]
fn a_failure_keeps_its_text_and_its_line_where_a_part_of_it_is_not_utf8() {
    for (block, reason, line) in [
        // The traceback names the field that holds the function, and the
        // line of an Engine failure is in the traceback alone.
        (
            "local t = {}\nt['\\xff'] = function() tasks.cancel(5) end\nt['\\xff']()",
            "tasks.cancel expects a Task handle or task id, got integer",
            2,
        ),
        // The message of the Engine's error table quotes the key.
        (
            "tasks.spawn('S', { ['\\xff'] = 1 })",
            "tasks.spawn: unknown key \"\u{fffd}\"; accepted keys are args, item, index",
            1,
        ),
    ] {
        let error = run(block, &json!({})).expect_err("the block fails");
        assert_eq!(
            (error.prose, error.at.map(|at| at.start_line.get())),
            (refused(reason), Some(line)),
            "{block}"
        );
    }
}

#[test]
fn an_installed_require_is_runvils_and_loads_no_module() {
    let vm = TestVm::new().with_empty_require().build();
    let step = vm
        .start_block_coro(&program(
            "local ok, err = pcall(require, 'os')\n\
             return type(require) .. '|' .. tostring(ok) .. '|' .. tostring(err) .. '|' \
               .. tostring(os) .. '|' .. tostring(package)",
        ))
        .expect("the refused require is caught");
    let CoroStep::Done(LuaBlockResult::Returned(Some(returned))) = step else {
        panic!("the block must return a string, got {step:?}");
    };
    assert_eq!(
        returned,
        format!(
            "function|false|prompt:1: section `os` not found. {}|nil|nil",
            ErrorCode::LuaRuntime.prose()
        )
    );
}

#[test]
fn setmetatable_refuses_finalizers_and_weak_globals_but_keeps_g_handlers() {
    let step = TestVm::new()
        .shims()
        .build()
        .start_block_coro(&program(
            "local _, gc = pcall(function() setmetatable({}, { __gc = function() end }) end)\n\
             local _, mode = pcall(function() setmetatable(_G, { __mode = 'v' }) end)\n\
             setmetatable(_G, { __index = function(_, key) return 'fallback ' .. key end })\n\
             return tostring(gc) .. '|' .. tostring(mode) .. '|' .. missing_name",
        ))
        .expect("the refusals are caught and the handler installs");
    let CoroStep::Done(LuaBlockResult::Returned(Some(returned))) = step else {
        panic!("the block must return a string, got {step:?}");
    };
    let parts: Vec<&str> = returned.split('|').collect();
    let [gc, mode, fallback] = parts.as_slice() else {
        panic!("expected three parts, got {returned}");
    };
    assert!(
        gc.ends_with("setmetatable: finalizers (__gc) are not available in the sandbox"),
        "a __gc metatable must be refused: {gc}"
    );
    assert!(
        mode.ends_with("setmetatable: weak tables (__mode) are not available in the sandbox"),
        "a weak _G must be refused: {mode}"
    );
    assert_eq!(*fallback, "fallback missing_name");
}

#[test]
fn table_concat_and_table_sort_end_a_sparse_table_at_its_first_gap_on_every_vm() {
    for_each_vm_seed(32, |vm| {
        let data = vm
            .lua()
            .load("return { [1] = 'a', [2] = 'b', [3] = 'c', [5] = 'e', [false] = 'f' }")
            .eval::<Value>()
            .expect("sparse data table");
        let view = crate::proxy::read_only_proxy(
            vm.lua(),
            data,
            |_| "read-only".to_owned(),
            "sparse view",
        )
        .expect("sparse view builds");
        vm.lua()
            .globals()
            .raw_set("sparse_view", view)
            .expect("view global installs");

        let outcome = drive_scalar(
            &vm,
            "local t = { [1] = 'c', [2] = 'a', [3] = 'b', [5] = 'e', [false] = 'f' }\n\
             local joined = table.concat(t, ',')\n\
             local from_two = table.concat(t, ',', 2)\n\
             local at_five = table.concat(t, ',', 5, 5)\n\
             local ok_five, err_five = pcall(table.concat, t, ',', 1, 5)\n\
             table.sort(t)\n\
             local sorted = t[1] .. ',' .. t[2] .. ',' .. t[3] .. '|' .. tostring(t[4]) .. '|' .. t[5]\n\
             local custom = setmetatable({ [1] = 'c', [2] = 'a', [3] = 'b', [5] = 'e', [false] = 'f' }, {\n\
               __len = function() return 2 end,\n\
             })\n\
             local custom_join = table.concat(custom, ',')\n\
             table.sort(custom)\n\
             local custom_sort = custom[1] .. ',' .. custom[2] .. ',' .. custom[3]\n\
             local locked = setmetatable({ [1] = 'c', [2] = 'a', [3] = 'b', [5] = 'e', [false] = 'f' }, {\n\
               __metatable = 'locked',\n\
               __index = function() error('uncalled') end,\n\
             })\n\
             local locked_join = table.concat(locked, ',')\n\
             table.sort(locked)\n\
             local locked_sort = locked[1] .. ',' .. locked[2] .. ',' .. locked[3]\n\
             local view_info = tostring(#sparse_view) .. ':' .. table.concat(sparse_view, ',')\n\
             return table.concat({\n\
               joined,\n\
               from_two,\n\
               at_five,\n\
               tostring(ok_five) .. ':' .. tostring(err_five),\n\
               sorted,\n\
               custom_join,\n\
               custom_sort,\n\
               locked_join,\n\
               locked_sort,\n\
               view_info,\n\
             }, ' / ')",
        )
        .expect("sparse operations run deterministically");
        assert_eq!(
            outcome.as_deref(),
            Some(
                "c,a,b / a,b / e / false:invalid value (nil) at index 4 in table for 'concat' / \
                 a,b,c|nil|e / c,a / a,c,b / c,a,b / a,b,c / 3:a,b,c"
            )
        );
    });
}

#[test]
fn attached_metatables_refuse_late_weak_mode_and_finalizers_and_keep_entries_across_gc() {
    let vm = TestVm::new().shims().build();
    let before = vm.eval::<String>(
        "held_mt = {}\n\
         held_table = setmetatable({ {} }, held_mt)\n\
         local ok_v, err_v = pcall(function() held_mt.__mode = 'v' end)\n\
         local ok_k, err_k = pcall(function() getmetatable(held_table).__mode = 'k' end)\n\
         local ok_gc, err_gc = pcall(function() held_mt.__gc = function() end end)\n\
         for _ = 1, 5000 do local _ = { 1, 2, 3, 4 } end\n\
         return table.concat({\n\
           tostring(ok_v),\n\
           tostring(err_v),\n\
           tostring(ok_k),\n\
           tostring(err_k),\n\
           tostring(ok_gc),\n\
           tostring(err_gc),\n\
         }, '|')",
    );
    vm.lua().gc_collect().expect("full GC runs");
    let kept: String = vm.eval("return type(held_table[1])");
    assert_eq!(kept, "table", "entry survived full GC");
    let parts: Vec<&str> = before.split('|').collect();
    let [ok_v, err_v, ok_k, err_k, ok_gc, err_gc] = parts.as_slice() else {
        panic!("expected six parts, got {before}");
    };
    assert_eq!((*ok_v, *ok_k, *ok_gc), ("false", "false", "false"));
    assert!(
        err_v.ends_with("weak tables (__mode) are not available in the sandbox"),
        "expected weak refusal, got {err_v}"
    );
    assert!(
        err_k.ends_with("weak tables (__mode) are not available in the sandbox"),
        "expected weak refusal, got {err_k}"
    );
    assert!(
        err_gc.ends_with("finalizers (__gc) are not available in the sandbox"),
        "expected finalizer refusal, got {err_gc}"
    );

    let extra: String = vm.eval(
        "local plain = { __mode = 'v' }\n\
         local assigned = {}\n\
         assigned.__mode = 'k'\n\
         local shared = {}\n\
         local a = setmetatable({}, shared)\n\
         local b = setmetatable({}, shared)\n\
         setmetatable(a, nil)\n\
         local still_attached = pcall(function() shared.__mode = 'v' end)\n\
         setmetatable(b, nil)\n\
         shared.__mode = 'v'\n\
         local reattach = pcall(setmetatable, {}, shared)\n\
         local g_target = setmetatable({}, _G)\n\
         local g_mode = pcall(function() __mode = 'v' end)\n\
         setmetatable(g_target, nil)\n\
         local s_target = setmetatable({}, getmetatable(''))\n\
         local s_mode = pcall(function() getmetatable('').__mode = 'v' end)\n\
         setmetatable(s_target, nil)\n\
         local self_mt = { n = 5 }\n\
         setmetatable(self_mt, self_mt)\n\
         local self_mode = pcall(function() self_mt.__mode = 'kv' end)\n\
         self_mt.__tostring = function(t) return 'self:' .. t.n end\n\
         self_mt.__add = function(a, b) return a.n + b.n end\n\
         local self_shown = tostring(self_mt) .. ':' .. tostring(self_mt + self_mt)\n\
         local _, err_obj = pcall(log)\n\
         err_obj[1] = {}\n\
         err_table = err_obj\n\
         local err_mt = getmetatable(err_obj)\n\
         local err_reattached = setmetatable({}, err_mt)\n\
         setmetatable(err_reattached, nil)\n\
         local err_mode = pcall(function() err_mt.__mode = 'v' end)\n\
         local err_gc = pcall(function() err_mt.__gc = function() end end)\n\
         setmetatable(err_obj, nil)\n\
         local err_detached_gc = pcall(function() err_mt.__gc = function() end end)\n\
         local fake = { __metatable = \"a library's environment is guarded\" }\n\
         local forged_mt = setmetatable({}, fake)\n\
         forged_table = setmetatable({ {} }, forged_mt)\n\
         local forged_mode = pcall(function() forged_mt.__mode = 'v' end)\n\
         local bool_m2 = { __metatable = false }\n\
         local bool_m1 = setmetatable({}, bool_m2)\n\
         local bool_child = setmetatable({}, bool_m1)\n\
         local bool_mode = pcall(function() bool_m1.__mode = 'v' end)\n\
         setmetatable(bool_child, nil)\n\
         local post_arr_mt = {}\n\
         post_arr_table = setmetatable({ {} }, post_arr_mt)\n\
         json.array(post_arr_mt)\n\
         local post_arr_mode = pcall(function() post_arr_mt.__mode = 'v' end)\n\
         local nested_p2 = {}\n\
         local nested_p1 = setmetatable({}, nested_p2)\n\
         local nested_pchild = setmetatable({}, nested_p1)\n\
         nested_p2.__pairs = function() return function(_, k) if k == nil then return 'custom', 1 end end, nil, nil end\n\
         local pkey = (function() for k in pairs(nested_p1) do return k end end)()\n\
         setmetatable(nested_pchild, nil)\n\
         local arr = json.array()\n\
         local arr_target = setmetatable({}, arr)\n\
         local arr_mode = pcall(function() arr.__mode = 'v' end)\n\
         setmetatable(arr_target, nil)\n\
         local dyn = {}\n\
         local obj = setmetatable({ n = 3 }, dyn)\n\
         dyn.__index = { extra = 4 }\n\
         dyn.__add = function(x, y) return x.n + y.extra end\n\
         dyn.__metatable = 'sealed-dyn'\n\
         local locked = pcall(setmetatable, obj, nil)\n\
         return table.concat({\n\
           plain.__mode,\n\
           assigned.__mode,\n\
           tostring(still_attached),\n\
           tostring(reattach),\n\
           tostring(g_mode),\n\
           tostring(s_mode),\n\
           tostring(self_mode),\n\
           self_shown,\n\
           tostring(err_mode),\n\
           tostring(err_gc),\n\
           tostring(err_detached_gc),\n\
           tostring(forged_mode),\n\
           tostring(getmetatable(bool_m1)),\n\
           tostring(bool_mode),\n\
           tostring(post_arr_mode),\n\
           tostring(pkey),\n\
           tostring(arr_mode),\n\
           tostring(obj + obj),\n\
           getmetatable(obj),\n\
           tostring(locked),\n\
         }, '|')",
    );
    vm.lua().gc_collect().expect("second full GC runs");
    let survived: String = vm.eval(
        "return type(err_table[1]) .. ':' .. type(forged_table[1]) .. ':' .. type(post_arr_table[1])",
    );
    assert_eq!(survived, "table:table:table");
    assert_eq!(
        extra,
        "v|k|false|false|false|false|false|self:5:10|false|false|false|false|false|false|false|custom|false|7|sealed-dyn|false"
    );
}

#[test]
fn untrusted_global_preserves_text_and_rejects_tables() {
    let outcome = run(
        "return untrusted('a < b') .. '\\n@@SPLIT@@\\n' .. untrusted('same') .. '\\n@@SPLIT@@\\n' .. untrusted('same')",
        &json!({}),
    )
    .expect("untrusted must run");
    let returned = outcome.returned.expect("untrusted returns a string");
    let parts: Vec<&str> = returned.split("\n@@SPLIT@@\n").collect();
    let [wrapped, first, second] = parts.as_slice() else {
        panic!("expected three parts");
    };
    assert_eq!(*wrapped, "a < b");
    assert_eq!(*first, "same");
    assert_eq!(first, second);

    let error = run("return untrusted({})", &json!({})).expect_err("a table is not a string");
    assert_eq!(error.code, ErrorCode::LuaRuntime);
}

#[test]
fn a_string_argument_that_is_not_utf8_is_refused_in_the_words_of_the_engine() {
    let vm = TestVm::new().shims().build();
    for (call, expected) in [
        (
            "tools.get('a\\xff')",
            "tools.get id must be a valid UTF-8 string",
        ),
        (
            "tools.packs.get('a\\xff')",
            "tools.packs.get name must be a valid UTF-8 string",
        ),
        (
            "jump('a\\xff')",
            "section target must be a valid UTF-8 string",
        ),
        (
            "prompt.section_or('a\\xff', 'd')",
            "section target must be a valid UTF-8 string",
        ),
        (
            "untrusted('a\\xff')",
            "untrusted text must be a valid UTF-8 string",
        ),
        (
            "models.get('a\\xff')",
            "models.get label must be a valid UTF-8 string",
        ),
    ] {
        assert_eq!(vm.refusal(call), expected, "{call}");
    }
}

#[test]
fn text_arguments_and_model_targets_report_their_distinct_type_requirements() {
    let vm = TestVm::new().shims().build();
    for (call, expected) in [
        (
            "untrusted({})",
            "bad argument #1: error converting Lua table to String (expected string or number)",
        ),
        (
            "models.get({})",
            "models.get takes a model role name or a model handle, got table; select a member such as clerks[1]",
        ),
        (
            "models.get(5)",
            "models.get takes a model role name or a model handle, got number",
        ),
    ] {
        if call.starts_with("models.") {
            assert_eq!(vm.refusal(call), expected, "{call}");
        } else {
            assert_eq!(
                root_text(&vm.eval_err(&format!("return {call}"))),
                expected,
                "{call}"
            );
        }
    }
}

#[test]
fn a_stack_overflow_has_no_position_of_an_engine_chunk_wherever_lua_meets_it() {
    // Lua raises a stack overflow in the function that makes the call it
    // has no room for: the author's `__tostring`, or a function of the
    // Engine's under it. The locals move the frame the stack runs out in.
    for pad in 0..PADS {
        let locals = "local p = 0\n".repeat(pad);
        let nest = format!(
            "local t = setmetatable({{}}, {{ __tostring = function(self)\n{locals}\
             local s = string.format('%d<%s>%d', 1, self, 2) return s end }})\n"
        );
        let raised = run(&format!("{nest}return string.format('%s', t)"), &json!({}))
            .expect_err("the nest overflows");
        assert_eq!(
            raised.prose,
            author_prose("stack overflow", ErrorCode::LuaRuntime),
            "pad {pad}"
        );
        // The caught failure is the string that Lua raised. It starts
        // with nothing, or with the line of the author's that made the
        // call.
        let caught = run(
            &format!(
                "{nest}local ok, failure = pcall(string.format, '%s', t)\n\
                 return type(failure) .. '|' .. tostring(failure)"
            ),
            &json!({}),
        )
        .expect("the block runs")
        .returned
        .expect("the block returns a text");
        let position = format!("[string \"line 1\"]:{}: ", pad + 2);
        assert_eq!(
            caught.replace(&position, ""),
            "string|stack overflow",
            "pad {pad}"
        );
    }
}

#[test]
fn a_failure_that_is_not_the_stock_functions_own_passes_a_replacement_as_it_is() {
    // The `pcall` of the stock function is the call that meets Lua's
    // limit of nested C calls, so the failure it catches is Lua's and no
    // refusal of the stock function. The replacement raises it again
    // with no position put in front.
    //
    // The join of a value with `__tostring` meets the limit too: the
    // replacement reads the elements itself and makes its one stock call
    // after them, so no refusal of the stock function is caught at each
    // level, which would set Lua's count of nested C calls back. The
    // nest ends itself far past that limit, so a join that went on would
    // fail with other words.
    for call in [
        "string.format('%d', 1)",
        "table.concat({ 'a', 'b' })",
        "table.concat({ value })",
    ] {
        let caught = run(
            &format!(
                "local value = setmetatable({{}}, {{ __tostring = function() return 'v' end }})\n\
                 local depth = 0\n\
                 local list list = setmetatable({{}}, {{ __len = function()\n\
                 depth = depth + 1\n\
                 if depth > 1000 then error('past the limit of nested C calls', 0) end\n\
                 local text = {call}\n\
                 return #list end }})\n\
                 local ok, failure = pcall(function() return #list end)\n\
                 return type(failure) .. '|' .. tostring(failure)"
            ),
            &json!({}),
        )
        .expect("the block runs")
        .returned;
        assert_eq!(caught.as_deref(), Some("string|C stack overflow"), "{call}");
    }
}

#[test]
fn a_block_joins_numbers_and_a_value_with_tostring_near_the_memory_limit() {
    // Whether such a join fits depends on what the heap holds when the
    // stock call starts: the buffer of that call grows with no
    // collection, beside the strings that the stock function makes of
    // the numbers. A replacement that first tries the stock function over
    // the author's list leaves the string of every number in front of the
    // value as garbage, and each of these joins then fails with `not
    // enough memory`. The VM has the shims, as the VM of every block has,
    // and the block holds a string of three sizes beside the list.
    for held in [0, 16_000, 32_000] {
        let vm = TestVm::new().limits(4 * 1024 * 1024).shims().build();
        let joined = vm.drive(&block(&format!(
            "local held = string.rep('x', {held})\n\
             local list = {{}}\n\
             for i = 1, 80000 do list[i] = i end\n\
             list[#list] = setmetatable({{}}, {{ __tostring = function() return 'v' end }})\n\
             return tostring(#table.concat(list))"
        )));
        assert_eq!(
            joined.and_then(returned_text).ok().flatten().as_deref(),
            Some("388890"),
            "a held string of {held} bytes"
        );
    }
}

#[test]
fn a_failure_under_the_concat_of_an_error_value_has_no_position_of_an_engine_chunk() {
    // The `__concat` of an error value is a Lua function of the Engine's.
    // Level 3 of the `error` names it, and so does a stack overflow that
    // Lua raises in it.
    let leveled = run(
        "local _, refused = pcall(tools.offer, 5)\n\
         local bad = setmetatable({}, { __tostring = function() error('boom', 3) end })\n\
         local _, failure = pcall(function() return refused .. bad end)\n\
         return failure",
        &json!({}),
    )
    .expect("the block runs");
    assert_eq!(leveled.returned.as_deref(), Some("boom"));
    for pad in CONCAT_PADS {
        let locals = "local p = 0\n".repeat(pad);
        let raised = run(
            &format!(
                "local _, refused = pcall(tools.offer, 5)\n\
                 local function nest(n)\n{locals}\
                 local text = refused .. 'x'\n\
                 return nest(n + 1) .. text end\n\
                 return nest(1)"
            ),
            &json!({}),
        )
        .expect_err("the nest overflows");
        assert_eq!(
            raised.prose,
            author_prose("stack overflow", ErrorCode::LuaRuntime),
            "pad {pad}"
        );
    }
    let joined = run(
        "tostring = function() return 'replaced' end\n\
         local _, refused = pcall(tools.offer, 5)\n\
         local a = refused .. '!'\n\
         local b = refused .. {}\n\
         return (a == refused.message .. '!' and b == refused.message .. 'table') and 'ok' or (a .. '|' .. b)",
        &json!({}),
    )
    .expect("the block runs");
    assert_eq!(joined.returned.as_deref(), Some("ok"));
}

#[test]
fn a_memory_error_under_a_replacement_is_caught_and_the_block_goes_on() {
    // The loop fills the heap, and each call asks a Rust function of the
    // replacement about a value: `tostring` about the `__tostring` and
    // the `__name` of a table, and the sort about the `__lt` of a
    // string. So the allocation that passes the limit is one that such a
    // function makes, when it makes any, or one of the block's with such
    // a function next. The filler moves which one.
    for pad in 0..MEMORY_PADS {
        for call in ["tostring(hold)", "pcall(table.sort, { label, 1 })"] {
            let vm = TestVm::new().limits(4 * 1024 * 1024).shims().build();
            let block = program(&format!(
                "local filler = string.rep('x', {pad})\n\
                 local hold = table.create(80000)\n\
                 local label = 'row'\n\
                 local ok, failure = pcall(function()\n\
                   local i = 0\n\
                   while true do\n\
                     i = i + 1\n\
                     local text = {call}\n\
                     hold[i] = {{}}\n\
                   end\n\
                 end)\n\
                 hold = nil\n\
                 store.write('after.txt', 'the block went on')\n\
                 return tostring(ok) .. ' | ' .. tostring(failure) .. ' | ' .. store.read('after.txt')"
            ));
            let went_on = "false | not enough memory | the block went on".to_owned();
            assert_eq!(
                vm.drive(&block).map_err(|error| error.message),
                Ok(LuaBlockResult::Returned(Some(went_on))),
                "pad {pad}, {call}"
            );
        }
    }
}

#[test]
fn an_argument_error_names_a_stock_function_by_its_stock_name_alone() {
    // A call from C or from an Engine chunk gives the function no name,
    // so Lua looks for the function in its libraries, in the order of
    // their hash, which differs from one VM to the next. The block holds
    // three stock functions under a second name each, a global or a
    // field of a library, and no VM names one by it.
    let block = "up = string.upper string.again = string.rep floor = math.floor \
                 local shown = {} \
                 local function note(_, failure) shown[#shown + 1] = tostring(failure) end \
                 note(pcall(up)) \
                 note(pcall(tostring, setmetatable({}, { __tostring = up }))) \
                 note(pcall(table.sort, { 'a', 'b' }, string.again)) \
                 note(pcall(string.gsub, 'x', '.', floor)) \
                 return table.concat(shown, ' | ')";
    let named = "bad argument #1 to 'string.upper' (string expected, got no value) | \
                 bad argument #1 to 'string.upper' (string expected, got table) | \
                 bad argument #2 to 'string.rep' (number expected, got string) | \
                 bad argument #1 to 'math.floor' (number expected, got string)";
    for_each_vm_seed(NAMING_VMS, |vm| {
        let outcome = drive_scalar(&vm, block).expect("the block runs");
        assert_eq!(outcome.as_deref(), Some(named));
    });
    // The libraries that Lua looks in hold no function under two names
    // as the Engine leaves them, its own global functions among them, so
    // the name of each is the same in every VM.
    let vm = TestVm::new().with_empty_require().build();
    let libraries = vm
        .lua()
        .named_registry_value::<mlua::Table>("_LOADED")
        .expect("the registry has the libraries");
    // Each global function of the Engine is in the copy of the globals
    // that Lua looks in, so a block that takes the global away takes no
    // name from the function.
    let copy = libraries
        .raw_get::<mlua::Table>("_G")
        .expect("the libraries have the copy of the globals");
    let engine = [
        "call",
        "execute",
        "jump",
        "log",
        "pcall",
        "require",
        "untrusted",
        "xpcall",
    ];
    let copied = engine
        .into_iter()
        .filter(|name| {
            let global = vm.lua().globals().raw_get::<Value>(*name);
            let global = global.expect("the global reads");
            let copy = copy.raw_get::<Value>(*name).expect("the copy reads");
            global.is_function() && global == copy
        })
        .collect::<Vec<_>>();
    assert_eq!(copied, engine);
    let mut held = std::collections::BTreeMap::<usize, Vec<String>>::new();
    for library in libraries.pairs::<String, mlua::Table>() {
        let (library, fields) = library.expect("a library is a table");
        for field in fields.pairs::<Value, Value>() {
            let (name, value) = field.expect("the field reads");
            if value.is_function() {
                let name = name.to_string().expect("the name is text");
                held.entry(value.to_pointer() as usize)
                    .or_default()
                    .push(format!("{library}.{name}"));
            }
        }
    }
    let twice = held
        .into_values()
        .filter(|names| names.len() > 1)
        .collect::<Vec<_>>();
    assert_eq!(twice, Vec::<Vec<String>>::new());
}

#[test]
fn a_traceback_names_a_call_that_no_lua_code_names_the_same_in_every_vm() {
    // The sort calls its comparison function from an Engine chunk, which
    // gives it no name. A function of Lua's library has its stock name
    // there, and a function of the block under two globals the line that
    // defines it. A global function of the Engine has the name of its
    // global, a Rust function as a Lua function, also where the block
    // holds it under another global and has taken that global away.
    let cases: [(&str, &[&str]); 4] = [
        (
            "floor = math.floor table.sort({ 'a', 'b' }, floor)",
            &["[C]: in function 'math.floor'"],
        ),
        (
            "function boom() local t = nil return t.x end again = boom \
             table.sort({ 2, 1 }, boom)",
            &[
                "Engine: in metamethod 'index'",
                "test program:1: in function <test program:1>",
            ],
        ),
        (
            "leap = jump jump = nil table.sort({ 2, 1 }, leap)",
            &["[C]: in function 'jump'"],
        ),
        (
            "guarded = xpcall xpcall = nil table.sort({ 2, 1 }, guarded)",
            &["[C]: in upvalue 'error'", "Engine: in function 'xpcall'"],
        ),
    ];
    let below = [
        "?: in field 'sort'",
        "test program:1: in function <test program:1>",
        "(...tail calls...)",
        "[C]: in upvalue 'raw_xpcall'",
    ];
    for (block, frames) in cases {
        for_each_vm_seed(NAMING_VMS, |vm| {
            let failure = drive_scalar(&vm, block).expect_err("the block fails");
            let shown = failure
                .message
                .lines()
                .skip_while(|line| *line != "stack traceback:")
                .skip(1)
                .filter_map(|line| {
                    let frame = line.trim();
                    match frame.split_once(": in ") {
                        Some((at, name)) if at.contains("__impl_coro.lua") => {
                            (!name.starts_with("function <")).then(|| format!("Engine: in {name}"))
                        }
                        _ => Some(frame.to_owned()),
                    }
                })
                .collect::<Vec<_>>();
            let expected = frames.iter().chain(&below).copied().collect::<Vec<_>>();
            assert_eq!(shown, expected, "{block}");
        });
    }
}

/// How many frame sizes `a_stack_overflow_has_no_position_of_an_engine_chunk_wherever_lua_meets_it`
/// tries.
const PADS: usize = 8;

/// The frame sizes
/// `a_failure_under_the_concat_of_an_error_value_has_no_position_of_an_engine_chunk`
/// tries, among which the stack runs out in the `__concat`.
const CONCAT_PADS: std::ops::Range<usize> = 26..36;

/// How many lengths of filler
/// `a_memory_error_under_a_replacement_is_caught_and_the_block_goes_on`
/// tries.
const MEMORY_PADS: usize = 16;

/// How many VMs
/// `an_argument_error_names_a_stock_function_by_its_stock_name_alone`
/// and `a_traceback_names_a_call_that_no_lua_code_names_the_same_in_every_vm`
/// run each block in. Without the copies of the libraries a VM names a
/// function that a block holds under two names by either, about one time
/// in two each.
const NAMING_VMS: usize = 16;

/// The cases of `the_replacements_answer_as_stock_lua_does`.
const CASES: &[&str] = &[
    r#"return (string.format('%5.2f|%-5d|%+d|%05d|%x|%c|%g|%i|%q', 1.5, 3, 4, 6, 255, 65, 1.5, 7, 'a"b'))"#,
    "return (string.format('%s %s %s %10s|%-6s|%.2s', nil, true, 1.5, 'abc', 'abc', 'abc'))",
    "return (string.format('%s|%.3s|%s|%d', {}, {}, function() end, 3))",
    "return (string.format('%s %s', setmetatable({}, { __name = 'Named' }), setmetatable({}, { __name = 5 })))",
    "return (string.format('100%% %%s %s', setmetatable({}, { __tostring = function() return 'T' end })))",
    "return (string.format('%s', setmetatable({}, { __tostring = function() return {} end })))",
    "return (string.format('%s', setmetatable({}, { __tostring = function() error('boom', 0) end })))",
    // A `__tostring` that changes what a later argument prints as: the
    // argument's own metatable, then another argument's.
    "local value = setmetatable({}, { __tostring = function(self) setmetatable(self, nil) return 'first' end }) \
     return (string.format('%s|%s', value, value))",
    "local later = {} \
     local first = setmetatable({}, { __tostring = function() \
       setmetatable(later, { __tostring = function() return 'later' end }) return 'first' end }) \
     return (string.format('%s|%s', first, later))",
    // The stock function refuses an argument before it prints a later one.
    "local calls = 0 \
     local counted = setmetatable({}, { __tostring = function() calls = calls + 1 return 'x' end }) \
     pcall(string.format, '%s %d %s', counted, 'x', counted) return calls",
    "getmetatable('').__tostring = function(text) return '<' .. text .. '>' end \
     return (string.format('%s %s %s', 'x', {}, setmetatable({}, { __tostring = function() return 't' end })))",
    // A `__name` is printed up to its first zero byte, as a C string,
    // and a refusal names a type by it up to there.
    "local named = setmetatable({}, { __name = 'a\\0b\\0c' }) \
     return (string.format('%s|', named) .. tostring(named))",
    "table.sort({ 1, 2 }, setmetatable({}, { __name = 'a\\0b\\0c' }))",
    "table.concat(setmetatable({}, { __len = setmetatable({}, { __name = 'a\\0b\\0c' }) }))",
    // A `__tostring` of the string metatable that returns no string. The
    // case takes it out again, because the comparison prints strings.
    "local strings = getmetatable('') \
     strings.__tostring = function() return {} end \
     local _, failure = pcall(function() return (tostring('x')) end) \
     strings.__tostring = nil \
     error(failure, 0)",
    // The parts of a format on the two sides of a `__tostring`: the
    // conversions keep their flags, and a refused argument its number.
    "local value = setmetatable({}, { __tostring = function() return 'v' end }) \
     return (string.format('%d|%5s|%-5s|%.1s|%%|%s|%x', 7, value, value, value, value, 255))",
    "local value = setmetatable({}, { __tostring = function() return 'v' end }) \
     return (string.format('%s %s %d', value, value, 'x'))",
    "local value = setmetatable({}, { __tostring = function() return 'v' end }) \
     return (string.format('%s %d', value))",
    "return (string.format('%s %5s', 1, setmetatable({}, { __tostring = function() return 'a\\0b' end })))",
    "return (string.format('%d %s', 1, setmetatable({}, { __tostring = function() return {} end })))",
    "return (string.format('%s|%5s', setmetatable({}, { __tostring = function() return 1.0 end }), \
       setmetatable({}, { __tostring = function() return 7 end })))",
    // What the stock function refuses before it asks the argument for
    // its text, and what it refuses after: a conversion too long by one
    // byte, the longest one it reads, a flag `%s` does not take, and a
    // `%` that is no conversion.
    "local calls = 0 \
     local counted = setmetatable({}, { __tostring = function() calls = calls + 1 return 'x' end }) \
     local _, failure = pcall(string.format, '%s %000000000000000000000s', counted, counted) \
     return calls .. ' ' .. failure",
    "local calls = 0 \
     local counted = setmetatable({}, { __tostring = function() calls = calls + 1 return 'x' end }) \
     local _, failure = pcall(string.format, '%s %00000000000000000000s', counted, counted) \
     return calls .. ' ' .. failure",
    "local calls = 0 \
     local counted = setmetatable({}, { __tostring = function() calls = calls + 1 return 'x' end }) \
     local _, failure = pcall(string.format, '%s %#s %s', counted, counted, counted) \
     return calls .. ' ' .. failure",
    "local calls = 0 \
     local counted = setmetatable({}, { __tostring = function() calls = calls + 1 return 'x' end }) \
     local _, failure = pcall(string.format, '%s %5% %s', counted, counted, counted) \
     return calls .. ' ' .. failure",
    // A `__tostring` that is no function: Lua calls it through
    // `__call`, at most 15 deep, or refuses it by the type of the first
    // value it cannot call.
    "local callee = setmetatable({}, { __call = function(_, value) return type(value) end }) \
     local value = setmetatable({}, { __tostring = callee }) \
     return (tostring(value) .. string.format('%s', value))",
    "return (tostring(setmetatable({}, { __tostring = setmetatable({}, { __call = function() return {} end }) })))",
    "return (string.format('%s', setmetatable({}, { __tostring = setmetatable({}, { __name = 'Named', __call = 5 }) })))",
    "local callee = function() return 'called' end \
     for _ = 1, 15 do callee = setmetatable({}, { __call = callee }) end \
     return (tostring(setmetatable({}, { __tostring = callee })))",
    "local callee = function() return 'called' end \
     for _ = 1, 16 do callee = setmetatable({}, { __call = callee }) end \
     return (tostring(setmetatable({}, { __tostring = callee })))",
    "return (tostring(setmetatable({}, { __tostring = function() return 2^53 end })))",
    "return (string.format('%s %s', 1))",
    "return (string.format('%d', 'x'))",
    "return (string.format('%y', 1))",
    "return (string.format())",
    "return (string.format(nil))",
    "return (string.format(5, {}))",
    "return (tostring())",
    "return (tostring(nil) .. tostring(2^63) .. tostring(-0.0) .. tostring(3) .. tostring(true))",
    "return (tostring({}) .. '|' .. tostring(function() end) .. '|' .. tostring(setmetatable({}, { __name = 'Named' })))",
    "return (tostring(setmetatable({}, { __tostring = function() return {} end })))",
    "return (tostring(setmetatable({}, { __tostring = 5 })))",
    "math.randomseed(42) local t = {} for i = 1, 500 do t[i] = math.random(1, 1000000) end \
     table.sort(t) return table.concat(t, ' ')",
    "local t = { 'pear', 'fig', 'apple', 'Apple' } table.sort(t, function(a, b) return a > b end) \
     return table.concat(t, ' ')",
    "table.sort({ 1, 'x', 2 })",
    // The default order of values that are no two numbers and no two
    // strings: by `__lt`, of the left value first, or refused by the
    // names of the two types.
    "local meta = { __lt = function(a, b) return a.key < b.key end } \
     local list = {} \
     for i, key in ipairs({ 3, 1, 2 }) do list[i] = setmetatable({ key = key }, meta) end \
     table.sort(list) \
     return list[1].key .. list[2].key .. list[3].key",
    "local strings = getmetatable('') \
     strings.__lt = function(a, b) return tonumber(a) < tonumber(b) end \
     local list = { 3, '1', 2 } \
     local ok, failure = pcall(table.sort, list) \
     strings.__lt = nil \
     return tostring(failure) .. list[1] .. list[2] .. list[3]",
    "table.sort({ {}, 1 })",
    "table.sort({ setmetatable({}, { __name = 'Named' }), setmetatable({}, { __name = 'Named' }) })",
    // A `__len` that cannot be called is named by its `__name`.
    "table.sort(setmetatable({}, { __len = setmetatable({}, { __name = 'Named' }) }))",
    "table.sort({ setmetatable({}, { __lt = false }), 1 })",
    "local low = { __lt = false } \
     table.sort({ setmetatable({}, low), setmetatable({}, low) })",
    // Of two values with a `__lt` each, the left one of the comparison
    // gives it: the sort asks whether the second item is less than the
    // first.
    "local good = setmetatable({}, { __lt = function() return true end }) \
     local bad = setmetatable({}, { __lt = 5 }) \
     table.sort({ good, bad })",
    "local good = setmetatable({}, { __lt = function() return true end }) \
     local bad = setmetatable({}, { __lt = 5 }) \
     table.sort({ bad, good }) \
     return 'sorted'",
    "table.sort({ 1, setmetatable({}, { __lt = setmetatable({}, { __call = function() error('called', 0) end }) }) })",
    "table.sort(setmetatable({}, { __len = false }))",
    "table.sort(setmetatable({ 2, 1 }, { __len = setmetatable({}, { __call = function() return 2 end }) }))",
    // A `__len` behind 15 `__call` metamethods is called, and a `__lt`
    // behind 16 is refused for their number before the last is asked for
    // its own.
    "local callee = function() return 0 end \
     for _ = 1, 15 do callee = setmetatable({}, { __call = callee }) end \
     table.sort(setmetatable({}, { __len = callee }))",
    "local callee = {} \
     for _ = 1, 16 do callee = setmetatable({}, { __call = callee }) end \
     local value = setmetatable({}, { __lt = callee }) \
     table.sort({ value, value })",
    "table.sort(setmetatable({}, { __len = function() return 0x7fffffff end }))",
    "table.sort()",
    "table.sort({ 3, 1, 2 }, 5)",
    "table.sort({ 1 }, 5)",
    "table.sort({ 3, 1, 2 }, function() error('boom', 0) end)",
    "local t = setmetatable({ 3, 1, 2 }, { __len = function() return 3.0 end }) table.sort(t) \
     return table.concat(t, ' ', 1, 3)",
    "table.sort(setmetatable({}, { __len = function() return 2.5 end }))",
    "table.sort(setmetatable({}, { __len = function() return 3 end, __index = 5 }))",
    // The write of an element follows a chain of `__newindex` tables, to
    // a table that takes it, to a value that cannot, or past the count
    // Lua follows. The list reads as 2, 1, so the stock sort writes it.
    "local taken = {} \
     table.sort(setmetatable({}, { __len = function() return 2 end, \
       __index = function(_, key) return 3 - key end, \
       __newindex = setmetatable({}, { __newindex = taken }) })) \
     return taken[1] .. taken[2]",
    "table.sort(setmetatable({}, { __len = function() return 2 end, \
       __index = function(_, key) return 3 - key end, __newindex = 5 }))",
    "local list = setmetatable({}, { __len = function() return 2 end, \
       __index = function(_, key) return 3 - key end }) \
     getmetatable(list).__newindex = list \
     table.sort(list)",
    "local a, b = math.randomseed(7, 9) return a .. ' ' .. b .. ' ' .. math.random(0)",
    "math.randomseed('5') return math.random(0)",
    "math.randomseed(1.5)",
    "math.randomseed(nil)",
    "math.randomseed(1, 'x')",
    "return (table.concat({ 1, 2, 3 }, ', ', 2))",
    "return (table.concat({}, {}))",
    "return (table.concat({ 1, {}, 3 }))",
    "return (table.concat({ 1, 2 }, '', 2, 1) .. table.concat({}, 'x') .. table.concat({ 1, nil, 3 }, '', 3, 3))",
    "return (table.concat({ 1, 2, 3 }, 5, '2', 3.0))",
    "return (table.concat({ 1, 2, true }))",
    "return (table.concat({ 1, 2, true }, '', 2))",
    "return (table.concat({ 1, 2 }, ', ', 1, 3))",
    "return (table.concat())",
    "return (table.concat(nil))",
    "return (table.concat('abc'))",
    "return (table.concat({ 1, 2 }, ', ', 'x'))",
    "return (table.concat({ 1, 2 }, ', ', 1.5))",
    "return (table.concat({ 1, 2 }, ', ', 1, {}))",
    "return (table.concat(setmetatable({}, { __len = false })))",
    "return (table.concat(setmetatable({}, { __len = function() return 'x' end })))",
    "return (table.concat(setmetatable({}, { __len = function() return 2 end, __index = 5 })))",
    "return (table.concat(setmetatable({}, { __len = function() return 2 end, \
       __index = function(_, key) return key end }), '-'))",
    // The read of an element follows a chain of `__index` tables, to
    // a value, to no value, or past the count Lua follows.
    "local last = { 'a', 'b' } \
     local list = setmetatable({}, { __len = function() return 2 end, \
       __index = setmetatable({}, { __index = setmetatable({}, { __index = last }) }) }) \
     return (table.concat(list, '-'))",
    "return (table.concat(setmetatable({}, { __len = function() return 1 end, __index = 'text' })))",
    "local list = setmetatable({}, { __len = function() return 1 end }) \
     getmetatable(list).__index = list \
     return (table.concat(list))",
    // The stock function takes the length, then refuses a separator or
    // a bound, and only then reads an element.
    "local seen = {} \
     local list = setmetatable({}, { \
       __len = function() seen[#seen + 1] = 'length' return 1 end, \
       __index = function() seen[#seen + 1] = 'read' return 'x' end }) \
     pcall(table.concat, list, {}) \
     pcall(table.concat, list, '', 'x') \
     pcall(table.concat, list, '', 1, 1) \
     return table.concat(seen, ' ')",
    // A refused list is named by the `__name` of its metatable.
    "getmetatable('').__name = 'Text' return (table.concat('abc'))",
    "getmetatable('').__name = 'Text' table.sort('abc')",
    "table.sort({ 2, 1 }, setmetatable({}, { __name = 'Comparator' }))",
    "table.sort({ 2, 1 }, setmetatable({}, { __call = function(_, a, b) return a < b end }))",
    "local strings = getmetatable('') \
     strings.__newindex = function() end \
     strings.__len = function() return 5 end \
     table.sort('ba')",
    // A list that is no table needs each event that the function uses: a
    // sort an `__index`, a `__newindex`, and a `__len`, and a join the
    // first and the last. The two cases that take the `__index` of
    // strings out put it back, because the comparison calls a method of
    // its text.
    "getmetatable('').__len = function() return 3 end table.sort('cab')",
    "local strings = getmetatable('') \
     local index = strings.__index \
     strings.__index = nil \
     strings.__newindex = function() end \
     strings.__len = function() return 3 end \
     local _, failure = pcall(function() table.sort('cab') end) \
     strings.__index = index \
     error(failure, 0)",
    "local strings = getmetatable('') \
     local index = strings.__index \
     strings.__index = nil \
     strings.__len = function() return 3 end \
     local _, failure = pcall(function() return (table.concat('cab')) end) \
     strings.__index = index \
     error(failure, 0)",
    // Lua takes the length of a string with no look at its `__len`.
    "local strings = getmetatable('') \
     strings.__len = false \
     strings.__index = function(text, at) \
       return type(at) == 'number' and string.sub(text, at, at) or string[at] \
     end \
     return (table.concat('abc', '-'))",
    // Lua finds the `__tostring` of a string by a raw read of the string
    // metatable, so an `__index` of a metatable of that metatable gives
    // none.
    "setmetatable(getmetatable(''), { __index = function(_, key) \
       if key == '__tostring' then return function() return 'indexed' end end \
     end }) \
     local shown = tostring('abc') .. '|' .. string.format('%s|%5s', 'abc', 'abc') \
     setmetatable(getmetatable(''), nil) \
     return shown",
    // Every other value between two renderings goes to the stock
    // function in one part.
    "local value = setmetatable({}, { __tostring = function() return 'v' end }) \
     local arguments = {} \
     for at = 1, 240 do arguments[at] = at % 80 == 0 and value or at end \
     return (string.format(string.rep('%s', 240, ' '), table.unpack(arguments)))",
    // The Engine's `pcall` and `xpcall` refuse their own arguments as the
    // stock ones do, and a handler that is missing as no value.
    "pcall()",
    "xpcall()",
    "xpcall(function() end)",
    "xpcall(function() end, nil)",
    "xpcall(function() end, 5)",
    "xpcall(function() end, setmetatable({}, { __name = 'Handler', __call = function() end }))",
    "xpcall(function() end, setmetatable({}, { __name = 'Hidden', __metatable = false }))",
    "return (select(2, pcall(pcall)))",
    // An argument error names the function as the call is written: by a
    // variable or a field, by its place in the library under a caller
    // that is no Lua code, and with the value left out of the count for a
    // call written `value:name(...)`.
    "local order = table.sort order(5)",
    "local library = { join = table.concat } library.join({}, {})",
    "local guarded = xpcall guarded(type, 5)",
    "return (select(2, pcall(table.sort, 5)))",
    "return (select(2, pcall(table.concat, {}, {})))",
    "return (select(2, pcall(string.format, '%d', 'x')))",
    "return (select(2, pcall(math.randomseed, 'x')))",
    "return (select(2, pcall(tostring)))",
    "return (select(2, pcall(xpcall, type, 5)))",
    // A stock function as the handler of an `xpcall` is called with no
    // name, and names itself by its place in the library.
    "return (select(2, xpcall(error, string.lower, {})))",
    "return (('%d'):format('x'))",
    "local value = setmetatable({}, { __tostring = function() return 'v' end }) \
     return (('%s %d'):format(value, 'x'))",
    "local text = setmetatable({}, { __index = string }) return (text:format())",
    "for _ in table.sort, 5 do end",
    // A light userdata has a type name of its own in an argument error.
    "xpcall(type, json.null)",
    "local set = setmetatable set({}, 5)",
    "local read = getmetatable read()",
    // A metamethod that calls the replacement again reaches Lua's limit
    // of nested C calls. Lua raises that failure, a string, and no Rust
    // function of the replacement does.
    "local list list = setmetatable({}, { __len = function() table.sort(list) return 0 end }) \
     table.sort(list)",
    "local low low = setmetatable({}, { __lt = function() table.sort({ low, low }) end }) \
     table.sort({ low, low })",
    "local list list = setmetatable({}, { __len = function() table.concat(list) return 0 end }) \
     table.concat(list)",
    // A replacement that is the metamethod another replacement runs is
    // named as under a C function, by its name in the library.
    "return table.concat(setmetatable({}, { __index = string.format, __len = function() return 1 end }))",
    "local low = { __lt = string.format } \
     table.sort({ setmetatable({}, low), setmetatable({}, low) })",
    // A list of a number and a table is compared by the `__lt` of the
    // table: Lua refuses one that it cannot call, and one that gives the
    // list a `__newindex` has it run from the frame of the sort.
    "table.sort({ 1, setmetatable({}, { __lt = false }) })",
    "local list = { 1 } \
     list[2] = setmetatable({}, { __lt = function() \
       list[1], list[2] = nil, nil \
       setmetatable(list, { __newindex = function() error('boom', 3) end }) \
       return true \
     end }) \
     table.sort(list)",
    // A comparison function that is a stock function refuses the items
    // in its own name, under the sort as under the stock one.
    "table.sort({ 'a', 'b' }, string.rep)",
    "local list list = setmetatable({}, { \
       __len = function() return 1 end, \
       __index = function() return table.concat(list) end, \
     }) \
     table.concat(list)",
];

/// A case of the comparison with stock Lua, as one chunk: the case's
/// result or failure as a text. A position of the case's own chunk in
/// front of a failure, which is named `chunk` in a Lua pattern, reads
/// `line N: `, where N is the line of the case: the case starts `above`
/// lines further down the chunk than its first line.
fn outcome_chunk(case: &str, chunk: &str, above: usize) -> String {
    format!(
        "local function body()\n{case}\nend\n\
         local ok, value = pcall(body)\n\
         local outcome = (ok and 'returned ' or 'failed ') .. type(value) .. ' ' .. tostring(value)\n\
         return (outcome:gsub('^(failed string ){chunk}:(%d+): ', function(front, line)\n\
           return front .. 'line ' .. line - {above} .. ': '\n\
         end))"
    )
}

/// What `case` gives as a block of a section VM.
fn in_a_section(case: &str) -> Option<String> {
    run(
        &outcome_chunk(case, r#"%[string "line 1"%]"#, 1),
        &json!({}),
    )
    .expect("the block runs")
    .returned
}

/// What `case` gives in a stock Lua, without the address that stock Lua
/// prints after the name of a table or a function. The stock Lua has a
/// `json.null` that is a light userdata, as the Engine's is.
fn in_stock_lua(case: &str) -> String {
    // C's `%p`, which Lua leaves to the platform: `0x` and hex digits, and
    // with `msvc` the hex digits of a pointer with nothing in front.
    let address = if cfg!(target_env = "msvc") {
        "%x".repeat(2 * size_of::<usize>())
    } else {
        "0x%x+".to_owned()
    };
    let lua = Lua::new();
    let json = lua.create_table().expect("the table is made");
    json.set("null", Value::NULL).expect("the field is set");
    lua.globals().set("json", json).expect("the global is set");
    lua.load(format!(
        "local outcome = (function()\n{}\nend)()\nreturn (outcome:gsub('(%a): {address}', '%1'))",
        outcome_chunk(case, "stock", 2)
    ))
    .set_name("=stock")
    .eval::<String>()
    .expect("the stock Lua runs")
}

/// A case in which the metamethod `event` of `value` holds a variable to
/// close and fails, and the handler of an `xpcall` around `call` reports
/// whether the variable is still open.
fn held_open(event: &str, call: &str) -> String {
    format!(
        "local closed = false \
         local meta = {{ __len = function() return 2 end }} \
         meta.{event} = function() \
           local held <close> = setmetatable({{}}, {{ __close = function() closed = true end }}) \
           error('boom', 0) \
         end \
         local value = setmetatable({{}}, meta) \
         local _, seen = xpcall(function() return {call} end, function() return closed and 'closed' or 'open' end) \
         return seen"
    )
}
