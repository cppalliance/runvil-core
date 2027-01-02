use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use runvil_context::InferenceResponse;
use runvil_types::{Error, ErrorCode, ErrorFact, SecretString};
use serde_json::Value;
use tokio::sync::{Notify, mpsc};
use tokio::time::{self, Instant};

use crate::transport::tests::spawn_mock;
use crate::{BaseUrl, Broker, BrokerPool, Client, Endpoint, Model, provider_by_name};

const OK: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n"
);

fn endpoint(id: &str, root: &str, key: Option<&str>) -> Endpoint {
    Endpoint::new(
        id,
        provider_by_name("openai").expect("provider"),
        BaseUrl::new(root).expect("root"),
        key.map(|key| SecretString::new(key).expect("key")),
    )
    .expect("endpoint")
}

async fn send(model: &Model) -> Result<InferenceResponse, Error> {
    model.infer("Hello").await
}

fn pressure(pool: &BrokerPool, root: &str) {
    for index in 0..80 {
        let route = endpoint("other", root, Some(&format!("other-{index}")));
        pool.client(route)
            .expect("other client")
            .model("m")
            .expect("other model");
    }
}

#[test]
fn pool_is_lazy_and_groups_quota_by_service_and_credential() {
    let pool = BrokerPool::default();
    let key = Some("private-test-key");
    let root = "https://API.Example.org.:443/v1";
    let route = endpoint("primary", root, key);
    assert!(
        pool.client(route.clone())
            .expect("client")
            .model("")
            .is_err()
    );
    assert!(pool.has_http());
    let first = pool
        .client(route.clone())
        .expect("client")
        .model("one")
        .expect("model");
    let same = |url, key| {
        let other = pool
            .client(endpoint("alias", url, key))
            .expect("client")
            .model("two")
            .expect("model");
        std::ptr::eq(first.pacer(), other.pacer())
    };
    assert!(same("https://api.example.org/another/v1", key));
    assert!(!same("https://api.example.com/v1", key));
    assert!(!same(root, Some("rotated")));
    assert!(!same(root, None));
    let standalone = Model::from_endpoint(route, "one").expect("standalone");
    assert!(!std::ptr::eq(first.pacer(), standalone.pacer()));
    let debug = format!("{pool:?}");
    assert!(!debug.contains("private-test-key"));
    assert!(!debug.contains("example.org"));
}

#[test]
fn runpod_deployments_share_quota_and_local_ports_stay_separate() {
    let pool = BrokerPool::default();
    let client = |root, key| {
        pool.client(endpoint("office", root, key))
            .expect("client")
            .model("m")
            .expect("model")
    };
    let key = Some("key");
    let a = client("https://api.runpod.ai/v2/a/openai/v1", key);
    let b = client("https://b.api.runpod.ai/v1", key);
    let proxy = client("https://b-8000.proxy.runpod.net/v1", key);
    let other = client("https://notrunpod.ai/v2/a/openai/v1", key);
    assert!(std::ptr::eq(a.pacer(), b.pacer()));
    assert!(!std::ptr::eq(a.pacer(), proxy.pacer()));
    assert!(!std::ptr::eq(a.pacer(), other.pacer()));
    assert_ne!(a.endpoint().base_url(), b.endpoint().base_url());

    let local = client("http://[::1]:8888/v1", None);
    let other_port = client("http://[::1]:9999/v1", None);
    let alias = client("http://[::1]:8888/v2", None);
    assert!(!std::ptr::eq(local.pacer(), other_port.pacer()));
    assert!(std::ptr::eq(local.pacer(), alias.pacer()));
}

#[tokio::test(start_paused = true)]
async fn models_reuse_one_connection_and_send_their_own_credentials() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/chat/completions",
        post(
            move |ConnectInfo(peer): ConnectInfo<SocketAddr>,
                  headers: HeaderMap,
                  Json(body): Json<Value>| {
                let tx = tx.clone();
                async move {
                    tx.send((peer, headers, body)).expect("capture");
                    OK
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let root = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve");
    });

    let pool = BrokerPool::default();
    let first = pool
        .client(endpoint("old", &root, Some("first")))
        .expect("client")
        .model("one")
        .expect("first");
    let other = pool.clone();
    let rotated = other
        .client(endpoint("new", &root, Some("second")))
        .expect("client")
        .model("two")
        .expect("rotated");
    let anonymous = other
        .client(endpoint("anonymous", &root, None))
        .expect("client")
        .model("three")
        .expect("anonymous");
    let sibling = other
        .client(endpoint("alias", &root, Some("first")))
        .expect("client")
        .model("four")
        .expect("sibling");
    let mut connection = None;
    for (client, auth) in [
        (&first, Some("Bearer first")),
        (&rotated, Some("Bearer second")),
        (&anonymous, None),
        (&sibling, Some("Bearer first")),
    ] {
        send(client).await.expect("completion");
        let (peer, headers, body) = rx.try_recv().expect("request");
        assert_eq!(peer, *connection.get_or_insert(peer));
        assert_eq!(body["model"], client.model_id().name());
        assert_eq!(
            headers
                .get("authorization")
                .map(|h| h.to_str().expect("auth")),
            auth
        );
    }
}

#[test]
fn loopback_endpoints_default_to_zero_min_gap_and_remote_keeps_one_second() {
    let pool = BrokerPool::default();
    let local = pool
        .client(endpoint("local", "http://127.0.0.1:8888/v1", None))
        .expect("local client");
    let dot_first = pool
        .client(endpoint("dot", "http://localhost.:8888/v1", None))
        .expect("dot client");
    let plain = pool
        .client(endpoint("plain", "http://localhost:8888/v1", None))
        .expect("plain client");
    let remote = pool
        .client(endpoint("remote", "https://api.example.org/v1", Some("k")))
        .expect("remote client");
    assert_eq!(local.pacer().adaptive_min_gap(), Duration::ZERO);
    assert_eq!(dot_first.pacer().adaptive_min_gap(), Duration::ZERO);
    assert!(std::ptr::eq(dot_first.pacer(), plain.pacer()));
    assert_eq!(remote.pacer().adaptive_min_gap(), Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn terminal_429_and_quota_windows_survive_last_drop_and_eviction_pressure() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let app = Router::new().route(
        "/chat/completions",
        post(move |headers: HeaderMap| {
            let n = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 1 {
                    assert_eq!(headers["authorization"], "Bearer independent");
                } else {
                    assert_eq!(headers["authorization"], "Bearer original");
                }
                match n {
                    0 => (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("x-should-retry", "false"), ("retry-after", "35")],
                        "rate limited",
                    )
                        .into_response(),
                    2 => (
                        [
                            ("x-ratelimit-remaining-requests", "0"),
                            ("x-ratelimit-reset-requests", "65s"),
                        ],
                        OK,
                    )
                        .into_response(),
                    3 => ([("x-ratelimit-limit-requests", "1")], OK).into_response(),
                    _ => OK.into_response(),
                }
            }
        }),
    );
    let root = spawn_mock(app).await;
    let pool = BrokerPool::default();
    let client = |model, key| {
        pool.client(endpoint("office", &root, Some(key)))
            .expect("client")
            .model(model)
            .expect("model")
    };
    let error = send(&client("first", "original"))
        .await
        .expect_err("terminal 429");
    assert_eq!(error.code, ErrorCode::RateLimited);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let limited = Instant::now();
    pressure(&pool, &root);
    send(&client("second", "independent"))
        .await
        .expect("independent");
    assert!(limited.elapsed() < Duration::from_secs(1));
    send(&client("third", "original")).await.expect("cooldown");
    assert!(limited.elapsed() >= Duration::from_secs(35));

    for (model, seconds) in [("fourth", 65), ("fifth", 60)] {
        let start = Instant::now();
        pressure(&pool, &root);
        send(&client(model, "original")).await.expect("quota reset");
        assert!(start.elapsed() >= Duration::from_secs(seconds));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 5);
}

#[tokio::test(start_paused = true)]
async fn oversized_429_keeps_retry_after_when_the_last_client_drops() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let root = spawn_mock(Router::new().route(
        "/chat/completions",
        post(move || {
            let n = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "35")],
                        "too large",
                    )
                        .into_response()
                } else {
                    OK.into_response()
                }
            }
        }),
    ))
    .await;
    let pool = BrokerPool::default();
    let client = |key| {
        pool.client(endpoint("office", &root, Some(key)))
            .unwrap()
            .model("model")
            .unwrap()
    };
    let limited =
        client("original").with_request_limits(Duration::from_secs(2), std::num::NonZeroU64::MIN);
    let error = send(&limited).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::MalformedResponse);
    drop(limited);
    let start = Instant::now();
    pressure(&pool, &root);
    send(&client("independent")).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    send(&client("original")).await.unwrap();
    assert!(start.elapsed() >= Duration::from_secs(35));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn stalled_429_keeps_the_remaining_header_delay_after_timeout() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        assert!(stream.read(&mut request).await.unwrap() > 0);
        stream
            .write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 35\r\nContent-Length: 8\r\n\r\n",
            )
            .await
            .unwrap();
        std::future::pending::<()>().await;
    });
    let pool = BrokerPool::default();
    let route = endpoint("office", &root, Some("original"));
    let limited = pool
        .client(route.clone())
        .unwrap()
        .model("model")
        .unwrap()
        .with_request_limits(Duration::from_secs(2), std::num::NonZeroU64::MAX);
    let error = send(&limited).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout);
    assert_eq!(error.facts[&ErrorFact::Reason], "inference_error_body");
    assert_eq!(
        error.prose,
        "Timed out reading the server's error response."
    );
    assert_eq!(limited.pacer().rolling_tokens(), 0);
    server.abort();
    drop(limited);
    pressure(&pool, &root);
    let next = pool.client(route).unwrap().model("other").unwrap();
    let remaining = next.pacer().active_cooldown().expect("retry after");
    assert!((Duration::from_secs(32)..=Duration::from_secs(33)).contains(&remaining));
}

#[tokio::test(start_paused = true)]
async fn cancelling_the_probe_releases_the_shared_permit_under_pressure() {
    let started = Arc::new(Notify::new());
    let signal = Arc::clone(&started);
    let app = Router::new().route(
        "/chat/completions",
        post(move |Json(body): Json<Value>| {
            let signal = Arc::clone(&signal);
            async move {
                if body["model"] == "slow" {
                    signal.notify_one();
                    std::future::pending::<()>().await;
                }
                OK
            }
        }),
    );
    let root = spawn_mock(app).await;
    let pool = BrokerPool::default();
    let route = endpoint("office", &root, Some("shared"));
    let slow = pool
        .client(route.clone())
        .expect("client")
        .model("slow")
        .expect("slow");
    let task = tokio::spawn(async move { send(&slow).await });
    time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("probe received");
    pressure(&pool, &root);
    let next = pool
        .client(route)
        .expect("client")
        .model("fast")
        .expect("fast");
    let wait = Duration::from_millis(500);
    assert!(time::timeout(wait, send(&next)).await.is_err());
    assert!(next.pacer().rolling_tokens() > 0);
    task.abort();
    assert!(task.await.expect_err("aborted").is_cancelled());
    assert_eq!(next.pacer().rolling_tokens(), 0);
    time::timeout(wait, send(&next))
        .await
        .expect("probe released")
        .expect("success");
}

async fn check_lifetimes<T>(
    count: usize,
    lookup: impl Fn(usize) -> T,
    pacer: impl Fn(&T) -> &crate::pacer::TokenRatePacer,
) {
    // A learned limit identifies a reused record without keeping a reference
    // to it. The limit alone does not restrict the next send.
    let mut headers = HeaderMap::new();
    headers.insert("x-ratelimit-limit-tokens", "1000".parse().unwrap());
    {
        let first = lookup(0);
        let probe = pacer(&first).acquire(10).await;
        let sibling = lookup(0);
        let mut waiter = std::pin::pin!(pacer(&sibling).acquire(20));
        let wait = Duration::from_millis(100);
        assert!(time::timeout(wait, &mut waiter).await.is_err());
        let others: Vec<_> = (1..count).map(&lookup).collect();
        assert!(std::ptr::eq(pacer(&first), pacer(&lookup(0))));
        assert_eq!(pacer(&sibling).rolling_tokens(), 10);
        drop(probe);
        time::timeout(wait, waiter)
            .await
            .expect("probe released")
            .note_headers_received(&headers);
        for (index, other) in others.iter().enumerate() {
            assert!(std::ptr::eq(pacer(other), pacer(&lookup(index + 1))));
            assert_eq!(pacer(other).rolling_tokens(), 0);
            if index == 0 {
                pacer(other).observe_headers(&headers);
                pacer(other)
                    .acquire(10)
                    .await
                    .note_retry_after(Instant::now(), Duration::from_secs(35));
            } else {
                pacer(other)
                    .acquire(10)
                    .await
                    .note_headers_received(&headers);
            }
        }
    }

    drop(lookup(count));
    let start = Instant::now();
    drop(pacer(&lookup(1)).acquire(1).await);
    assert!(start.elapsed() >= Duration::from_secs(35));
    drop(lookup(count + 1));
    assert_eq!(
        pacer(&lookup(1)).learned_tpm(),
        None,
        "expired cooldown on miss"
    );
    assert_eq!(pacer(&lookup(0)).rolling_tokens(), 20);
    for index in 2..count {
        assert_eq!(pacer(&lookup(index)).rolling_tokens(), 10);
    }

    time::advance(Duration::from_secs(26)).await;
    let requested = lookup(0);
    assert_eq!(
        pacer(&requested).learned_tpm(),
        Some(1000),
        "reuse requested record"
    );
    assert_eq!(pacer(&requested).rolling_tokens(), 0);
    assert_eq!(
        pacer(&lookup(2)).learned_tpm(),
        None,
        "expired window on hit"
    );
}

#[tokio::test(start_paused = true)]
async fn direct_pacer_lifetimes_follow_clients_and_send_gates() {
    for count in [3, 80] {
        let pool = BrokerPool::default();
        let client = |index| {
            let route = endpoint(
                "alias",
                "https://example.org",
                Some(&format!("key-{index}")),
            );
            pool.client(route).expect("client")
        };
        check_lifetimes(count, client, Client::pacer).await;
    }
}

#[tokio::test(start_paused = true)]
async fn direct_cooldown_applies_to_broker_prepared_from_the_same_pool() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let root = spawn_mock(Router::new().route(
        "/chat/completions",
        post(move || {
            let n = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("x-should-retry", "false"), ("retry-after", "35")],
                        "rate limited",
                    )
                        .into_response()
                } else {
                    OK.into_response()
                }
            }
        }),
    ))
    .await;
    let pool = BrokerPool::default();
    let route = endpoint("office", &root, Some("shared"));
    let client = pool.client(route).expect("client");
    let model = client.model("first").expect("model");
    let error = send(&model).await.expect_err("terminal 429");
    assert_eq!(error.code, ErrorCode::RateLimited);
    let start = Instant::now();
    let broker = pool
        .prepare(Broker::builder().with_model(model), None)
        .expect("broker");
    let id = runvil_types::ModelId::new("office", "first").unwrap();
    broker
        .model(&id)
        .expect("configured model")
        .infer("after cooldown")
        .await
        .expect("succeeds after cooldown");
    assert!(start.elapsed() >= Duration::from_secs(35));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}
