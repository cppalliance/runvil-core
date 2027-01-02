//! Tests for the streaming accumulator and the SSE data-line scanner.

use host_providers::{Dialect, encode_request};
use runvil_context::InferenceRequest;
use runvil_types::{
    BlockContent, ErrorCode, ErrorFact, InferenceOptions, InferenceStopReason, MessageBlock,
    ModelId, StreamDelta, ToolReply,
};
use serde_json::Value;

use super::*;

#[path = "stream-tests-metrics.rs"]
mod metrics;
#[path = "read-tests.rs"]
mod read;

fn no_delta(_: StreamEvent) {}

fn content_chunk(text: &str) -> Value {
    json!({
        "model": "qwen3-30b",
        "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": null }]
    })
}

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
    assert_eq!(scanner.next_data().unwrap().as_deref(), Some("{\"a\":1}"));
    assert_eq!(
        scanner.next_data().unwrap(),
        None,
        "partial line stays buffered"
    );
    scanner.extend(b"NE]\n");
    assert_eq!(scanner.next_data().unwrap().as_deref(), Some("[DONE]"));
    scanner.extend(b"data: {\"content\":\"\xff\"}\n");
    assert_eq!(
        scanner.next_data().unwrap_err().code,
        ErrorCode::MalformedResponse
    );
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
        while let Some(data) = scanner.next_data().expect("valid UTF-8") {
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
    let completion = accumulator
        .finish("m".into(), None)
        .expect("a streamed text turn finishes");
    assert_eq!(completion.visible_text(), "Hello!");
    assert!(completion.pending_calls().is_empty());
    assert_eq!(completion.stop_reason(), &InferenceStopReason::Stop);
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
    assert_eq!(completion.reported_model.as_deref(), Some("qwen3-30b"));
}

#[test]
fn finish_fails_a_tool_call_batch_truncated_by_length_or_content_filter() {
    let partial_batch = |reason: Option<&str>| {
        accumulate(&[
            serde_json::json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [
                {
                    "index": 0, "id": "c1", "type": "function",
                    "function": { "name": "first", "arguments": "{\"whole\":true}" }
                },
                {
                    "index": 1, "id": "c2", "type": "function",
                    "function": { "name": "second", "arguments": "{\"partial\":" }
                }
            ] } }] }),
            serde_json::json!({
                "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }]
            }),
        ])
    };
    for reason in ["length", "content_filter"] {
        let error = partial_batch(Some(reason))
            .finish("m".into(), None)
            .expect_err("a truncated tool-call batch must fail");
        assert_eq!(
            error.code,
            ErrorCode::MalformedResponse,
            "finish_reason {reason:?}"
        );
        assert_eq!(
            error.facts.get(&ErrorFact::FinishReason),
            Some(&Value::from(reason)),
            "finish_reason {reason:?}"
        );
        assert!(
            error.to_string().contains("truncated"),
            "the error's message names the truncation: {error:?}"
        );
        assert_eq!(error.message, error.prose);
    }
    let control = partial_batch(None)
        .finish("m".into(), None)
        .expect_err("a malformed batch without finish_reason must fail");
    assert_eq!(control.code, ErrorCode::MalformedResponse);
    assert_eq!(control.facts.get(&ErrorFact::FinishReason), None);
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
    .finish("m".into(), None)
    .expect_err("two calls sharing an id must fail");
    assert_eq!(error.code, ErrorCode::MalformedResponse);
    assert!(error.prose.contains("duplicate tool call id"));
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
    .finish("m".into(), None)
    .expect("truncated text is still a product");
    assert_eq!(completion.visible_text(), "partial answ");
    assert!(completion.pending_calls().is_empty());
    assert_eq!(completion.stop_reason(), &InferenceStopReason::Length);
}

#[test]
fn finish_hard_fails_on_an_empty_model_reply() {
    let error = accumulate(&[
        serde_json::json!({ "choices": [{ "index": 0,
            "delta": { "reasoning_content": "ignored" } }] }),
        serde_json::json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] }),
    ])
    .finish("m".into(), None)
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

    let truncated = accumulate(&[
        serde_json::json!({ "choices": [{ "index": 0,
            "delta": { "reasoning_content": "still thinking" } }] }),
        serde_json::json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "length" }] }),
    ])
    .finish("m".into(), None)
    .expect_err("truncated reasoning must fail");
    assert_eq!(truncated.code, ErrorCode::EmptyReply);
    assert_eq!(
        truncated.facts.get(&ErrorFact::FinishReason),
        Some(&Value::from("length"))
    );
    assert_eq!(
        truncated.to_string(),
        "the model replied with no text and no tool calls: \
hit max_tokens during reasoning; raise max_tokens or lower the reasoning effort or budget"
    );
    assert_eq!(truncated.message, truncated.prose);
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
fn chat_completions_replays_each_signature_in_its_original_field() {
    let completion = accumulate(&[
        json!({"choices":[{"index":0,"delta":{"reasoning_content":"plan","content":"checking"}}]}),
        serde_json::json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [
            { "index": 0, "id": "call_0", "type": "function",
              "function": { "name": "search", "arguments": "{\"q\":\"x\"}" },
              "thought_signature": "c2lnXzA=" },
            { "index": 1, "id": "call_1", "type": "function",
              "function": { "name": "fetch", "arguments": "{}" },
              "extra_content": { "google": { "thought_signature": "c2ln" } } },
            { "index": 2, "id": "call_2", "type": "function",
              "function": { "name": "noop", "arguments": "{}" } }
        ] } }] }),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":1,"extra_content":{"google":{"thought_signature":"XzE="}}}
        ]}}]}),
        serde_json::json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        }),
    ])
    .finish("gemini-2.5-pro".into(), None)
    .expect("stream finishes");

    assert_eq!(completion.pending_calls().len(), 3);
    let blocks = &completion.output()[0].blocks[2..];
    for (block, signature) in blocks.iter().zip(["c2lnXzA=", "c2lnXzE="]) {
        let replay = block
            .replay
            .as_ref()
            .expect("signature belongs on the call");
        assert_eq!(replay.provider, "openai");
        assert_eq!(replay.payload, json!({"signature": signature}));
    }
    assert_eq!(blocks[2].replay, None);
    let results = completion
        .pending_calls()
        .into_iter()
        .map(|call| ToolReply::text(call, "ok"))
        .collect();
    let request = InferenceRequest::new(
        ModelId::new("compat", "gemini-2.5-pro").unwrap(),
        completion.exchange(results).unwrap(),
        vec![],
        InferenceOptions::default(),
    )
    .unwrap();
    let body = encode_request(Dialect::OpenAi, &request).unwrap();
    let assistant = &body["messages"][0];
    assert_eq!(assistant["reasoning_content"], "plan");
    assert_eq!(assistant["content"], "checking");
    assert_eq!(
        assistant["tool_calls"],
        json!([
            {"id":"call_0","type":"function","function":{"name":"search","arguments":"{\"q\":\"x\"}"},"thought_signature":"c2lnXzA="},
            {"id":"call_1","type":"function","function":{"name":"fetch","arguments":"{}"},"extra_content":{"google":{"thought_signature":"c2lnXzE="}}},
            {"id":"call_2","type":"function","function":{"name":"noop","arguments":"{}"}}
        ])
    );
    for dialect in [Dialect::Gemini, Dialect::Anthropic] {
        assert_eq!(
            encode_request(dialect, &request).unwrap_err().code,
            ErrorCode::InvalidValue
        );
    }
}

#[test]
fn malformed_or_oversized_signatures_never_yield_pending_calls() {
    for sig in [json!(""), json!(" "), json!("a".repeat(1024 * 1024))] {
        let chunk = json!({"choices":[{"index":0,"finish_reason":"tool_calls","delta":{"tool_calls":[
            {"index":0,"id":"call","function":{"name":"find","arguments":"{}"},
             "extra_content":{"google":{"thought_signature":sig}}}
        ]}}]});
        let error = accumulate(&[chunk]).finish("m".into(), None).unwrap_err();
        assert_eq!(error.code, ErrorCode::MalformedResponse);
    }
}

#[test]
fn reasoning_and_text_deltas_reach_the_callback_separated_in_order() {
    let seen = std::sync::Mutex::new(Vec::new());
    let mut accumulator = StreamAccumulator::new();
    let record = |event: StreamEvent| {
        if let Some(delta) = event.into_delta() {
            seen.lock().expect("delta log").push(delta);
        }
    };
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
            StreamDelta::Reasoning("think".to_owned()),
            StreamDelta::Text("ans".to_owned()),
            StreamDelta::Text("wer".to_owned()),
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
fn mixed_runs_and_parallel_calls_keep_their_preview_positions() {
    let mut accumulator = StreamAccumulator::new();
    let events = std::cell::RefCell::new(Vec::new());
    let record = |event| events.borrow_mut().push(event);
    for delta in [
        json!({"thinking":"why"}),
        json!({"content":"before 🦀"}),
        json!({"tool_calls":[{"index":1,"id":"b","function":{"name":"second","arguments":"{}"}}]}),
        json!({"tool_calls":[{"index":0,"id":"a","function":{"name":"first","arguments":"{\"a\":"}}]}),
        json!({"content":"after"}),
        json!({"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]}),
        json!({"reasoning":"more"}),
    ] {
        let choice = json!({"choices":[{"index":0,"delta":delta}]});
        accumulator
            .apply(&choice.to_string(), &record)
            .expect("valid delta");
    }
    let finish = json!({"choices":[{"index":0,"finish_reason":"stop"}]});
    accumulator
        .apply(&finish.to_string(), &record)
        .expect("normal stop");
    accumulator.apply("[DONE]", &record).expect("complete");
    let reply = accumulator.finish("m".into(), None).expect("mixed turn");
    assert_eq!(reply.stop_reason(), &InferenceStopReason::Stop);
    assert_eq!(reply.visible_text(), "before 🦀after");
    assert_eq!(reply.reasoning_content().as_deref(), Some("whymore"));
    let calls = reply.pending_calls();
    assert_eq!([calls[0].id(), calls[1].id()], ["a", "b"]);
    assert_eq!(calls[0].arguments["a"], 1);
    assert_eq!(
        reply.output()[0].blocks,
        [
            MessageBlock::new(BlockContent::Reasoning {
                text: Some("why".into())
            }),
            MessageBlock::text("before 🦀"),
            MessageBlock::tool_call(calls[0].clone()),
            MessageBlock::tool_call(calls[1].clone()),
            MessageBlock::text("after"),
            MessageBlock::new(BlockContent::Reasoning {
                text: Some("more".into())
            }),
        ]
        .map(std::sync::Arc::new)
    );
    let events = events.into_inner();
    let mut open = [false; 6];
    let mut starts = Vec::new();
    let mut arguments = Vec::new();
    let mut display = Vec::new();
    for event in &events {
        match event {
            StreamEvent::BlockStart { at, kind } => {
                assert_eq!(at.message, 0);
                assert_eq!(at.block as usize, starts.len());
                starts.push(*kind);
                open[at.block as usize] = true;
            }
            StreamEvent::BlockEnd { at } => {
                assert!(open[at.block as usize]);
                open[at.block as usize] = false;
            }
            StreamEvent::BlockDelta { at, piece } => {
                assert!(open[at.block as usize]);
                assert_ne!(starts[at.block as usize], StreamBlockKind::ToolCall);
                display.push(piece.clone());
            }
            StreamEvent::ArgumentDelta { at, fragment } => {
                assert!(open[at.block as usize]);
                assert_eq!(starts[at.block as usize], StreamBlockKind::ToolCall);
                arguments.push((at.block, fragment.as_str()));
            }
            _ => {}
        }
    }
    assert_eq!(
        starts,
        [
            StreamBlockKind::Reasoning,
            StreamBlockKind::Text,
            StreamBlockKind::ToolCall,
            StreamBlockKind::ToolCall,
            StreamBlockKind::Text,
            StreamBlockKind::Reasoning
        ]
    );
    assert_eq!(open, [false; 6]);
    assert_eq!(arguments, [(2, "{\"a\":"), (3, "{}"), (2, "1}")]);
    assert_eq!(
        display,
        [
            StreamDelta::Reasoning("why".into()),
            StreamDelta::Text("before 🦀".into()),
            StreamDelta::Text("after".into()),
            StreamDelta::Reasoning("more".into())
        ]
    );
}

#[test]
fn complete_json_alone_never_authorizes_a_tool_batch() {
    for reason in [
        None,
        Some("incomplete"),
        Some("unexpected_tool_call"),
        Some("malformed_function_call"),
    ] {
        let error = accumulate(&[json!({"choices":[{"index":0, "finish_reason":reason, "delta":{
            "content":"Checking", "tool_calls":[{"index":0, "id":"a","function":{"name":"x","arguments":"{}"}}]
        }}]})]).finish("m".into(), None).expect_err("missing or invalid finish");
        assert_eq!(error.code, ErrorCode::MalformedResponse, "{reason:?}");
    }
}

#[test]
fn a_later_stop_cannot_overwrite_a_truncation() {
    let mut accumulator = accumulate(&[json!({"choices":[{"index":0,"finish_reason":"length"}]})]);
    let other = json!({"choices":[{"index":0,"finish_reason":"stop"}]});
    let error = accumulator
        .apply(&other.to_string(), &no_delta)
        .expect_err("conflicting finishes");
    assert_eq!(error.code, ErrorCode::MalformedResponse);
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

#[test]
fn error_envelope_classifies_context_limit_past_2000_chars_while_bounding_detail() {
    let prefix = "p".repeat(2500);
    let message = format!(
        "{prefix} This model's maximum context length is 4096 tokens, \
         however you requested 5000 tokens"
    );
    let mut accumulator = StreamAccumulator::new();
    let error = accumulator
        .apply(
            &serde_json::json!({ "error": {
                "message": message,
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
    let detail = error
        .message
        .strip_prefix(&format!("{}: ", error.prose))
        .expect("detail follows prose");
    assert!(
        detail.chars().count() <= 2003,
        "detail was bounded: {detail}"
    );
    assert!(
        !detail.contains("4096"),
        "overflow tail stays out of detail"
    );
}

#[test]
fn error_envelope_truncates_raw_body_on_a_utf8_char_boundary() {
    let mut prefix = "a".repeat(65_535);
    prefix.push('é');
    let message = format!("{prefix} maximum context length is 4096 tokens");
    let mut accumulator = StreamAccumulator::new();
    let error = accumulator
        .apply(
            &serde_json::json!({ "error": { "message": message } }).to_string(),
            &no_delta,
        )
        .expect_err("an error envelope must fail the stream");
    assert_eq!(error.code, ErrorCode::Transport);
}

const MALFORMED_CHUNKS: &[(&str, &str)] = &[
    ("not json", "undecodable payload"),
    ("[]", "non-object chunk"),
    (
        r#"{"choices":[{"index":0,"delta":{"content":"text","extra_content":{"google":{"thought_signature":"s"}}}}]}"#,
        "signature outside a tool call",
    ),
    (
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"extra_content":{"google":{"thought_signature":7}}}]}}]}"#,
        "non-string Google signature",
    ),
    (
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"thought_signature":"a","extra_content":{"google":{"thought_signature":"b"}}}]}}]}"#,
        "ambiguous signature",
    ),
    ("{\"choices\":{}}", "non-array choices"),
    (
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"type":"custom"}]}}]}"#,
        "non-function call",
    ),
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
