//! Tests for capped body reads and SSE completion-stream reassembly.

use std::cell::Cell;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use runvil_types::{ClientTimings, Error, ErrorCode, InferenceStopReason, TokenUsage};
use serde_json::json;

use super::super::*;

fn sse_events(events: &[Value]) -> String {
    use std::fmt::Write;
    let mut body = String::new();
    for event in events {
        write!(body, "data: {event}\n\n").expect("writing to a string");
    }
    body
}

fn sse_body(events: &[Value]) -> String {
    let mut body = sse_events(events);
    body.push_str("data: [DONE]\n\n");
    body
}

/// A chunk source over canned chunks; it never pends, so the tests need
/// no executor.
struct Canned(VecDeque<Result<Vec<u8>, Error>>);

impl Canned {
    fn of(chunks: &[&str]) -> Canned {
        Canned(
            chunks
                .iter()
                .map(|chunk| Ok(chunk.as_bytes().to_vec()))
                .collect(),
        )
    }

    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
        self.0.pop_front().transpose()
    }
}

/// Drives a future that never pends to its output.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
}

fn text_chunk(text: &str) -> serde_json::Value {
    json!({ "choices": [{ "index": 0, "delta": { "content": text } }] })
}

fn read_route(
    provider: &str,
    body: &str,
    cap: u64,
    emit: impl Fn(StreamEvent),
) -> Result<InferenceResponse, Error> {
    let mut chunks = body.as_bytes().chunks(11);
    block_on(read_completion_stream(
        async || Ok(chunks.next()),
        CompletionRequest::new(provider, json!({"model":"mistral-large-4-0"})),
        cap,
        emit,
        Instant::now(),
        Instant::now,
    ))
}

#[test]
fn mistral_transition_and_plain_string_tail_keep_thoughts_private() {
    let body = sse_body(&[
        json!({"choices":[{"index":0,"delta":{"content":[
            {"type":"thinking","thinking":[{"type":"text","text":"a"},{"type":"text","text":"β"}]}
        ]}}]}),
        json!({"choices":[{"index":0,"delta":{"content":[
            {"type":"thinking","thinking":[{"type":"text","text":"c"}]},
            {"type":"text","text":"an"}
        ]}}]}),
        text_chunk("swer"),
        json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
    ]);
    let cap = body.len() as u64;
    let seen = std::cell::RefCell::new(Vec::new());
    let reply = read_route("mistral", &body, cap, |event| {
        if let Some(delta) = event.into_delta() {
            seen.borrow_mut().push(delta);
        }
    })
    .unwrap();
    assert_eq!(reply.visible_text(), "answer");
    assert_eq!(reply.reasoning_content().as_deref(), Some("aβc"));
    assert_eq!(
        seen.into_inner(),
        [
            StreamDelta::Reasoning("aβ".into()),
            StreamDelta::Reasoning("c".into()),
            StreamDelta::Text("an".into()),
            StreamDelta::Text("swer".into()),
        ]
    );
    assert_eq!(
        reply.raw().unwrap().response["choices"][0]["message"],
        json!({
            "role":"assistant","content":[
                {"type":"thinking","thinking":[{"type":"text","text":"aβc"}]},
                {"type":"text","text":"answer"}
            ]
        })
    );
    for (provider, limit) in [("mistral", cap - 1), ("openai", cap), ("", cap)] {
        assert_eq!(
            read_route(provider, &body, limit, |_| {}).unwrap_err().code,
            ErrorCode::MalformedResponse
        );
    }
}

#[test]
fn mistral_thinking_before_a_tool_round_replays_with_results() {
    use runvil_providers::{Dialect, encode_for_provider};
    use runvil_types::{InferenceOptions, InferenceRequest, ModelId, ToolReply};

    let content = json!([{"type":"thinking","thinking":[{"type":"text","text":"look up"}]}]);
    let body = sse_body(&[
        json!({"choices":[{"index":0,"delta":{"content":content}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":"abcdef123","type":"function","function":{"name":"lookup","arguments":"{"}
        }]}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"function":{"arguments":"}"}
        }]},"finish_reason":"tool_calls"}]}),
    ]);
    let reply = read_route("mistral", &body, 4096, |_| {}).unwrap();
    assert_eq!(reply.visible_text(), "");
    assert_eq!(reply.stop_reason(), &InferenceStopReason::ToolCalls);
    let result = ToolReply::text(reply.pending_calls()[0], "found");
    let request = InferenceRequest::new(
        ModelId::new("alias", "mistral-large-4-0").unwrap(),
        reply.exchange(vec![result]).unwrap(),
        vec![],
        InferenceOptions::default(),
    )
    .unwrap();
    let encoded = encode_for_provider("mistral", Dialect::OpenAi, &request).unwrap();
    assert_eq!(
        encoded["messages"],
        json!([
            {"role":"assistant","content":content,"tool_calls":[{
                "id":"abcdef123","type":"function","function":{"name":"lookup","arguments":"{}"}
            }]},
            {"role":"tool","tool_call_id":"abcdef123","content":"found"}
        ])
    );
    let truncated = body.replace(
        "\"finish_reason\":\"tool_calls\"",
        "\"finish_reason\":\"length\"",
    );
    assert_eq!(
        read_route("mistral", &truncated, 4096, |_| {})
            .unwrap_err()
            .code,
        ErrorCode::MalformedResponse
    );
}

#[test]
fn mistral_closing_signature_survives_an_empty_final_thinking_fragment() {
    let body = sse_body(&[
        json!({"choices":[{"index":0,"delta":{"content":[
            {"type":"thinking","thinking":[{"type":"text","text":"private"}],"closed":false}
        ]}}]}),
        json!({"choices":[{"index":0,"delta":{"content":[
            {"type":"thinking","thinking":[],"closed":true,"signature":"sig"},
            {"type":"text","text":"public"}
        ]},"finish_reason":"stop"}]}),
    ]);
    let reply = read_route("mistral", &body, 4096, |_| {}).unwrap();
    assert_eq!(reply.visible_text(), "public");
    let data = reply.output()[0].blocks[0].replay.as_ref().unwrap();
    assert_eq!(data.payload, json!({"signature":"sig","closed":true}));
    let oversized = body.replace("\"sig\"", &format!("\"{}\"", "x".repeat(1024 * 1024)));
    assert_eq!(
        read_route("mistral", &oversized, oversized.len() as u64, |_| {})
            .unwrap_err()
            .code,
        ErrorCode::MalformedResponse
    );
}

#[test]
fn mistral_rejects_malformed_chunks_and_thought_only_replies() {
    for (chunk, code) in [
        (
            json!({"type":"thinking","thinking":[{"type":"text","text":"private"}]}),
            ErrorCode::EmptyReply,
        ),
        (
            json!({"type":"thinking","thinking":"private"}),
            ErrorCode::MalformedResponse,
        ),
        (
            json!({"type":"thinking","thinking":[{"type":"image","text":"x"}]}),
            ErrorCode::MalformedResponse,
        ),
        (
            json!({"type":"text","text":4}),
            ErrorCode::MalformedResponse,
        ),
        (
            json!({"type":"other","text":"private"}),
            ErrorCode::MalformedResponse,
        ),
    ] {
        let body = sse_body(&[
            json!({"choices":[{"index":0,"delta":{"content":[chunk]},"finish_reason":"stop"}]}),
        ]);
        let error = read_route("mistral", &body, 4096, |_| {}).unwrap_err();
        assert_eq!(error.code, code);
        assert!(!error.to_string().contains("private"));
    }
}

#[test]
fn read_body_capped_refuses_an_advertised_oversize_length_before_reading() {
    let mut source = Canned::of(&["never read"]);
    let err = block_on(read_body_capped(
        async || source.next_chunk(),
        Some(100),
        8,
        "response body",
    ))
    .expect_err("an advertised length over the cap is refused");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    assert_eq!(
        err.to_string(),
        "the model backend sent a reply that could not be understood: \
response body of 100 bytes exceeds the 8-byte limit"
    );
    assert_eq!(err.message, err.prose);
    assert_eq!(source.0.len(), 1, "nothing was read");
}

#[test]
fn read_body_capped_refuses_streamed_chunks_over_the_cap() {
    let mut source = Canned::of(&["12345", "6789"]);
    let err = block_on(read_body_capped(
        async || source.next_chunk(),
        None,
        8,
        "response body",
    ))
    .expect_err("chunks past the cap are refused");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    assert_eq!(
        err.to_string(),
        "the model backend sent a reply that could not be understood: \
response body exceeds the 8-byte limit"
    );
}

#[test]
fn read_body_capped_returns_a_body_within_the_cap() {
    let mut source = Canned::of(&["12345", "678"]);
    let body = block_on(read_body_capped(
        async || source.next_chunk(),
        Some(8),
        8,
        "response body",
    ))
    .expect("within the cap");
    assert_eq!(body, b"12345678");
}

#[test]
fn read_completion_stream_reassembles_the_turn_and_times_it_on_the_injected_clock() {
    let body = sse_body(&[
        json!({ "choices": [{ "index": 0, "delta": { "role": "assistant" } }] }),
        text_chunk("hel"),
        text_chunk("lo"),
        json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] }),
        json!({"choices":[], "usage":{"prompt_tokens":7,"completion_tokens":2,"total_tokens":9}}),
    ]);
    let (head, tail) = body.split_at(body.len() / 2);
    let mut source = Canned::of(&[head, tail]);
    let started = Instant::now();
    // The clock advances 10ms per reading: delta one at +10, delta two at
    // +20, the end-to-end reading at +30. Nothing here reads a real clock.
    let ticks = Cell::new(0_u32);
    let now = || {
        ticks.set(ticks.get() + 1);
        started + Duration::from_millis(10 * u64::from(ticks.get()))
    };
    let seen = std::cell::RefCell::new(Vec::new());
    let completion = block_on(read_completion_stream(
        async || source.next_chunk(),
        json!({ "model": "m" }),
        1024,
        |event| seen.borrow_mut().push(event),
        started,
        now,
    ))
    .expect("a whole stream reassembles");
    assert_eq!(completion.visible_text(), "hello");
    assert_eq!(completion.stop_reason(), &InferenceStopReason::Stop);
    let at = StreamBlockPosition {
        message: 0,
        block: 0,
    };
    let usage = TokenUsage::new(7, 2, 9);
    assert_eq!(completion.usage(), Some(&usage));
    assert_eq!(
        seen.into_inner(),
        [
            StreamEvent::MessageStart {
                index: 0,
                role: MessageRole::Assistant
            },
            StreamEvent::BlockStart {
                at,
                kind: StreamBlockKind::Text
            },
            StreamEvent::BlockDelta {
                at,
                piece: StreamDelta::Text("hel".into())
            },
            StreamEvent::BlockDelta {
                at,
                piece: StreamDelta::Text("lo".into())
            },
            StreamEvent::BlockEnd { at },
            StreamEvent::Usage(usage),
            StreamEvent::MessageEnd { index: 0 },
        ]
    );
    let timing = completion
        .metrics()
        .and_then(|metrics| metrics.client.as_ref())
        .expect("timing is measured");
    // Rounding makes every timing a whole microsecond, so the serialized
    // text is exact and short: there is no epsilon left to choose.
    assert_eq!(
        serde_json::to_string(timing).expect("timing serializes"),
        r#"{"ttft_ms":10.0,"mean_itl_ms":10.0,"e2e_ms":30.0}"#
    );
    assert_eq!(
        completion.raw().expect("raw exchange").request(),
        &json!({ "model": "m" }),
        "the completion carries back the request body the transport sent"
    );
}

#[test]
fn read_completion_stream_keeps_the_requested_label_and_provider_name_separate() {
    for (body_model, expected) in [
        (Some("served-elsewhere"), Some("served-elsewhere")),
        (Some("routed-to"), Some("routed-to")),
        (Some(" \t"), None),
        (None, None),
    ] {
        let mut chunks = vec![
            text_chunk("ok"),
            json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] }),
        ];
        if let Some(model) = body_model {
            for chunk in &mut chunks {
                chunk["model"] = json!(model);
            }
        }
        let body = sse_body(&chunks);
        let mut source = Canned::of(&[&body]);
        let started = Instant::now();
        let completion = block_on(read_completion_stream(
            async || source.next_chunk(),
            json!({ "model": "routed-to" }),
            1024,
            |_| {},
            started,
            || started,
        ))
        .expect("a whole stream reassembles");
        assert_eq!(
            completion.model(),
            "routed-to",
            "the label is the requested model, whatever the body named ({body_model:?})"
        );
        assert_eq!(completion.reported_model.as_deref(), expected);
        assert_eq!(
            completion.raw().unwrap().response()["model"],
            json!(body_model)
        );
        if body_model.is_none() {
            assert_eq!(
                completion.metadata_diagnostics(),
                ["completion response named no string `model`; labeled with the requested model"],
                "the diagnostic says where the label came from"
            );
        }
    }
}

#[test]
fn blank_summary_keeps_the_last_reported_name_and_the_raw_summary_value() {
    let body = sse_body(&[
        json!({"model":"served", "choices":[{"index":0, "delta":{"content":"ok"}, "finish_reason":"stop"}]}),
        json!({"model":" ", "choices":[]}),
    ]);
    let completion = read_route("openai", &body, 1024, |_| {}).unwrap();
    assert_eq!(completion.reported_model.as_deref(), Some("served"));
    assert_eq!(completion.raw().unwrap().response()["model"], " ");
}

#[test]
fn read_completion_stream_rounds_timings_to_microseconds_for_the_log() {
    let body = sse_body(&[
        text_chunk("a"),
        text_chunk("b"),
        text_chunk("c"),
        text_chunk("d"),
        json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] }),
    ]);
    let (head, tail) = body.split_at(body.len() / 2);
    let mut source = Canned::of(&[head, tail]);
    let started = Instant::now();
    // Every reading carries nanosecond noise: without rounding the logged
    // text would be a long nanosecond expansion that need not survive.
    // Four deltas make the mean divide by three, so its quotient is a long
    // decimal only the mean's own rounding trims; with two deltas the
    // divisor is one and the already-rounded gap would pass through whole.
    let ticks = Cell::new(0_u32);
    let now = || {
        ticks.set(ticks.get() + 1);
        match ticks.get() {
            1 => started + Duration::new(0, 1_234_567_891),
            2 => started + Duration::new(0, 1_600_000_000),
            3 => started + Duration::new(0, 1_900_000_000),
            4 => started + Duration::new(0, 2_234_567_891),
            _ => started + Duration::new(0, 3_703_703_673),
        }
    };
    let completion = block_on(read_completion_stream(
        async || source.next_chunk(),
        json!({ "model": "m" }),
        1024,
        |_| {},
        started,
        now,
    ))
    .expect("a whole stream reassembles");
    let timing = completion
        .metrics()
        .and_then(|metrics| metrics.client.as_ref())
        .expect("timing is measured");
    let text = serde_json::to_string(timing).expect("timing serializes");
    assert_eq!(
        text, r#"{"ttft_ms":1234.568,"mean_itl_ms":333.333,"e2e_ms":3703.704}"#,
        "each timing is a whole microsecond, so its decimal text is short"
    );
    let back: ClientTimings = serde_json::from_str(&text).expect("its own text parses");
    assert_eq!(&back, timing, "every field reads back bit-for-bit");
}

#[test]
fn read_completion_stream_refuses_a_stream_over_the_byte_cap() {
    let body = sse_events(&[text_chunk("a long reply")]);
    let mut source = Canned::of(&[&body]);
    let started = Instant::now();
    let err = block_on(read_completion_stream(
        async || source.next_chunk(),
        json!({}),
        8,
        |_| {},
        started,
        || started,
    ))
    .expect_err("an oversize stream is refused");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    assert_eq!(
        err.to_string(),
        "the model backend sent a reply that could not be understood: \
response stream exceeds the 8-byte limit"
    );
}

#[test]
fn done_does_not_hide_a_late_read_error_or_byte_limit() {
    let body = sse_body(&[
        text_chunk("ok"),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
    ]);
    for (tail, expected) in [
        (Err(Error::phrased(ErrorCode::Timeout)), ErrorCode::Timeout),
        (Ok(b"\n".to_vec()), ErrorCode::MalformedResponse),
    ] {
        let mut source = Canned(VecDeque::from([Ok(body.as_bytes().to_vec()), tail]));
        let error = block_on(read_completion_stream(
            async || source.next_chunk(),
            json!({"model":"m"}),
            body.len() as u64,
            |event| assert!(!matches!(event, StreamEvent::MessageEnd { .. })),
            Instant::now(),
            Instant::now,
        ))
        .expect_err("the HTTP body must complete within the limits");
        assert_eq!(error.code, expected);
    }
}

#[test]
fn only_comments_and_framing_can_follow_done() {
    let body = sse_body(&[
        text_chunk("ok"),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
    ]);
    for tail in [": keepalive\n\n", "data: [DONE]\n\n", "data: unfinished"] {
        let combined = format!("{body}{tail}");
        for mut source in [Canned::of(&[&combined]), Canned::of(&[&body, tail])] {
            let result = block_on(read_completion_stream(
                async || source.next_chunk(),
                json!({"model":"m"}),
                1024,
                |_| {},
                Instant::now(),
                Instant::now,
            ));
            if tail.starts_with(':') {
                assert_eq!(result.unwrap().visible_text(), "ok");
            } else {
                assert_eq!(result.unwrap_err().code, ErrorCode::MalformedResponse);
            }
        }
    }
}

#[test]
fn read_completion_stream_refuses_a_stream_without_the_sentinel() {
    let body = sse_events(&[text_chunk("half")]);
    let mut source = Canned::of(&[&body]);
    let started = Instant::now();
    let err = block_on(read_completion_stream(
        async || source.next_chunk(),
        json!({}),
        1024,
        |_| {},
        started,
        || started,
    ))
    .expect_err("a cut-off stream is refused");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    assert_eq!(
        err.to_string(),
        "the model backend sent a reply that could not be understood: \
completion stream ended without the [DONE] sentinel"
    );
    assert_eq!(err.message, err.prose);
}

#[test]
fn a_finished_tool_call_without_done_is_only_a_preview() {
    let body = sse_events(
        &[json!({"choices":[{"index":0, "finish_reason":"tool_calls",
            "delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"run","arguments":"{}"}}]}
        }]})],
    );
    let mut source = Canned::of(&[&body]);
    let events = std::cell::RefCell::new(Vec::new());
    let error = block_on(read_completion_stream(
        async || source.next_chunk(),
        json!({"model":"m"}),
        1024,
        |event| events.borrow_mut().push(event),
        Instant::now(),
        Instant::now,
    ))
    .expect_err("a finished choice does not replace the sentinel");
    assert_eq!(error.code, ErrorCode::MalformedResponse);
    assert!(error.prose.contains("[DONE]"));
    let events = events.into_inner();
    assert!(events.iter().any(|event| matches!(
        event,
        StreamEvent::BlockStart {
            kind: StreamBlockKind::ToolCall,
            ..
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, StreamEvent::MessageEnd { .. }))
    );
}

#[test]
fn read_completion_stream_returns_the_source_failure_as_is() {
    let timed_out =
        Error::new(ErrorCode::Timeout, "no chunk in time", "no chunk in time").with_cause(
            &std::io::Error::new(std::io::ErrorKind::TimedOut, "deadline"),
        );
    let mut source = Canned(VecDeque::from([
        Ok(sse_events(&[text_chunk("par")]).into_bytes()),
        Err(timed_out.clone()),
    ]));
    let started = Instant::now();
    let err = block_on(read_completion_stream(
        async || source.next_chunk(),
        json!({}),
        1024,
        |_| {},
        started,
        || started,
    ))
    .expect_err("a read failure fails the round");
    assert_eq!(err, timed_out);
    assert_eq!(err.code, ErrorCode::Timeout);
    assert_eq!(err.prose, "no chunk in time");
    assert_eq!(err.message, "no chunk in time: deadline");
}
