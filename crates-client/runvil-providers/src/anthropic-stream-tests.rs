use super::AnthropicStream as Translator;
use crate::sse::SseEvent;
use crate::translate::{TEST_CREATED as CREATED, read_sse_events as read};
use serde_json::Value;
use serde_json::json;

/// An event named `name` (when given) with `data` as its data.
fn event(name: Option<&str>, data: &Value) -> SseEvent {
    SseEvent {
        name: name.map(str::to_owned),
        data: Some(data.to_string()),
    }
}

/// An event with its name and its data's `type` both `kind`.
fn named(kind: &str, mut data: Value) -> SseEvent {
    data["type"] = json!(kind);
    event(Some(kind), &data)
}

/// Runs `events` then the stream's end through a new translator.
fn translate(events: &[SseEvent], usage: bool) -> Vec<Value> {
    let mut translator = Translator::new("public/claude", CREATED, usage);
    let mut out = Vec::new();
    for one in events {
        out.extend(translator.event(one));
    }
    out.extend(translator.end());
    read(&out)
}

fn chunk(id: &str, delta: Value, finish: Value) -> Value {
    let mut chunk = json!({
        "id": id, "object": "chat.completion.chunk", "created": CREATED,
        "model": "public/claude",
        "choices": [{"index": 0}],
    });
    chunk["choices"][0]["delta"] = delta;
    chunk["choices"][0]["finish_reason"] = finish;
    chunk
}

fn start(id: &str, input: u64) -> SseEvent {
    named(
        "message_start",
        json!({"message": {"id": id, "type": "message", "role": "assistant",
            "content": [], "usage": {"input_tokens": input, "output_tokens": 1}}}),
    )
}

fn delta(index: u64, delta: Value) -> SseEvent {
    let mut data = json!({"index": index});
    data["delta"] = delta;
    named("content_block_delta", data)
}

fn block(index: u64, block: Value) -> SseEvent {
    let mut data = json!({"index": index});
    data["content_block"] = block;
    named("content_block_start", data)
}

fn stop(index: u64) -> SseEvent {
    named("content_block_stop", json!({"index": index}))
}

fn message_delta(stop_reason: &str, output: u64) -> SseEvent {
    named(
        "message_delta",
        json!({"delta": {"stop_reason": stop_reason, "stop_sequence": null},
            "usage": {"output_tokens": output}}),
    )
}

#[test]
fn s16_17_every_row_of_the_table() {
    let events = [
        start("msg_9", 25),
        named("ping", json!({})),
        block(0, json!({"type": "thinking", "thinking": ""})),
        delta(
            0,
            json!({"type": "thinking_delta", "thinking": "Let me think."}),
        ),
        delta(0, json!({"type": "signature_delta", "signature": "sig"})),
        stop(0),
        block(1, json!({"type": "text", "text": ""})),
        delta(1, json!({"type": "text_delta", "text": "Looking "})),
        delta(1, json!({"type": "text_delta", "text": "it up."})),
        stop(1),
        block(
            2,
            json!({"type": "tool_use", "id": "toolu_a", "name": "find", "input": {}}),
        ),
        delta(
            2,
            json!({"type": "input_json_delta", "partial_json": "{\"q\":"}),
        ),
        block(
            3,
            json!({"type": "tool_use", "id": "toolu_b", "name": "time", "input": {}}),
        ),
        delta(3, json!({"type": "input_json_delta", "partial_json": "{}"})),
        delta(
            2,
            json!({"type": "input_json_delta", "partial_json": "\"x\"}"}),
        ),
        stop(2),
        stop(3),
        message_delta("tool_use", 40),
        named("message_stop", json!({})),
    ];
    let id = "msg_9";
    let none = Value::Null;
    assert_eq!(
        translate(&events, true),
        vec![
            chunk(
                id,
                json!({"role": "assistant", "content": ""}),
                none.clone()
            ),
            chunk(
                id,
                json!({"reasoning_content": "Let me think."}),
                none.clone()
            ),
            chunk(id, json!({"content": "Looking "}), none.clone()),
            chunk(id, json!({"content": "it up."}), none.clone()),
            chunk(
                id,
                json!({"tool_calls": [{"index": 0, "id": "toolu_a", "type": "function",
                "function": {"name": "find", "arguments": ""}}]}),
                none.clone()
            ),
            chunk(
                id,
                json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"q\":"}}]}),
                none.clone()
            ),
            chunk(
                id,
                json!({"tool_calls": [{"index": 1, "id": "toolu_b", "type": "function",
                "function": {"name": "time", "arguments": ""}}]}),
                none.clone()
            ),
            chunk(
                id,
                json!({"tool_calls": [{"index": 1, "function": {"arguments": "{}"}}]}),
                none.clone()
            ),
            chunk(
                id,
                json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"x\"}"}}]}),
                none.clone()
            ),
            chunk(id, json!({}), json!("tool_calls")),
            json!({"id": id, "object": "chat.completion.chunk", "created": CREATED,
                "model": "public/claude", "choices": [],
                "usage": {"prompt_tokens": 25, "completion_tokens": 40, "total_tokens": 65}}),
            json!("[DONE]"),
        ]
    );
}

#[test]
fn s16_17_the_id_is_a_placeholder_until_message_start() {
    let events = [
        delta(0, json!({"type": "text_delta", "text": "early"})),
        start("msg_late", 1),
        delta(0, json!({"type": "text_delta", "text": "later"})),
    ];
    let out = translate(&events, false);
    assert_eq!(out[0]["id"], json!("chatcmpl-anthropic"));
    assert_eq!(out[1]["id"], json!("msg_late"));
    assert_eq!(out[2]["id"], json!("msg_late"));
}

#[test]
fn s16_17_an_events_kind_is_its_name_else_its_datas_type() {
    let by_type = event(
        None,
        &json!({"type": "content_block_delta", "index": 0,
        "delta": {"type": "text_delta", "text": "a"}}),
    );
    let by_name = event(
        Some("content_block_delta"),
        &json!({"type": "ping", "index": 0,
        "delta": {"type": "text_delta", "text": "b"}}),
    );
    let out = translate(&[by_type, by_name], false);
    assert_eq!(out[0]["choices"][0]["delta"], json!({"content": "a"}));
    assert_eq!(out[1]["choices"][0]["delta"], json!({"content": "b"}));
}

#[test]
fn s16_17_an_unknown_blocks_arguments_go_to_tool_index_0() {
    let events = [
        block(
            0,
            json!({"type": "tool_use", "id": "t0", "name": "a", "input": {}}),
        ),
        block(
            5,
            json!({"type": "tool_use", "id": "t1", "name": "b", "input": {}}),
        ),
        delta(7, json!({"type": "input_json_delta", "partial_json": "{}"})),
        delta(5, json!({"type": "input_json_delta", "partial_json": "[]"})),
    ];
    let out = translate(&events, false);
    assert_eq!(
        out[2]["choices"][0]["delta"]["tool_calls"][0]["index"],
        json!(0)
    );
    assert_eq!(
        out[3]["choices"][0]["delta"]["tool_calls"][0]["index"],
        json!(1)
    );
}

#[test]
fn s16_17_the_ending_comes_once_at_the_streams_end_without_message_stop() {
    let events = [
        start("m", 3),
        delta(0, json!({"type": "text_delta", "text": "cut"})),
        message_delta("max_tokens", 9),
    ];
    let mut translator = Translator::new("public/claude", CREATED, false);
    let mut out = Vec::new();
    for one in &events {
        out.extend(translator.event(one));
    }
    assert!(!translator.finished());
    out.extend(translator.end());
    assert!(translator.finished());
    assert!(translator.end().is_empty());
    let out = read(&out);
    assert_eq!(out.len(), 4);
    assert_eq!(out[2], chunk("m", json!({}), json!("length")));
    assert_eq!(out[3], json!("[DONE]"));
}

#[test]
fn s16_17_nothing_follows_message_stop_and_the_reason_defaults_to_stop() {
    let mut translator = Translator::new("public/claude", CREATED, false);
    let mut out = translator.event(&named("message_stop", json!({})));
    assert!(translator.finished());
    out.extend(translator.event(&delta(0, json!({"type": "text_delta", "text": "late"}))));
    out.extend(translator.end());
    assert_eq!(
        read(&out),
        vec![
            chunk("chatcmpl-anthropic", json!({}), json!("stop")),
            json!("[DONE]")
        ]
    );
}

#[test]
fn s16_17_the_usage_chunk_only_when_asked() {
    let events = [
        start("m", 2),
        message_delta("end_turn", 5),
        named("message_stop", json!({})),
    ];
    let out = translate(&events, false);
    assert_eq!(out.len(), 3);
    assert!(out.iter().all(|one| one.get("usage").is_none()));
    let out = translate(&events, true);
    assert_eq!(out.len(), 4);
    assert_eq!(
        out[2]["usage"],
        json!({"prompt_tokens": 2, "completion_tokens": 5, "total_tokens": 7})
    );
    assert_eq!(out[2]["choices"], json!([]));
    let out = translate(&[named("message_stop", json!({}))], true);
    assert_eq!(
        out[1]["usage"],
        json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0})
    );

    let cached_events = [
        named(
            "message_start",
            json!({
                "message": {
                    "id": "m_cache",
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "usage": {
                        "input_tokens": 15,
                        "cache_creation_input_tokens": 85,
                        "cache_read_input_tokens": 1900,
                        "output_tokens": 1,
                    }
                }
            }),
        ),
        message_delta("end_turn", 24),
        named("message_stop", json!({})),
    ];
    let out = translate(&cached_events, true);
    assert_eq!(
        out[2]["usage"],
        json!({
            "prompt_tokens": 2000,
            "completion_tokens": 24,
            "total_tokens": 2024,
            "prompt_tokens_details": {"cached_tokens": 1900},
        })
    );
}

#[test]
fn s16_17_other_events_and_unreadable_data_send_nothing() {
    let events = [
        named("ping", json!({})),
        stop(0),
        delta(0, json!({"type": "citations_delta", "citation": {}})),
        named("something_new", json!({})),
        SseEvent {
            name: Some("content_block_delta".to_owned()),
            data: Some("not json".to_owned()),
        },
        SseEvent {
            name: None,
            data: Some("not json".to_owned()),
        },
    ];
    let mut translator = Translator::new("public/claude", CREATED, false);
    for one in &events {
        assert!(translator.event(one).is_empty(), "{one:?}");
    }
}

#[test]
fn s16_22_an_error_event_is_one_contract_event_and_ends_the_stream() {
    let mut translator = Translator::new("public/claude", CREATED, true);
    let mut out = translator.event(&start("m", 1));
    out.extend(translator.event(&named(
        "error",
        json!({"error": {"type": "overloaded_error", "message": "Overloaded"}}),
    )));
    assert!(translator.finished());
    out.extend(translator.event(&delta(0, json!({"type": "text_delta", "text": "late"}))));
    out.extend(translator.event(&named("message_stop", json!({}))));
    out.extend(translator.end());
    assert_eq!(out.len(), 2);
    assert_eq!(
        out[1],
        "data: {\"error\":{\"code\":\"upstream_error\",\"message\":\"Overloaded\",\"type\":\"server_error\"}}\n\n"
    );
}

#[test]
fn s16_22_the_errors_type_and_code_follow_its_kind() {
    let error = |error: Value| {
        let mut translator = Translator::new("p", CREATED, false);
        let out = read(&translator.event(&named("error", json!({"error": error}))));
        assert_eq!(out.len(), 1);
        out[0]["error"].clone()
    };
    let kinds = |value: Value| {
        let got = error(value);
        (
            got["type"].as_str().unwrap().to_owned(),
            got["code"].as_str().unwrap().to_owned(),
        )
    };
    let pair = |kind: &str, code: &str| (kind.to_owned(), code.to_owned());
    let rate = pair("rate_limit_error", "upstream_rate_limited");
    let auth = pair("authentication_error", "upstream_client_error");
    let client = pair("invalid_request_error", "upstream_client_error");
    let server = pair("server_error", "upstream_error");
    assert_eq!(kinds(json!({"type": "rate_limit_error"})), rate);
    assert_eq!(kinds(json!({"type": "authentication_error"})), auth);
    assert_eq!(kinds(json!({"type": "permission_error"})), auth);
    for kind in [
        "invalid_request_error",
        "not_found_error",
        "request_too_large",
    ] {
        assert_eq!(kinds(json!({"type": kind})), client, "{kind}");
    }
    for kind in [
        "overloaded_error",
        "api_error",
        "billing_error",
        "timeout_error",
    ] {
        assert_eq!(kinds(json!({"type": kind})), server, "{kind}");
    }
    assert_eq!(kinds(json!({})), server);
    // A numeric code wins over the type.
    assert_eq!(kinds(json!({"type": "api_error", "code": 429})), rate);
    assert_eq!(kinds(json!({"type": "api_error", "code": 403})), auth);
    assert_eq!(
        kinds(json!({"type": "rate_limit_error", "code": 404})),
        client
    );
    assert_eq!(
        kinds(json!({"type": "rate_limit_error", "code": 503})),
        server
    );
    // The message: the provider's own, else `provider error`; only the
    // three fields.
    assert_eq!(
        error(
            json!({"type": "invalid_request_error", "message": "prompt is too long: 1 > 0", "extra": 1})
        ),
        json!({"message": "prompt is too long: 1 > 0", "type": "invalid_request_error",
            "code": "upstream_client_error"})
    );
    assert_eq!(
        error(json!({"type": "api_error"}))["message"],
        json!("provider error")
    );
    let mut translator = Translator::new("p", CREATED, false);
    let out = read(&translator.event(&event(Some("error"), &json!("garbled"))));
    assert_eq!(out[0]["error"]["message"], json!("provider error"));
    assert!(translator.finished());
}

#[test]
fn s16_17_an_empty_name_falls_back_to_the_datas_type() {
    let data = json!({"type": "content_block_delta", "index": 0,
        "delta": {"type": "text_delta", "text": "a"}});
    let out = translate(&[event(Some(""), &data)], false);
    assert_eq!(out[0]["choices"][0]["delta"], json!({"content": "a"}));
}

#[test]
fn anthropic_empty_text_and_thinking_deltas_are_filtered() {
    let events = [
        start("msg_e", 4),
        delta(0, json!({"type": "thinking_delta", "thinking": ""})),
        delta(0, json!({"type": "thinking_delta"})),
        delta(
            0,
            json!({"type": "thinking_delta", "thinking": "real thought"}),
        ),
        delta(1, json!({"type": "text_delta", "text": ""})),
        delta(1, json!({"type": "text_delta"})),
        delta(1, json!({"type": "text_delta", "text": "real text"})),
        named("message_stop", json!({})),
    ];
    let out = translate(&events, false);
    assert_eq!(
        out,
        vec![
            chunk(
                "msg_e",
                json!({"role": "assistant", "content": ""}),
                Value::Null
            ),
            chunk(
                "msg_e",
                json!({"reasoning_content": "real thought"}),
                Value::Null
            ),
            chunk("msg_e", json!({"content": "real text"}), Value::Null),
            chunk("msg_e", json!({}), json!("stop")),
            json!("[DONE]"),
        ]
    );
}
