//! Tests for error tables in both directions: every table's `code`, a
//! table read back as the universal error it stands for via
//! `retained_error`, and `lua_error_table` retaining `LuaRuntime`.

use mlua::{Lua, Table, Value};
use runvil_engine_types::ids::TaskId;
use runvil_types::{Error, ErrorCode, ErrorFact};

use super::super::{error_table, lua_error_table, normalized, retained_error};
use super::every_store_failure;
use crate::error::{
    QuotaResource, make_context_exhausted_error, make_internal_error, make_lua_quota_error,
    make_lua_runtime_error, make_task_canceled_error, make_task_consumed_error,
    make_task_not_owned_error, make_tool_loop_exhausted_error, tool,
};

/// The task id `path` names.
fn task(path: &str) -> TaskId {
    path.parse().expect("the test task id parses")
}

/// An error with `code`, `message`, a prose of its own, and `facts`.
fn failure(code: ErrorCode, facts: &[(ErrorFact, serde_json::Value)]) -> Error {
    let mut error = Error::new(code, "the message", "the prose");
    error.facts.extend(facts.iter().cloned());
    error
}

/// Errors across the families whose facts their tables' fields hold.
fn located_by_their_fields() -> Vec<Error> {
    let mut errors = vec![
        make_context_exhausted_error("manual"),
        failure(
            ErrorCode::EmptyReply,
            &[(ErrorFact::FinishReason, "length".into())],
        ),
        failure(
            ErrorCode::MalformedResponse,
            &[(ErrorFact::FinishReason, "length".into())],
        ),
        failure(
            ErrorCode::OutOfScopeTool,
            &[(ErrorFact::Name, "echo".into())],
        ),
        failure(ErrorCode::UnboundTool, &[(ErrorFact::Name, "echo".into())]),
        failure(
            ErrorCode::ModelOnlyTool,
            &[(ErrorFact::Name, "echo".into())],
        ),
        failure(
            ErrorCode::TasksLive,
            &[(ErrorFact::Tasks, serde_json::Value::from(vec!["1", "1.2"]))],
        ),
        make_task_not_owned_error(&task("0.4")),
        make_task_consumed_error(&task("0.5")),
        make_task_canceled_error(&task("0.6")),
        make_lua_runtime_error("a refused edit"),
        make_tool_loop_exhausted_error(),
    ];
    errors.extend(
        every_store_failure()
            .iter()
            .map(|(failure, _)| crate::make_store_error(failure)),
    );
    errors
}

/// The string field `name` of `table`.
fn field(table: &Table, name: &str) -> Option<String> {
    table.raw_get(name).expect("the field reads")
}

/// What `table` reads back as.
fn read_back(lua: &Lua, table: &Table) -> Error {
    retained_error(lua, &Value::Table(table.clone()))
        .expect("the table reads")
        .expect("the table is an error table")
}

#[test]
fn every_table_carries_its_errors_code_beside_its_kind() {
    let lua = Lua::new();
    let mut errors = located_by_their_fields();
    errors.extend([
        make_lua_quota_error(QuotaResource::LogByte),
        tool(failure(ErrorCode::ToolBackend, &[])),
        failure(ErrorCode::Transport, &[]),
        failure(ErrorCode::CallDepthExceeded, &[]),
        make_internal_error("a test invariant broke"),
    ]);
    for error in errors {
        let table = error_table(&lua, &error).expect("the table renders");
        assert_eq!(
            field(&table, "code").as_deref(),
            Some(error.code.tag()),
            "{error:?}"
        );
        assert_eq!(
            field(&table, "message").as_deref(),
            Some(error.prose.as_str()),
            "the table's message is the prose: {error:?}"
        );
    }
}

#[test]
fn a_table_read_back_keeps_its_code_prose_and_facts() {
    let lua = Lua::new();
    for error in located_by_their_fields() {
        let table = error_table(&lua, &error).expect("the table renders");
        let back = read_back(&lua, &table);
        assert_eq!(
            (back.code, &back.prose, &back.facts),
            (error.code, &error.prose, &error.facts),
            "{error:?}"
        );
        assert_eq!(back.message, error.message);
    }
}

#[test]
fn a_rendered_table_and_a_lua_error_table_keep_their_errors_whole() {
    let lua = Lua::new();
    let error = make_context_exhausted_error("precheck");
    let table = Value::Table(error_table(&lua, &error).expect("the table renders"));
    assert_eq!(
        retained_error(&lua, &table).expect("the table reads"),
        Some(error)
    );
    let shim = lua_error_table(&lua, "the shim's own text").expect("the table builds");
    assert_eq!(field(&shim, "kind").as_deref(), Some("lua"));
    assert_eq!(
        field(&shim, "code").as_deref(),
        Some(ErrorCode::LuaRuntime.tag())
    );
    let back = read_back(&lua, &shim);
    assert_eq!(back.code, ErrorCode::LuaRuntime);
    assert_eq!(back.message, "the shim's own text");
    assert_eq!(
        retained_error(&lua, &Value::Integer(1)).expect("a value reads"),
        None
    );
}

#[test]
fn a_caught_string_loses_the_position_of_an_engine_chunk_in_front_of_it() {
    let lua = Lua::new();
    for (raised, caught) in [
        ("?:?: stack overflow", "stack overflow"),
        (
            "[string \"line 1\"]:2: stack overflow",
            "[string \"line 1\"]:2: stack overflow",
        ),
    ] {
        let failure = Value::String(lua.create_string(raised).expect("the string builds"));
        let Value::String(text) = normalized(&lua, failure).expect("the failure reads") else {
            panic!("{raised}: a string stays a string");
        };
        assert_eq!(text.to_string_lossy(), caught);
    }
}

#[test]
fn an_authors_own_table_is_no_error_table() {
    let lua = Lua::new();
    let own = lua.create_table().expect("the table builds");
    own.raw_set("kind", "lua").expect("a field sets");
    assert_eq!(
        retained_error(&lua, &Value::Table(own)).expect("the table reads"),
        None
    );
}
