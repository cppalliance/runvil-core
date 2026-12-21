//! The `args` global: a table in every section, read through the guard,
//! measured and walked as the object it holds, and read-only at any depth.

use super::*;

/// Runs one chunk on an args VM, returning the block's failure.
fn run_args(vm: &SectionVm, source: &str) -> Result<Option<String>> {
    run_scalar(vm, &program(source), &null_emitter(), "Args")
}

#[test]
fn args_reads_fields_nested_nulls_and_empty_lists_through_the_guard() {
    let args = json!({
        "query": "papers",
        "a": null,
        "ids": [1, null, 3],
        "items": [],
        "list": ["a", "b", "c"],
        "nested": { "hits": 2, "more": [], "list": [1, 2] },
    });
    let vm = TestVm::new().args(&args).shims().build();
    vm.assert_values(&[
        ("args.query", r#""papers""#),
        ("args.nested.hits", "2"),
        ("args.absent", "nil"),
        ("args.a == json.null", "true"),
        ("args.ids[2] == json.null", "true"),
        ("args.items", "[]"),
        ("args.nested.more", "[]"),
        (
            "#args.list .. ',' .. #args.items .. ',' .. #args.nested.list .. ',' .. #args",
            r#""3,0,2,0""#,
        ),
        ("getmetatable(args)", r#""args is read-only""#),
        ("getmetatable(args.nested)", r#""args is read-only""#),
    ]);
    vm.teardown();
}

#[test]
fn args_refuses_reassignment_and_writes_at_every_depth() {
    let args = json!({ "query": "papers", "nested": { "hits": 2 }, "list": ["a"] });
    let vm = TestVm::new().args(&args).shims().build();
    vm.assert_raises(&[
        (
            "args = { query = 'hijacked' }",
            "args is read-only: assign to `var` or a section global instead",
        ),
        (
            "args.query = 'hijacked'",
            "args is read-only: cannot set field 'query'",
        ),
        ("args[1] = 1", "args is read-only: cannot set field 1"),
        (
            "args[2.5] = 1",
            "args is read-only: cannot set field number",
        ),
        (
            "args.nested.hits = 3",
            "args is read-only: cannot set field 'hits'",
        ),
        (
            "args.nested[true] = 1",
            "args is read-only: cannot set field boolean",
        ),
        (
            "args.list[1] = 'b'",
            "args is read-only: cannot set field 1",
        ),
    ]);
    for (write, refusal) in [
        (
            "args = {}",
            "prompt:1: args is read-only: assign to `var` or a section global instead",
        ),
        (
            "args.query = 1",
            "prompt:1: args is read-only: cannot set field 'query'",
        ),
        (
            "args[1] = 1",
            "prompt:1: args is read-only: cannot set field 1",
        ),
        (
            "args[2.5] = 1",
            "prompt:1: args is read-only: cannot set field number",
        ),
    ] {
        let source = format!("local ok, err = pcall(function() {write} end)\nreturn tostring(err)");
        let caught = run_args(&vm, &source)
            .expect("the pcall catches the refusal")
            .expect("the chunk returns the caught error");
        assert_eq!(refusal_line(&caught), Some(refusal), "{write}");
    }
    vm.teardown();
}

#[test]
fn pairs_walks_args_and_a_list_inside_it_in_key_order() {
    let args = json!({ "query": "papers", "limit": 3, "tags": ["x", "y"] });
    let vm = TestVm::new().args(&args).build();
    let out = run_args(
        &vm,
        "local seen = {}\n\
         for key, value in pairs(args) do seen[#seen + 1] = key .. '=' .. type(value) end\n\
         for index, tag in pairs(args.tags) do seen[#seen + 1] = index .. ':' .. tag end\n\
         return table.concat(seen, ' ')",
    )
    .expect("the walk must run");
    assert_eq!(
        out.as_deref(),
        Some("limit=number query=string tags=table 1:x 2:y")
    );
    vm.teardown();
}

#[test]
fn an_injection_of_args_that_are_not_an_object_is_refused_as_internal() {
    let refused = |args: &Json| {
        SectionVm::new(&test_nonce(), &null_emitter(), "Args")
            .expect("VM must build")
            .inject_test_values(args, &json!({}))
            .expect_err("args that are not an object are refused")
            .teardown(&null_emitter(), "Args")
    };
    for args in [json!(5), json!(["papers"]), json!(null)] {
        let error = refused(&args);
        assert_eq!(error.code, ErrorCode::Internal, "{args}");
        assert!(
            error.message.contains("args must be a JSON object"),
            "the refusal of {args} names the shape args must have: {}",
            error.message
        );
    }
    let error = refused(&json!("papers"));
    assert_eq!(error.code, ErrorCode::Internal);
    assert_eq!(
        error.message,
        "internal invariant violated: args must be a JSON object, got string"
    );
}

#[test]
fn the_args_guard_leaves_other_globals_alone() {
    let args = json!({ "query": "papers" });
    let vm = TestVm::new().args(&args).build();
    let out = run_args(
        &vm,
        "scratch = 42\n\
         assert(scratch == 42, 'a bare global still assigns')\n\
         assert(absent_global == nil, 'an absent global still reads nil')\n\
         return 'ok'",
    )
    .expect("ordinary globals must be untouched by the args guard");
    assert_eq!(out.as_deref(), Some("ok"));
    vm.teardown();
}

#[test]
fn item_reads_tables_lists_and_scalars_through_the_guard_and_refuses_writes() {
    let item = json!({
        "name": "alpha",
        "none": null,
        "tags": ["x", "y"],
        "empty": [],
        "nested": { "hits": 2 },
    });
    let vm = TestVm::new().item(&item).shims().build();
    vm.assert_values(&[
        ("item.name", r#""alpha""#),
        ("item.nested.hits", "2"),
        ("item.absent", "nil"),
        ("item.none == json.null", "true"),
        ("item.empty", "[]"),
        (
            "#item.tags .. ',' .. #item.empty .. ',' .. #item",
            r#""2,0,0""#,
        ),
        ("getmetatable(item)", r#""item is read-only""#),
        ("getmetatable(item.nested)", r#""item is read-only""#),
        ("getmetatable(item.tags)", r#""item is read-only""#),
    ]);
    vm.assert_raises(&[
        (
            "item = 'hijacked'",
            "item is read-only: assign to `var` or a section global instead",
        ),
        (
            "item.name = 'hijacked'",
            "item is read-only: cannot set field 'name'",
        ),
        (
            "item.nested.hits = 9",
            "item is read-only: cannot set field 'hits'",
        ),
        (
            "item.tags[1] = 'z'",
            "item is read-only: cannot set field 1",
        ),
        (
            "item[2.5] = 1",
            "item is read-only: cannot set field number",
        ),
    ]);
    vm.teardown();

    for (scalar, check) in [
        (json!("plain"), "item == 'plain'"),
        (json!(7), "item == 7 and math.type(item) == 'integer'"),
        (json!(true), "item == true"),
        (json!(null), "item == json.null"),
    ] {
        let vm = TestVm::new().item(&scalar).shims().build();
        vm.assert_values(&[(check, "true")]);
        vm.assert_raises(&[(
            "item = 'other'",
            "item is read-only: assign to `var` or a section global instead",
        )]);
        vm.teardown();
    }
}
