//! Tests for the startup deadline, pagination bounds, socket cleanup, and
//! secret scrubbing during connection setup.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::watch;

use super::tests::{await_failed_start, spawn_mcp_router};
use super::{State, run};
use crate::entry::RemoteEntry;

async fn closed_port_url(suffix: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let port = listener.local_addr().expect("has an address").port();
    drop(listener);
    format!("http://127.0.0.1:{port}{suffix}")
}

#[tokio::test]
async fn startup_deadline_retry_and_refused_or_html_handshake_reasons_hold() {
    const SECRET: &str = "ghp_secret_token_value_0042";
    // 1. Silent server fails within startup deadline
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
    let silent = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    let reason = await_failed_start("silent", url, Duration::from_millis(200)).await;
    assert!(reason.contains("did not finish starting"), "{reason}");
    silent.abort();

    // 2. Refused connection fails with handshake reason and strips URL secrets
    let refused_reason = await_failed_start(
        "closed",
        closed_port_url("/mcp").await,
        Duration::from_secs(10),
    )
    .await;
    assert!(refused_reason.contains("handshake"), "{refused_reason}");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    let secret_url = format!("http://{SECRET}@127.0.0.1:{port}/mcp/{SECRET}?key={SECRET}");
    let scrubbed = await_failed_start("secret", secret_url, Duration::from_secs(10)).await;
    assert!(scrubbed.contains("handshake"), "{scrubbed}");
    assert!(
        !scrubbed.contains(SECRET) && !scrubbed.contains("127.0.0.1"),
        "{scrubbed}"
    );

    // 3. Reverse-proxy 200 OK with text/html body on initialize fails handshake without leaking URL secret
    let html_app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(|| async {
            (
                StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, "text/html")],
                "<html><body>502 Bad Gateway</body></html>",
            )
        }),
    );
    let html_listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let html_addr = html_listener.local_addr().expect("addr");
    let html_srv = tokio::spawn(async move {
        let _ = axum::serve(html_listener, html_app).await;
    });
    let html_reason = await_failed_start(
        "html",
        format!("http://{html_addr}/mcp?key={SECRET}"),
        Duration::from_secs(5),
    )
    .await;
    assert!(html_reason.contains("handshake"), "{html_reason}");
    assert!(
        !html_reason.contains(SECRET) && !html_reason.contains("Bad Gateway"),
        "{html_reason}"
    );
    html_srv.abort();
}

#[tokio::test]
async fn a_failed_server_stays_failed_while_a_later_attempt_is_in_flight() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
    let (accepted, mut accepts) = watch::channel(0_usize);
    let silent = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
            accepted.send_modify(|count| *count += 1);
        }
    });
    let (state, mut watching) = watch::channel(State::Starting);
    let entry = RemoteEntry {
        url,
        headers: HashMap::new(),
    };
    let task = tokio::spawn(run(
        "silent".to_owned(),
        entry,
        Duration::from_secs(2),
        state,
    ));
    tokio::time::timeout(
        Duration::from_secs(30),
        watching.wait_for(|now| matches!(now, State::Failed(_))),
    )
    .await
    .expect("first deadline")
    .expect("sender alive");
    let before_retry = *accepts.borrow_and_update();
    tokio::time::timeout(
        Duration::from_secs(30),
        accepts.wait_for(|count| *count > before_retry),
    )
    .await
    .expect("retry connects")
    .expect("listener alive");

    match &*watching.borrow() {
        State::Failed(reason) => assert!(reason.contains("did not finish starting"), "{reason}"),
        other => panic!("expected Failed during retry, got {other:?}"),
    }
    task.abort();
    silent.abort();
}

#[test]
fn retry_delay_and_handshake_cause_behave_as_specified() {
    use std::any::TypeId;

    use rmcp::service::ClientInitializeError;
    use rmcp::transport::DynamicTransportError;

    use super::{handshake_cause, retry_delay};

    let delays: Vec<u64> = (0..8)
        .map(|failures| retry_delay(failures).as_secs())
        .collect();
    assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60]);

    let secret_url = "error sending request for url (http://host/mcp?key=ghp_secret)";
    let error = ClientInitializeError::TransportError {
        error: DynamicTransportError::from_parts(
            "streamable-http",
            TypeId::of::<()>(),
            secret_url.into(),
        ),
        context: "send initialize request".into(),
    };
    let cause = handshake_cause(&error);
    assert!(
        cause.contains("send initialize request") && !cause.contains("ghp_secret"),
        "{cause}"
    );
}

struct CollectingSubscriber {
    lines: Arc<std::sync::Mutex<Vec<String>>>,
}

struct FieldCollector(String);

impl tracing::field::Visit for FieldCollector {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        use std::fmt::Write as _;
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        use std::fmt::Write as _;
        let _ = write!(self.0, "{}={value} ", field.name());
    }
}

impl tracing::Subscriber for CollectingSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut collector = FieldCollector(String::new());
        event.record(&mut collector);
        self.lines.lock().expect("lock").push(collector.0);
    }
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

#[test]
fn rmcp_transport_error_logs_omit_url_secrets() {
    const SECRET: &str = "ghp_secret_in_url_9911";
    let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = CollectingSubscriber {
        lines: Arc::clone(&lines),
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");

    tracing::subscriber::with_default(subscriber, || {
        rt.block_on(async {
            let url = closed_port_url(&format!("/mcp?key={SECRET}")).await;
            let _ = await_failed_start("secret", url, Duration::from_secs(10)).await;
        });
    });

    let logged = lines.lock().expect("lock");
    assert!(
        logged.iter().all(|line| !line.contains(SECRET)),
        "tracing events must not leak URL secret: {logged:?}"
    );
}

#[tokio::test]
async fn both_post_methods_guard_startup_streams_and_keep_their_event_limits() {
    use super::{HttpClient, StartupGate, StartupGuard};
    use futures_util::StreamExt as _;
    use rmcp::transport::streamable_http_client::{
        StreamableHttpClient as _, StreamableHttpPostResponse,
    };

    let (url, server) = spawn_mcp_router(|_, _, _, mut headers| {
        headers.insert(
            "content-type",
            axum::http::HeaderValue::from_static("text/event-stream"),
        );
        (
            headers,
            "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n",
        )
            .into_response()
    })
    .await;
    let inner = reqwest::Client::new();
    for (limit, cancel) in [
        (None, true),
        (Some(1024), true),
        (None, false),
        (Some(8), false),
    ] {
        let (tx, startup) = watch::channel(StartupGate::Active);
        let guard = StartupGuard(Some(tx));
        let client = HttpClient {
            inner: inner.clone(),
            startup,
        };
        let message = serde_json::from_value(json!({"jsonrpc":"2.0", "id":1, "method":"ping"}))
            .expect("ping");
        let uri = Arc::from(url.as_str());
        let response = match limit {
            None => {
                client
                    .post_message(uri, message, None, None, HashMap::new())
                    .await
            }
            Some(bytes) => {
                client
                    .post_message_with_max_sse_event_size(
                        uri,
                        message,
                        None,
                        None,
                        HashMap::new(),
                        bytes,
                    )
                    .await
            }
        }
        .expect("SSE response");
        let StreamableHttpPostResponse::Sse(mut stream, id) = response else {
            panic!("expected an SSE stream");
        };
        assert_eq!(id.as_deref(), Some("sess-1"));
        if cancel {
            drop(guard);
            assert!(stream.next().await.is_none());
        } else {
            guard.disarm();
            let event = stream.next().await.expect("one event");
            assert_eq!(event.is_err(), limit.is_some());
        }
    }
    server.abort();
}

#[tokio::test]
async fn handshake_timeout_and_abort_close_hanging_tcp_and_sse_sockets() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    for send_sse_headers in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
        let addr = listener.local_addr().expect("addr");
        let accepted = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let (acc_s, cls_s) = (Arc::clone(&accepted), Arc::clone(&closed));
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                acc_s.fetch_add(1, Ordering::SeqCst);
                let cls = Arc::clone(&cls_s);
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    if send_sse_headers {
                        let _ = socket.read(&mut buf).await;
                        // lint-allow(drop-call-result): mock test server ignores client disconnect during SSE write
                        let _ = socket
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
                            )
                            .await;
                    }
                    loop {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => {
                                cls.fetch_add(1, Ordering::SeqCst);
                                break;
                            }
                            Ok(_) => {}
                        }
                    }
                });
            }
        });

        let _ = await_failed_start(
            "hang",
            format!("http://{addr}/mcp"),
            Duration::from_millis(200),
        )
        .await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while closed.load(Ordering::SeqCst) < accepted.load(Ordering::SeqCst)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(accepted.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            closed.load(Ordering::SeqCst),
            accepted.load(Ordering::SeqCst),
            "send_sse_headers={send_sse_headers}: timed-out handshake socket leaked open"
        );
        server.abort();
    }
}

#[tokio::test]
async fn tools_list_pagination_enforces_cursor_cycle_and_catalog_size_limits() {
    // 1. Immediate cursor repeat (`loop -> loop`) and 2-step cycle (`p0 -> p1 -> p0`) fail promptly
    for cursors in [vec!["loop", "loop"], vec!["p1", "p2", "p1"]] {
        let step = Arc::new(AtomicUsize::new(0));
        let step_c = Arc::clone(&step);
        let (url, server) = spawn_mcp_router(move |method, id, _body, headers| {
            if method == "tools/list" {
                let idx = step_c.fetch_add(1, Ordering::SeqCst);
                let next = cursors[idx.min(cursors.len() - 1)];
                (
                    StatusCode::OK,
                    headers,
                    axum::Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{ "name": format!("t_{idx}"), "inputSchema": { "type": "object" } }],
                            "nextCursor": next
                        }
                    })),
                )
                    .into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        })
        .await;
        let reason = await_failed_start("looping", url, Duration::from_secs(5)).await;
        assert!(
            reason.contains("cursor") || reason.contains("pagination"),
            "{reason}"
        );
        server.abort();
    }

    // 2. Oversized multi-page catalog, >2 MiB inputSchema, and >2 MiB outputSchema all fail promptly
    for (pages, schema_bytes, use_output_schema) in [
        (12_usize, 256 * 1024_usize, false),
        (1_usize, 2 * 1024 * 1024 + 64, false),
        (12_usize, 256 * 1024_usize, true),
        (1_usize, 2 * 1024 * 1024 + 64, true),
    ] {
        let page_counter = Arc::new(AtomicUsize::new(0));
        let pages_served = Arc::clone(&page_counter);
        let (url, server) = spawn_mcp_router(move |method, id, _body, headers| {
            if method == "tools/list" {
                let page = page_counter.fetch_add(1, Ordering::SeqCst);
                let pad = "x".repeat(schema_bytes);
                let tool = if use_output_schema {
                    json!({
                        "name": format!("tool_{page}"),
                        "description": "big",
                        "inputSchema": { "type": "object" },
                        "outputSchema": { "type": "object", "description": pad }
                    })
                } else {
                    json!({
                        "name": format!("tool_{page}"),
                        "description": "big",
                        "inputSchema": { "type": "object", "description": pad }
                    })
                };
                let mut result = json!({ "tools": [tool] });
                if page + 1 < pages {
                    result["nextCursor"] = json!(format!("p{}", page + 1));
                }
                (
                    StatusCode::OK,
                    headers,
                    axum::Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                )
                    .into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        })
        .await;
        let reason = await_failed_start("huge", url, Duration::from_secs(5)).await;
        assert!(
            reason.contains("catalog") || reason.contains("limit") || reason.contains("size"),
            "{reason}"
        );
        if pages > 1 {
            assert!(pages_served.load(Ordering::SeqCst) < pages);
        }
        server.abort();
    }
}
