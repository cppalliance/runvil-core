//! Tests for the usage, backend timings, client timing, and raw exchange that
//! `finish` attaches to a [`Completion`].

use runvil_types::{CallMetrics, ClientTiming, CompletionResult, LlamaTimings, Usage, VllmMetrics};
use serde_json::{Value, json};

use super::super::*;

/// Feeds every payload into a fresh accumulator, as the read loop does.
fn accumulate(payloads: &[Value]) -> StreamAccumulator {
    let mut accumulator = StreamAccumulator::new();
    for payload in payloads {
        accumulator
            .apply(&payload.to_string(), &|_| {})
            .expect("fixture payloads are well-formed");
    }
    accumulator
}

fn text_and_stop() -> [Value; 2] {
    [
        json!({
            "model": "qwen3-30b",
            "choices": [{ "index": 0, "delta": { "content": "Hello!" }, "finish_reason": null }]
        }),
        json!({
            "model": "qwen3-30b",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        }),
    ]
}

#[test]
fn finish_attaches_the_request_and_the_reassembled_response_as_the_raw_exchange() {
    let request = json!({ "model": "m", "messages": [{ "role": "user", "content": "hi" }] });
    let accumulator = accumulate(&text_and_stop());
    let response = accumulate(&text_and_stop()).into_body();
    let completion = accumulator
        .finish(request.clone(), None)
        .expect("a complete turn finishes");
    let raw = completion.raw().expect("raw exchange attached");
    assert_eq!(raw.request(), &request);
    assert_eq!(raw.response(), &response);
    assert_eq!(
        raw.response().pointer("/choices/0/message/content"),
        Some(&json!("Hello!")),
        "the response is the buffered shape a non-streaming backend returns"
    );
}

fn client_timing() -> ClientTiming {
    ClientTiming::new(41.5).with_ttft_ms(Some(9.5))
}

#[test]
fn finish_merges_usage_llama_vllm_and_client_clock_into_call_metrics() {
    let [text, stop] = text_and_stop();
    let summary = json!({
        "model": "qwen3-30b",
        "choices": [],
        "usage": {
            "prompt_tokens": 20,
            "completion_tokens": 5,
            "total_tokens": 25,
            "prompt_tokens_details": { "cached_tokens": 16 },
            "completion_tokens_details": { "reasoning_tokens": 2 }
        },
        "timings": {
            "prompt_n": 20, "prompt_ms": 12.5, "prompt_per_second": 1600.0,
            "predicted_n": 5, "predicted_ms": 30.5, "predicted_per_second": 98.5
        },
        "metrics": { "time_to_first_token_ms": 8.5 }
    });
    let completion = accumulate(&[text, stop, summary])
        .finish(json!({ "model": "m" }), Some(client_timing()))
        .expect("a complete turn finishes");
    assert_eq!(
        completion.metrics(),
        Some(
            &CallMetrics::new()
                .with_usage(Some(
                    Usage::new(20, 5, 25)
                        .with_cached_tokens(Some(16))
                        .with_reasoning_tokens(Some(2))
                ))
                .with_llama(Some(LlamaTimings::new(20, 12.5, 1600.0, 5, 30.5, 98.5)))
                .with_vllm(Some(
                    VllmMetrics::new().with_time_to_first_token_ms(Some(8.5))
                ))
                .with_client(Some(client_timing()))
        )
    );
}

#[test]
fn a_stream_with_no_usage_chunk_yields_no_usage_and_keeps_the_client_timing() {
    let completion = accumulate(&text_and_stop())
        .finish(json!({ "model": "m" }), Some(client_timing()))
        .expect("a complete turn finishes");
    let metrics = completion.metrics().expect("client timing was measured");
    assert_eq!(metrics.usage, None);
    assert_eq!(metrics.llama, None);
    assert_eq!(metrics.vllm, None);
    assert_eq!(metrics.client, Some(client_timing()));
}

#[test]
fn a_turn_nothing_measured_has_no_metrics() {
    let completion = accumulate(&text_and_stop())
        .finish(json!({ "model": "m" }), None)
        .expect("a complete turn finishes");
    assert_eq!(completion.metrics(), None);
}

#[test]
fn malformed_metadata_sections_degrade_independently_with_bounded_diagnostics() {
    let [text, stop] = text_and_stop();
    let summary = json!({
        "choices": [],
        "usage": "broken",
        "timings": {
            "prompt_n": 7, "prompt_ms": 12.5, "prompt_per_second": 560.0,
            "predicted_n": 3, "predicted_ms": 30.5, "predicted_per_second": 98.5
        }
    });
    let completion = accumulate(&[text, stop, summary])
        .finish(Value::Null, None)
        .expect("metadata never fails a usable turn");
    let metrics = completion.metrics().expect("timings measured");
    assert!(metrics.usage.is_none() && metrics.llama.is_some());
    assert_eq!(completion.metadata_diagnostics().len(), 1);

    let quad = accumulate(&[
        json!({ "choices": [{ "index": 0, "delta": { "content": "Hello!" }, "finish_reason": null }] }),
        json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": "bad-usage",
            "timings": "bad-timings",
            "metrics": "bad-metrics"
        }),
    ])
    .finish(json!({ "model": "m" }), None)
    .expect("metadata never fails a usable turn");
    assert_eq!(quad.result(), &CompletionResult::Text("Hello!".to_owned()));
    assert_eq!(quad.metadata_diagnostics().len(), 4);
    assert!(quad.metadata_diagnostics()[0].contains("model"));
    assert!(quad.metadata_diagnostics()[1].contains("usage"));
    assert!(quad.metadata_diagnostics()[2].contains("timings"));
    assert!(quad.metadata_diagnostics()[3].contains("metrics"));
}

#[test]
fn huge_and_control_char_usage_diagnostics_are_bounded_and_escaped() {
    for payload in ["x".repeat(100_000), "\u{0007}".repeat(10_000)] {
        let [text, stop] = text_and_stop();
        let completion = accumulate(&[text, stop, json!({ "choices": [], "usage": payload })])
            .finish(json!({ "model": "m" }), None)
            .expect("metadata never fails a usable turn");
        assert_eq!(completion.metadata_diagnostics().len(), 1);
        let line = &completion.metadata_diagnostics()[0];
        assert!(line.chars().count() <= 2000);
        assert!(!line.chars().any(char::is_control));
    }
}
