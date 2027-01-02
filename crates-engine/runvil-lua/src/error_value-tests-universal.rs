//! Tests for the universal error's Lua error value: the kind each code
//! renders as, the text its table holds, and the fields its facts give.

use runvil_types::{Error, ErrorCode, ErrorFact};
use serde_json::Value;

use super::super::{
    ErrorField, ErrorKind, error_fields, error_kind, make_store_error, store_error_value_fields,
};
use super::every_store_failure;

/// An error with `code` and `facts`, whose message and prose say which
/// they are.
fn error(code: ErrorCode, facts: &[(ErrorFact, Value)]) -> Error {
    let mut error = Error::new(code, "the message", "the prose");
    error.facts.extend(facts.iter().cloned());
    error
}

/// What `error`'s table holds: its kind, its message, which is the error's
/// prose, and its fields.
fn rendered(error: &Error) -> (ErrorKind, String, Vec<(String, ErrorField)>) {
    (error_kind(error), error.prose.clone(), error_fields(error))
}

/// The string field `name` with `value`.
fn string(name: &str, value: &str) -> (String, ErrorField) {
    (name.to_owned(), ErrorField::String(value.to_owned()))
}

#[test]
fn error_codes_render_their_documented_kinds_and_fact_fields() {
    for (code, facts, kind, fields) in [
        (
            ErrorCode::TaskNotOwned,
            vec![(ErrorFact::Task, Value::from("1.2"))],
            ErrorKind::TaskNotOwned,
            vec![string("task", "1.2")],
        ),
        (
            ErrorCode::TaskConsumed,
            vec![(ErrorFact::Task, Value::from("1.2"))],
            ErrorKind::TaskConsumed,
            vec![string("task", "1.2")],
        ),
        (
            ErrorCode::TaskCanceled,
            vec![(ErrorFact::Task, Value::from("1.2"))],
            ErrorKind::Canceled,
            vec![string("task", "1.2")],
        ),
        (
            ErrorCode::Canceled,
            Vec::new(),
            ErrorKind::Canceled,
            Vec::new(),
        ),
        (
            ErrorCode::TasksLive,
            vec![(ErrorFact::Tasks, Value::from(vec!["1", "1.2"]))],
            ErrorKind::TasksLive,
            vec![string("tasks", "1, 1.2")],
        ),
        (
            ErrorCode::EmptyReply,
            vec![(ErrorFact::FinishReason, Value::from("length"))],
            ErrorKind::EmptyModelReply,
            vec![string("finish_reason", "length")],
        ),
        (
            ErrorCode::EmptyReply,
            Vec::new(),
            ErrorKind::EmptyModelReply,
            Vec::new(),
        ),
        (
            ErrorCode::MalformedResponse,
            vec![(ErrorFact::FinishReason, Value::from("length"))],
            ErrorKind::ModelFailure,
            vec![string("finish_reason", "length")],
        ),
        (
            ErrorCode::MalformedResponse,
            vec![(ErrorFact::FinishReason, Value::from("content_filter"))],
            ErrorKind::ModelFailure,
            vec![string("finish_reason", "content_filter")],
        ),
        (
            ErrorCode::MalformedResponse,
            Vec::new(),
            ErrorKind::ModelFailure,
            Vec::new(),
        ),
        (
            ErrorCode::Transport,
            vec![(ErrorFact::Count, Value::from(3))],
            ErrorKind::ModelFailure,
            Vec::new(),
        ),
        (
            ErrorCode::ContextExhausted,
            vec![(ErrorFact::Reason, Value::from("precheck"))],
            ErrorKind::ContextExhausted,
            vec![string("reason", "precheck")],
        ),
        (
            ErrorCode::OutOfScopeTool,
            vec![(ErrorFact::Name, Value::from("echo"))],
            ErrorKind::OutOfScopeTool,
            vec![string("name", "echo")],
        ),
        (
            ErrorCode::UnboundTool,
            vec![(ErrorFact::Name, Value::from("echo"))],
            ErrorKind::UnboundTool,
            vec![string("name", "echo")],
        ),
        (
            ErrorCode::ModelOnlyTool,
            vec![(ErrorFact::Name, Value::from("echo"))],
            ErrorKind::ModelOnlyTool,
            vec![string("name", "echo")],
        ),
    ] {
        assert_eq!(
            rendered(&error(code, &facts)),
            (kind, "the prose".to_owned(), fields),
            "{code:?}"
        );
    }
}

#[test]
fn every_store_failure_renders_the_fields_its_variant_gives() {
    for (failure, code) in every_store_failure() {
        let converted = make_store_error(&failure);
        assert_eq!(
            rendered(&converted),
            (
                ErrorKind::Store,
                converted.prose.clone(),
                store_error_value_fields(&failure)
            ),
            "{code:?}"
        );
    }
}

#[test]
fn a_code_without_table_fields_renders_none_whatever_facts_it_holds() {
    let facts = [
        (ErrorFact::Name, Value::from("echo")),
        (ErrorFact::Reason, Value::from("why")),
        (ErrorFact::Path, Value::from("a.md")),
    ];
    for (code, kind) in [
        (ErrorCode::ToolSchemaInvalid, ErrorKind::Internal),
        (ErrorCode::Substitution, ErrorKind::Lua),
        (ErrorCode::LuaQuota, ErrorKind::Lua),
        (ErrorCode::LuaCompile, ErrorKind::Lua),
        (ErrorCode::ToolOther, ErrorKind::Tool),
        (ErrorCode::ModelRequired, ErrorKind::ModelRequired),
        (ErrorCode::Determinism, ErrorKind::Internal),
        (ErrorCode::StructureInvalid, ErrorKind::Internal),
    ] {
        assert_eq!(
            rendered(&error(code, &facts)),
            (kind, "the prose".to_owned(), Vec::new()),
            "{code:?}"
        );
    }
}
