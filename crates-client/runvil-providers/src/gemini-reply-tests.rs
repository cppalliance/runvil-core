use super::finish_reason;
use super::reply;
use serde_json::Value;
use serde_json::json;
/// Google's reply with `parts`, `finish` and `usage` in its first
/// candidate.
fn answer(parts: Value, finish: Value, usage: Value) -> Value {
    let mut answer = json!({"candidates": [
        {"content": {"role": "model"}},
        {"content": {"role": "model", "parts": [{"text": "second candidate"}]}},
    ]});
    answer["candidates"][0]["content"]["parts"] = parts;
    answer["candidates"][0]["finishReason"] = finish;
    answer["usageMetadata"] = usage;
    answer
}

#[test]
fn s16_19_parts_become_the_message_with_calls_and_usage() {
    let got = reply(
        &answer(
            json!([
                {"text": "Thinking ", "thought": true},
                {"text": "Hello "},
                {"text": "more.", "thought": true},
                {"text": "world", "thought": false},
                {"functionCall": {"name": "find", "args": {"q": "x"}}},
                {"functionCall": {"name": "bare"}},
            ]),
            json!("STOP"),
            json!({"promptTokenCount": 12, "candidatesTokenCount": 30, "totalTokenCount": 99}),
        ),
        "public/gemini",
        1_700_000_000,
    );
    assert_eq!(
        got,
        json!({
            "id": "chatcmpl-gemini-1700000000",
            "object": "chat.completion",
            "created": 1_700_000_000,
            "model": "public/gemini",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Hello world",
                    "reasoning_content": "Thinking more.",
                    "tool_calls": [
                        {"id": "call_0", "type": "function",
                         "function": {"name": "find", "arguments": "{\"q\":\"x\"}"}},
                        {"id": "call_1", "type": "function",
                         "function": {"name": "bare", "arguments": "{}"}},
                    ],
                },
                "finish_reason": "tool_calls",
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 30, "total_tokens": 42},
        })
    );
}

#[test]
fn s16_19_content_is_null_only_with_calls_and_no_text() {
    let message = |parts: Value| {
        reply(&answer(parts, Value::Null, Value::Null), "p", 1)["choices"][0]["message"].clone()
    };
    let calls = message(json!([{"functionCall": {"name": "f", "args": {}}}]));
    assert_eq!(calls["content"], Value::Null);
    assert!(calls.get("reasoning_content").is_none());
    let empty = message(json!([]));
    assert_eq!(empty, json!({"role": "assistant", "content": ""}));
    let nothing = reply(&json!({}), "p", 1);
    assert_eq!(
        nothing["choices"][0],
        json!({"index": 0, "message": {"role": "assistant", "content": ""}, "finish_reason": "stop"})
    );
    assert_eq!(
        nothing["usage"],
        json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0})
    );
}

#[test]
fn s16_19_finish_reasons_follow_the_table() {
    assert_eq!(finish_reason(Some("MAX_TOKENS")), "length");
    for reason in [
        "SAFETY",
        "RECITATION",
        "BLOCKLIST",
        "PROHIBITED_CONTENT",
        "SPII",
    ] {
        assert_eq!(finish_reason(Some(reason)), "content_filter", "{reason}");
    }
    for reason in [Some("STOP"), Some("OTHER"), Some("LANGUAGE"), None] {
        assert_eq!(finish_reason(reason), "stop", "{reason:?}");
    }
    assert_eq!(
        finish_reason(Some("MALFORMED_FUNCTION_CALL")),
        "malformed_function_call"
    );
    assert_eq!(
        finish_reason(Some("UNEXPECTED_TOOL_CALL")),
        "unexpected_tool_call"
    );
    let got = reply(
        &answer(json!([{"text": "a"}]), json!("MAX_TOKENS"), Value::Null),
        "p",
        1,
    );
    assert_eq!(got["choices"][0]["finish_reason"], json!("length"));

    for (raw, expected) in [("MAX_TOKENS", "length"), ("SAFETY", "content_filter")] {
        let truncated_calls = reply(
            &answer(
                json!([{"functionCall": {"name": "find", "args": {"q": "x"}}}]),
                json!(raw),
                Value::Null,
            ),
            "p",
            1,
        );
        assert_eq!(
            truncated_calls["choices"][0]["finish_reason"],
            json!(expected),
            "{raw} must not be overwritten with tool_calls"
        );
    }
}

#[test]
fn usage_includes_thoughts_and_cached_tokens_matching_openai_totals() {
    let got = reply(
        &answer(
            json!([{"text": "ok"}]),
            json!("STOP"),
            json!({
                "promptTokenCount": 100,
                "candidatesTokenCount": 15,
                "thoughtsTokenCount": 25,
                "cachedContentTokenCount": 64,
                "totalTokenCount": 140,
            }),
        ),
        "p",
        1,
    );
    assert_eq!(
        got["usage"],
        json!({
            "prompt_tokens": 100,
            "completion_tokens": 40,
            "total_tokens": 140,
            "prompt_tokens_details": {"cached_tokens": 64},
            "completion_tokens_details": {"reasoning_tokens": 25},
        })
    );
}

#[test]
fn s16_19_a_missing_count_is_zero() {
    let got = reply(
        &answer(json!([]), Value::Null, json!({"promptTokenCount": 5})),
        "p",
        1,
    );
    assert_eq!(
        got["usage"],
        json!({"prompt_tokens": 5, "completion_tokens": 0, "total_tokens": 5})
    );
}

#[test]
fn reply_preserves_thought_signature_on_signed_function_calls_only() {
    let got = reply(
        &answer(
            json!([
                {"functionCall": {"name": "find", "args": {"q": "x"}}, "thoughtSignature": "c2lnXzA="},
                {"functionCall": {"name": "bare", "args": {}}},
            ]),
            json!("STOP"),
            Value::Null,
        ),
        "public/gemini",
        1,
    );
    assert_eq!(
        got["choices"][0]["message"]["tool_calls"],
        json!([
            {
                "id": "call_0",
                "type": "function",
                "function": {"name": "find", "arguments": "{\"q\":\"x\"}"},
                "thought_signature": "c2lnXzA=",
            },
            {
                "id": "call_1",
                "type": "function",
                "function": {"name": "bare", "arguments": "{}"},
            },
        ])
    );
}
