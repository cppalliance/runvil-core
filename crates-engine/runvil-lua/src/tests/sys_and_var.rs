//! What a block returns, the read-only `sys` table, and the guarded `var`
//! table.

use std::cell::Cell;

use super::*;
use crate::var::PATHS_BUILT;

#[test]
fn block_returns_args_or_none_and_rejects_a_bare_expression() {
    assert_eq!(
        run("return args.text", &json!({ "text": "hello" }))
            .unwrap()
            .returned
            .as_deref(),
        Some("hello")
    );
    assert_eq!(run("local x = 1", &json!({})).unwrap().returned, None);
    let error = LuaProgram::compile("42", "prompt", "test program", NonZeroU32::MIN)
        .expect_err("a bare expression is no chunk of statements");
    assert_eq!(error.code, ErrorCode::LuaCompile, "{error:?}");
    assert!(
        error.message.contains("unexpected symbol near '42'"),
        "the failure holds the Lua diagnostic: {error:?}"
    );
}

#[test]
fn sys_reads_fields_and_refuses_unknown_keys_and_writes() {
    let sys = json!({ "id": 1, "when": "t" });
    let vm = TestVm::new().sys(&sys).shims().build();
    vm.assert_values(&[
        ("sys.id", "1"),
        ("sys.when", r#""t""#),
        ("getmetatable(sys)", r#""sys is sealed""#),
    ]);
    vm.assert_raises(&[
        ("sys.bogus", "unknown sys field 'bogus'"),
        ("sys.when = 'x'", "sys is read-only; cannot set 'when'"),
        ("sys.extra = 1", "sys is read-only; cannot set 'extra'"),
        ("sys[1] = 1", "sys is read-only; cannot set '1'"),
        ("sys[true] = 1", "sys is read-only; cannot set 'boolean'"),
    ]);
    for (target, refusal) in [
        (
            "sys.extra",
            "prompt:1: sys is read-only; cannot set 'extra'",
        ),
        ("sys[1]", "prompt:1: sys is read-only; cannot set '1'"),
        (
            "sys[true]",
            "prompt:1: sys is read-only; cannot set 'boolean'",
        ),
    ] {
        let source =
            format!("local ok, err = pcall(function() {target} = 1 end)\nreturn tostring(err)");
        let caught = drive_scalar(&vm, &source)
            .expect("the pcall catches the refusal")
            .expect("the chunk returns the caught error");
        assert_eq!(refusal_line(&caught), Some(refusal), "writing {target}");
    }
}

#[test]
fn var_stores_json_data_and_rejects_functions_at_the_assigning_line() {
    let out = run(
        "var.greeting = 'hi ' .. args.text\n\
         var.n = 1\nvar.s = 'x'\nvar.t = { a = {1, 2} }\nvar.b = true",
        &json!({ "text": "bob" }),
    )
    .expect("JSON data writes must pass the guard");
    assert_eq!(
        out.var,
        json!({ "greeting": "hi bob", "n": 1, "s": "x", "t": { "a": [1, 2] }, "b": true })
    );

    let out = run(
        "var.t = {}\n\
         for _, write in ipairs({\n\
           function() var.f = function() end end,\n\
           function() var.t = { f = function() end } end,\n\
           function() var.t.f = function() end end,\n\
         }) do\n\
           local ok, err = pcall(write)\n\
           assert(not ok and tostring(err):match('must be JSON data'), tostring(err))\n\
         end\n\
         var.kept = 'yes'\n\
         var.t.kept = 'yes'\n\
         return var.kept .. ':' .. var.t.kept",
        &json!({}),
    )
    .expect("caught guard errors must not fail the chunk");
    assert_eq!(out.returned.as_deref(), Some("yes:yes"));
    assert_eq!(out.var, json!({ "kept": "yes", "t": { "kept": "yes" } }));
}

#[test]
fn assigning_nil_to_a_var_field_removes_it_from_var_and_its_snapshot() {
    let lua = Lua::new();
    let var = guarded_var(&lua, Some(&json!({ "k": 1, "kept": "yes" })))
        .expect("the guarded var builds from a JSON object");
    lua.globals()
        .raw_set("var", var)
        .expect("a fresh VM's globals take the var table");
    let reads_nil: bool = lua
        .load("var.k = nil\nreturn var.k == nil")
        .eval()
        .expect("assigning nil passes the guard");
    assert!(reads_nil, "var.k must read as nil after `var.k = nil`");
    let snapshot = crate::var::var_snapshot(&lua).expect("the snapshot reads back");
    assert_eq!(
        *snapshot.0,
        json!({ "kept": "yes" }),
        "the snapshot must drop the removed key"
    );
    assert_eq!(
        var_to_json(&lua).expect("var reads back"),
        json!({ "kept": "yes" })
    );
}

#[test]
fn var_preserves_marked_lists_plain_objects_and_json_null() {
    let seed = json!({ "items": [] });
    let vm = TestVm::new().var(&seed).shims().build();
    assert_eq!(vm.var().expect("var reads back"), json!({ "items": [] }));
    vm.exec(
        "var.arr = json.array()\n\
         var.dec = json.decode('[]')\n\
         var.t = { list = json.array() }\n\
         var.plain = {}\n\
         var.x = json.null",
    );
    vm.assert_values(&[("var.x == json.null", "true")]);
    assert_eq!(
        vm.var().expect("var reads back"),
        json!({
            "items": [],
            "arr": [],
            "dec": [],
            "t": { "list": [] },
            "plain": {},
            "x": null,
        })
    );
}

#[test]
fn reassigning_the_var_global_fails_read_back() {
    // `var = 5` drops the guarded proxy from reach; read-back must reject it
    // rather than silently roll the pre-reassignment data forward. Another
    // table in its place is not the proxy either.
    // An `__index` of the block's on the globals does not answer for a
    // `var` that the block took out of them.
    let hidden = "local kept = var\n\
                  var = nil\n\
                  setmetatable(_G, { __index = function(_, name)\n\
                    if name == 'var' then return kept end\n\
                  end })";
    // The table in its place is the proxy or it is not: an `__eq` of the
    // block's does not run, so its failure is not the one reported, and
    // its `true` does not pass the table for the proxy.
    let raising = "var = setmetatable({}, { __eq = function() error('the __eq ran') end })";
    let equal = "var = setmetatable({}, { __eq = function() return true end })";
    for source in ["var = 5", "var = {}", hidden, raising, equal] {
        let error =
            run(source, &json!({})).expect_err("reassigning the var global must fail at read-back");
        assert!(
            error.to_string().contains("`var` global was reassigned"),
            "the error must name the reassignment after {source}: {error}"
        );
    }
}

/// Runs `write` on a fresh VM under `pcall`, after `var.t = {}` and
/// `var.list = { 'a' }`, and returns whether it raised, the error's kind,
/// its refusal line, and `var` as JSON text after it.
fn var_write(write: &str) -> (bool, String, String, String) {
    let vm = TestVm::new().shims().build();
    let (raised, kind, message, var): (bool, String, String, String) = vm.eval(&format!(
        "var.t = {{}}\n\
         var.list = {{ 'a' }}\n\
         local ok, err = pcall(function() {write} end)\n\
         if ok then return false, '', '', json.encode(var) end\n\
         return true, tostring(err.kind), tostring(err), json.encode(var)"
    ));
    let line = refusal_line(&message).unwrap_or(&message).to_owned();
    (raised, kind, line, var)
}

#[test]
fn a_var_write_under_a_key_with_no_json_form_is_refused_at_the_assigning_line() {
    // Each key would break the read-back of `var` long after the write, so
    // the guard refuses it where it is written and stores nothing.
    for (write, refusal) in [
        (
            "var[true] = 1",
            "a key of var must be a string, got boolean",
        ),
        ("var[2.5] = 1", "a key of var must be a string, got number"),
        ("var[{}] = 1", "a key of var must be a string, got table"),
        // The root holds named fields alone.
        ("var[1] = 'x'", "a key of var must be a string, got integer"),
        ("var['\\xff'] = 1", "var.\u{fffd} is not valid UTF-8"),
        ("var.t['\\xff'] = 1", "var.t.\u{fffd} is not valid UTF-8"),
        (
            "var.t[true] = 1",
            "a key of var.t must be a string or a list index, got boolean",
        ),
        (
            "var.t[2.5] = 1",
            "a key of var.t must be a string or a list index, got number",
        ),
        (
            "var.t[0] = 'x'",
            "a list index of var.t must be 1 or more, got 0",
        ),
        (
            "var.t[5] = 'x'",
            "var.t[5] is past the end of the list, whose length is 0",
        ),
        (
            "var.list[3] = 'c'",
            "var.list[3] is past the end of the list, whose length is 1",
        ),
    ] {
        let (raised, kind, line, var) = var_write(write);
        assert!(raised, "{write} must raise");
        assert_eq!(kind, "lua", "{write}");
        assert_eq!(line, refusal, "{write}");
        assert_eq!(var, r#"{"list":["a"],"t":{}}"#, "{write} stores nothing");
    }
}

#[test]
fn a_var_list_takes_its_next_item_and_a_new_value_for_an_item_it_holds() {
    for (write, held) in [
        ("var.list[2] = 'b'", r#"{"list":["a","b"],"t":{}}"#),
        ("var.list[1] = 'z'", r#"{"list":["z"],"t":{}}"#),
        // A float with no fraction is the integer it equals.
        ("var.list[2.0] = 'b'", r#"{"list":["a","b"],"t":{}}"#),
        ("var.t[1] = 'first'", r#"{"list":["a"],"t":["first"]}"#),
        // A nil removes a key of any kind without a refusal.
        ("var[true] = nil", r#"{"list":["a"],"t":{}}"#),
        ("var['\\xff'] = nil", r#"{"list":["a"],"t":{}}"#),
        ("var.list.name = nil", r#"{"list":["a"],"t":{}}"#),
    ] {
        let (raised, _kind, line, var) = var_write(write);
        assert!(!raised, "{write} must pass, got {line}");
        assert_eq!(var, held, "{write}");
    }
}

#[test]
fn a_var_write_that_would_mix_list_items_and_named_fields_is_refused() {
    // A table of JSON data is a list or an object. A write that would
    // make one both is refused, where the read-back would drop a part.
    for (write, refusal, held) in [
        (
            "var.list.name = 'x'",
            "var.list.name is a named field, and var.list is a list",
            r#"{"list":["a"],"t":{}}"#,
        ),
        (
            "var.t.a = 1 var.t[1] = 'x'",
            "var.t[1] is a list item, and var.t holds named fields",
            r#"{"list":["a"],"t":{"a":1}}"#,
        ),
        (
            "var.empty = json.array() var.empty.name = 'x'",
            "var.empty.name is a named field, and var.empty is a list",
            r#"{"empty":[],"list":["a"],"t":{}}"#,
        ),
    ] {
        let (raised, kind, line, var) = var_write(write);
        assert!(raised, "{write} must raise");
        assert_eq!(kind, "lua", "{write}");
        assert_eq!(line, refusal, "{write}");
        assert_eq!(var, held, "{write}");
    }
}

#[test]
fn a_var_path_shows_64_bytes_of_a_key_wherever_the_key_was_written() {
    // The key is the key of the write, and then a key inside the value
    // written.
    let long = "k".repeat(100);
    let shown = format!("{}... (100 bytes)", "k".repeat(64));
    for write in [
        format!("var.t['{long}'] = {{ 'a' }} var.t['{long}'].name = 'x'"),
        format!("var.t = {{ ['{long}'] = {{ 'a' }} }} var.t['{long}'].name = 'x'"),
    ] {
        let (raised, _kind, line, _var) = var_write(&write);
        assert!(raised, "{write} must raise");
        assert_eq!(
            line,
            format!("var.t.{shown}.name is a named field, and var.t.{shown} is a list"),
            "{write}"
        );
    }
}

#[test]
fn var_nests_as_deep_as_data_may_whether_written_whole_or_one_table_at_a_time() {
    // `var` itself is level 1, so 126 tables under it make 127 levels.
    let one_at_a_time =
        |tables: usize| format!("local t = var for _ = 1, {tables} do t.n = {{}} t = t.n end");
    let whole = |tables: usize| {
        format!("local v = {{}} for _ = 2, {tables} do v = {{ n = v }} end var.n = v")
    };
    for write in [one_at_a_time(126), whole(126)] {
        let (raised, line, stored) = nested_var_write(&write);
        assert_eq!((raised, line.as_str()), (false, ""), "{write}");
        let read_back = serde_json::from_str::<Json>(&stored)
            .expect("the text of the whole of `var` at the limit reads back");
        assert_eq!(tables_under_n(&read_back), 127, "{write}");
    }
    let deepest = format!("var{}", ".n".repeat(127));
    for write in [one_at_a_time(127), whole(127)] {
        let (raised, line, _stored) = nested_var_write(&write);
        assert!(raised, "{write} must raise");
        assert_eq!(
            line,
            format!("{deepest} is nested more than 127 levels deep"),
            "{write}"
        );
    }
}

#[test]
fn a_key_that_serde_json_keeps_for_itself_reads_back_from_var_as_a_name() {
    // `serde_json::Value` reads a map whose first key is this name as the
    // JSON text under the key, with its `raw_value` feature on.
    let out = run(
        "var.t = { ['$serde_json::private::RawValue'] = '[1,2]' }",
        &json!({}),
    )
    .expect("the write passes the guard");
    assert_eq!(
        out.var,
        json!({ "t": { "$serde_json::private::RawValue": "[1,2]" } })
    );
}

#[test]
fn a_var_list_gives_up_its_last_item_alone() {
    // Removing an item that is not the last would leave a gap.
    let (raised, kind, line, var) = var_write("var.list[2] = 'b' var.list[1] = nil");
    assert!(raised, "the removal must raise");
    assert_eq!(kind, "lua");
    assert_eq!(
        line,
        "var.list[1] is not the last item of the list, whose length is 2; remove it with \
         table.remove"
    );
    assert_eq!(var, r#"{"list":["a","b"],"t":{}}"#);
    for (write, held) in [
        ("var.list[1] = nil", r#"{"list":[],"t":{}}"#),
        (
            "var.list[2] = 'b' var.list[2] = nil",
            r#"{"list":["a"],"t":{}}"#,
        ),
        (
            "var.list[2] = 'b' table.remove(var.list, 1)",
            r#"{"list":["b"],"t":{}}"#,
        ),
        // An index the list does not hold has nothing to remove.
        ("var.list[7] = nil", r#"{"list":["a"],"t":{}}"#),
    ] {
        let (raised, _kind, line, var) = var_write(write);
        assert!(!raised, "{write} must pass, got {line}");
        assert_eq!(var, held, "{write}");
    }
}

#[test]
fn a_var_write_of_a_value_with_no_json_form_names_the_failing_part() {
    for (write, refusal) in [
        (
            "var.t = { [true] = 1 }",
            "var.t has a boolean key; object keys must be strings",
        ),
        (
            "var.t = { 'a', name = 'x' }",
            "var.t mixes list items and named keys",
        ),
        (
            "var.t = { [1] = 'a', [3] = 'c' }",
            "var.t is missing list item [2]",
        ),
        (
            "var.t = { inner = { f = function() end } }",
            "var.t.inner.f must be JSON data, got function",
        ),
        (
            "var.list[2] = { 'b', k = 1 }",
            "var.list[2] mixes list items and named keys",
        ),
        ("var.n = 0/0", "var.n is not a finite number"),
    ] {
        let (raised, kind, line, var) = var_write(write);
        assert!(raised, "{write} must raise");
        assert_eq!(kind, "lua", "{write}");
        assert_eq!(line, refusal, "{write}");
        assert_eq!(var, r#"{"list":["a"],"t":{}}"#, "{write} stores nothing");
    }
}

#[test]
fn a_float_with_no_fraction_stays_a_float_in_var() {
    let vm = TestVm::new().shims().build();
    let kinds: String = vm.eval(
        "var.whole = 2.0\n\
         var.count = 2\n\
         var.t = { ratio = 1.0 }\n\
         return math.type(var.whole) .. ' ' .. math.type(var.count) .. ' ' .. math.type(var.t.ratio)",
    );
    assert_eq!(kinds, "float integer float");
}

#[test]
fn a_var_write_writes_the_path_of_its_target_only_to_refuse() {
    // The path of a target under many tables is long, and a write that
    // is taken does not pay for it.
    let vm = TestVm::new().shims().build();
    let before = PATHS_BUILT.with(Cell::get);
    vm.exec(
        "var.a = { b = { list = {} } }\n\
         for i = 1, 3 do var.a.b.list[i] = { n = i } end\n\
         var.a.b.list[3] = nil",
    );
    assert_eq!(PATHS_BUILT.with(Cell::get) - before, 0);
    let taken = vm.eval::<bool>("return (pcall(function() var.a.b.list[9] = 1 end))");
    assert_eq!((taken, PATHS_BUILT.with(Cell::get) - before), (false, 1));
}

#[test]
fn a_var_write_past_the_walk_budget_or_with_a_cycle_is_refused() {
    // 4 MiB heap allows at most 524,288 values and 4 MiB of text.
    for (setup, refusal) in [
        // 19 levels of `{ t, t }` over one empty table (~1M values in walk).
        (
            "t = {} for i = 1, 19 do t = { t, t } end",
            "var.x is too large to store",
        ),
        // 32 references to one 512 KiB string (16 MiB of string value bytes).
        (
            "s = string.rep('x', 2^19) t = { s } for i = 1, 5 do t = { t, t } end",
            "var.x is too large to store",
        ),
        // 32 references to one table with a 512 KiB key (16 MiB of key bytes).
        (
            "local key = string.rep('x', 2^19)\n\
             t = { { [key] = 1 } } for i = 1, 5 do t = { t, t } end",
            "var.x is too large to store",
        ),
        // A table that holds itself twice stops at the cycle rather than running out of budget.
        ("t = {} t.a = t t.b = t", "var.x.a contains itself"),
    ] {
        let vm = TestVm::new().limits(4 * 1024 * 1024).shims().build();
        vm.exec(setup);
        vm.assert_raises(&[("var.x = t", refusal)]);
    }
}

#[test]
fn replacing_guarded_var_tables_collects_dropped_proxies_under_a_tight_heap() {
    let vm = TestVm::new().limits(2 * 1024 * 1024).shims().build();
    let (restored, final_count) = vm.eval::<(i64, i64)>(
        "var.keep = { v = 7 }\n\
         local held = var.keep\n\
         var.keep = nil\n\
         local pad = string.rep('x', 2000)\n\
         for i = 1, 2000 do\n\
             var.scratch = { payload = pad .. tostring(i), n = i }\n\
         end\n\
         var.scratch = nil\n\
         var.restored = held\n\
         return var.restored.v, 2000",
    );
    assert_eq!(restored, 7);
    assert_eq!(final_count, 2000);
    let stored = vm.var().expect("var reads back cleanly after GC cycles");
    assert_eq!(stored, json!({ "restored": { "v": 7 } }));
}

/// Runs `write` on a fresh VM under `pcall`, and returns whether it
/// raised, its refusal line, and the read-back of `var` as JSON text
/// after it when it did not raise.
fn nested_var_write(write: &str) -> (bool, String, String) {
    let vm = TestVm::new().shims().build();
    let (raised, message) = vm.eval::<(bool, String)>(&format!(
        "local ok, err = pcall(function() {write} end)\n\
         return not ok, ok and '' or tostring(err)"
    ));
    let line = refusal_line(&message).unwrap_or(&message).to_owned();
    let stored = if raised {
        String::new()
    } else {
        let var = vm.var().expect("`var` reads back");
        serde_json::to_string(&var).expect("`var` is JSON data")
    };
    (raised, line, stored)
}

/// The count of tables from `value` down its chain of `n` fields, `value`
/// included.
fn tables_under_n(value: &Json) -> usize {
    std::iter::successors(Some(value), |table| table.get("n")).count()
}
