//! S-16.18's contents: roles, parts and merging.

use super::request;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;
fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

/// The Gemini body for a chat with `messages`.
fn translated(messages: Value) -> Value {
    let mut chat = object(json!({"model": "public"}));
    chat.insert("messages".to_owned(), messages);
    Value::Object(request(&chat))
}

#[test]
fn s16_18_system_and_developer_turns_join_into_the_system_instruction() {
    let body = translated(json!([
        {"role": "system", "content": "Be brief."},
        {"role": "user", "content": "hi"},
        {"role": "developer", "content": [
            {"type": "text", "text": "Line one."},
            {"type": "image_url", "image_url": {"url": "https://x/y.png"}},
            {"type": "text", "text": "Line two."},
        ]},
    ]));
    assert_eq!(
        body["systemInstruction"],
        json!({"parts": [{"text": "Be brief.\n\nLine one.\nLine two."}]})
    );
    assert_eq!(
        body["contents"],
        json!([{"role": "user", "parts": [{"text": "hi"}]}])
    );
    let none = translated(json!([{"role": "user", "content": "hi"}]));
    assert!(none.get("systemInstruction").is_none(), "{none}");
}

#[test]
fn s16_18_assistant_text_and_tool_calls_become_function_calls() {
    let body = translated(json!([
        {"role": "user", "content": "go"},
        {"role": "assistant", "content": "Let me look.", "tool_calls": [
            {"id": "call_1", "type": "function",
             "function": {"name": "find", "arguments": "{\"q\":\"x\",\"n\":2}"}},
            {"id": "call_2", "type": "function",
             "function": {"name": "broken", "arguments": "{not json"}},
            {"id": "call_3", "type": "function", "function": {"name": "bare"}},
        ]},
    ]));
    assert_eq!(
        body["contents"][1],
        json!({"role": "model", "parts": [
            {"text": "Let me look."},
            {"functionCall": {"name": "find", "args": {"q": "x", "n": 2}}},
            {"functionCall": {"name": "broken", "args": {}}},
            {"functionCall": {"name": "bare", "args": {}}},
        ]})
    );
}

#[test]
fn assistant_tool_calls_replay_thought_signatures_on_function_call_parts() {
    let body = translated(json!([
        {"role": "user", "content": "go"},
        {"role": "assistant", "content": "", "tool_calls": [
            {"id": "call_0", "type": "function",
             "function": {"name": "find", "arguments": "{\"q\":\"x\"}"},
             "thought_signature": "c2lnXzE="},
            {"id": "call_1", "type": "function",
             "function": {"name": "bare", "arguments": "{}"}},
            {"id": "call_2", "type": "function",
             "function": {"name": "extra", "arguments": "{}"},
             "extra_content": {"google": {"thought_signature": "c2lnXzM="}}},
        ]},
    ]));
    assert_eq!(
        body["contents"][1],
        json!({"role": "model", "parts": [
            {"functionCall": {"name": "find", "args": {"q": "x"}}, "thoughtSignature": "c2lnXzE="},
            {"functionCall": {"name": "bare", "args": {}}},
            {"functionCall": {"name": "extra", "args": {}}, "thoughtSignature": "c2lnXzM="},
        ]})
    );
}

#[test]
fn s16_18_a_tool_turn_is_a_function_response_named_by_the_earlier_call() {
    let body = translated(json!([
        {"role": "user", "content": "go"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "call_a", "type": "function", "function": {"name": "find", "arguments": "{}"}},
        ]},
        {"role": "tool", "tool_call_id": "call_a", "content": [
            {"type": "text", "text": "one"},
            {"type": "text", "text": "two"},
        ]},
        {"role": "tool", "tool_call_id": "call_unknown", "content": "lost"},
    ]));
    assert_eq!(
        body["contents"][2],
        json!({"role": "user", "parts": [
            {"functionResponse": {"name": "find", "response": {"content": "one\ntwo"}}},
            {"functionResponse": {"name": "", "response": {"content": "lost"}}},
        ]})
    );
}

#[test]
fn s16_18_other_roles_are_user_turns_with_text_and_data_pictures() {
    let body = translated(json!([
        {"role": "user", "content": [
            {"type": "text", "text": "Look:"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
            {"type": "image_url", "image_url": {"url": "https://x/y.png"}},
            {"type": "image_url", "image_url": "data:image/png;base64,BBBB"},
            {"type": "image_url", "image_url": {"url": "data:image/png,CCCC"}},
            {"type": "input_audio", "input_audio": {"data": "x", "format": "wav"}},
        ]},
        {"role": "someone", "content": "more"},
    ]));
    assert_eq!(
        body["contents"],
        json!([{"role": "user", "parts": [
            {"text": "Look:"},
            {"inline_data": {"mime_type": "image/png", "data": "AAAA"}},
            {"text": "more"},
        ]}])
    );
}

#[test]
fn s16_18_empty_part_lists_are_skipped_and_same_roles_merged() {
    let body = translated(json!([
        {"role": "user", "content": "a"},
        // Empty text is left out (question 2's recommendation).
        {"role": "user", "content": ""},
        {"role": "assistant", "content": ""},
        {"role": "user", "content": [{"type": "image_url", "image_url": {"url": "https://x"}}]},
        {"role": "user", "content": "b"},
        {"role": "assistant", "content": "c"},
        {"role": "assistant", "content": [{"type": "text", "text": "d"}]},
        {"role": "tool", "tool_call_id": "x", "content": "e"},
        {"role": "user", "content": "f"},
    ]));
    assert_eq!(
        body["contents"],
        json!([
            {"role": "user", "parts": [{"text": "a"}, {"text": "b"}]},
            {"role": "model", "parts": [{"text": "c"}, {"text": "d"}]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "", "response": {"content": "e"}}},
                {"text": "f"},
            ]},
        ])
    );
}

#[test]
fn kv_cache_leaves_below_threshold_system_and_user_turns_unchanged() {
    let sub_threshold = "a".repeat(4_095);
    let single = translated(json!([
        {"role": "system", "content": sub_threshold.clone()},
        {"role": "user", "content": "hi"},
    ]));
    assert_eq!(
        single["systemInstruction"],
        json!({"parts": [{"text": sub_threshold.clone()}]})
    );
    assert_eq!(
        single["contents"],
        json!([{"role": "user", "parts": [{"text": "hi"}]}])
    );

    let consecutive = translated(json!([
        {"role": "user", "content": sub_threshold.clone()},
        {"role": "user", "content": "follow up"},
    ]));
    assert_eq!(
        consecutive["contents"],
        json!([{
            "role": "user",
            "parts": [{"text": sub_threshold}, {"text": "follow up"}],
        }])
    );
}

#[test]
fn kv_cache_injects_warmup_pair_for_large_system_with_single_user_turn() {
    let large_system = "s".repeat(4_096);
    let single = translated(json!([
        {"role": "system", "content": large_system.clone()},
        {"role": "user", "content": "question"},
    ]));
    assert_eq!(
        single["systemInstruction"],
        json!({"parts": [{"text": large_system.clone()}]})
    );
    assert_eq!(
        single["contents"],
        json!([
            {"role": "user", "parts": [{"text": " "}]},
            {"role": "model", "parts": [{"text": " "}]},
            {"role": "user", "parts": [{"text": "question"}]},
        ])
    );

    // Multi-turn history already carries a completed user -> model pair.
    let multi = translated(json!([
        {"role": "system", "content": large_system.clone()},
        {"role": "user", "content": "q1"},
        {"role": "assistant", "content": "a1"},
        {"role": "user", "content": "q2"},
    ]));
    assert_eq!(
        multi["contents"],
        json!([
            {"role": "user", "parts": [{"text": "q1"}]},
            {"role": "model", "parts": [{"text": "a1"}]},
            {"role": "user", "parts": [{"text": "q2"}]},
        ])
    );

    // Empty contents stay empty even when systemInstruction is large.
    let empty = translated(json!([
        {"role": "system", "content": large_system},
    ]));
    assert_eq!(empty["contents"], json!([]));
}

#[test]
fn kv_cache_splits_large_plain_user_turns_while_keeping_tool_responses_merged() {
    let large_doc = "d".repeat(4_096);
    let large_system = "s".repeat(4_096);
    let split = translated(json!([
        {"role": "system", "content": large_system},
        {"role": "user", "content": large_doc.clone()},
        {"role": "user", "content": "summarize"},
    ]));
    assert_eq!(
        split["contents"],
        json!([
            {"role": "user", "parts": [{"text": large_doc.clone()}]},
            {"role": "model", "parts": [{"text": " "}]},
            {"role": "user", "parts": [{"text": "summarize"}]},
        ])
    );

    // Parallel tool responses always stay in a single user entry regardless of size.
    let big_tool_a = "x".repeat(5_000);
    let big_tool_b = "y".repeat(5_000);
    let tool_batch = translated(json!([
        {"role": "user", "content": "run both"},
        {"role": "assistant", "content": "", "tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "read_a", "arguments": "{}"}},
            {"id": "c2", "type": "function", "function": {"name": "read_b", "arguments": "{}"}},
        ]},
        {"role": "tool", "tool_call_id": "c1", "content": big_tool_a.clone()},
        {"role": "tool", "tool_call_id": "c2", "content": big_tool_b.clone()},
        {"role": "user", "content": "now compare"},
    ]));
    assert_eq!(
        tool_batch["contents"],
        json!([
            {"role": "user", "parts": [{"text": "run both"}]},
            {"role": "model", "parts": [
                {"functionCall": {"name": "read_a", "args": {}}},
                {"functionCall": {"name": "read_b", "args": {}}},
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "read_a", "response": {"content": big_tool_a}}},
                {"functionResponse": {"name": "read_b", "response": {"content": big_tool_b}}},
                {"text": "now compare"},
            ]},
        ])
    );
}
