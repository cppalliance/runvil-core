//! Tool names, schemas, argument parsing and replies.

use serde_json::json;

use super::*;

const INVALID_PARTS_PHRASE: &str = "the completion was built from invalid parts";

fn json_object() -> Value {
    json!({"type": "object", "properties": {}})
}

#[test]
fn tool_arguments_view_exposes_no_raw_value() {
    let call = ToolCall::from_parts("call_1", "search", json!({"query": "rust", "limit": 5}))
        .expect("a whole call");
    let args = call.arguments();
    assert!(!args.is_empty());
    assert!(args.contains("query"));
    assert!(!args.contains("absent"));
    let iter: ToolArgumentNames<'_> = args.names();
    let mut names: Vec<_> = iter.collect();
    names.sort_unstable();
    assert_eq!(names, ["limit", "query"]);
    assert_eq!(
        args.names().size_hint(),
        (2, Some(2)),
        "the key iterator's hint matches the map it reads"
    );
    let json = args.to_json_string();
    assert!(json.contains("\"query\":\"rust\""), "got {json}");
}

#[test]
fn an_arguments_view_of_an_empty_object_serializes_as_an_empty_object() {
    let call = ToolCall::from_parts("call_1", "noop", json!({})).expect("a whole call");
    let args = call.arguments();
    assert_eq!(
        args.to_json_string(),
        "{}",
        "empty arguments are still a JSON object, never a blank string"
    );
    assert!(args.is_empty(), "an object with no keys is empty");
    assert!(!args.contains("anything"));
    assert_eq!(args.names().count(), 0);
    assert_eq!(
        args.names().size_hint(),
        (0, Some(0)),
        "the key iterator's hint matches the map it reads"
    );
}

#[test]
fn tool_call_exposes_its_parsed_arguments_map() {
    let call =
        ToolCall::from_parts("call_1", "search", json!({"query": "rust"})).expect("a whole call");
    assert_eq!(Value::Object(call.arguments), json!({ "query": "rust" }));
}

#[test]
fn from_parts_refuses_a_blank_id_a_blank_name_and_non_object_arguments() {
    let object = || json!({ "url": "x" });
    for (id, name, arguments, label, expected) in [
        (
            " ",
            "fetch",
            object(),
            "blank id",
            format!("{INVALID_PARTS_PHRASE}: tool call id was blank"),
        ),
        (
            "call_1",
            "\t",
            object(),
            "blank name",
            format!("{INVALID_PARTS_PHRASE}: tool call name was blank"),
        ),
        (
            "call_1",
            "fetch",
            Value::Null,
            "null arguments",
            format!("{INVALID_PARTS_PHRASE}: tool call arguments were not a JSON object"),
        ),
        (
            "call_1",
            "fetch",
            json!("{}"),
            "string arguments",
            format!("{INVALID_PARTS_PHRASE}: tool call arguments were not a JSON object"),
        ),
        (
            "call_1",
            "fetch",
            json!([1]),
            "array arguments",
            format!("{INVALID_PARTS_PHRASE}: tool call arguments were not a JSON object"),
        ),
    ] {
        let error = ToolCall::from_parts(id, name, arguments).expect_err(label);
        assert_eq!(
            error.code,
            ErrorCode::InvalidParts,
            "{label} must be refused"
        );
        assert_eq!(error.to_string(), expected);
    }
    let call = ToolCall::from_parts("call_1", "fetch", object()).expect("a whole call is accepted");
    assert_eq!((call.id(), call.name()), ("call_1", "fetch"));
}

#[test]
fn decoding_requires_a_call_id_and_typed_result_parts() {
    for result in [
        json!({"call_id":"a","is_error":false,"content":[]}),
        json!({"call_id":"a","is_error":false,"content":[{"type":"tool_call"}]}),
        json!({"call_id":" ","is_error":false,"content":[{"type":"text","text":""}]}),
    ] {
        assert!(serde_json::from_value::<ToolReply>(result).is_err());
    }
}

#[test]
fn validate_tool_schema_checks_wire_name_and_object_schema() {
    for name in ["a", "Web", "web_search-1", &format!("a{}", "z".repeat(63))] {
        validate_tool_schema(name, &json_object()).expect("a valid schema");
    }
    for name in [
        "",
        "1search",
        "_search",
        "web.search",
        "bad name",
        &format!("a{}", "z".repeat(64)),
    ] {
        assert_schema_refused(name, &json_object(), "invalid_name");
    }
    assert_schema_refused("ok", &json!([1, 2, 3]), "non_object_schema");
    assert_schema_refused("ok", &json!("scalar"), "non_object_schema");
}

#[track_caller]
fn assert_schema_refused(name: &str, parameters: &Value, reason: &str) {
    let error = validate_tool_schema(name, parameters).expect_err("the schema must be refused");
    assert_eq!(error.code, ErrorCode::ToolSchemaInvalid, "{name:?}");
    assert_eq!(
        error.facts.get(&ErrorFact::Name),
        Some(&Value::from(name)),
        "{name:?}"
    );
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from(reason)),
        "{name:?}"
    );
    assert_eq!(
        error.prose,
        ErrorCode::ToolSchemaInvalid.prose(),
        "{name:?}"
    );
    assert!(error.message.contains(&format!("{name:?}")), "{error:?}");
}
