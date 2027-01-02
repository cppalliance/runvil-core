use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

fn fixture() -> Client {
    Model::with_endpoint(
        "fixture",
        Dialect::OpenAi,
        "http://127.0.0.1:1",
        "reviewer",
        SecretString::new("fixture").unwrap(),
    )
    .unwrap()
    .client
}

#[tokio::test(start_paused = true)]
async fn rejected_posts_age_header_waits_but_start_body_hints_when_available() {
    for (header, reset, body, remaining) in [
        (Some("35"), None, "", 33),
        (Some("35"), Some("35s"), r#"{"message":"Retry in 50s"}"#, 33),
        (None, Some("35s"), "", 33),
        (None, None, r#"{"message":"Retry in 35s"}"#, 35),
        (Some("1"), Some("1s"), "", 0),
        (Some("66"), Some("66s"), "", 63),
    ] {
        let client = fixture();
        let mut response = axum::http::Response::builder().status(429);
        if let Some(hint) = header {
            response = response.header("retry-after", hint);
        }
        if let Some(reset) = reset {
            response = response
                .header("x-ratelimit-remaining-requests", "0")
                .header("x-ratelimit-reset-requests", reset);
        }
        let response = reqwest::Response::from(response.body("").unwrap());
        let pacer = client.pacer();
        let rejected = Rejection::new(&client, &response, pacer.acquire(1).await, None).unwrap();
        time::advance(Duration::from_secs(2)).await;
        let (error, retry) = rejected.finish(body.as_bytes(), None, client.dialect());
        assert_eq!(error.code, ErrorCode::RateLimited);
        assert_eq!(retry, None);
        let wait = Duration::from_secs(remaining);
        assert_eq!(pacer.active_cooldown().unwrap_or_default(), wait);
        let start = time::Instant::now();
        let _permit = pacer.acquire(1).await;
        assert_eq!(start.elapsed(), wait, "reset: {reset:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn inference_uses_one_jittered_wait_and_checks_eligibility_before_aging() {
    for (hint, body, attempt, retryable) in [
        ("35", "", 0, true),
        ("66", "", 0, false),
        ("35", "", 3, false),
        ("35", "Quota limit: 0, please retry in 2 seconds.", 0, false),
    ] {
        let client = fixture();
        let response = reqwest::Response::from(
            axum::http::Response::builder()
                .status(429)
                .header("retry-after", hint)
                .body("")
                .unwrap(),
        );
        let pacer = client.pacer();
        let rejected = Rejection::new(&client, &response, pacer.acquire(1).await, None).unwrap();
        time::advance(Duration::from_secs(2)).await;
        let (error, retry) = rejected.finish(body.as_bytes(), Some(attempt), client.dialect());
        assert_eq!(retry.is_some(), retryable);
        if !body.is_empty() {
            assert_eq!(error.code, ErrorCode::QuotaExhausted);
        }
        let remaining = pacer.active_cooldown().unwrap();
        if let Some(at) = retry {
            assert_eq!(at - time::Instant::now(), remaining);
            assert!((33_250..33_750).contains(&remaining.as_millis()));
        } else {
            assert_eq!(remaining.as_secs(), if hint == "66" { 63 } else { 33 });
        }
    }
}

#[tokio::test(start_paused = true)]
async fn canceling_a_rejection_drops_the_reservation_but_retains_the_header_wait() {
    let client = fixture();
    let response = reqwest::Response::from(
        axum::http::Response::builder()
            .status(503)
            .header("retry-after", "35")
            .body("")
            .unwrap(),
    );
    let pacer = client.pacer();
    let rejected = Rejection::new(&client, &response, pacer.acquire(10).await, None).unwrap();
    assert_eq!(pacer.active_cooldown(), Some(Duration::from_secs(35)));
    time::advance(Duration::from_secs(2)).await;
    drop(rejected);
    assert_eq!(pacer.rolling_tokens(), 0);
    assert_eq!(pacer.active_cooldown(), Some(Duration::from_secs(33)));
}

#[tokio::test(start_paused = true)]
async fn inference_keeps_reading_a_progressing_reply_past_two_minutes() {
    let client = fixture();
    let mut chunks = [
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ].into_iter();
    let start = time::Instant::now();
    let mut permit = client.pacer().acquire(1).await;
    permit.note_headers_received(&HeaderMap::new());
    let reply = read_reply(
        &client,
        "reviewer".into(),
        async || {
            InferencePhase::ReplyBody
                .receive(Duration::from_secs(90), async {
                    time::sleep(Duration::from_secs(70)).await;
                    Ok(chunks.next().map(Bytes::from))
                })
                .await
        },
        None,
        Instant::now(),
        &mut permit,
    )
    .await;
    reply.unwrap();
    assert!(start.elapsed() > Duration::from_secs(120));
}

async fn check_timeout(prefix: &str, reason: &str, detail: &str) {
    let wait = Duration::from_millis(500);
    for via_reqwest in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}/private-route", listener.local_addr().unwrap());
        let mut model = Model::with_endpoint(
            "openai",
            Dialect::OpenAi,
            &root,
            "m",
            SecretString::new("private-key").unwrap(),
        )
        .unwrap();
        if via_reqwest {
            model.client.http = HttpClient::builder()
                .no_proxy()
                .timeout(wait)
                .build()
                .unwrap();
        } else {
            model = model.with_request_limits(wait, NonZeroU64::MAX);
        }

        let mut requests = 0;
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            requests += 1;
            socket.write_all(prefix.as_bytes()).await.unwrap();
            // Keep the response open and catch any second attempt.
            listener.accept().await.unwrap()
        };
        let mut call = model.infer("private-prompt");
        let previews = Arc::new(AtomicUsize::new(0));
        if !via_reqwest {
            let seen = Arc::clone(&previews);
            call = call.on_event(Arc::new(move |event| {
                if let Some(StreamDelta::Text(_)) = event.into_delta() {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        let error = tokio::select! {
            _ = server => panic!("retried after {reason} timeout"),
            result = call.into_future() => result.unwrap_err(),
        };
        assert_eq!(requests, 1);
        assert_eq!(error.code, ErrorCode::Timeout);
        assert_eq!(error.facts[&ErrorFact::Reason], reason);
        assert_eq!(error.prose, detail);
        let cause = error.message.strip_prefix(&error.prose).unwrap();
        if via_reqwest {
            assert!(cause.contains("timed out"), "{error:?}");
        } else {
            assert_eq!(cause, ": deadline has elapsed");
        }
        assert!(!format!("{error:?}").contains("private-"));

        let accepted = reason == "inference_reply_body";
        assert_eq!(model.pacer().rolling_tokens() > 0, accepted);
        assert_eq!(
            previews.load(Ordering::SeqCst),
            usize::from(accepted && !via_reqwest)
        );
    }
}

#[tokio::test]
async fn timeout_waiting_for_inference_headers() {
    check_timeout(
        "",
        "inference_headers",
        "Timed out waiting for the model to respond.",
    )
    .await;
}

#[tokio::test]
async fn timeout_reading_an_inference_error_body() {
    check_timeout(
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 35\r\nContent-Length: 1024\r\n\r\nprivate-error",
        "inference_error_body",
        "Timed out reading the server's error response.",
    )
    .await;
}

#[tokio::test]
async fn accepted_inference_timeout_after_done_never_retries() {
    check_timeout(
        concat!(
            "HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"private-answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ),
        "inference_reply_body",
        "Timed out while receiving the model's answer.",
    )
    .await;
}
