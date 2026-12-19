//! The streamed round end to end: what goes on the wire, how the stream comes
//! back as one completion, and how `InferenceBroker` dispatches rounds.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use runvil_types::{
    CompletionOptions, CompletionResult, Delta, InferenceBroker, Message, ModelBinding, ModelId,
    ModelInvocation, PieceSink, ReplyOrigin, Role, Round, RoundId,
};

use super::*;

#[tokio::test]
async fn complete_sends_completion_options_and_stream_flags_on_the_wire() {
    use axum::Router;
    use axum::extract::Json;
    use axum::routing::post;

    let captured: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&captured);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let slot = Arc::clone(&slot);
            async move {
                *slot.lock().expect("capture lock") = Some(body);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    ok_stream(),
                )
            }
        }),
    );
    let client = client_for(app).await;
    let options = CompletionOptions::new("analyst")
        .with_temperature(0.0)
        .expect("0.0 is valid")
        .with_max_tokens(NonZeroU32::new(128).expect("128 is non-zero"))
        .with_thinking(false);
    let tools = [Arc::new(
        runvil_types::ToolInfo::new(
            "fetch",
            "Fetch a URL.",
            serde_json::json!({ "type": "object", "properties": {} }),
        )
        .with_pack("web"),
    )];
    client
        .complete(
            &[Message::text(Role::User, "hi")],
            Some(&tools),
            &options,
            |_| {},
        )
        .await
        .unwrap();
    let body = captured.lock().expect("capture lock").clone().unwrap();
    assert_eq!(body["model"], "analyst");
    assert_eq!(body["temperature"], 0.0);
    assert_eq!(body["max_tokens"], 128);
    assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(body["tool_choice"], "auto");
    assert_eq!(body["tools"][0]["function"]["name"], "web_fetch");
}

#[tokio::test]
async fn a_streamed_round_returns_text_usage_llama_timings_and_client_timing() {
    let client = sse_client(sse_body(&[
        content_chunk("Hel"),
        content_chunk("lo!"),
        serde_json::json!({
            "model": "qwen3-30b",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        }),
        serde_json::json!({
            "model": "qwen3-30b",
            "choices": [],
            "usage": { "completion_tokens": 3, "prompt_tokens": 7, "total_tokens": 10 },
            "timings": {
                "prompt_n": 7, "prompt_ms": 12.5, "prompt_per_second": 560.0,
                "predicted_n": 3, "predicted_ms": 30.5, "predicted_per_second": 98.5
            }
        }),
    ]))
    .await;
    let seen = Mutex::new(Vec::new());
    let completion = client
        .complete(
            &[Message::text(Role::User, "hi")],
            None,
            &openai_options(),
            |delta| {
                seen.lock().expect("delta log").push(delta);
            },
        )
        .await
        .expect("a streamed text turn completes");
    match completion.result() {
        CompletionResult::Text(text) => assert_eq!(text, "Hello!"),
        other @ CompletionResult::ToolCalls(_) => panic!("expected text, got {other:?}"),
    }
    assert_eq!(
        *seen.lock().expect("delta log"),
        vec![Delta::Text("Hel".to_owned()), Delta::Text("lo!".to_owned()),],
        "each content fragment reaches the callback live, in order"
    );
    assert_eq!(completion.finish_reason(), Some("stop"));
    assert_eq!(
        completion.model(),
        "m",
        "the label is the requested model, not the body's `qwen3-30b`"
    );
    let metrics = completion.metrics().expect("metrics from final chunk");
    assert_eq!(metrics.usage.as_ref().expect("usage").total_tokens, 10);
    assert_eq!(metrics.llama.as_ref().expect("timings").predicted_n, 3);
    let timing = metrics
        .client
        .as_ref()
        .expect("the streaming transport measures its own clock");
    assert!(
        timing.ttft_ms.is_some_and(|ttft| ttft >= 0.0),
        "TTFT is measured once the first delta arrives: {timing:?}"
    );
    assert!(
        timing.mean_itl_ms.is_some_and(|itl| itl >= 0.0),
        "mean ITL is measured with two delta chunks: {timing:?}"
    );
    assert!(timing.e2e_ms >= 0.0);
    let raw = completion.raw().expect("raw exchange");
    assert_eq!(raw.request()["messages"][0]["content"], "hi");
    assert_eq!(raw.request()["stream"], true);
    assert_eq!(
        raw.response()["choices"][0]["message"]["content"],
        "Hello!",
        "the response is the reassembled buffered body"
    );
}

#[tokio::test]
async fn inference_broker_chat_streams_pieces_and_returns_whole_completion() {
    let broker = sse_client(sse_body(&[
        serde_json::json!({
            "choices": [{ "index": 0, "delta": { "reasoning_content": "hmm" }, "finish_reason": null }]
        }),
        content_chunk("one "),
        content_chunk("two "),
        content_chunk("three"),
        serde_json::json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        }),
    ]))
    .await;
    assert!(broker.supports_streaming());

    let kept: Arc<Mutex<Vec<Delta>>> = Arc::default();
    let sink = Arc::clone(&kept);
    let on_piece: PieceSink = Arc::new(move |piece| sink.lock().unwrap().push(piece));
    let binding = ModelBinding::new(
        "writer",
        "the round's model",
        ModelId::gateway("m").expect("valid model id"),
        ModelInvocation::new(),
        NonZeroU32::new(4096).expect("non-zero"),
    );
    let completion = broker
        .chat(
            binding,
            vec![Message::user("hi")],
            Vec::new(),
            CompletionOptions::new("m"),
            Round::new(RoundId::new(0), ReplyOrigin::Chat),
            Some(on_piece),
        )
        .await
        .expect("broker round completes");
    assert_eq!(
        completion.result(),
        &CompletionResult::Text("one two three".to_owned())
    );
    assert_eq!(
        *kept.lock().unwrap(),
        vec![
            Delta::Reasoning("hmm".to_owned()),
            Delta::Text("one ".to_owned()),
            Delta::Text("two ".to_owned()),
            Delta::Text("three".to_owned()),
        ]
    );
}
