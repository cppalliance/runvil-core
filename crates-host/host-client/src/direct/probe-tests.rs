//! Loopback checks for the paid request boundary and terminal reply evidence.

use std::fmt::Write;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use runvil_types::SecretString;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::transport::tests::spawn_mock;

fn model(root: &str, dialect: Dialect) -> Model {
    Model::with_endpoint(
        "fixture",
        dialect,
        &format!("{root}/private-route"),
        "reviewer",
        SecretString::new("private-token").unwrap(),
    )
    .unwrap()
}

async fn fixture(
    dialect: Dialect,
    status: StatusCode,
    body: impl Into<String>,
) -> (Model, Arc<AtomicUsize>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&requests);
    let body = body.into();
    // Count every path and method, including a redirected GET.
    let root = spawn_mock(Router::new().fallback(move || {
        let body = body.clone();
        seen.fetch_add(1, Ordering::SeqCst);
        async move { (status, [("location", "/private-next")], body) }
    }))
    .await;
    (model(&root, dialect), requests)
}

async fn once(model: &Model, requests: &AtomicUsize) -> Result<ToolProbeOutcome, Error> {
    let result = model
        .probe_tools(&InferenceOptions::default(), ProbeConsent::AllowCharge)
        .await;
    assert_eq!(requests.load(Ordering::SeqCst), 1, "{result:?}");
    result
}

fn call(index: u32, name: &str, args: &str) -> Value {
    json!({"index":index, "id":format!("c{index}"), "type":"function",
        "function":{"name":name,"arguments":args}})
}

fn completion(calls: &[Value], finish: &str) -> String {
    let chunk = json!({"choices":[{"index":0,
        "delta":{"content":"Here you go.","tool_calls":calls},"finish_reason":finish}],
        "usage":{"prompt_tokens":19,"completion_tokens":4,"total_tokens":23}});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

#[tokio::test]
async fn validates_before_sending_one_ping_and_accounts_for_usage() -> Result<(), Error> {
    let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
    let root = spawn_mock(
        Router::new().fallback(move |headers: HeaderMap, body: Bytes| {
            sent.send((headers, body)).unwrap();
            async { completion(&[call(0, "ping", "{}")], "tool_calls") }
        }),
    )
    .await;
    let model = model(&root, Dialect::OpenAi).with_max_output(NonZeroU32::new(64).unwrap());
    let invalid = InferenceOptions::default().with_max_tokens(NonZeroU32::new(65).unwrap());
    model
        .probe_tools(&invalid, ProbeConsent::AllowCharge)
        .await
        .unwrap_err();
    assert!(received.try_recv().is_err());

    let options = InferenceOptions::default().with_max_tokens(NonZeroU32::new(32).unwrap());
    let result = model
        .probe_tools(&options, ProbeConsent::AllowCharge)
        .await?;
    assert_eq!(result, ToolProbeOutcome::Supported);
    assert_eq!(model.pacer().rolling_tokens(), 19);
    let (headers, raw) = received.try_recv().unwrap();
    assert!(received.try_recv().is_err());
    assert_eq!(headers["authorization"], "Bearer private-token");
    let body: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(body["model"], "reviewer");
    assert_eq!(body["max_tokens"], 32);
    assert_eq!(
        body["messages"],
        json!([{"role":"user","content":"Call ping once."}])
    );
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    let ping = &body["tools"][0]["function"];
    assert_eq!(ping["name"], "ping");
    assert_eq!(
        ping["parameters"],
        json!({"type":"object","properties":{},"additionalProperties":false})
    );
    Ok(())
}

#[tokio::test]
async fn ambiguous_or_incomplete_replies_are_inconclusive() {
    let ping = call(0, "ping", "{}");
    let valid = completion(std::slice::from_ref(&ping), "tool_calls");
    for body in [
        completion(&[], "stop"),
        completion(&[call(0, "pong", "{}")], "tool_calls"),
        completion(&[call(0, "ping", r#"{"x":1}"#)], "tool_calls"),
        completion(&[call(0, "ping", "[")], "tool_calls"),
        completion(&[ping.clone(), call(1, "ping", "{}")], "tool_calls"),
        completion(std::slice::from_ref(&ping), "length"),
        completion(&[ping], "unknown"),
        valid.replace("data: [DONE]\n\n", ""),
        "data: not-json\n\n".to_owned(),
    ] {
        let (model, count) = fixture(Dialect::OpenAi, StatusCode::OK, &body).await;
        assert_eq!(
            once(&model, &count).await.unwrap(),
            ToolProbeOutcome::Inconclusive,
            "{body}"
        );
    }
    let (model, count) = fixture(Dialect::OpenAi, StatusCode::OK, valid).await;
    let capped = model.with_request_limits(Duration::from_secs(10), NonZeroU64::MIN);
    assert_eq!(
        once(&capped, &count).await.unwrap(),
        ToolProbeOutcome::Inconclusive
    );
}

#[tokio::test]
async fn provider_calls_alone_or_beside_ping_do_not_prove_support() {
    for (kinds, expected) in [
        (&["tool_use"][..], ToolProbeOutcome::Supported),
        (&["server_tool_use"][..], ToolProbeOutcome::Inconclusive),
        (
            &["tool_use", "server_tool_use"][..],
            ToolProbeOutcome::Inconclusive,
        ),
    ] {
        let mut events = vec![json!({"type":"message_start","message":{}})];
        for (index, kind) in kinds.iter().enumerate() {
            events.push(json!({"type":"content_block_start","index":index,
                "content_block":{"type":kind,"id":format!("id{index}"),"name":"ping","input":{}}}));
            events.push(json!({"type":"content_block_stop","index":index}));
        }
        events.push(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}));
        events.push(json!({"type":"message_stop"}));
        let mut body = String::new();
        for event in events {
            write!(body, "data: {event}\n\n").unwrap();
        }
        let (model, count) = fixture(Dialect::Anthropic, StatusCode::OK, body).await;
        assert_eq!(once(&model, &count).await.unwrap(), expected, "{kinds:?}");
    }
}

#[tokio::test]
async fn only_an_explicit_tools_rejection_proves_lack_of_support() {
    const REJECTION: &str = r#"{"error":{"code":"unsupported_parameter","param":"tools"}}"#;
    for dialect in [Dialect::OpenAi, Dialect::OpenAiResponses] {
        let (model, count) = fixture(dialect, StatusCode::BAD_REQUEST, REJECTION).await;
        assert_eq!(
            once(&model, &count).await.unwrap(),
            ToolProbeOutcome::Unsupported
        );
    }
    for (status, body, code) in [
        (
            400,
            r#"{"error":{"code":"invalid_function_parameters","param":"tools"}}"#,
            ErrorCode::Rejected,
        ),
        (
            400,
            r#"{"error":{"code":"unsupported_parameter","param":"tools[0].schema"}}"#,
            ErrorCode::Rejected,
        ),
        (
            400,
            "unsupported tools private-token private-route",
            ErrorCode::Rejected,
        ),
        (401, "private-token private-route", ErrorCode::Unavailable),
        (403, REJECTION, ErrorCode::Unavailable),
        (307, REJECTION, ErrorCode::Rejected),
        (429, REJECTION, ErrorCode::RateLimited),
        (503, REJECTION, ErrorCode::Overloaded),
        (500, REJECTION, ErrorCode::ServerError),
        (500, "overloaded private-token", ErrorCode::Overloaded),
    ] {
        let (model, count) =
            fixture(Dialect::OpenAi, StatusCode::from_u16(status).unwrap(), body).await;
        let error = once(&model, &count).await.unwrap_err();
        assert_eq!(error.code, code, "{status}");
        assert!(!format!("{error:?}").contains("private-"));
        if matches!(code, ErrorCode::RateLimited | ErrorCode::Overloaded) {
            let pacer = model.pacer();
            assert!(pacer.active_cooldown().is_some());
            time::pause();
            assert!(
                time::timeout(Duration::from_millis(100), pacer.acquire(1))
                    .await
                    .is_err()
            );
            time::resume();
        }
    }
    let (model, count) = fixture(Dialect::Anthropic, StatusCode::BAD_REQUEST, REJECTION).await;
    assert_eq!(
        once(&model, &count).await.unwrap_err().code,
        ErrorCode::Rejected
    );
}

#[tokio::test]
async fn timeout_after_sending_is_inconclusive_without_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let model =
        model(&root, Dialect::OpenAi).with_request_limits(Duration::from_secs(60), NonZeroU64::MAX);
    let mut requests = 0;
    let server = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        assert!(socket.read(&mut [0; 4096]).await.unwrap() > 0);
        requests += 1;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        listener.accept().await.unwrap()
    };
    let options = InferenceOptions::default();
    let outcome = tokio::select! {
        _ = server => panic!("repeated the paid request"),
        result = model.probe_tools(&options, ProbeConsent::AllowCharge) => result.unwrap(),
    };
    assert_eq!(requests, 1);
    assert_eq!(outcome, ToolProbeOutcome::Inconclusive);
}

#[tokio::test(start_paused = true)]
async fn queue_expiry_cannot_start_a_paid_post_even_if_the_permit_is_ready() {
    // A send would reject this invalid header before any socket I/O.
    let model = Model::with_endpoint(
        "fixture",
        Dialect::OpenAi,
        "http://127.0.0.1:1",
        "reviewer",
        SecretString::new("invalid\nheader").unwrap(),
    )
    .unwrap();
    let pacer = model.pacer();
    let mut sibling = pacer.acquire(1).await;
    sibling.note_headers_received(&HeaderMap::new());
    let start = time::Instant::now();
    sibling.note_retry_after(start, Duration::from_secs(65));
    let options = InferenceOptions::default();
    let check = model.probe_tools(&options, ProbeConsent::AllowCharge);
    tokio::pin!(check);
    assert!(
        time::timeout(Duration::from_secs(60), &mut check)
            .await
            .is_err()
    );
    sibling.note_retry_after(start + Duration::from_secs(60), Duration::from_secs(60));
    assert_eq!(check.await.unwrap(), ToolProbeOutcome::Inconclusive);
    assert_eq!(start.elapsed(), Duration::from_secs(120));
    assert_eq!(pacer.rolling_tokens(), 0);
}

#[tokio::test]
async fn stalled_bodies_share_the_post_deadline_and_preserve_known_rejections() {
    for (status, prefix) in [
        (429, "429 Too Many Requests\r\nRetry-After: 35"),
        (200, "200 OK"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let model = model(&root, Dialect::OpenAi)
            .with_request_limits(Duration::from_secs(180), NonZeroU64::MAX);
        let pacer = model.pacer();
        let options = InferenceOptions::default();
        let start = time::Instant::now();
        let check = model.probe_tools(&options, ProbeConsent::AllowCharge);
        tokio::pin!(check);
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert_ne!(socket.read(&mut [0; 4096]).await.unwrap(), 0);
            // Advance only while the peer deliberately withholds the response.
            time::pause();
            time::advance(Duration::from_secs(100)).await;
            time::resume();
            let reply = format!("HTTP/1.1 {prefix}\r\nContent-Length: 1024\r\n\r\nprivate-body");
            socket.write_all(reply.as_bytes()).await.unwrap();
            while pacer.active_cooldown().is_none() && !pacer.is_probed() {
                tokio::task::yield_now().await;
            }
            socket
        };
        let _socket = tokio::select! {
            result = &mut check => panic!("finished before the stall: {result:?}"),
            socket = time::timeout(Duration::from_secs(105), server) => socket.unwrap(),
        };
        time::pause();
        let result = time::timeout(Duration::from_secs(21), check).await.unwrap();
        time::resume();
        assert!((120..=121).contains(&start.elapsed().as_secs()));
        if status == 429 {
            let error = result.unwrap_err();
            assert_eq!(error.code, ErrorCode::RateLimited);
            assert!(!format!("{error:?}").contains("private-"));
            let remaining = pacer.active_cooldown().unwrap();
            assert!((14..=15).contains(&remaining.as_secs()), "{remaining:?}");
        } else {
            assert_eq!(result.unwrap(), ToolProbeOutcome::Inconclusive);
            assert!(pacer.is_probed());
        }
    }
}

#[test]
fn probe_contract_is_shareable_and_outcomes_round_trip() {
    fn shared<T: Send + Sync + Copy + Eq>() {}
    shared::<ProbeConsent>();
    shared::<ToolProbeOutcome>();
    for (outcome, name) in [
        (ToolProbeOutcome::Supported, "supported"),
        (ToolProbeOutcome::Unsupported, "unsupported"),
        (ToolProbeOutcome::Inconclusive, "inconclusive"),
    ] {
        assert_eq!(serde_json::to_value(outcome).unwrap(), name);
        assert_eq!(
            serde_json::from_value::<ToolProbeOutcome>(json!(name)).unwrap(),
            outcome
        );
    }
}
