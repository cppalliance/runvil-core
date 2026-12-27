//! Yield-to-request parsing for the leaf and structural requests (`infer`,
//! `call`, `execute`, `tool_calls`, `adhoc_tool_done`), and the
//! malformed-yield rejections shared by every op. The `tool_call` request
//! is in `parse_tool_call`, the task-operation requests (`spawn`, `timer`,
//! `concurrency`) are in `parse_tasks`, and the `args` a `call`, an
//! `execute`, or a spawn hands its chain are in `parse_args`.

use std::sync::Arc;

use super::*;

#[test]
fn leaf_structural_and_adhoc_requests_parse_their_fields() {
    assert_parsed_requests([
        (
            "{ op = 'infer', prompt = 'summarize this' }",
            Request::Infer {
                prompt: "summarize this".to_owned(),
                binding: None,
            },
        ),
        (
            "{ op = 'call', target = '../Child', args = { query = 'papers', limit = 3 }, \
               var = { k = 1 } }",
            Request::Call {
                target: "../Child".to_owned(),
                args: Some(json!({ "query": "papers", "limit": 3 })),
                var: Arc::new(json!({ "k": 1 })),
                from: None,
            },
        ),
        (
            "{ op = 'call', target = '../Child', var = { k = 1 } }",
            Request::Call {
                target: "../Child".to_owned(),
                args: None,
                var: Arc::new(json!({ "k": 1 })),
                from: None,
            },
        ),
        (
            "{ op = 'call', target = '../Child', \
               var = { t = { ['$serde_json::private::RawValue'] = '[1,2]' } } }",
            Request::Call {
                target: "../Child".to_owned(),
                args: None,
                var: Arc::new(json!({ "t": { "$serde_json::private::RawValue": "[1,2]" } })),
                from: None,
            },
        ),
        // A `var` and a `from` no shim sets on `execute` are not read.
        (
            "{ op = 'execute', name = 'review.md', args = { query = 'papers', limit = 3 }, \
               var = 7, from = 7 }",
            Request::Execute {
                name: "review.md".to_owned(),
                args: Some(json!({ "query": "papers", "limit": 3 })),
            },
        ),
        (
            "{ op = 'execute', name = 'review.md' }",
            Request::Execute {
                name: "review.md".to_owned(),
                args: None,
            },
        ),
        (
            "{ op = 'tool_calls', turn = 7, calls = { { alias = 'echo', call_id = 'c1' } } }",
            Request::ToolCalls {
                calls: vec![ToolCallRecord::new("c1", "echo", json!({}))],
                turn: 7,
            },
        ),
        (
            "{ op = 'adhoc_tool_done', ok = true, value = 'hi' }",
            Request::AdhocToolDone {
                outcome: AdhocToolOutcome::Returned("hi".to_owned()),
            },
        ),
        (
            "{ op = 'adhoc_tool_done', ok = true, value = 42 }",
            Request::AdhocToolDone {
                outcome: AdhocToolOutcome::Returned("42".to_owned()),
            },
        ),
        (
            "{ op = 'adhoc_tool_done', ok = true, value = true }",
            Request::AdhocToolDone {
                outcome: AdhocToolOutcome::Returned("true".to_owned()),
            },
        ),
        (
            "{ op = 'adhoc_tool_done', ok = true, value = nil }",
            Request::AdhocToolDone {
                outcome: AdhocToolOutcome::Returned(String::new()),
            },
        ),
        (
            "{ op = 'adhoc_tool_done', ok = true, value = { 1, 2 } }",
            Request::AdhocToolDone {
                outcome: AdhocToolOutcome::BadReturn(crate::make_lua_runtime_error(
                    "cannot return a table as a result",
                )),
            },
        ),
        (
            "{ op = 'adhoc_tool_done', ok = true, rejected = true, value = 'need 3 searches' }",
            Request::AdhocToolDone {
                outcome: AdhocToolOutcome::Returned("need 3 searches".to_owned()),
            },
        ),
        (
            "{ op = 'adhoc_tool_done', ok = true, rejected = true, value = nil }",
            Request::AdhocToolDone {
                outcome: AdhocToolOutcome::BadReturn(crate::make_lua_runtime_error(
                    "stop tool rejection reason must be a string, got nil",
                )),
            },
        ),
        (
            "{ op = 'adhoc_tool_done', ok = false, value = 'ignored' }",
            Request::AdhocToolDone {
                outcome: AdhocToolOutcome::Raised,
            },
        ),
    ]);
}

#[test]
fn task_and_store_names_validate_before_request_payloads() {
    use runvil_vfs::VfsOp;

    assert_parsed_requests([
        (
            "{ op = 'ready', task = '0.1.2' }",
            Request::Ready {
                task: "0.1.2".parse().expect("task id"),
            },
        ),
        (
            "{ op = 'store', store_op = 'write', path = 'a.md', contents = 'café' }",
            Request::Store {
                op: VfsOp::Write {
                    path: "a.md".to_owned(),
                    contents: "café".as_bytes().to_vec(),
                },
            },
        ),
    ]);
    assert_refused_yields(&[
        (
            r"{ op = 'send', task = '\255', text = false }",
            "task must be a valid UTF-8 string",
        ),
        (
            r"{ op = 'store', store_op = '\255', path = false }",
            "store_op must be a valid UTF-8 string",
        ),
        (
            "{ op = 'store', store_op = 'unknown' }",
            r#"unknown store operation "unknown""#,
        ),
        (
            "{ op = 'status', task = 7 }",
            "task must be a string, got integer",
        ),
    ]);
}

#[test]
fn single_value_yields_use_the_same_scalar_rules_as_block_returns() {
    let lua = Lua::new();
    for value in [
        Value::Nil,
        Value::Boolean(false),
        Value::Integer(-42),
        Value::String(lua.create_string(b"x\xff").unwrap()),
        Value::Table(lua.create_table().unwrap()),
    ] {
        let block = crate::section::block_result(MultiValue::from_vec(vec![
            value.clone(),
            Value::Integer(999),
        ]));
        let parse = |op: &str| {
            let table = lua.create_table().unwrap();
            table.raw_set("op", op).unwrap();
            table.raw_set("ok", true).unwrap();
            table.raw_set("value", value.clone()).unwrap();
            Request::from_yield(&lua, &Value::Table(table))
        };
        let reply = parse("reply");
        let done = expect_request(parse("adhoc_tool_done"));
        match block {
            Ok(crate::LuaBlockResult::Returned(text)) => {
                let expected = text.unwrap_or_default();
                assert!(
                    matches!(expect_request(reply), Request::Reply { text } if text == expected)
                );
                assert!(matches!(done, Request::AdhocToolDone {
                    outcome: AdhocToolOutcome::Returned(text)
                } if text == expected));
            }
            Err(error) => {
                assert!(matches!(reply, YieldParse::Refused(e) if e == error));
                assert!(matches!(done, Request::AdhocToolDone {
                    outcome: AdhocToolOutcome::BadReturn(e)
                } if e == error));
            }
            other => panic!("expected a scalar result or error, got {other:?}"),
        }
    }
}

#[test]
fn infer_with_a_handle_clones_its_frozen_binding() {
    let lua = Lua::new();
    let table = lua_table_with(
        &lua,
        "local handle = ...\nreturn { op = 'infer', prompt = 'hi', handle = handle }",
        handle_userdata(&lua),
    );
    match expect_request(Request::from_yield(&lua, &Value::Table(table))) {
        Request::Infer {
            binding: Some(binding),
            ..
        } => {
            assert_eq!(binding.alias(), "fast");
            assert_eq!(binding.id().name(), "test-model");
        }
        other => panic!("expected an infer request with a binding, got {other:?}"),
    }
}

#[test]
fn author_argument_errors_on_infer_call_and_execute_are_refused() {
    assert_refused_yields(&[
        ("{ op = 'execute' }", "name must be a string, got nil"),
        (
            "{ op = 'execute', name = 42 }",
            "name must be a string, got integer",
        ),
        (
            "{ op = 'execute', name = { 'review.md' } }",
            "name must be a string, got table",
        ),
        ("{ op = 'infer' }", "prompt must be a string, got nil"),
        (
            "{ op = 'infer', prompt = 42 }",
            "prompt must be a string, got integer",
        ),
        (
            "{ op = 'infer', prompt = 'hi', handle = 'not a handle' }",
            "models.infer handle must be a model handle, got string",
        ),
        (
            "{ op = 'call', target = 42, var = { k = 1 } }",
            "section target must be a string, got integer",
        ),
    ]);
    let lua = Lua::new();
    let wrong = lua
        .create_userdata(OtherUserData)
        .expect("userdata creation cannot fail on a fresh VM");
    let as_other_userdata = lua_table_with(
        &lua,
        "local handle = ...\nreturn { op = 'infer', prompt = 'hi', handle = handle }",
        wrong,
    );
    match Request::from_yield(&lua, &Value::Table(as_other_userdata)) {
        YieldParse::Refused(Error {
            code: ErrorCode::LuaRuntime,
            message,
            ..
        }) => {
            assert_eq!(message, "models.infer handle must be a model handle");
        }
        other => panic!("expected the handle call error, got {other:?}"),
    }
}

#[test]
fn non_table_unknown_or_corrupted_shim_yields_are_rejected_as_malformed() {
    let lua = Lua::new();
    assert_direct_yield(Request::from_yield(&lua, &Value::Integer(1)));
    let text = lua
        .create_string("infer")
        .expect("a fresh VM creates a short string");
    assert_direct_yield(Request::from_yield(&lua, &Value::String(text)));

    assert_malformed_yields(&[
        "{}",
        "{ op = 'teleport' }",
        "{ op = 'fanout', worker = 'Worker', collection = {}, var = { k = 1 } }",
        "{ op = 'call', target = '../Child' }",
        "setmetatable({}, { __index = { op = 'infer', prompt = 'hi' } })",
        "{ op = 'tool_calls', calls = { { alias = 'echo', call_id = 'c1' } } }",
        "{ op = 'tool_calls', turn = 7 }",
        "{ op = 'tool_calls', turn = 7, calls = 'c1' }",
        "{ op = 'tool_calls', turn = 7, calls = { 'c1' } }",
        "{ op = 'tool_calls', turn = 7, calls = { { alias = 'echo' } } }",
        "{ op = 'tool_calls', turn = 7, calls = { { alias = 'echo', call_id = 7 } } }",
        "{ op = 'adhoc_tool_done', value = 'hi' }",
        "{ op = 'adhoc_tool_done', ok = 1, value = 'hi' }",
        "{ op = 'adhoc_tool_done', ok = true, rejected = 1, value = 'hi' }",
    ]);
}
