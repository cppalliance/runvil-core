//! Tests for the streaming accumulator and the SSE data-line scanner.

use runvil_types::{CompletionResult, Delta, ErrorCode, ErrorFact};
use serde_json::Value;

use super::*;
use crate::transport::tests::content_chunk;

#[path = "stream-tests-metrics.rs"]
mod metrics;
#[path = "read-tests.rs"]
mod read;

fn no_delta(_: Delta) {}

/// Feeds every `data:` payload into a fresh accumulator and returns it.
fn accumulate(payloads: &[Value]) -> StreamAccumulator {
    let mut accumulator = StreamAccumulator::new();
    for payload in payloads {
        accumulator
            .apply(&payload.to_string(), &no_delta)
            .expect("fixture payloads are well-formed");
    }
    accumulator
}

#[test]
fn scanner_splits_data_lines_and_skips_noise() {
    let mut scanner = SseScanner::new();
    scanner.extend(b": comment\nevent: message\ndata: {\"a\":1}\r\n\ndata: [DO");
    assert_eq!(scanner.next_data().as_deref(), Some("{\"a\":1}"));
    assert_eq!(scanner.next_data(), None, "partial line stays buffered");
    scanner.extend(b"NE]\n");
    assert_eq!(scanner.next_data().as_deref(), Some("[DONE]"));
}

#[test]
fn a_data_line_read_one_byte_at_a_time_is_returned_whole_once_its_newline_arrives() {
    let stream = b"data: {\"a\":1}\r\n: keep-alive\ndata: [DONE]\n";
    let newlines: Vec<usize> = (0..stream.len())
        .filter(|index| stream[*index] == b'\n')
        .collect();
    let mut scanner = SseScanner::new();
    let mut returned = Vec::new();
    for (index, byte) in stream.iter().enumerate() {
        scanner.extend(std::slice::from_ref(byte));
        while let Some(data) = scanner.next_data() {
            returned.push((index, data));
        }
    }
    assert_eq!(
        returned,
        [
            (newlines[0], "{\"a\":1}".to_owned()),
            (newlines[2], "[DONE]".to_owned()),
        ]
    );
}

#[test]
fn a_chunk_with_a_null_error_parses_as_an_ordinary_chunk() {
    let mut accumulator = StreamAccumulator::new();
    let chunk = serde_json::json!({
        "error": null,
        "choices": [{ "index": 0, "delta": { "content": "hi" } }]
    });
    let applied = accumulator
        .apply(&chunk.to_string(), &no_delta)
        .expect("a null error is not an error envelope");
    assert_eq!(applied, Applied::Chunk { delta: true });
    assert_eq!(
        accumulator
            .into_body()
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str),
        Some("hi")
    );
}

#[test]
fn streamed_accumulation_matches_the_buffered_fixture_byte_for_byte() {
    let usage =
        serde_json::json!({ "completion_tokens": 3, "prompt_tokens": 7, "total_tokens": 10 });
    let timings = serde_json::json!({
        "prompt_n": 7, "prompt_ms": 12.5, "prompt_per_second": 560.0,
        "predicted_n": 3, "predicted_ms": 30.5, "predicted_per_second": 98.5
    });
    let accumulator = accumulate(&[
        content_chunk("Hel"),
        content_chunk("lo \u{1F980}"),
        content_chunk("!"),
        serde_json::json!({
            "model": "qwen3-30b",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        }),
        serde_json::json!({
            "model": "qwen3-30b",
            "choices": [],
            "usage": usage,
            "timings": timings
        }),
    ]);
    let body = accumulator.into_body();
    assert_eq!(
        body.pointer("/choices/0/message/content")
            .and_then(Value::as_str),
        Some("Hello \u{1F980}!"),
        "fragments concatenate byte-for-byte"
    );
    assert_eq!(
        body.pointer("/choices/0/finish_reason")
            .and_then(Value::as_str),
        Some("stop")
    );
    assert_eq!(body.get("model").and_then(Value::as_str), Some("qwen3-30b"));
    assert_eq!(body.get("usage"), Some(&usage), "usage kept verbatim");
    assert_eq!(body.get("timings"), Some(&timings), "timings kept verbatim");
}

#[test]
fn finish_normalizes_the_turn_and_returns_the_metadata() {
    let accumulator = accumulate(&[
        content_chunk("Hel"),
        content_chunk("lo!"),
        serde_json::json!({
            "model": "qwen3-30b",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        }),
        serde_json::json!({
            "model": "qwen3-30b",
            "choices": [],
            "usage": { "completion_tokens": 3, "prompt_tokens": 7, "total_tokens": 10 }
        }),
    ]);
    let request = serde_json::json!({ "model": "m" });
    let completion = accumulator
        .finish(request.clone(), None)
        .expect("a streamed text turn finishes");
    match completion.result() {
        CompletionResult::Text(text) => assert_eq!(text, "Hello!"),
        other @ CompletionResult::ToolCalls(_) => panic!("expected text, got {other:?}"),
    }
    assert_eq!(completion.finish_reason(), Some("stop"));
    assert_eq!(
        completion.model(),
        "m",
        "the label is the requested model, not the body's"
    );
    let metrics = completion.metrics().expect("usage was reported");
    assert_eq!(
        metrics.usage.as_ref().map(|usage| usage.total_tokens),
        Some(10)
    );
    assert!(metrics.client.is_none());
    assert_eq!(completion.raw().expect("raw exchange").request(), &request);
}

#[test]
fn finish_fails_a_tool_call_batch_truncated_by_length_or_content_filter() {
    for reason in ["length", "content_filter"] {
        let accumulator = accumulate(&[
            serde_json::json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [{
                "index": 0, "id": "c1", "type": "function",
                "function": { "name": "t", "arguments": "{\"whole\":true}" }
            }] } }] }),
            serde_json::json!({
                "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }]
            }),
        ]);
        let error = accumulator
            .finish(Value::Null, None)
            .expect_err("a truncated tool-call batch must fail");
        assert_eq!(
            error.code,
            ErrorCode::MalformedResponse,
            "finish_reason {reason:?}"
        );
        assert!(
            error.to_string().contains("truncated"),
            "the error's message names the truncation: {error:?}"
        );
        assert_eq!(error.message, error.prose);
    }
}

#[test]
fn finish_fails_a_tool_call_batch_sharing_an_id_as_a_retryable_malformed_reply() {
    let error = accumulate(&[
        serde_json::json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [
            { "index": 0, "id": "provider_secret_call_99", "type": "function",
              "function": { "name": "a", "arguments": "{}" } },
            { "index": 1, "id": "provider_secret_call_99", "type": "function",
              "function": { "name": "b", "arguments": "{}" } }
        ] } }] }),
        serde_json::json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        }),
    ])
    .finish(Value::Null, None)
    .expect_err("two calls sharing an id must fail");
    assert_eq!(error.code, ErrorCode::MalformedResponse);
    assert!(!error.prose.contains("provider_secret_call_99"));
    assert!(!error.message.contains("provider_secret_call_99"));
}

#[test]
fn finish_returns_truncated_text_with_its_finish_reason() {
    let completion = accumulate(&[
        content_chunk("partial answ"),
        serde_json::json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "length" }]
        }),
    ])
    .finish(Value::Null, None)
    .expect("truncated text is still a product");
    match completion.result() {
        CompletionResult::Text(text) => assert_eq!(text, "partial answ"),
        other @ CompletionResult::ToolCalls(_) => panic!("expected text, got {other:?}"),
    }
    assert_eq!(completion.finish_reason(), Some("length"));
}

#[test]
fn finish_hard_fails_on_an_empty_model_reply() {
    let error = accumulate(&[
        serde_json::json!({ "choices": [{ "index": 0,
            "delta": { "reasoning_content": "ignored" } }] }),
        serde_json::json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] }),
    ])
    .finish(Value::Null, None)
    .expect_err("empty product must fail");
    assert_eq!(error.code, ErrorCode::EmptyReply);
    assert_eq!(
        error.facts.get(&ErrorFact::FinishReason),
        Some(&Value::from("stop")),
        "the finish_reason must survive the conversion into the error"
    );
    assert_eq!(
        error.to_string(),
        "the model replied with no text and no tool calls: \
reasoning content was present but ignored",
        "the ignored-reasoning note extends the message"
    );
    assert_eq!(error.message, error.prose);
}

#[test]
fn tool_call_fragments_buffer_across_chunks_by_index() {
    let accumulator = accumulate(&[
        serde_json::json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [
            { "index": 0, "id": "call_a", "type": "function",
              "function": { "name": "search", "arguments": "{\"qu" } }
        ] } }] }),
        serde_json::json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [
            { "index": 1, "id": "call_b", "type": "function",
              "function": { "name": "fetch", "arguments": "{\"url\":\"x\"}" } }
        ] } }] }),
        serde_json::json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [
            { "index": 0, "function": { "arguments": "ery\":\"a\"}" } }
        ] } }] }),
        serde_json::json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        }),
    ]);
    assert!(!accumulator.tool_calls.is_empty());
    let body = accumulator.into_body();
    let calls = body
        .pointer("/choices/0/message/tool_calls")
        .and_then(Value::as_array)
        .expect("tool calls reassembled");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["id"], "call_a");
    assert_eq!(calls[0]["function"]["arguments"], "{\"query\":\"a\"}");
    assert_eq!(calls[1]["id"], "call_b");
    assert_eq!(calls[1]["function"]["name"], "fetch");
}

#[test]
fn tool_call_thought_signature_survives_stream_finish() {
    let completion = accumulate(&[
        serde_json::json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [
            { "index": 0, "id": "call_0", "type": "function",
              "function": { "name": "search", "arguments": "{\"q\":\"x\"}" },
              "thought_signature": "c2lnXzA=" },
            { "index": 1, "id": "call_1", "type": "function",
              "function": { "name": "fetch", "arguments": "{}" },
              "extra_content": { "google": { "thought_signature": "c2lnXzE=" } } },
            { "index": 2, "id": "call_2", "type": "function",
              "function": { "name": "noop", "arguments": "{}" } }
        ] } }] }),
        serde_json::json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        }),
    ])
    .finish(serde_json::json!({ "model": "gemini-2.5-pro" }), None)
    .expect("stream finishes");

    let CompletionResult::ToolCalls(calls) = completion.result() else {
        panic!("expected tool calls");
    };
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].thought_signature(), Some("c2lnXzA="));
    assert_eq!(calls[1].thought_signature(), Some("c2lnXzE="));
    assert_eq!(calls[2].thought_signature(), None);
}

#[test]
fn reasoning_and_text_deltas_reach_the_callback_separated_in_order() {
    let seen = std::sync::Mutex::new(Vec::new());
    let mut accumulator = StreamAccumulator::new();
    let record = |delta: Delta| seen.lock().expect("delta log").push(delta);
    for payload in [
        serde_json::json!({ "choices": [{ "index": 0,
            "delta": { "reasoning_content": "think" } }] }),
        serde_json::json!({ "choices": [{ "index": 0, "delta": { "content": "ans" } }] }),
        serde_json::json!({ "choices": [{ "index": 0, "delta": { "content": "wer" } }] }),
    ] {
        accumulator
            .apply(&payload.to_string(), &record)
            .expect("well-formed");
    }
    assert_eq!(
        *seen.lock().expect("delta log"),
        vec![
            Delta::Reasoning("think".to_owned()),
            Delta::Text("ans".to_owned()),
            Delta::Text("wer".to_owned()),
        ]
    );
    let body = accumulator.into_body();
    assert_eq!(
        body.pointer("/choices/0/message/reasoning_content")
            .and_then(Value::as_str),
        Some("think"),
        "reasoning stays a side channel on the reassembled message"
    );
    assert_eq!(
        body.pointer("/choices/0/message/content")
            .and_then(Value::as_str),
        Some("answer")
    );
}

#[test]
fn empty_choices_usage_chunk_is_metadata_not_a_turn() {
    let mut accumulator = StreamAccumulator::new();
    let applied = accumulator
        .apply(
            &serde_json::json!({ "choices": [], "usage": { "prompt_tokens": 1,
                "completion_tokens": 2, "total_tokens": 3 } })
            .to_string(),
            &no_delta,
        )
        .expect("summary chunk is well-formed");
    assert_eq!(applied, Applied::Chunk { delta: false });
    let body = accumulator.into_body();
    assert_eq!(
        body.pointer("/usage/total_tokens").and_then(Value::as_u64),
        Some(3)
    );
}

#[test]
fn error_envelope_fails_the_stream_with_the_escaped_message_in_its_message_only() {
    let mut accumulator = StreamAccumulator::new();
    let error = accumulator
        .apply(
            &serde_json::json!({ "error": { "message": "upstream\ndied", "code": "x" } })
                .to_string(),
            &no_delta,
        )
        .expect_err("an error envelope must fail the stream");
    assert_eq!(error.code, ErrorCode::Transport);
    assert_eq!(error.prose, "the connection to the model backend failed");
    assert_eq!(
        error.message,
        "the connection to the model backend failed: upstream\\ndied"
    );
}

#[test]
fn error_envelope_naming_a_context_limit_is_a_context_overflow() {
    let mut accumulator = StreamAccumulator::new();
    let error = accumulator
        .apply(
            &serde_json::json!({ "error": {
                "message": "This model's maximum context length is 4096 tokens, \
                            however you requested 5000 tokens",
                "type": "invalid_request_error"
            } })
            .to_string(),
            &no_delta,
        )
        .expect_err("an error envelope must fail the stream");
    assert_eq!(error.code, ErrorCode::ContextOverflow);
    assert_eq!(
        (
            error.facts.get(&ErrorFact::Count),
            error.facts.get(&ErrorFact::Limit),
        ),
        (Some(&Value::from(5000_u32)), Some(&Value::from(4096_u32)),)
    );
}

const MALFORMED_CHUNKS: &[(&str, &str)] = &[
    ("not json", "undecodable payload"),
    ("{\"choices\":{}}", "non-array choices"),
    (
        "{\"choices\":[{\"index\":0,\"delta\":{\"content\":7}}]}",
        "non-string content",
    ),
    (
        "{\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"id\":\"x\"}]}}]}",
        "fragment without index",
    ),
    (
        "{\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"t\",\"arguments\":123}}]}}]}",
        "non-string tool-call arguments",
    ),
    (
        "{\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"thought_signature\":7,\"function\":{\"name\":\"t\",\"arguments\":\"{}\"}}]}}]}",
        "non-string thought_signature",
    ),
];

#[test]
fn malformed_chunks_are_rejected_not_skipped() {
    for &(payload, label) in MALFORMED_CHUNKS {
        let mut accumulator = StreamAccumulator::new();
        let error = accumulator.apply(payload, &no_delta).expect_err(label);
        assert_eq!(
            error.code,
            ErrorCode::MalformedResponse,
            "{label}: {error:?}"
        );
        assert!(
            error
                .prose
                .starts_with("the model backend sent a reply that could not be understood: "),
            "{label}: the prose extends the fixed phrase: {error:?}"
        );
    }
}

#[test]
fn a_malformed_chunk_keeps_the_decode_error_in_its_message_only() {
    let decode = serde_json::from_str::<Value>("{ not json")
        .expect_err("the payload is not JSON")
        .to_string();
    let mut accumulator = StreamAccumulator::new();
    let error = accumulator
        .apply("{ not json", &no_delta)
        .expect_err("undecodable chunk must fail");
    assert!(
        error.message.contains(&decode),
        "the message holds the JSON decode error: {error:?}"
    );
    assert!(!error.prose.contains(&decode), "{error:?}");
}

#[test]
fn non_first_choices_are_ignored_like_the_buffered_parser() {
    let accumulator = accumulate(&[
        content_chunk("kept"),
        serde_json::json!({ "choices": [{ "index": 1,
            "delta": { "content": "dropped" } }] }),
    ]);
    let body = accumulator.into_body();
    assert_eq!(
        body.pointer("/choices/0/message/content")
            .and_then(Value::as_str),
        Some("kept")
    );
}

#[test]
fn no_content_at_all_reassembles_null_content() {
    let accumulator = accumulate(&[serde_json::json!({
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
    })]);
    let body = accumulator.into_body();
    assert_eq!(
        body.pointer("/choices/0/message/content"),
        Some(&Value::Null),
        "a stream with no content fragments yields a null content"
    );
}
