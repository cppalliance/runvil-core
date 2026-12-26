//! Integration tests for `plugin-mcp`, through `install` and `TestCall`
//! only, against a hand-written Streamable HTTP server: the Pack
//! `install` inserts over a map of servers, the instances its factory
//! makes, and the connection each server keeps here, the listing
//! `get_dynamic_tools` answers in `listing`, and the calls
//! `call_dynamic_tool` makes in `calls`.
#![expect(
    clippy::expect_used,
    reason = "test helpers panic on setup failure, which is the desired behavior"
)]

mod calls;
mod fixture;
mod listing;
mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use fixture::Fixture;
use serde_json::{Value, json};
use support::{
    SECRET, call, factory, inserted, instance, list, pack_over, ready, ready_github, remote,
    settled,
};

#[tokio::test]
async fn install_adds_runvil_mcp_with_no_prelude() {
    let inserted = inserted(Value::Null);
    let [(info, id, factory)] = inserted.as_slice() else {
        panic!("install inserts one Pack");
    };
    assert_eq!(info.fqn.as_ref(), "runvil/mcp");
    assert_eq!(id.to_string(), "mcp");
    assert!(factory.is_ok(), "no servers is a usable Pack");
    assert!(info.prelude.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_list_that_is_not_an_object_inserts_the_pack_unavailable() {
    for servers in [json!([]), json!("servers"), json!(1)] {
        let error = factory(servers.clone())
            .err()
            .expect("only an object or null is a server map");
        assert_eq!(
            error.to_string(),
            "the MCP configuration must be a JSON object of servers by name, as the \
             `mcpServers` object of an mcp.json file is",
            "{servers}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_instances_from_one_install_report_the_same_server_status() {
    let fixture = Fixture::start().await;
    let factory = factory(json!({ "remote": remote(&fixture, &json!({})) }))
        .expect("a server map inserts the Pack");
    let first = instance(&factory);
    let second = instance(&factory);

    let entry = ready(&first, "remote").await;
    assert_eq!(
        list(&second, json!({ "namespace": "remote" })).await,
        entry,
        "the second instance sees the server the first one waited on"
    );
    let initializes = fixture
        .shared
        .recorded
        .lock()
        .expect("lock")
        .initializes
        .len();
    assert_eq!(initializes, 1, "one install connects each server once");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_initialize_request_names_runvil_and_declares_no_capabilities() {
    let (fixture, _pack) = ready_github().await;
    let initializes = fixture
        .shared
        .recorded
        .lock()
        .expect("lock")
        .initializes
        .clone();
    assert_eq!(initializes.len(), 1);
    assert_eq!(initializes[0]["clientInfo"]["name"], "Runvil");
    assert_eq!(initializes[0]["capabilities"], json!({}));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_configured_headers_arrive_on_every_request() {
    let fixture = Fixture::start().await;
    let headers = json!({ "Authorization": format!("Bearer {SECRET}"), "X-MCP-Tools": "echo" });
    let pack = pack_over(json!({ "remote": remote(&fixture, &headers) }));
    ready(&pack, "remote").await;
    call(&pack, "remote", "Echo", json!({}))
        .await
        .expect("the call succeeds");

    let seen = fixture.shared.recorded.lock().expect("lock").seen.clone();
    let methods: Vec<&str> = seen.iter().map(|s| s.method.as_str()).collect();
    assert!(methods.contains(&"initialize"));
    assert!(methods.contains(&"notifications/initialized"));
    assert!(methods.contains(&"tools/list"));
    assert!(methods.contains(&"tools/call"));
    for request in &seen {
        assert_eq!(
            request.headers["authorization"],
            format!("Bearer {SECRET}"),
            "{}",
            request.method
        );
        assert_eq!(request.headers["x-mcp-tools"], "echo", "{}", request.method);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejecting_server_is_an_error_without_leaking_headers_and_recovers_once_it_accepts() {
    let fixture = Fixture::rejecting().await;
    let headers = json!({ "Authorization": format!("Bearer {SECRET}") });
    let pack = pack_over(json!({ "remote": remote(&fixture, &headers) }));

    let entry = settled(&pack, "remote").await;
    assert_eq!(entry["status"], "error", "a 401 fails the start: {entry}");
    assert!(entry.get("tools").is_none(), "{entry}");
    let reason = entry["reason"].as_str().expect("an error has a reason");
    assert!(reason.contains("handshake"), "{reason}");
    assert!(!list(&pack, json!({})).await.to_string().contains(SECRET));
    let refused = call(&pack, "remote", "Echo", json!({}))
        .await
        .expect_err("no call goes out");
    assert!(!refused.to_string().contains(SECRET), "{refused}");

    fixture.accept();
    let entry = ready(&pack, "remote").await;
    assert_eq!(entry["tools"][0]["tool"], "Echo", "{entry}");
    let text = call(&pack, "remote", "Echo", json!({ "q": "hello" }))
        .await
        .expect("succeeds");
    assert_eq!(text, r#"echo: {"q":"hello"}"#);
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_pack_ends_every_session_and_stops_the_connection_tasks() {
    let first = Fixture::start().await;
    let second = Fixture::start().await;
    let pack = pack_over(json!({
        "first": remote(&first, &json!({})),
        "second": remote(&second, &json!({})),
    }));
    ready(&pack, "first").await;
    ready(&pack, "second").await;
    drop(pack);

    tokio::time::timeout(Duration::from_secs(30), async {
        while [&first, &second]
            .iter()
            .any(|fixture| fixture.shared.recorded.lock().expect("lock").deletes == 0)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("rmcp's worker ends each session when its service drops");
}

#[tokio::test(flavor = "multi_thread")]
async fn all_redirect_statuses_are_refused_without_following() {
    for status in [
        StatusCode::MOVED_PERMANENTLY,
        StatusCode::FOUND,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::PERMANENT_REDIRECT,
    ] {
        let mcp_hits = Arc::new(AtomicUsize::new(0));
        let redirect_hits = Arc::clone(&mcp_hits);
        let target_hits = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&target_hits);
        let app = Router::new()
            .route(
                "/mcp",
                post(move || {
                    let redirect_hits = Arc::clone(&redirect_hits);
                    async move {
                        redirect_hits.fetch_add(1, Ordering::SeqCst);
                        (
                            status,
                            [(
                                axum::http::header::LOCATION,
                                HeaderValue::from_static("/v2/mcp"),
                            )],
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/v2/mcp",
                post(move || {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let pack = pack_over(json!({
            "remote": {
                "url": format!("http://{addr}/mcp"),
                "headers": { "Authorization": format!("Bearer {SECRET}") }
            }
        }));
        let entry = settled(&pack, "remote").await;
        assert_eq!(
            entry["status"], "error",
            "{status} redirect must fail: {entry}"
        );
        assert!(mcp_hits.load(Ordering::SeqCst) >= 1, "{status}");
        assert_eq!(target_hits.load(Ordering::SeqCst), 0, "{status}");
        drop(pack);
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicate_install_rejects_without_spawning_servers_or_logging_warnings() {
    use runvil_plugin::{PackInfo, PackRegistry};
    use runvil_types::{Error, ErrorCode, ErrorFact};
    use tokio::net::TcpListener;

    struct CountWarnings(Arc<AtomicUsize>);
    impl tracing::Subscriber for CountWarnings {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    for (existing_fqn, reason) in [
        ("runvil/mcp", "duplicate_pack"),
        ("acme/mcp", "pack_id_taken"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/mcp", listener.local_addr().expect("address"));
        let mut packs = PackRegistry::new();
        if existing_fqn == "runvil/mcp" {
            plugin_mcp::install(&mut packs, Value::Null, tokio::runtime::Handle::current())
                .expect("first install");
        } else {
            packs
                .insert_unavailable(
                    PackInfo::new(existing_fqn),
                    Error::from_text(ErrorCode::ToolOther, "offline"),
                )
                .expect("unavailable Pack reserves its id");
        }

        let warnings = Arc::new(AtomicUsize::new(0));
        let handle = tokio::runtime::Handle::current();
        let config = json!({
            "local": { "command": "npx" },
            "live": { "url": url },
        });
        let err = tracing::subscriber::with_default(CountWarnings(Arc::clone(&warnings)), || {
            plugin_mcp::install(&mut packs, config, handle)
        })
        .expect_err("duplicate or colliding mcp pack id must be refused");

        assert_eq!(err.code, ErrorCode::InvalidValue, "{existing_fqn}: {err}");
        assert_eq!(err.facts[&ErrorFact::Reason], reason);
        assert_eq!(err.facts[&ErrorFact::Name], "runvil/mcp");
        assert_eq!(warnings.load(Ordering::SeqCst), 0, "{existing_fqn}");
        assert!(
            tokio::time::timeout(Duration::from_millis(150), listener.accept())
                .await
                .is_err(),
            "{existing_fqn}"
        );
    }
}
