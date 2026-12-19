//! S-16.15's other fields: the model, lengths, sampling, stops, tools and
//! the tool choice; everything else left out.

use super::request;
use crate::translate::wants_usage;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;
fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

/// The Anthropic body for a chat of `fields` plus one user message.
fn translated(fields: Value) -> Value {
    let mut chat = object(json!({
        "model": "public",
        "messages": [{"role": "user", "content": "hi"}],
    }));
    chat.extend(object(fields));
    Value::Object(request(&chat, "claude-up"))
}

#[test]
fn s16_15_the_model_is_upstream_and_fields_without_a_place_are_left_out() {
    let body = translated(json!({
        "seed": 7, "response_format": {"type": "json_object"},
        "presence_penalty": 0.1, "frequency_penalty": 0.2, "top_k": 40,
        "user": "u", "metadata": {"a": "b"}, "n": 1, "logprobs": false,
        "stream_options": {"include_usage": true},
        "chat_template_kwargs": {"enable_thinking": true},
        "cancel_token": "t", "conversation_id": "c",
        "parallel_tool_calls": true,
    }));
    assert_eq!(
        body,
        json!({
            "model": "claude-up",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
            "max_tokens": 4096,
        })
    );
}

#[test]
fn s16_15_max_tokens_from_either_field_else_4096() {
    let length = |fields: Value| translated(fields)["max_tokens"].clone();
    assert_eq!(
        length(json!({"max_completion_tokens": 50, "max_tokens": 9})),
        json!(50)
    );
    assert_eq!(length(json!({"max_tokens": 9})), json!(9));
    assert_eq!(
        length(json!({"max_completion_tokens": null, "max_tokens": 9})),
        json!(9)
    );
    assert_eq!(length(json!({})), json!(4096));
    assert_eq!(length(json!({"max_tokens": null})), json!(4096));
}

#[test]
fn s16_15_temperature_top_p_and_stream_are_copied_when_not_null() {
    let body = translated(json!({"temperature": 0.25, "top_p": 0.9, "stream": true}));
    assert_eq!(body["temperature"], json!(0.25));
    assert_eq!(body["top_p"], json!(0.9));
    assert_eq!(body["stream"], json!(true));
    let body = translated(json!({"temperature": null, "top_p": null, "stream": null}));
    for field in ["temperature", "top_p", "stream"] {
        assert!(body.get(field).is_none(), "{field}: {body}");
    }
    assert_eq!(translated(json!({"stream": false}))["stream"], json!(false));
}

#[test]
fn s16_15_stop_becomes_stop_sequences() {
    assert_eq!(
        translated(json!({"stop": "END"}))["stop_sequences"],
        json!(["END"])
    );
    assert_eq!(
        translated(json!({"stop": ["a", "b"]}))["stop_sequences"],
        json!(["a", "b"])
    );
    assert!(
        translated(json!({"stop": null}))
            .get("stop_sequences")
            .is_none()
    );
}

#[test]
fn s16_15_function_tools_become_anthropic_tools() {
    let body = translated(json!({"tools": [
        {"type": "function", "function": {
            "name": "find", "description": "Finds.",
            "parameters": {"type": "object", "properties": {"q": {"type": "string"}}},
        }},
        {"type": "function", "function": {"name": "bare"}},
        {"type": "function", "function": {"name": "odd", "parameters": "nope"}},
        {"type": "web_search"},
    ]}));
    assert_eq!(
        body["tools"],
        json!([
            {"name": "find", "description": "Finds.",
             "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}},
            {"name": "bare", "description": "", "input_schema": {"type": "object"}},
            {"name": "odd", "description": "", "input_schema": {"type": "object"}},
        ])
    );
}

#[test]
fn s16_15_tools_are_sent_even_when_the_list_is_empty() {
    assert_eq!(translated(json!({"tools": []}))["tools"], json!([]));
    assert!(translated(json!({})).get("tools").is_none());
}

#[test]
fn s16_15_tool_choice_in_its_four_forms() {
    let choice = |value: Value| {
        translated(json!({"tool_choice": value}))
            .get("tool_choice")
            .cloned()
    };
    assert_eq!(choice(json!("auto")), Some(json!({"type": "auto"})));
    assert_eq!(choice(json!("none")), Some(json!({"type": "none"})));
    assert_eq!(choice(json!("required")), Some(json!({"type": "any"})));
    assert_eq!(
        choice(json!({"type": "function", "function": {"name": "find"}})),
        Some(json!({"type": "tool", "name": "find"}))
    );
    assert_eq!(choice(json!("sometimes")), None);
    assert_eq!(choice(json!({"type": "function"})), None);
    assert_eq!(choice(json!(null)), None);
}

#[test]
fn s16_15_include_usage_asks_for_the_usage_chunk() {
    let asks = |fields: Value| {
        let mut chat = object(json!({"messages": []}));
        chat.extend(object(fields));
        wants_usage(&chat)
    };
    assert!(asks(json!({"stream_options": {"include_usage": true}})));
    assert!(!asks(json!({"stream_options": {"include_usage": false}})));
    assert!(!asks(json!({"stream_options": {}})));
    assert!(!asks(json!({})));
}
