//! The task-operation request parsers: `spawn`'s target, seeds, and var
//! snapshot; the `timer` leaf request's author-supplied `seconds`, its
//! domain checks, and the `Duration` it parses into; `pending`'s refusal
//! of any argument; `receive` and `arrivals`, which have no fields; `send`'s
//! task and text; `reply`'s value, converted as a section's return value
//! is; and `concurrency`'s optional shim-validated limit.

use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use super::*;

#[test]
fn task_operations_parse_their_fields() {
    let from = Some(crate::LibraryKey::new("2.0".to_owned()));
    assert_parsed_requests([
        (
            "{ op = 'spawn', target = '../Child', args = { query = 'papers' }, \
               item = { name = 'alpha' }, index = 3, var = { k = 1 } }",
            Request::Spawn {
                target: "../Child".to_owned(),
                args: Some(json!({ "query": "papers" })),
                item: Some(json!({ "name": "alpha" })),
                index: Some(3),
                var: Arc::new(json!({ "k": 1 })),
                from: None,
            },
        ),
        (
            "{ op = 'spawn', target = '../Child', var = { k = 1 } }",
            Request::Spawn {
                target: "../Child".to_owned(),
                args: None,
                item: None,
                index: None,
                var: Arc::new(json!({ "k": 1 })),
                from: None,
            },
        ),
        (
            "{ op = 'call', target = 'Worker', var = {}, from = '2.0' }",
            Request::Call {
                target: "Worker".to_owned(),
                args: None,
                var: Arc::new(json!({})),
                from: from.clone(),
            },
        ),
        (
            "{ op = 'spawn', target = 'Worker', var = {}, from = '2.0' }",
            Request::Spawn {
                target: "Worker".to_owned(),
                args: None,
                item: None,
                index: None,
                var: Arc::new(json!({})),
                from,
            },
        ),
        ("{ op = 'pending' }", Request::Pending),
        ("{ op = 'receive' }", Request::Receive),
        ("{ op = 'arrivals' }", Request::Arrivals),
        (
            "{ op = 'send', task = '0.2', text = 'also cover the tests' }",
            Request::Send {
                task: "0.2".parse().expect("task id"),
                text: "also cover the tests".to_owned(),
            },
        ),
        (
            "{ op = 'send', task = '0.2', text = '' }",
            Request::Send {
                task: "0.2".parse().expect("task id"),
                text: String::new(),
            },
        ),
        (
            "{ op = 'reply', value = 'summary' }",
            Request::Reply {
                text: "summary".to_owned(),
            },
        ),
        (
            "{ op = 'reply', value = 42 }",
            Request::Reply {
                text: "42".to_owned(),
            },
        ),
        (
            "{ op = 'reply', value = 1.5 }",
            Request::Reply {
                text: "1.5".to_owned(),
            },
        ),
        (
            "{ op = 'reply', value = true }",
            Request::Reply {
                text: "true".to_owned(),
            },
        ),
        (
            "{ op = 'reply', value = nil }",
            Request::Reply {
                text: String::new(),
            },
        ),
        (
            "{ op = 'timer', seconds = 1.5 }",
            Request::Timer {
                duration: Duration::from_millis(1_500),
            },
        ),
        (
            "{ op = 'timer', seconds = 30 }",
            Request::Timer {
                duration: Duration::from_secs(30),
            },
        ),
        (
            "{ op = 'timer', seconds = 0.0 }",
            Request::Timer {
                duration: Duration::ZERO,
            },
        ),
        (
            "{ op = 'concurrency' }",
            Request::Concurrency { limit: None },
        ),
        (
            "{ op = 'concurrency', limit = 1 }",
            Request::Concurrency {
                limit: NonZeroU64::new(1),
            },
        ),
        (
            "{ op = 'concurrency', limit = 16 }",
            Request::Concurrency {
                limit: NonZeroU64::new(16),
            },
        ),
        (
            "{ op = 'concurrency', limit = 8.0 }",
            Request::Concurrency {
                limit: NonZeroU64::new(8),
            },
        ),
        (
            "{ op = 'concurrency', limit = 1.0 }",
            Request::Concurrency {
                limit: NonZeroU64::new(1),
            },
        ),
    ]);
    assert_malformed_yields(&[
        "{ op = 'concurrency', limit = 0 }",
        "{ op = 'concurrency', limit = -2 }",
        "{ op = 'concurrency', limit = 2.5 }",
        "{ op = 'concurrency', limit = 'two' }",
    ]);
}

#[test]
fn spawn_items_preserve_json_null_and_read_through_views() {
    let data = json!({ "rows": [{ "n": 1 }, { "n": 2 }] });
    let vm = crate::test_vm::TestVm::new().var(&data).build();
    for (item, parsed) in [
        ("json.null", json!(null)),
        ("{ a = json.null }", json!({ "a": null })),
        ("var.rows[1]", json!({ "n": 1 })),
        ("{ row = var.rows[2] }", json!({ "row": { "n": 2 } })),
        ("var.rows", json!([{ "n": 1 }, { "n": 2 }])),
    ] {
        let table: mlua::Table = vm.eval(&format!(
            "return {{ op = 'spawn', target = '../Child', item = {item}, var = {{}} }}"
        ));
        match expect_request(Request::from_yield(vm.lua(), &Value::Table(table))) {
            Request::Spawn { item: actual, .. } => assert_eq!(actual, Some(parsed), "{item}"),
            other => panic!("expected a spawn request, got {other:?}"),
        }
    }
}

#[test]
fn task_operation_author_argument_errors_are_refused() {
    let bad_task = format!(
        "`0.x` is not a task id such as `0.1`: {}",
        "0.x".parse::<TaskId>().expect_err("`0.x` is not a task id")
    );
    assert_refused_yields(&[
        (
            "{ op = 'spawn', target = 42, var = { k = 1 } }",
            "section target must be a string, got integer",
        ),
        (
            "{ op = 'spawn', target = '../Child', item = function() end, var = { k = 1 } }",
            "item must be JSON data, got function",
        ),
        (
            "{ op = 'spawn', target = '../Child', index = -1, var = { k = 1 } }",
            "index must be a non-negative integer, got -1",
        ),
        (
            "{ op = 'spawn', target = '../Child', item = { f = function() end }, var = { k = 1 } }",
            "item must be a JSON-representable value: deserialize error: unsupported value type `function`",
        ),
        (
            "{ op = 'spawn', target = '../Child', var = { k = 1 }, \
               item = { rows = { [1] = 'a', [2] = 'b', [3] = 'c', [5] = 'e' } } }",
            "item must be a JSON-representable value: deserialize error: value.rows is missing list item [4]",
        ),
        ("{ op = 'ready', task = '0.x' }", &bad_task),
        (
            "{ op = 'join_any', tasks = { '0.1', '0\\xff' } }",
            "task must be a valid UTF-8 string",
        ),
        ("{ op = 'send', task = '0.x', text = 'hi' }", &bad_task),
        (
            "{ op = 'reply', value = { done = true } }",
            "cannot return a table as a result",
        ),
        (
            "{ op = 'timer', seconds = 'soon' }",
            "timeout must be a number, got string",
        ),
        (
            "{ op = 'concurrency', limit = 1e20 }",
            "concurrency limit must be a positive whole number in 64-bit range, got 100000000000000000000",
        ),
    ]);
    let lua = Lua::new();
    for (seconds, needle) in [
        ("-1.0", "-1"),
        ("0/0", "NaN"),
        ("math.huge", "inf"),
        ("1e20", "100000000000000000000"),
        ("nil", "nil"),
    ] {
        let table = lua_table(&lua, &format!("{{ op = 'timer', seconds = {seconds} }}"));
        match Request::from_yield(&lua, &Value::Table(table)) {
            YieldParse::Refused(Error {
                code: ErrorCode::LuaRuntime,
                message,
                ..
            }) => {
                assert!(
                    message.contains("timeout") && message.contains(needle),
                    "the message names the option and the value: {message}"
                );
            }
            other => panic!("expected the timeout call error for {needle}, got {other:?}"),
        }
    }
}
