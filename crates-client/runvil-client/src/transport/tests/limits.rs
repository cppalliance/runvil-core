//! The bounds and refusals: the disabled sentinel, the byte caps on both
//! paths, the per-receive timeout, and the malformed or cut-off stream.

use std::num::NonZeroU64;
use std::time::Duration;

use super::*;

#[tokio::test]
async fn infer_on_a_disabled_client_is_an_unavailable_error() {
    // F14: a disabled client never touches the network.
    let client = GatewayClient::disabled();
    let err = client
        .infer(prompt("m", "hi"), None)
        .await
        .expect_err("a disabled client cannot complete");
    assert_eq!(err.code, ErrorCode::Unavailable);
    assert_eq!(
        err.to_string(),
        "model access is turned off or not configured"
    );
}

#[tokio::test]
async fn backend_error_prose_is_body_free_and_the_message_holds_the_escaped_body() {
    use axum::Router;
    use axum::routing::post;

    // A non-success body holding control characters and a would-be secret.
    async fn handler() -> (axum::http::StatusCode, String) {
        (
            axum::http::StatusCode::BAD_GATEWAY,
            "forged\nlog: super-secret".to_owned(),
        )
    }
    let app = Router::new().route("/v1/infer", post(handler));
    let client = client_for(app).await;
    let err = client
        .infer(prompt("m", "hi"), None)
        .await
        .expect_err("a 502 must surface as a classified failure");

    // F5: the prose the model reads names only the code and the status,
    // never the raw body.
    assert_eq!(err.code, ErrorCode::ServerError);
    let shown = &err.prose;
    assert_eq!(
        shown,
        "the model backend reported a fault of its own (status 502)"
    );
    assert!(
        !shown.contains("super-secret") && !shown.contains('\n'),
        "the raw body must not appear in the prose, got {shown}"
    );
    // The bounded, control-escaped body is in the message only.
    let body = err
        .message
        .strip_prefix(&format!("{shown}: "))
        .expect("the message holds the body");
    assert!(
        body.contains("\\n"),
        "control chars must be escaped, got {body}"
    );
    assert!(
        !err.message.contains('\n'),
        "no raw newline in the diagnostic message"
    );
}

#[tokio::test]
async fn infer_refuses_a_success_stream_over_the_size_cap() {
    // F14 (body-size, success path): a 200 stream larger than the cap is
    // refused as the bytes arrive, before any further parsing.
    let client = sse_client(ok_stream()).await.with_request_limits(
        DEFAULT_RECEIVE_TIMEOUT,
        NonZeroU64::new(8).expect("non-zero cap"),
    );
    let err = client
        .infer(prompt("m", "hi"), None)
        .await
        .expect_err("an oversize stream must be refused");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    assert_eq!(
        err.to_string(),
        "the model backend sent a reply that could not be understood: \
         response stream exceeds the 8-byte limit"
    );
}

#[tokio::test]
async fn infer_refuses_a_backend_error_body_over_the_size_cap() {
    // F14 (body-size, error path): a non-success body larger than the cap is
    // also refused before it is buffered.
    let base = spawn_raw_gateway(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "this backend error body is definitely longer than eight bytes",
    )
    .await;
    let client = keyed_client(&base).with_request_limits(
        DEFAULT_RECEIVE_TIMEOUT,
        NonZeroU64::new(8).expect("non-zero cap"),
    );
    let err = client
        .infer(prompt("m", "hi"), None)
        .await
        .expect_err("an oversize error body must be refused");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    assert_eq!(err.message, err.prose, "the refused body is never kept");
}

#[tokio::test]
async fn a_request_past_the_timeout_is_a_timeout_failure() {
    use axum::Router;
    use axum::routing::post;

    // The timeout bounds the wait for the response headers; a gateway that
    // never answers within it fails as Timeout.
    async fn stall() -> (axum::http::StatusCode, String) {
        std::future::pending().await
    }
    let app = Router::new().route("/v1/infer", post(stall));
    let client = client_for(app).await.with_request_limits(
        Duration::from_millis(50),
        NonZeroU64::new(1024).expect("non-zero cap"),
    );
    let err = client
        .infer(prompt("m", "hi"), None)
        .await
        .expect_err("a stalled gateway must time out");
    assert_eq!(
        err.code,
        ErrorCode::Timeout,
        "the timeout must be recognizable: {err:?}"
    );
}

/// Reads one request through its body, so answering and closing never
/// resets a connection that still holds unread bytes.
async fn read_request(sock: &mut tokio::net::TcpStream) {
    use tokio::io::AsyncReadExt;

    let mut request = Vec::new();
    let mut buf = [0u8; 1024];
    while let Ok(read @ 1..) = sock.read(&mut buf).await {
        request.extend_from_slice(&buf[..read]);
        let text = String::from_utf8_lossy(&request);
        let Some(end) = text.find("\r\n\r\n") else {
            continue;
        };
        let length = text[..end]
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if request.len() >= end + 4 + length {
            assert!(text.starts_with("POST /v1/infer HTTP/1.1\r\n"));
            return;
        }
    }
}

/// Serves one completion as a chunked SSE response written piece by piece,
/// each after its pause, and returns the `/v1` base. With `stall` the body
/// is never terminated and the socket stays open.
async fn spawn_paced_gateway(pieces: Vec<(Duration, String)>, stall: bool) -> String {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        // Small paced writes must leave at once, not wait on Nagle.
        let _ = sock.set_nodelay(true);
        read_request(&mut sock).await;
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                    Transfer-Encoding: chunked\r\n\r\n";
        if sock.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        for (pause, piece) in pieces {
            tokio::time::sleep(pause).await;
            let frame = format!("{:x}\r\n{piece}\r\n", piece.len());
            if sock.write_all(frame.as_bytes()).await.is_err() {
                return;
            }
        }
        if stall {
            std::future::pending::<()>().await;
        }
        let _sent = sock.write_all(b"0\r\n\r\n").await.is_ok();
    });
    format!("http://{addr}/v1")
}

/// A keyed client for `base` whose timeout is `budget`.
fn budgeted_client(base: &str, budget: Duration) -> GatewayClient {
    keyed_client(base).with_request_limits(budget, NonZeroU64::new(1024 * 1024).expect("non-zero"))
}

#[tokio::test]
async fn a_steady_stream_longer_than_the_timeout_completes() {
    let gap = Duration::from_millis(50);
    let mut pieces: Vec<(Duration, String)> = (0..5)
        .map(|_| (gap, gateway_protocol::event(&preview("tick")).unwrap()))
        .collect();
    pieces.push((gap, text_frame("m", &"tick".repeat(5))));
    let base = spawn_paced_gateway(pieces, false).await;
    let completion = budgeted_client(&base, Duration::from_millis(100))
        .infer(prompt("m", "hi"), None)
        .await
        .expect("a stream that keeps arriving is not timed out");
    assert_eq!(completion.visible_text(), "tick".repeat(5));
}

#[tokio::test]
async fn a_single_event_trickled_past_the_timeout_completes() {
    let event = gateway_protocol::event(&preview("trickled")).unwrap();
    let gap = Duration::from_millis(30);
    let step = event.len().div_ceil(10);
    let mut pieces: Vec<(Duration, String)> = event
        .as_bytes()
        .chunks(step)
        .map(|piece| (gap, String::from_utf8(piece.to_vec()).expect("ASCII event")))
        .collect();
    assert!(pieces.len() >= 9, "the event arrives in about ten pieces");
    pieces.push((gap, text_frame("m", "trickled")));
    let base = spawn_paced_gateway(pieces, false).await;
    let completion = budgeted_client(&base, Duration::from_millis(100))
        .infer(prompt("m", "hi"), None)
        .await
        .expect("every received piece restarts the timeout");
    assert_eq!(completion.visible_text(), "trickled");
}

#[tokio::test]
async fn a_stream_that_stalls_after_the_headers_is_a_timeout_failure() {
    let pieces = vec![(
        Duration::ZERO,
        gateway_protocol::event(&preview("half")).unwrap(),
    )];
    let base = spawn_paced_gateway(pieces, true).await;
    let err = budgeted_client(&base, Duration::from_millis(100))
        .infer(prompt("m", "hi"), None)
        .await
        .expect_err("a stream that stops arriving must time out");
    assert_eq!(
        err.code,
        ErrorCode::Timeout,
        "the timeout must be recognizable: {err:?}"
    );
}

#[tokio::test]
async fn a_disconnect_after_a_live_preview_is_a_transport_failure_without_replay() {
    use tokio::io::AsyncWriteExt;
    use tokio::sync::mpsc;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = budgeted_client(&format!("http://{addr}/v1"), Duration::from_secs(2));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink: EventSink = Arc::new(move |event| tx.send(event).unwrap());
    let mut turn = client.infer(prompt("m", "hi"), Some(sink));
    let interrupt = async {
        let (mut sock, _) = listener.accept().await.unwrap();
        read_request(&mut sock).await;
        let event = gateway_protocol::event(&preview("visible")).unwrap();
        let wire = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
             Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{event}\r\n",
            event.len()
        );
        sock.write_all(wire.as_bytes()).await.unwrap();
        // Wait until the preview reaches the caller, then drop the socket
        // before the terminating zero-length HTTP chunk.
        assert_eq!(rx.recv().await, Some(preview("visible")));
        drop(sock);
    };
    tokio::select! {
        () = interrupt => {}
        result = &mut turn => panic!("turn ended before the disconnect: {result:?}"),
    }
    tokio::select! {
        result = turn => assert_eq!(result.unwrap_err().code, ErrorCode::Transport),
        _ = listener.accept() => panic!("the accepted turn was resubmitted"),
    }
}

#[tokio::test]
async fn a_response_frame_still_needs_eof() {
    let base = spawn_paced_gateway(vec![(Duration::ZERO, ok_stream())], true).await;
    let err = budgeted_client(&base, Duration::from_millis(100))
        .infer(prompt("m", "hi"), None)
        .await
        .expect_err("a response alone cannot prove it is the last frame");
    assert_eq!(err.code, ErrorCode::Timeout);
}

#[tokio::test]
async fn a_body_read_timeout_is_a_timeout_failure() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // The catalog fetch builds a failed error-body read through the same
    // helper as a send failure, so a timeout during that read is still a
    // `Timeout`. The server answers a 500 with a large promised body, then
    // stalls.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let header = "HTTP/1.1 500 Internal Server Error\r\n\
                 Content-Length: 1000000\r\n\r\nabc";
            if sock.write_all(header.as_bytes()).await.is_ok() {
                std::future::pending::<()>().await;
            }
        }
    });
    let response = reqwest::Client::new()
        .get(format!("http://{addr}/models"))
        .timeout(Duration::from_millis(50))
        .send()
        .await
        .expect("the headers arrive before the stall");
    let read = response
        .bytes()
        .await
        .expect_err("the body read stalls past the timeout");
    assert!(read.is_timeout(), "reqwest reports the read as a timeout");

    let read_text = read.to_string();
    let err = from_reqwest(read);
    assert_eq!(
        err.code,
        ErrorCode::Timeout,
        "a timed-out body read is a Timeout: {err:?}"
    );
    assert_eq!(err.prose, "the model backend did not answer in time");
    assert!(
        err.message.contains(&read_text) && !err.prose.contains(&read_text),
        "the reqwest error is kept in the message only: {err:?}"
    );
}

#[tokio::test]
async fn a_refused_connection_is_a_transport_failure() {
    // Bind a port, then drop the listener so nothing accepts on it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let err = keyed_client(&format!("http://{addr}/v1"))
        .infer(prompt("m", "hi"), None)
        .await
        .expect_err("nothing listens on the port");
    assert_eq!(err.code, ErrorCode::Transport);
    assert_eq!(err.prose, "the connection to the model backend failed");
    assert!(
        err.message.starts_with(&format!("{}: ", err.prose)),
        "the connection error joins the message: {err:?}"
    );
}

async fn rejecting_gateway(status: u16) -> GatewayClient {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stalled, _) = listener.accept().await.unwrap();
        read_request(&mut stalled).await;
        let head =
            format!("HTTP/1.1 {status} Busy\r\nRetry-After: 35\r\nContent-Length: 8\r\n\r\n");
        stalled.write_all(head.as_bytes()).await.unwrap();

        let (mut sibling, _) = listener.accept().await.unwrap();
        read_request(&mut sibling).await;
        let body = ok_stream();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        sibling.write_all(reply.as_bytes()).await.unwrap();
    });
    keyed_client(&format!("http://{addr}/v1"))
}

async fn assert_sibling_cooldown(client: &GatewayClient, start: time::Instant) {
    client
        .clone()
        .infer(prompt("m", "sibling"), None)
        .await
        .unwrap();
    assert!((Duration::from_secs(35)..Duration::from_secs(36)).contains(&start.elapsed()));
}

#[tokio::test(start_paused = true)]
async fn oversized_gateway_rejection_preserves_sibling_cooldown() {
    let client = rejecting_gateway(429).await;
    let limited = client
        .clone()
        .with_request_limits(DEFAULT_RECEIVE_TIMEOUT, NonZeroU64::MIN);
    let start = time::Instant::now();
    let error = limited.infer(prompt("m", "hi"), None).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::MalformedResponse);
    assert_sibling_cooldown(&client, start).await;
}

#[tokio::test(start_paused = true)]
async fn timed_out_gateway_rejection_preserves_sibling_cooldown() {
    let client = rejecting_gateway(503).await;
    let limited = client
        .clone()
        .with_request_limits(Duration::from_secs(2), NonZeroU64::MAX);
    let start = time::Instant::now();
    let error = limited.infer(prompt("m", "hi"), None).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout);
    assert_sibling_cooldown(&client, start).await;
}

#[tokio::test(start_paused = true)]
async fn canceled_gateway_rejection_preserves_sibling_cooldown() {
    let client = rejecting_gateway(529).await;
    let start = time::Instant::now();
    let turn = client.infer(prompt("m", "hi"), None);
    time::timeout(Duration::from_secs(1), turn)
        .await
        .expect_err("cancel while reading");
    assert_sibling_cooldown(&client, start).await;
}

#[tokio::test(start_paused = true)]
async fn gateway_retries_503_exponentially_and_fails_fast_when_retry_after_exceeds_65s() {
    use axum::Router;
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. 503 Overloaded retries 3 times with 1s, 2s, 4s exponential backoff and succeeds on attempt 4.
    let overloaded_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let overloaded_cb = std::sync::Arc::clone(&overloaded_calls);
    let overloaded_app = Router::new().route(
        "/v1/infer",
        post(move || {
            let calls = std::sync::Arc::clone(&overloaded_cb);
            async move {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n <= 3 {
                    (StatusCode::SERVICE_UNAVAILABLE, "temporarily overloaded").into_response()
                } else {
                    ([(header::CONTENT_TYPE, "text/event-stream")], ok_stream()).into_response()
                }
            }
        }),
    );
    let overloaded_client = client_for(overloaded_app).await;
    let start = tokio::time::Instant::now();
    let completion = overloaded_client
        .infer(prompt("m", "hi"), None)
        .await
        .expect("4th attempt succeeds");
    let elapsed_ms = start.elapsed().as_millis();
    assert_eq!(overloaded_calls.load(Ordering::SeqCst), 4);
    assert_eq!(completion.visible_text(), "ok");
    assert!(
        (7_000..=8_600).contains(&elapsed_ms),
        "expected 1s + 2s + 4s + jitter, got {elapsed_ms}ms"
    );

    // 2. Retry-After > 65s fails immediately on attempt 1 without sleeping, while still
    // publishing a 65s cooldown and AIMD step-up so waiting siblings do not stampede.
    let long_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let long_cb = std::sync::Arc::clone(&long_calls);
    let long_app = Router::new().route(
        "/v1/infer",
        post(move || {
            let calls = std::sync::Arc::clone(&long_cb);
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, "66")],
                        "rate limit hit",
                    )
                        .into_response()
                } else {
                    ([(header::CONTENT_TYPE, "text/event-stream")], ok_stream()).into_response()
                }
            }
        }),
    );
    let long_client = client_for(long_app).await;
    let long_start = tokio::time::Instant::now();
    let sibling_client = long_client.clone();
    let sibling = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        sibling_client
            .infer(prompt("m", "sibling"), None)
            .await
            .expect("sibling succeeds after 65s cooldown");
        long_start.elapsed()
    });
    let err = long_client
        .infer(prompt("m", "hi"), None)
        .await
        .expect_err("Retry-After > 65s must fail fast");
    assert_eq!(err.code, ErrorCode::RateLimited);
    assert_eq!(long_calls.load(Ordering::SeqCst), 1);
    assert!(long_start.elapsed() < Duration::from_millis(50));
    let sibling_elapsed = sibling.await.expect("sibling joined");
    assert!(
        sibling_elapsed >= Duration::from_secs(65),
        "non-retried 429 must still hold waiting sibling behind 65s cooldown: {sibling_elapsed:?}"
    );
    assert_eq!(long_calls.load(Ordering::SeqCst), 2);

    // 3. Catalog fetch retries transient 502 and succeeds on attempt 2.
    let catalog_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let catalog_cb = std::sync::Arc::clone(&catalog_calls);
    let catalog_app = Router::new().route(
        "/v1/models",
        get(move || {
            let calls = std::sync::Arc::clone(&catalog_cb);
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    (StatusCode::BAD_GATEWAY, "upstream 502").into_response()
                } else {
                    axum::Json(serde_json::json!({
                        "object": "list",
                        "data": [{
                            "id": "m1",
                            "kind": "chat",
                            "description": "ok",
                            "context": 8192,
                            "thinking": "never"
                        }]
                    }))
                    .into_response()
                }
            }
        }),
    );
    let catalog_client = client_for(catalog_app).await;
    let models = catalog_client
        .fetch_models()
        .await
        .expect("catalog retries 502");
    assert_eq!(catalog_calls.load(Ordering::SeqCst), 2);
    assert_eq!(models.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn gateway_paces_concurrent_clones_per_model_without_blocking_other_models() {
    use axum::Router;
    use axum::extract::Json;
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fast_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let fast_cb = std::sync::Arc::clone(&fast_calls);
    let app = Router::new().route(
        "/v1/infer",
        post(move |Json(body): Json<Value>| {
            let fast = std::sync::Arc::clone(&fast_cb);
            async move {
                let model = body["model"].as_str().unwrap_or_default();
                if model == "cloud-fast" {
                    let n = fast.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        let mut headers = HeaderMap::new();
                        headers.insert(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("text/event-stream"),
                        );
                        headers
                            .insert("x-ratelimit-limit-tokens", HeaderValue::from_static("5000"));
                        headers.insert(
                            "x-ratelimit-remaining-tokens",
                            HeaderValue::from_static("1"),
                        );
                        headers.insert(
                            "x-ratelimit-reset-tokens",
                            HeaderValue::from_static("300ms"),
                        );
                        return (StatusCode::OK, headers, text_frame(model, "ok")).into_response();
                    }
                }
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    text_frame(model, "ok"),
                )
                    .into_response()
            }
        }),
    );

    let client = client_for(app).await;
    let t0 = tokio::time::Instant::now();
    client
        .infer(prompt("cloud-fast", "hi"), None)
        .await
        .expect("first cloud-fast call");

    // Another model on the same GatewayClient proceeds immediately without waiting 300ms.
    let local_start = tokio::time::Instant::now();
    client
        .clone()
        .infer(prompt("local-qwen", "hi"), None)
        .await
        .expect("local-qwen call unblocked");
    assert!(local_start.elapsed() < Duration::from_millis(50));

    // A clone calling `cloud-fast` honors the shared proactive reset window and 1s min_gap.
    client
        .clone()
        .infer(prompt("cloud-fast", "hi"), None)
        .await
        .expect("second cloud-fast call paced");
    assert!(t0.elapsed() >= Duration::from_secs(1));
    assert_eq!(fast_calls.load(Ordering::SeqCst), 2);

    // Concurrent cold-start probes and 1s pacers on two distinct models never block each other.
    let slow_model_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let slow_cb = std::sync::Arc::clone(&slow_model_calls);
    let fast_model_times = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u128>::new()));
    let fast_times_cb = std::sync::Arc::clone(&fast_model_times);
    let iso_t0 = tokio::time::Instant::now();
    let iso_app = Router::new().route(
        "/v1/infer",
        post(move |Json(body): Json<Value>| {
            let slow = std::sync::Arc::clone(&slow_cb);
            let fast_times = std::sync::Arc::clone(&fast_times_cb);
            async move {
                let model = body["model"].as_str().expect("public selector");
                if model == "provider-a/slow-probe" {
                    if slow.fetch_add(1, Ordering::SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_secs(4)).await;
                    }
                } else if model == "provider-b/fast-model" {
                    fast_times
                        .lock()
                        .expect("lock")
                        .push(iso_t0.elapsed().as_millis());
                }
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    text_frame(model, "ok"),
                )
                    .into_response()
            }
        }),
    );
    let iso_client = client_for(iso_app).await;
    let c_slow1 = iso_client.clone();
    let s1 = tokio::spawn(async move {
        c_slow1
            .infer(prompt("provider-a/slow-probe", "s1"), None)
            .await
            .expect("s1");
        iso_t0.elapsed().as_millis()
    });
    let c_slow2 = iso_client.clone();
    let s2 = tokio::spawn(async move {
        c_slow2
            .infer(prompt("provider-a/slow-probe", "s2"), None)
            .await
            .expect("s2");
        iso_t0.elapsed().as_millis()
    });
    let c_fast1 = iso_client.clone();
    let f1 = tokio::spawn(async move {
        c_fast1
            .infer(prompt("provider-b/fast-model", "f1"), None)
            .await
            .expect("f1");
    });
    let c_fast2 = iso_client.clone();
    let f2 = tokio::spawn(async move {
        c_fast2
            .infer(prompt("provider-b/fast-model", "f2"), None)
            .await
            .expect("f2");
    });

    let (s1_res, s2_res, f1_res, f2_res) = tokio::join!(s1, s2, f1, f2);
    f1_res.expect("f1");
    f2_res.expect("f2");
    let (s1_ms, s2_ms) = (s1_res.expect("s1"), s2_res.expect("s2"));
    let mut b_times = fast_model_times.lock().expect("lock").clone();
    b_times.sort_unstable();
    assert!(
        b_times[0] < 50 && (950..=1_100).contains(&b_times[1]),
        "provider-b/fast-model ran at ~0ms and ~1s without waiting on provider-a's 4s probe: {b_times:?}"
    );
    assert!((3_950..=4_150).contains(&s1_ms) && (3_950..=4_150).contains(&s2_ms));
}
