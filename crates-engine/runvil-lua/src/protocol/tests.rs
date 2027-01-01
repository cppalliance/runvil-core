//! Protocol tests: yield parsing and answer envelopes.
//!
//! The submodules follow the protocol's own split: `parse` the generic
//! yield-to-request validation, `parse_args` the `args` a `call` or a
//! spawn hands its chain, `parse_chat` the message-list request,
//! `parse_tasks` the task-operation requests, `parse_tool_call` the
//! `tool_call` request, `answer` the answer-to-envelope round trips, and
//! `answer_retained` when a block's failure is the answer's retained
//! error. The helpers below are shared.

use std::num::NonZeroU32;

use mlua::{AnyUserData, Function, IntoLuaMulti, Lua, LuaSerdeExt, MultiValue, Value};
use runvil_engine_types::ids::TaskId;
use runvil_types::{Error, ErrorCode, ModelBinding, ModelBindingOptions, ModelId};
use serde_json::json;

use super::*;
use crate::models::LuaModelHandle;
use crate::test_support::answer_envelope;

/// A userdata that is neither a model handle nor a Tool object, for the
/// wrong-userdata argument cases.
struct OtherUserData;

impl mlua::UserData for OtherUserData {}

fn test_binding() -> ModelBinding {
    ModelBinding::new(
        runvil_types::ModelTarget::role(runvil_types::ModelRole::new("fast").expect("valid role")),
        "a fast model",
        ModelId::new("test", "test-model").expect("a static model id is valid"),
        ModelBindingOptions::new(),
        NonZeroU32::new(4096).expect("4096 is non-zero"),
    )
}

fn handle_userdata(lua: &Lua) -> AnyUserData {
    lua.create_userdata(LuaModelHandle::from_binding(test_binding()))
        .expect("userdata creation cannot fail on a fresh VM")
}

fn assert_direct_yield(parse: YieldParse) {
    match parse {
        YieldParse::Malformed(Error {
            code: ErrorCode::LuaRuntime,
            message,
            ..
        }) => {
            assert_eq!(message, "scripts may not yield directly");
        }
        other => panic!("expected the direct-yield Lua error, got {other:?}"),
    }
}

fn expect_request(parse: YieldParse) -> Request {
    match parse {
        YieldParse::Request(request) => request,
        other => panic!("expected a well-formed request, got {other:?}"),
    }
}

fn echo_through_lua(lua: &Lua, envelope: MultiValue) -> (bool, Value) {
    let echo: Function = lua
        .create_function(|_, (ok, result): (bool, Value)| Ok((ok, result)))
        .expect("echo function creation cannot fail");
    echo.call::<(bool, Value)>(envelope)
        .expect("the envelope round-trips through Lua")
}

/// Reads a failure envelope's payload as `(kind, tostring)`: every failure
/// that reaches Lua is a `{ kind, message, ... }` table whose `tostring` is
/// the message.
fn failure_parts(lua: &Lua, result: Value) -> (String, String) {
    lua.load("local err = ...; return err.kind, tostring(err)")
        .call(result)
        .expect("the failure table reads back through Lua")
}

/// Evaluates a Lua table constructor, so each test builds its yield,
/// message, and opts tables from the exact source a shim or an author
/// would write.
fn lua_table(lua: &Lua, source: &str) -> mlua::Table {
    lua.load(source)
        .eval()
        .expect("test table source evaluates")
}

/// Runs a Lua chunk that names `args` from `...` and returns a table, for
/// a field no source text can write, such as a userdata.
fn lua_table_with(lua: &Lua, chunk: &str, args: impl IntoLuaMulti) -> mlua::Table {
    lua.load(chunk)
        .call(args)
        .expect("test table chunk returns a table")
}

/// Asserts that each [`Answer`] renders to an `(ok, result)` envelope with
/// no retained error, `ok == true`, and `result` equal to `expected` when
/// converted to JSON (`nil` for `serde_json::Value::Null`).
#[track_caller]
fn assert_ok_answers(cases: impl IntoIterator<Item = (Answer, serde_json::Value)>) {
    let lua = Lua::new();
    for (answer, expected) in cases {
        let label = format!("{answer:?}");
        let (envelope, retained) = answer_envelope(&lua, Ok(answer)).expect("the envelope renders");
        assert!(retained.is_none(), "{label}");
        let (ok, result) = echo_through_lua(&lua, envelope);
        assert!(ok, "{label}");
        if expected.is_null() {
            assert!(
                matches!(result, Value::Nil),
                "expected nil for {label}, got {result:?}"
            );
        } else {
            let actual: serde_json::Value = lua
                .from_value(result)
                .expect("the resumed Lua value converts to JSON");
            assert_eq!(actual, expected, "{label}");
        }
    }
}

/// Asserts that each Lua table expression parses to the [`Request`] beside
/// it.
#[track_caller]
fn assert_parsed_requests(cases: impl IntoIterator<Item = (&'static str, Request)>) {
    let lua = Lua::new();
    for (source, expected) in cases {
        let table = lua_table(&lua, source);
        let actual = expect_request(Request::from_yield(&lua, &Value::Table(table)));
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"), "{source}");
    }
}

/// Asserts that each Lua table expression is refused with a `LuaRuntime`
/// call error whose message is `expected`.
#[track_caller]
fn assert_refused_yields(cases: &[(&str, &str)]) {
    let lua = Lua::new();
    for (source, expected) in cases {
        let table = lua_table(&lua, source);
        match Request::from_yield(&lua, &Value::Table(table)) {
            YieldParse::Refused(Error {
                code: ErrorCode::LuaRuntime,
                message,
                ..
            }) => {
                assert_eq!(message, *expected, "{source}");
            }
            other => panic!("expected the call error {expected:?} for {source}, got {other:?}"),
        }
    }
}

/// Asserts that each Lua table expression is rejected as a malformed
/// direct yield.
#[track_caller]
fn assert_malformed_yields(sources: &[&str]) {
    let lua = Lua::new();
    for source in sources {
        let table = lua_table(&lua, source);
        assert_direct_yield(Request::from_yield(&lua, &Value::Table(table)));
    }
}

mod answer;
mod answer_retained;
mod parse;
mod parse_args;
mod parse_chat;
mod parse_tasks;
mod parse_tool_call;
