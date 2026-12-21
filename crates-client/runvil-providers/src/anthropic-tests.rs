//! S-16.15's messages: roles, content parts and merging.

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

/// The Anthropic body for a chat with `messages`.
fn translated(messages: Value) -> Value {
    let mut chat = object(json!({"model": "public"}));
    chat.insert("messages".to_owned(), messages);
    Value::Object(request(&chat, "claude-up"))
}

#[test]
fn s16_15_system_and_developer_turns_join_into_system() {
    let body = translated(json!([
        {"role": "system", "content": "Be brief."},
        {"role": "user", "content": "hi"},
        {"role": "developer", "content": [
            {"type": "text", "text": "Line one."},
            {"type": "image_url", "image_url": {"url": "https://x/y.png"}},
            {"type": "text", "text": "Line two."},
        ]},
    ]));
    assert_eq!(body["system"], json!("Be brief.\n\nLine one.\nLine two."));
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": [{"type": "text", "text": "hi"}]}])
    );
    let none = translated(json!([{"role": "user", "content": "hi"}]));
    assert!(none.get("system").is_none(), "{none}");
}

#[test]
fn s16_15_assistant_text_and_tool_calls_become_tool_use() {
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
        body["messages"][1],
        json!({"role": "assistant", "content": [
            {"type": "text", "text": "Let me look."},
            {"type": "tool_use", "id": "call_1", "name": "find", "input": {"q": "x", "n": 2}},
            {"type": "tool_use", "id": "call_2", "name": "broken", "input": {}},
            {"type": "tool_use", "id": "call_3", "name": "bare", "input": {}},
        ]})
    );
}

#[test]
fn s16_15_an_empty_assistant_string_is_dropped() {
    let body = translated(json!([
        {"role": "user", "content": "go"},
        {"role": "assistant", "content": "", "tool_calls": [
            {"id": "c", "type": "function", "function": {"name": "f", "arguments": "{}"}},
        ]},
    ]));
    assert_eq!(
        body["messages"][1]["content"],
        json!([{"type": "tool_use", "id": "c", "name": "f", "input": {}}])
    );
}

/// The owner's answer of 2026-11-26 (decision 477, SPEC-QUESTIONS.md row
/// 44): a user's empty message is left out, as an assistant's is, since
/// Anthropic refuses an empty text block.
#[test]
fn s16_15_a_users_empty_message_is_left_out() {
    let body = translated(json!([
        {"role": "user", "content": ""},
        {"role": "user", "content": "hi"},
        {"role": "assistant", "content": "hello"},
        {"role": "user", "content": ""},
    ]));
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "hi"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "hello"}]},
        ])
    );
}

#[test]
fn s16_15_tool_turns_become_tool_results_in_a_user_message() {
    let body = translated(json!([
        {"role": "user", "content": "go"},
        {"role": "assistant", "tool_calls": [
            {"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}},
            {"id": "b", "type": "function", "function": {"name": "g", "arguments": "{}"}},
        ]},
        {"role": "tool", "tool_call_id": "a", "content": "sunny"},
        {"role": "tool", "tool_call_id": "b", "content": [
            {"type": "text", "text": "one"},
            {"type": "image_url", "image_url": {"url": "https://x/y.png"}},
            {"type": "text", "text": "two"},
        ]},
        {"role": "user", "content": "thanks"},
    ]));
    assert_eq!(
        body["messages"][2],
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "a", "content": "sunny"},
            {"type": "tool_result", "tool_use_id": "b", "content": "one\ntwo"},
            {"type": "text", "text": "thanks"},
        ]})
    );
    assert_eq!(body["messages"].as_array().map(Vec::len), Some(3));
}

#[test]
fn s16_15_any_other_role_is_a_user_message() {
    let body = translated(json!([
        {"role": "user", "content": "one"},
        {"role": "narrator", "content": [{"type": "text", "text": "two"}]},
    ]));
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": [
            {"type": "text", "text": "one"},
            {"type": "text", "text": "two"},
        ]}])
    );
}

#[test]
fn s16_15_pictures_become_image_blocks() {
    let body = translated(json!([{"role": "user", "content": [
        {"type": "text", "text": "look"},
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0K"}},
        {"type": "image_url", "image_url": {"url": "data:image/png,rawbytes"}},
        {"type": "image_url", "image_url": {"url": "https://example.com/cat.jpg", "detail": "high"}},
        {"type": "image_url", "image_url": "https://example.com/dog.webp"},
    ]}]));
    assert_eq!(
        body["messages"][0]["content"],
        json!([
            {"type": "text", "text": "look"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0K"}},
            {"type": "image", "source": {"type": "url", "url": "https://example.com/cat.jpg"}},
            {"type": "image", "source": {"type": "url", "url": "https://example.com/dog.webp"}},
        ])
    );
}

#[test]
fn s16_15_other_known_parts_are_dropped() {
    let body = translated(json!([{"role": "user", "content": [
        {"type": "video_url", "video_url": {"url": "https://x/v.mp4"}},
        {"type": "input_audio", "input_audio": {"data": "AAAA", "format": "wav"}},
        {"type": "input_document", "input_document": {}},
        {"type": "reasoning", "text": "hmm"},
        {"type": "image_generation_call"},
        {"type": "compaction"},
        {"type": "text", "text": "kept"},
    ]}]));
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": [{"type": "text", "text": "kept"}]}])
    );
}

#[test]
fn s16_15_messages_without_blocks_are_skipped_and_neighbours_merge() {
    let body = translated(json!([
        {"role": "user", "content": "a"},
        {"role": "assistant", "content": ""},
        {"role": "user", "content": [{"type": "input_audio", "input_audio": {}}]},
        {"role": "user", "content": "b"},
        {"role": "assistant", "content": "c"},
        {"role": "assistant", "content": [{"type": "text", "text": "d"}]},
        {"role": "system", "content": "s"},
        {"role": "assistant", "content": "e"},
    ]));
    assert_eq!(
        body["messages"],
        json!([
            {"role": "user", "content": [
                {"type": "text", "text": "a"},
                {"type": "text", "text": "b"},
            ]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "c"},
                {"type": "text", "text": "d"},
                {"type": "text", "text": "e"},
            ]},
        ])
    );
    assert_eq!(body["system"], json!("s"));
}

#[test]
fn kv_cache_leaves_below_threshold_and_whitespace_requests_unchanged() {
    let sub_threshold = "a".repeat(4_095);
    let body = translated(json!([
        {"role": "system", "content": sub_threshold.clone()},
        {"role": "user", "content": sub_threshold.clone()},
        {"role": "assistant", "content": "ack"},
        {"role": "user", "content": "next"},
    ]));
    // 4_095 + 3 = 4_098 across two turns would exceed 4_096, so check 4_090 + 3 = 4_093 too.
    assert_eq!(body["system"], json!(sub_threshold));

    let short_doc = "b".repeat(4_090);
    let short_history = translated(json!([
        {"role": "user", "content": short_doc.clone()},
        {"role": "assistant", "content": "ok"},
        {"role": "user", "content": "next"},
    ]));
    assert_eq!(
        short_history["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": short_doc}]},
            {"role": "assistant", "content": [{"type": "text", "text": "ok"}]},
            {"role": "user", "content": [{"type": "text", "text": "next"}]},
        ])
    );

    let blank_system = " ".repeat(4_096);
    let blank = translated(json!([
        {"role": "system", "content": blank_system.clone()},
        {"role": "user", "content": "hi"},
    ]));
    assert_eq!(blank["system"], json!(blank_system));
}

#[test]
fn kv_cache_stamps_ephemeral_on_large_system_and_multi_turn_history() {
    let large_system = "s".repeat(4_096);
    let single = translated(json!([
        {"role": "system", "content": large_system.clone()},
        {"role": "user", "content": "hi"},
    ]));
    assert_eq!(
        single["system"],
        json!([{
            "type": "text",
            "text": large_system,
            "cache_control": {"type": "ephemeral"},
        }])
    );
    assert_eq!(
        single["messages"],
        json!([{"role": "user", "content": [{"type": "text", "text": "hi"}]}])
    );

    let large_doc = "d".repeat(4_096);
    let multi = translated(json!([
        {"role": "user", "content": large_doc.clone()},
        {"role": "assistant", "content": "acknowledged"},
        {"role": "user", "content": "follow up"},
    ]));
    assert_eq!(
        multi["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": large_doc.clone()}]},
            {"role": "assistant", "content": [{
                "type": "text",
                "text": "acknowledged",
                "cache_control": {"type": "ephemeral"},
            }]},
            {"role": "user", "content": [{"type": "text", "text": "follow up"}]},
        ])
    );

    // Multi-step tool loop: messages[len - 2] ends on a tool_use block.
    let tool_loop = translated(json!([
        {"role": "user", "content": "inspect"},
        {"role": "assistant", "content": "", "tool_calls": [
            {"id": "t1", "type": "function", "function": {"name": "read", "arguments": "{}"}},
        ]},
        {"role": "tool", "tool_call_id": "t1", "content": large_doc.clone()},
        {"role": "assistant", "content": "", "tool_calls": [
            {"id": "t2", "type": "function", "function": {"name": "grep", "arguments": "{\"q\":\"fn\"}"}},
        ]},
        {"role": "tool", "tool_call_id": "t2", "content": "hit line 10"},
    ]));
    assert_eq!(
        tool_loop["messages"][3],
        json!({
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "t2",
                "name": "grep",
                "input": {"q": "fn"},
                "cache_control": {"type": "ephemeral"},
            }],
        })
    );
    assert!(
        tool_loop["messages"][4]["content"][0]
            .get("cache_control")
            .is_none()
    );

    // Consecutive user turns with a large leading document checkpoint the leading block.
    let merged_users = translated(json!([
        {"role": "user", "content": large_doc.clone()},
        {"role": "user", "content": "question one"},
    ]));
    assert_eq!(
        merged_users["messages"],
        json!([{
            "role": "user",
            "content": [
                {
                    "type": "text",
                    "text": large_doc,
                    "cache_control": {"type": "ephemeral"},
                },
                {"type": "text", "text": "question one"},
            ],
        }])
    );
}
