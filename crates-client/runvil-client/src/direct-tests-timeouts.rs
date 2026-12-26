use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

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
