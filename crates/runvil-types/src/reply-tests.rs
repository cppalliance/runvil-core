//! Tests for [`ToolCall`], [`ToolArguments`], [`Completion`], [`RawExchange`],
//! and [`Delta`].

use serde_json::{Value, json};

use super::*;
use crate::error::{ErrorCode, ErrorFact};
use crate::metrics::{CallMetrics, Usage};

const EMPTY_REPLY_PHRASE: &str = "the model replied with no text and no tool calls";
const INVALID_PARTS_PHRASE: &str = "the completion was built from invalid parts";

fn pong(model: &str) -> Completion {
    Completion::from_result(CompletionResult::Text("pong".to_owned()), model)
        .expect("a text completion builds")
}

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
    let iter: ArgumentNames<'_> = args.names();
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
fn from_result_refuses_an_empty_batch_and_duplicate_ids_and_accepts_text() {
    let empty = Completion::from_result(CompletionResult::ToolCalls(Vec::new()), "m")
        .expect_err("an empty batch is refused");
    assert_eq!(empty.code, ErrorCode::EmptyReply);
    assert_eq!(empty.to_string(), EMPTY_REPLY_PHRASE);
    assert_eq!(empty.facts.get(&ErrorFact::FinishReason), None);
    let call = ToolCall::from_parts("call_1", "fetch", json_object()).expect("a whole call");
    let twice = CompletionResult::ToolCalls(vec![call.clone(), call.clone()]);
    let duplicate = Completion::from_result(twice, "m").expect_err("a duplicate id is refused");
    assert_eq!(duplicate.code, ErrorCode::InvalidParts);
    assert_eq!(
        duplicate.to_string(),
        format!(
            "{INVALID_PARTS_PHRASE}: duplicate tool call id at call 2 (matches call 1) within one turn"
        )
    );
    assert!(
        !duplicate.prose.contains("call_1"),
        "the provider id stays out of prose: {duplicate}"
    );
    assert_eq!(pong("m").model(), "m");
    Completion::from_result(CompletionResult::ToolCalls(vec![call]), "m")
        .expect("a batch of distinct calls is accepted");
}

#[test]
fn a_completion_from_a_bare_result_carries_no_metrics_and_no_raw_exchange() {
    let completion = pong("m");
    assert_eq!(completion.metrics(), None);
    assert_eq!(completion.raw(), None);
    assert_eq!(completion.finish_reason(), None);
    assert_eq!(completion.reasoning_content(), None);
}

#[test]
fn the_builders_set_metrics_the_raw_exchange_and_the_finish_reason() {
    let metrics = CallMetrics::new().with_usage(Some(Usage::new(7, 3, 10)));
    let request = json!({ "model": "m", "messages": [] });
    let response = json!({ "choices": [] });
    let completion = pong("m")
        .with_metrics(metrics.clone())
        .with_raw(RawExchange::new(request.clone(), response.clone()))
        .with_finish_reason("stop");
    assert_eq!(completion.metrics(), Some(&metrics));
    let raw = completion.raw().expect("the raw exchange was attached");
    assert_eq!(raw.request(), &request);
    assert_eq!(raw.response(), &response);
    assert_eq!(completion.finish_reason(), Some("stop"));
    assert_eq!(
        completion.result(),
        &CompletionResult::Text("pong".to_owned()),
        "the builders leave the outcome as it was"
    );
}

#[test]
fn the_builders_set_the_reasoning_content_and_the_metadata_diagnostics() {
    let bare = pong("m");
    assert!(bare.metadata_diagnostics().is_empty());
    let diagnostics = vec!["usage: expected an object".to_owned()];
    let completion = bare
        .with_reasoning_content("scratch work")
        .with_metadata_diagnostics(vec!["timings: expected an object".to_owned()])
        .with_metadata_diagnostics(diagnostics.clone());
    assert_eq!(completion.reasoning_content(), Some("scratch work"));
    assert_eq!(
        completion.metadata_diagnostics(),
        diagnostics.as_slice(),
        "a second call replaces the first list"
    );
    assert_eq!(
        completion.result(),
        &CompletionResult::Text("pong".to_owned()),
        "the builders leave the outcome as it was"
    );
}

#[test]
fn with_model_replaces_the_served_model_name_and_keeps_the_rest() {
    let completion = pong("reported")
        .with_finish_reason("stop")
        .with_model("routed");
    assert_eq!(completion.model(), "routed");
    assert_eq!(completion.finish_reason(), Some("stop"));
    assert_eq!(
        completion.result(),
        &CompletionResult::Text("pong".to_owned()),
        "the label leaves the outcome as it was"
    );
}

#[test]
fn delta_variants_distinguish_text_and_reasoning() {
    let text = Delta::Text("hello".to_owned());
    let reasoning = Delta::Reasoning("think".to_owned());
    assert_ne!(text, reasoning);
    assert_eq!(text.clone(), Delta::Text("hello".to_owned()));
}

#[test]
fn tool_call_thought_signature_round_trips_and_omits_when_absent() {
    let plain = ToolCall::from_parts("call_1", "search", json!({"q": "rust"})).expect("whole");
    assert_eq!(plain.thought_signature(), None);
    assert_eq!(
        serde_json::to_string(&plain).expect("serializes"),
        r#"{"id":"call_1","name":"search","arguments":{"q":"rust"}}"#
    );
    assert_eq!(
        plain.clone().with_thought_signature("").thought_signature(),
        None,
        "an empty signature normalizes to None"
    );

    let signed = plain.with_thought_signature("c2lnXzE=");
    assert_eq!(signed.thought_signature(), Some("c2lnXzE="));
    let wire = serde_json::to_string(&signed).expect("serializes");
    assert_eq!(
        wire,
        r#"{"id":"call_1","name":"search","arguments":{"q":"rust"},"thought_signature":"c2lnXzE="}"#
    );
    let decoded: ToolCall = serde_json::from_str(&wire).expect("deserializes");
    assert_eq!(decoded, signed);
}
