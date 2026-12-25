//! Public selectors, provisional events and the one authoritative reply.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::{HeaderMap, Method, Uri, header};
use axum::routing::post;
use runvil_types::{
    CallMetrics, Effort, InferenceOptions, LlamaTimings, Message, StopReason, Thinking,
    ToolDefinition, Usage, VllmMetrics,
};
use serde_json::json;

use super::*;

#[tokio::test]
async fn infer_posts_the_versioned_public_request_and_accepts_sse() {
    let captured = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&captured);
    let app = Router::new().route(
        "/v1/infer",
        post(move |headers: HeaderMap, body: Bytes| {
            let slot = Arc::clone(&slot);
            async move {
                *slot.lock().expect("capture lock") = Some((headers, body));
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    text_frame("analyst", "ok"),
                )
            }
        }),
    );
    let client = client_for(app).await;
    let request = InferenceRequest::new(
        ModelId::gateway("analyst").unwrap(),
        vec![Message::user("hi")],
        vec![ToolDefinition {
            name: "web_fetch".into(),
            description: "Fetch a URL.".into(),
            input_schema: json!({"type": "object", "properties": {}}),
        }],
        InferenceOptions {
            temperature: Some(Temperature::new(0.0).unwrap()),
            max_tokens: NonZeroU32::new(128),
            thinking: Some(Thinking::Disabled),
            ..InferenceOptions::default()
        },
    )
    .unwrap();
    let reply = client.infer(request.clone(), None).await.unwrap();
    let (headers, bytes) = captured.lock().unwrap().take().expect("posted request");
    assert_eq!(headers[header::ACCEPT], "text/event-stream");
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(gateway_protocol::decode_request(&bytes).unwrap(), request);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body,
        json!({
            "version": "1",
            "model": "analyst",
            "messages": [{"role": "user", "blocks": [{"type": "text", "text": "hi"}]}],
            "options": {"temperature": 0.0, "max_tokens": 128, "thinking": {"type": "disabled"}},
            "tools": [{
                "name": "web_fetch", "description": "Fetch a URL.",
                "input_schema": {"type": "object", "properties": {}}
            }]
        })
    );
    assert_eq!(reply.raw().unwrap().request(), &body);
}

#[test]
fn gateway_preserves_relative_effort_and_nonblank_model_names() {
    for effort in [Effort::Highest, Effort::Lowest, Effort::Exact("max".into())] {
        let request =
            prompt(" analyst ", "hi").with_options(InferenceOptions::default().with_effort(effort));
        let bytes = gateway_protocol::encode_request(&request).unwrap();
        assert_eq!(gateway_protocol::decode_request(&bytes).unwrap(), request);
    }
}

#[tokio::test]
async fn invalid_exact_effort_fails_before_gateway_dispatch() {
    let calls = Arc::new(Mutex::new(0));
    let count = Arc::clone(&calls);
    let client = client_for(Router::new().route(
        "/v1/infer",
        post(move || {
            *count.lock().unwrap() += 1;
            async { ([(header::CONTENT_TYPE, "text/event-stream")], ok_stream()) }
        }),
    ))
    .await;
    for level in ["highest", "lowest", "", "off", "none", "a b", "a\0"] {
        let request = prompt("m", "hi")
            .with_options(InferenceOptions::default().with_effort(Effort::Exact(level.into())));
        let result = client.infer(request, None).await;
        assert_eq!(*calls.lock().unwrap(), 0, "{level:?}");
        assert_eq!(result.unwrap_err().code, ErrorCode::InvalidValue);
    }
}

#[test]
fn gateway_sends_only_the_resolved_portable_controls() {
    let id = ModelId::gateway("analyst").unwrap();
    let info = ModelInfo::new(id.clone(), "", None, ThinkingMode::Switchable)
        .with_effort_levels(vec!["low".into(), "high".into()])
        .with_controls(crate::ModelControls {
            effort_with_budget: true,
            budget_range: Some(NonZeroU32::MIN..=NonZeroU32::MAX),
            ..Default::default()
        });
    let request = InferenceRequest::prompt(id, "review")
        .with_options(
            InferenceOptions::default()
                .with_effort("highest")
                .with_thinking_budget(NonZeroU32::new(1024).unwrap()),
        )
        .resolve_for(&info)
        .unwrap();
    let wire = gateway_protocol::encode_request(&request).unwrap();
    let body: Value = serde_json::from_slice(&wire).unwrap();
    assert_eq!(
        body["options"],
        json!({
            "effort": "high", "thinking_budget": 1024, "thinking": {"type":"enabled"}
        })
    );
    assert_eq!(
        gateway_protocol::decode_request(&wire).unwrap().options(),
        request.options()
    );
    assert!(body.get("frozen").is_none());
}

fn record_events() -> (EventSink, Arc<Mutex<Vec<InferenceEvent>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    (Arc::new(move |event| log.lock().unwrap().push(event)), seen)
}

#[tokio::test]
async fn streamed_usage_and_client_timing_keep_backend_measurements_private() {
    let metrics = CallMetrics::new()
        .with_usage(Some(Usage::new(7, 3, 10)))
        .with_llama(Some(LlamaTimings::new(7, 12.5, 560.0, 3, 30.5, 98.5)))
        .with_vllm(Some(
            VllmMetrics::new().with_time_to_first_token_ms(Some(42.0)),
        ));
    let reply = InferenceResponse::text("m", "Hello!")
        .unwrap()
        .with_metrics(metrics);
    let mut body = gateway_protocol::event(&preview("Hel")).unwrap();
    body.push_str(&gateway_protocol::event(&preview("lo!")).unwrap());
    body.push_str(&gateway_protocol::response(&reply).unwrap());
    let client = sse_client(body).await;
    let (sink, seen) = record_events();
    let completion = client
        .infer(prompt("m", "hi"), Some(sink))
        .await
        .expect("a streamed text turn completes");
    assert_eq!(completion.visible_text(), "Hello!");
    assert_eq!(*seen.lock().unwrap(), [preview("Hel"), preview("lo!")]);
    assert_eq!(completion.stop_reason(), &StopReason::Stop);
    assert_eq!(completion.model(), "m");
    assert_eq!(completion.usage(), Some(&Usage::new(7, 3, 10)));
    let metrics = completion.metrics().expect("client measurements");
    assert!(metrics.llama.is_none() && metrics.vllm.is_none());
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
    assert_eq!(raw.request()["version"], "1");
    assert_eq!(raw.response(), &serde_json::to_value(&reply).unwrap());
    assert_eq!(raw.response()["output"][0]["blocks"][0]["text"], "Hello!");
}

#[tokio::test]
async fn broker_forwards_previews_but_only_the_response_decides_the_answer() {
    let events = [
        InferenceEvent::BlockDelta {
            at: BlockIndex {
                message: 0,
                block: 0,
            },
            piece: Delta::Reasoning("hmm".into()),
        },
        InferenceEvent::BlockDelta {
            at: BlockIndex {
                message: 0,
                block: 1,
            },
            piece: Delta::Text("draft".into()),
        },
        InferenceEvent::ArgumentDelta {
            at: BlockIndex {
                message: 0,
                block: 2,
            },
            fragment: "{}".into(),
        },
    ];
    let mut body = String::new();
    for event in &events {
        body.push_str(&gateway_protocol::event(event).unwrap());
    }
    body.push_str(&text_frame("m", "final"));
    let client = sse_client(body).await;
    let broker: &dyn InferenceBroker = &client;
    assert!(broker.supports_streaming());
    let (sink, seen) = record_events();
    let reply = broker.infer(prompt("m", "hi"), Some(sink)).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), events);
    assert_eq!(reply.visible_text(), "final");
    assert!(reply.pending_calls().is_empty());
}

#[tokio::test]
async fn accepted_stream_failures_after_visible_previews_never_resubmit_or_fall_back() {
    let failure = Error::phrased(ErrorCode::RateLimited).with_detail("internal provider detail");
    let error = gateway_protocol::error(&failure).unwrap();
    assert!(!error.contains("internal provider detail"));
    for (ending, expected) in [
        (String::new(), ErrorCode::MalformedResponse),
        (error, ErrorCode::RateLimited),
    ] {
        let mut body = gateway_protocol::event(&preview("visible")).unwrap();
        body.push_str(&ending);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        // Record every URL, including any attempt to use a legacy endpoint.
        let app = Router::new().fallback(move |method: Method, uri: Uri| {
            let mut requests = log.lock().unwrap();
            requests.push(format!("{method} {uri}"));
            let body = if requests.len() == 1 {
                body.clone()
            } else {
                ok_stream()
            };
            async move { ([(header::CONTENT_TYPE, "text/event-stream")], body) }
        });
        let client = client_for(app).await;
        let (sink, seen) = record_events();
        let err = client
            .infer(prompt("m", "hi"), Some(sink))
            .await
            .expect_err("failed stream");
        assert_eq!(err.code, expected);
        assert_eq!(*seen.lock().unwrap(), [preview("visible")]);
        assert_eq!(*requests.lock().unwrap(), ["POST /v1/infer"]);
    }
}

#[tokio::test]
async fn infer_rejects_wrong_versions_selectors_and_invalid_terminal_frames() {
    let reply = ok_stream();
    let wrong_version = reply.replace(r#""version":"1""#, r#""version":"2""#);
    let event = gateway_protocol::event(&preview("late")).unwrap();
    let error = gateway_protocol::error(&Error::phrased(ErrorCode::Overloaded)).unwrap();
    for (case, body) in [
        ("unsupported version", wrong_version),
        ("wrong selector", text_frame("other", "ok")),
        ("incomplete frame", reply.trim_end().to_owned()),
        (
            "invalid output",
            reply.replace(r#""assistant""#, r#""user""#),
        ),
        ("multiple responses", format!("{reply}{reply}")),
        ("preview after response", format!("{reply}{event}")),
        ("error after response", format!("{reply}{error}")),
        (
            "unknown failure",
            error.replace("overloaded", "unknown_code"),
        ),
        ("corrupt tail", format!("{reply}data: {{\n\n")),
        ("legacy sentinel", format!("{reply}data: [DONE]\n\n")),
    ] {
        let client = sse_client(body).await;
        let err = client.infer(prompt("m", "hi"), None).await.expect_err(case);
        assert_eq!(err.code, ErrorCode::MalformedResponse, "{case}: {err:?}");
    }
}
