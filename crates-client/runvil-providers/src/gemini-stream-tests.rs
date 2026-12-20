use super::GeminiStream as Translator;
use crate::sse::SseEvent;
use crate::translate::{TEST_CREATED as CREATED, read_sse_events as read};
use serde_json::Value;
use serde_json::json;

/// An event with `data` as its data.
fn event(data: &Value) -> SseEvent {
    SseEvent {
        name: None,
        data: Some(data.to_string()),
    }
}

/// An event whose first candidate has `parts`.
fn parts(parts: Value) -> SseEvent {
    let mut data = json!({"candidates": [{"content": {"role": "model"}}]});
    data["candidates"][0]["content"]["parts"] = parts;
    event(&data)
}

/// Every event through one translator, then the end.
fn translate(events: &[SseEvent], usage: bool) -> Vec<Value> {
    let mut translator = Translator::new("public/gemini", CREATED, usage);
    let mut out = Vec::new();
    for one in events {
        out.extend(translator.event(one));
    }
    out.extend(translator.end());
    read(&out)
}

/// The deltas and finish reasons of `chunks`, `[DONE]` as itself.
fn deltas(chunks: &[Value]) -> Vec<Value> {
    chunks
        .iter()
        .map(|chunk| match chunk.get("choices").and_then(|c| c.get(0)) {
            Some(choice) => json!([choice["delta"], choice["finish_reason"]]),
            None => chunk.clone(),
        })
        .collect()
}

#[test]
fn s16_20_every_step_in_order() {
    let out = translate(
        &[
            parts(json!([
                {"text": "Hmm ", "thought": true},
                {"text": "Hel"},
                {"text": "so.", "thought": true},
                {"text": "lo"},
            ])),
            parts(json!([
                {"functionCall": {"name": "find", "args": {"q": "x"}}},
                {"functionCall": {"name": "bare"}},
            ])),
            event(&json!({
                "candidates": [{
                    "content": {"parts": [
                        {"functionCall": {"name": "more", "args": {}}},
                    ]},
                    "finishReason": "STOP",
                }],
                "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 4},
            })),
        ],
        true,
    );
    let call = |index: u64, name: &str, arguments: &str| {
        json!({"tool_calls": [{"index": index, "id": format!("call_{index}"), "type": "function",
            "function": {"name": name, "arguments": arguments}}]})
    };
    assert_eq!(
        deltas(&out),
        [
            json!([{"role": "assistant", "content": ""}, null]),
            json!([{"reasoning_content": "Hmm so."}, null]),
            json!([{"content": "Hello"}, null]),
            json!([call(0, "find", "{\"q\":\"x\"}"), null]),
            json!([call(1, "bare", "{}"), null]),
            json!([call(2, "more", "{}"), null]),
            json!([{}, "tool_calls"]),
            json!({"id": "chatcmpl-gemini-1700000000", "object": "chat.completion.chunk",
                "created": CREATED, "model": "public/gemini", "choices": [],
                "usage": {"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7}}),
            json!("[DONE]"),
        ]
    );
    for chunk in &out[..7] {
        assert_eq!(chunk["id"], json!("chatcmpl-gemini-1700000000"));
        assert_eq!(chunk["object"], json!("chat.completion.chunk"));
        assert_eq!(chunk["created"], json!(CREATED));
        assert_eq!(chunk["model"], json!("public/gemini"));
        assert_eq!(chunk["choices"][0]["index"], json!(0));
    }
}

#[test]
fn s16_20_the_ending_comes_once_with_the_kept_reason_else_stop() {
    let finish = |reason: Value| {
        let mut translator = Translator::new("p", CREATED, false);
        translator.event(&event(&json!({"candidates": [{"finishReason": reason}]})));
        translator.event(&parts(json!([{"text": "late part, no reason"}])));
        let out = read(&translator.end());
        assert!(translator.finished());
        assert!(translator.end().is_empty());
        assert!(translator.event(&parts(json!([{"text": "x"}]))).is_empty());
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[1], json!("[DONE]"));
        out[0]["choices"][0]["finish_reason"].clone()
    };
    assert_eq!(finish(json!("MAX_TOKENS")), json!("length"));
    assert_eq!(finish(json!("SAFETY")), json!("content_filter"));
    assert_eq!(finish(Value::Null), json!("stop"));
    // A stream with no events at all still ends properly.
    assert_eq!(
        deltas(&translate(&[], true)),
        [json!([{}, "stop"]), json!("[DONE]")]
    );
}

#[test]
fn s16_20_the_usage_chunk_only_when_asked_and_seen_the_latest_counts() {
    let with = |prompt: u64| {
        event(&json!({"candidates": [], "usageMetadata": {"promptTokenCount": prompt}}))
    };
    let out = translate(&[with(1), with(2)], true);
    assert_eq!(
        out[out.len() - 2]["usage"],
        json!({"prompt_tokens": 2, "completion_tokens": 0, "total_tokens": 2})
    );
    assert_eq!(translate(&[with(1)], false).len(), 3);
    assert_eq!(translate(&[parts(json!([{"text": "a"}]))], true).len(), 4);
}

#[test]
fn invalid_json_data_surfaces_malformed_error_while_comment_or_ping_is_ignored() {
    // An event without `data:` (such as `event: ping`) is ignored.
    let ok = translate(
        &[
            SseEvent {
                name: Some("ping".to_owned()),
                data: None,
            },
            parts(json!([{"text": "a"}])),
        ],
        false,
    );
    assert_eq!(
        deltas(&ok),
        [
            json!([{"role": "assistant", "content": ""}, null]),
            json!([{"content": "a"}, null]),
            json!([{}, "stop"]),
            json!("[DONE]"),
        ]
    );

    // A `data:` frame that is not valid JSON emits a `malformed_response`
    // error event and terminates the stream.
    let mut translator = Translator::new("p", CREATED, true);
    let out = translator.event(&SseEvent {
        name: None,
        data: Some("not json".to_owned()),
    });
    assert!(translator.finished());
    assert!(translator.end().is_empty());
    let parsed = read(&out);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0]["error"]["code"], json!("malformed_response"));
}

#[test]
fn malformed_function_call_and_unexpected_tool_call_emit_stream_errors() {
    for reason in ["MALFORMED_FUNCTION_CALL", "UNEXPECTED_TOOL_CALL"] {
        let mut translator = Translator::new("p", CREATED, false);
        let mut out = translator.event(&parts(json!([{"text": "partial"}])));
        out.extend(translator.event(&event(&json!({
            "candidates": [{"finishReason": reason}]
        }))));
        assert!(translator.finished(), "{reason}");
        assert!(translator.end().is_empty(), "{reason}");
        let parsed = read(&out);
        let last = parsed.last().expect("error event");
        assert_eq!(last["error"]["code"], json!("malformed_response"));
        assert!(
            last["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains(reason),
            "{last}"
        );
    }
}

#[test]
fn tool_calls_preserve_max_tokens_and_content_filter_finish_reasons_and_thoughts_usage() {
    for (raw, expected) in [("MAX_TOKENS", "length"), ("SAFETY", "content_filter")] {
        let out = translate(
            &[
                parts(json!([{"functionCall": {"name": "find", "args": {"q": "x"}}}])),
                event(&json!({
                    "candidates": [{"finishReason": raw}],
                    "usageMetadata": {
                        "promptTokenCount": 10,
                        "candidatesTokenCount": 5,
                        "thoughtsTokenCount": 7,
                        "cachedContentTokenCount": 4,
                    },
                })),
            ],
            true,
        );
        assert_eq!(
            out[out.len() - 3]["choices"][0]["finish_reason"],
            json!(expected),
            "{raw}"
        );
        assert_eq!(
            out[out.len() - 2]["usage"],
            json!({
                "prompt_tokens": 10,
                "completion_tokens": 12,
                "total_tokens": 22,
                "prompt_tokens_details": {"cached_tokens": 4},
                "completion_tokens_details": {"reasoning_tokens": 7},
            })
        );
    }
}

#[test]
fn s16_22_an_error_object_is_one_contract_event_and_ends_the_stream() {
    let mut translator = Translator::new("p", CREATED, true);
    let mut out = translator.event(&parts(json!([{"text": "a"}])));
    out.extend(translator.event(&event(&json!({"error": {
        "code": 429, "message": "Quota exceeded.", "status": "RESOURCE_EXHAUSTED", "details": [],
    }}))));
    assert!(translator.finished());
    out.extend(translator.event(&parts(json!([{"text": "late"}]))));
    out.extend(translator.end());
    assert_eq!(out.len(), 3);
    assert_eq!(
        out[2],
        "data: {\"error\":{\"code\":\"upstream_rate_limited\",\"message\":\"Quota exceeded.\",\"type\":\"rate_limit_error\"}}\n\n"
    );
}

#[test]
fn s16_22_googles_names_count_when_the_error_has_no_number() {
    let error = |error: Value| {
        let mut translator = Translator::new("p", CREATED, false);
        let out = read(&translator.event(&event(&json!({"error": error}))));
        assert_eq!(out.len(), 1);
        out[0]["error"].clone()
    };
    let kinds = |status: &str| {
        let got = error(json!({"status": status, "message": "m"}));
        (got["type"].clone(), got["code"].clone())
    };
    let pair = |kind: &str, code: &str| (json!(kind), json!(code));
    let auth = pair("authentication_error", "upstream_client_error");
    let client = pair("invalid_request_error", "upstream_client_error");
    let server = pair("server_error", "upstream_error");
    assert_eq!(
        kinds("RESOURCE_EXHAUSTED"),
        pair("rate_limit_error", "upstream_rate_limited")
    );
    assert_eq!(kinds("UNAUTHENTICATED"), auth);
    assert_eq!(kinds("PERMISSION_DENIED"), auth);
    for status in [
        "INVALID_ARGUMENT",
        "NOT_FOUND",
        "FAILED_PRECONDITION",
        "OUT_OF_RANGE",
    ] {
        assert_eq!(kinds(status), client, "{status}");
    }
    for status in ["UNAVAILABLE", "INTERNAL", "DEADLINE_EXCEEDED"] {
        assert_eq!(kinds(status), server, "{status}");
    }
    // The number wins over the name; the message defaults.
    let got = error(json!({"code": 503, "status": "INVALID_ARGUMENT"}));
    assert_eq!(
        got,
        json!({"message": "provider error", "type": "server_error", "code": "upstream_error"})
    );
}

#[test]
fn stream_preserves_thought_signature_on_tool_call_deltas() {
    let out = translate(
        &[parts(json!([
            {"functionCall": {"name": "find", "args": {"q": "x"}}, "thoughtSignature": "c2lnXzA="},
            {"functionCall": {"name": "bare", "args": {}}},
        ]))],
        false,
    );
    assert_eq!(
        deltas(&out),
        [
            json!([{"role": "assistant", "content": ""}, null]),
            json!([{"tool_calls": [{
                "index": 0,
                "id": "call_0",
                "type": "function",
                "function": {"name": "find", "arguments": "{\"q\":\"x\"}"},
                "thought_signature": "c2lnXzA=",
            }]}, null]),
            json!([{"tool_calls": [{
                "index": 1,
                "id": "call_1",
                "type": "function",
                "function": {"name": "bare", "arguments": "{}"},
            }]}, null]),
            json!([{}, "tool_calls"]),
            json!("[DONE]"),
        ]
    );
}
