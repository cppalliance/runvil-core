use super::finish_reason;
use super::reply;
use super::usage;
use serde_json::Value;
use serde_json::json;
fn completion(content: Value, stop_reason: Value, usage: Value) -> Value {
    let mut message = json!({
        "id": "msg_01",
        "type": "message",
        "role": "assistant",
        "model": "claude-up",
    });
    message["content"] = content;
    message["stop_reason"] = stop_reason;
    message["usage"] = usage;
    reply(&message, "public/claude", 1_700_000_000)
}

#[test]
fn s16_16_text_thinking_and_tool_use_make_one_message() {
    let out = completion(
        json!([
            {"type": "thinking", "thinking": "Hmm, ", "signature": "sig"},
            {"type": "redacted_thinking", "data": "xyz"},
            {"type": "text", "text": "Let me "},
            {"type": "thinking", "thinking": "yes."},
            {"type": "text", "text": "check."},
            {"type": "tool_use", "id": "toolu_1", "name": "find", "input": {"q": "x", "n": [1, 2]}},
            {"type": "server_tool_use", "id": "srv", "name": "web", "input": {}},
            {"type": "tool_use", "id": "toolu_2", "name": "none", "input": {}},
        ]),
        json!("tool_use"),
        json!({"input_tokens": 12, "output_tokens": 30}),
    );
    assert_eq!(
        out,
        json!({
            "id": "msg_01",
            "object": "chat.completion",
            "created": 1_700_000_000,
            "model": "public/claude",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Let me check.",
                    "reasoning_content": "Hmm, yes.",
                    "tool_calls": [
                        {"id": "toolu_1", "type": "function",
                         "function": {"name": "find", "arguments": "{\"n\":[1,2],\"q\":\"x\"}"}},
                        {"id": "toolu_2", "type": "function",
                         "function": {"name": "none", "arguments": "{}"}},
                    ],
                },
                "finish_reason": "tool_calls",
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 30, "total_tokens": 42},
        })
    );
}

#[test]
fn s16_16_content_is_null_only_with_tool_calls_and_no_text() {
    let tools_only = completion(
        json!([{"type": "tool_use", "id": "t", "name": "f", "input": {}}]),
        json!("tool_use"),
        json!({}),
    );
    let message = &tools_only["choices"][0]["message"];
    assert_eq!(message["content"], Value::Null);
    assert!(message.get("reasoning_content").is_none(), "{message}");
    let empty = completion(json!([]), json!("end_turn"), json!({}));
    let message = &empty["choices"][0]["message"];
    assert_eq!(message, &json!({"role": "assistant", "content": ""}));
}

#[test]
fn s16_16_stop_reasons_map_to_finish_reasons() {
    assert_eq!(finish_reason(Some("max_tokens")), "length");
    assert_eq!(finish_reason(Some("tool_use")), "tool_calls");
    assert_eq!(finish_reason(Some("refusal")), "content_filter");
    assert_eq!(finish_reason(Some("end_turn")), "stop");
    assert_eq!(finish_reason(Some("stop_sequence")), "stop");
    assert_eq!(finish_reason(Some("pause_turn")), "stop");
    assert_eq!(finish_reason(None), "stop");
    let out = completion(
        json!([{"type": "text", "text": "a"}]),
        json!("max_tokens"),
        json!({}),
    );
    assert_eq!(out["choices"][0]["finish_reason"], json!("length"));
    let out = completion(
        json!([{"type": "text", "text": "a"}]),
        Value::Null,
        json!({}),
    );
    assert_eq!(out["choices"][0]["finish_reason"], json!("stop"));
}

#[test]
fn s16_16_usage_counts_a_missing_number_as_zero() {
    assert_eq!(
        usage(Some(5), None),
        json!({"prompt_tokens": 5, "completion_tokens": 0, "total_tokens": 5})
    );
    let out = completion(json!([]), json!("end_turn"), json!({"output_tokens": 3}));
    assert_eq!(
        out["usage"],
        json!({"prompt_tokens": 0, "completion_tokens": 3, "total_tokens": 3})
    );
    let mut message = json!({"id": "m", "content": []});
    message["usage"] = Value::Null;
    assert_eq!(
        reply(&message, "p", 1)["usage"],
        json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0})
    );
}

#[test]
fn usage_includes_cache_creation_and_cache_read_tokens_in_prompt_totals() {
    let out = completion(
        json!([{"type": "text", "text": "ok"}]),
        json!("end_turn"),
        json!({
            "input_tokens": 18,
            "cache_creation_input_tokens": 120,
            "cache_read_input_tokens": 2400,
            "output_tokens": 32,
        }),
    );
    assert_eq!(
        out["usage"],
        json!({
            "prompt_tokens": 2538,
            "completion_tokens": 32,
            "total_tokens": 2570,
            "prompt_tokens_details": {"cached_tokens": 2400},
        })
    );
}
