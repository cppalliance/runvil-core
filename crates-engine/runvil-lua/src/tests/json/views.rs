//! `json.encode` reading through sealed views: `var`, `args`, and
//! the views it refuses, `sys` and message-record views.

use super::*;

#[test]
fn var_and_its_tables_encode_their_stored_data() {
    let seed = json!({
        "items": [],
        "cfg": { "mode": "fast", "list": [1, 2] },
    });
    let vm = TestVm::new().var(&seed).shims().build();
    for (call, text) in [
        ("json.encode(var.items)", "[]"),
        ("json.encode(var.cfg.list)", "[1,2]"),
        (
            "json.encode(var)",
            r#"{"cfg":{"list":[1,2],"mode":"fast"},"items":[]}"#,
        ),
    ] {
        assert_eq!(encoded(&vm, call), text, "{call}");
    }
    vm.exec("var.rows = { { n = 1 }, json.array() }\nvar.empty = json.array()");
    assert_eq!(encoded(&vm, "json.encode(var.rows)"), r#"[{"n":1},[]]"#);
    assert_eq!(encoded(&vm, "json.encode(var.empty)"), "[]");
}

#[test]
fn json_encode_unseals_view_options() {
    let args = json!({ "opts": { "debug": true } });
    let vm = TestVm::new().args(&args).shims().build();
    vm.exec("var.opts = { debug = true }\nvar.bad = { bogus = true }");
    assert_eq!(
        encoded(&vm, "json.encode({ f = function() end }, var.opts)"),
        r#"{"f":"[function]"}"#
    );
    assert_eq!(
        encoded(&vm, "json.encode({ f = function() end }, args.opts)"),
        r#"{"f":"[function]"}"#
    );
    vm.assert_raises(&[(
        "json.encode({}, var.bad)",
        "json.encode: unknown option bogus",
    )]);
}

#[test]
fn args_encodes_its_stored_data() {
    let args = json!({ "query": "papers", "tags": [], "nested": { "hits": [1, 2] } });
    let vm = TestVm::new().args(&args).shims().build();
    for (call, text) in [
        ("json.encode(args.tags)", "[]"),
        (
            "json.encode(args)",
            r#"{"nested":{"hits":[1,2]},"query":"papers","tags":[]}"#,
        ),
    ] {
        assert_eq!(encoded(&vm, call), text, "{call}");
    }
}

#[test]
fn args_encodes_its_nested_nulls() {
    let args = json!({ "ids": [1, null, 3], "tail": [1, null], "a": null });
    let vm = TestVm::new().args(&args).shims().build();
    assert_eq!(
        encoded(&vm, "json.encode(args)"),
        r#"{"a":null,"ids":[1,null,3],"tail":[1,null]}"#
    );
}

#[test]
fn var_at_its_127_levels_encodes_because_views_add_no_level() {
    // `var` itself is the first level, and each table in it is a view.
    let vm = TestVm::new().shims().build();
    vm.eval::<()>("local deep = 1 for _ = 1, 126 do deep = { deep } end var.deep = deep");
    assert_eq!(
        encoded(&vm, "json.encode(var)"),
        format!(r#"{{"deep":{}1{}}}"#, "[".repeat(126), "]".repeat(126))
    );
}

#[test]
fn sys_cannot_be_read_and_debug_mode_names_its_label() {
    let vm = json_vm();
    vm.assert_raises(&[
        (
            "json.encode(sys)",
            "json.encode: value cannot be read (sys is sealed); \
             copy the fields you need into a plain table",
        ),
        (
            "json.encode({ meta = sys })",
            "json.encode: value.meta cannot be read (sys is sealed); \
             copy the fields you need into a plain table",
        ),
    ]);
    assert_eq!(
        encoded(&vm, "json.encode(sys, { debug = true })"),
        r#""[cannot read: sys is sealed]""#
    );
    // A hand-built author proxy with `__metatable` is not duck-typed as an Engine view.
    assert_eq!(
        encoded(
            &vm,
            "json.encode(setmetatable({}, { __index = function() end, __metatable = {} }))"
        ),
        "{}"
    );
}

#[test]
fn a_message_record_view_is_not_json_data() {
    let vm = json_vm();
    vm.exec("messages:user('u')\nrecord = messages[1]");
    vm.assert_raises(&[(
        "json.encode(record)",
        "json.encode: value must be JSON data, got userdata",
    )]);
    assert_eq!(
        encoded(&vm, "json.encode(record, { debug = true })"),
        r#""[userdata]""#
    );
}

#[test]
fn a_table_whose_index_is_neither_a_table_nor_a_function_encodes_its_own_entries() {
    let vm = json_vm();
    for (call, text) in [
        (
            "json.encode(setmetatable({}, { __index = 5, __metatable = 'locked' }))",
            "{}",
        ),
        (
            "json.encode(setmetatable({ a = 1 }, { __index = { b = 2 }, __metatable = 'locked' }))",
            r#"{"a":1}"#,
        ),
        (
            "json.encode(setmetatable({}, { __index = { b = 2 } }))",
            "{}",
        ),
        (
            "json.encode(setmetatable({}, { __index = { b = 2 }, __metatable = 'view' }))",
            "{}",
        ),
    ] {
        assert_eq!(encoded(&vm, call), text, "{call}");
    }
}

#[test]
fn a_view_whose_data_table_contains_the_view_reports_the_cycle() {
    let vm = json_vm();
    let data = vm.lua().create_table().expect("data table builds");
    let view = crate::proxy::read_only_proxy(
        vm.lua(),
        Value::Table(data.clone()),
        |_| "read-only".to_owned(),
        "view",
    )
    .expect("engine view builds");
    data.raw_set("again", view.clone()).expect("cycle sets");
    vm.lua()
        .globals()
        .raw_set("view", view)
        .expect("view global sets");
    vm.assert_raises(&[
        (
            "json.encode(view)",
            "json.encode: value.again contains itself",
        ),
        (
            "json.encode({ view, view })",
            "json.encode: value[1].again contains itself",
        ),
    ]);
}
