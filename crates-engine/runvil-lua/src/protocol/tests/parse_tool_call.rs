//! Yield parsing for the `tool_call` request: the alias or tool object,
//! the args table, and the shim-produced call id and turn, with every
//! author-argument failure as the call's own answer and every wrong shim
//! field as a malformed yield.

use super::*;

#[test]
fn tool_call_and_tool_calls_parse_aliases_args_and_model_rounds() {
    assert_parsed_requests([
        (
            "{ op = 'tool_call', alias = 'tools/echo', args = { value = 'hi' } }",
            Request::ToolCall {
                alias: "tools/echo".to_owned(),
                args: json!({ "value": "hi" }),
                model: None,
            },
        ),
        (
            "{ op = 'tool_call', alias = 'tools/echo' }",
            Request::ToolCall {
                alias: "tools/echo".to_owned(),
                args: json!({}),
                model: None,
            },
        ),
        (
            "{ op = 'tool_call', alias = 'echo', call_id = 'call_7', turn = 3 }",
            Request::ToolCall {
                alias: "echo".to_owned(),
                args: json!({}),
                model: Some(ModelCall {
                    call_id: "call_7".to_owned(),
                    turn: 3,
                }),
            },
        ),
        (
            "{ op = 'tool_call', alias = 'echo', call_id = 'call_max', turn = 4294967295 }",
            Request::ToolCall {
                alias: "echo".to_owned(),
                args: json!({}),
                model: Some(ModelCall {
                    call_id: "call_max".to_owned(),
                    turn: u32::MAX,
                }),
            },
        ),
        (
            "{ op = 'tool_calls', turn = 4, calls = {\n\
               { alias = 'echo', call_id = 'call_1', args = { value = 'a' } },\n\
               { alias = 'grab', call_id = 'call_2' },\n\
             } }",
            Request::ToolCalls {
                calls: vec![
                    ToolCallRecord {
                        id: "call_1".to_owned(),
                        name: "echo".to_owned(),
                        arguments: json!({ "value": "a" }),
                    },
                    ToolCallRecord {
                        id: "call_2".to_owned(),
                        name: "grab".to_owned(),
                        arguments: json!({}),
                    },
                ],
                turn: 4,
            },
        ),
    ]);
}

#[test]
fn tool_call_malformed_shim_fields_are_rejected() {
    assert_malformed_yields(&[
        "{ op = 'tool_call', alias = 'echo', call_id = 7 }",
        "{ op = 'tool_call', alias = 'echo', call_id = 'call_7' }",
        "{ op = 'tool_call', alias = 'tools/echo', turn = 3 }",
        "{ op = 'tool_call', alias = 'echo', call_id = 'call_7', turn = -1 }",
        "{ op = 'tool_call', alias = 'echo', call_id = 'call_7', turn = 4294967296 }",
        "{ op = 'tool_call', alias = 'echo', call_id = 'call_7', turn = 2.0 }",
        "{ op = 'tool_call', alias = 'echo', call_id = 'call_7', turn = 2.5 }",
        "{ op = 'tool_call', alias = 'echo', call_id = 'call_7', turn = '2' }",
    ]);
}

#[test]
fn tool_call_parses_marked_arrays_views_and_tool_objects() {
    let data = json!({ "value": "hi", "tags": ["a", "b"], "none": [] });
    let vm = crate::test_vm::TestVm::new()
        .tools(crate::test_vm::catalog_set([crate::test_vm::echo_tool()]))
        .var(&data)
        .build();
    for (source, want_alias, want_args) in [
        (
            "return { op = 'tool_call', alias = 'tools/echo', args = { items = json.array() } }",
            "tools/echo",
            json!({ "items": [] }),
        ),
        (
            "return { op = 'tool_call', alias = 'tools/echo', args = var }",
            "tools/echo",
            data,
        ),
        (
            "return { op = 'tool_call', alias = 'tools/echo', args = { tags = var.tags, n = 1 } }",
            "tools/echo",
            json!({ "tags": ["a", "b"], "n": 1 }),
        ),
        (
            "return { op = 'tool_call', alias = tools.get('tools/echo') }",
            "tools/echo",
            json!({}),
        ),
    ] {
        let table: mlua::Table = vm.eval(source);
        match expect_request(Request::from_yield(vm.lua(), &Value::Table(table))) {
            Request::ToolCall { alias, args, .. } => {
                assert_eq!(alias, want_alias, "{source}");
                assert_eq!(args, want_args, "{source}");
            }
            other => panic!("expected a tool_call request, got {other:?}"),
        }
    }
}

#[test]
fn tool_call_author_argument_errors_are_refused() {
    assert_refused_yields(&[
        (
            "{ op = 'tool_call', alias = 42 }",
            "tools.call takes a tool id or a tool object, got integer",
        ),
        (
            "{ op = 'tool_call', alias = 'grab' }",
            "tools.call: \"grab\" is not a tool id",
        ),
        (
            "{ op = 'tool_call', alias = 'tools/echo', args = 42 }",
            "args must be a table, got integer",
        ),
        (
            "{ op = 'tool_call', alias = 'tools/echo', args = { rows = { [1] = 'a', [3] = 'c' } } }",
            "args must be a JSON-representable table: deserialize error: value.rows is missing list item [2]",
        ),
        (
            "{ op = 'tool_call', alias = 'tools/echo', args = { f = function() end } }",
            "args must be a JSON-representable table: deserialize error: unsupported value type `function`",
        ),
    ]);
}
