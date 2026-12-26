//! Tests for the [`Ready`] catalog `list_ready` builds, shared mock MCP
//! server router helpers, and the call deadline.

use std::collections::HashMap;
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use rmcp::ServiceExt as _;
use rmcp::model::{ClientCapabilities, ClientConfig, Implementation, Tool};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::{Ready, State, list_ready, run};
use crate::entry::RemoteEntry;

/// Spawns a Streamable-HTTP MCP server on loopback handling `initialize` and
/// `notifications/initialized` by default and delegating other methods to `handler`.
pub(super) async fn spawn_mcp_router(
    handler: impl Fn(&str, Option<Value>, &Value, HeaderMap) -> Response + Send + Sync + 'static,
) -> (String, JoinHandle<()>) {
    let handler = std::sync::Arc::new(handler);
    let app = Router::new().route(
        "/mcp",
        post(move |body: axum::Json<Value>| {
            let handler = std::sync::Arc::clone(&handler);
            async move {
                let method = body
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let id = body.get("id").cloned();
                let mut headers = HeaderMap::new();
                headers.insert("mcp-session-id", HeaderValue::from_static("sess-1"));
                match method {
                    "initialize" => (
                        StatusCode::OK,
                        headers,
                        axum::Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2025-03-26",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "test", "version": "0.1.0" }
                            }
                        })),
                    )
                        .into_response(),
                    "notifications/initialized" => (StatusCode::ACCEPTED, headers).into_response(),
                    _ => handler(method, id, &body.0, headers),
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/mcp"), server)
}

/// Runs `super::run` against `url` with `deadline`, awaits the first non-`Starting`
/// state, aborts the background task, and returns the `State::Failed` reason.
pub(super) async fn await_failed_start(name: &str, url: String, deadline: Duration) -> String {
    let (state, mut watching) = watch::channel(State::Starting);
    let entry = RemoteEntry {
        url,
        headers: HashMap::new(),
    };
    let task = tokio::spawn(run(name.to_owned(), entry, deadline, state));
    let settled = tokio::time::timeout(
        Duration::from_secs(15),
        watching.wait_for(|now| !matches!(now, State::Starting)),
    )
    .await
    .expect("server start settles before outer test timeout")
    .expect("state sender alive");
    let reason = match &*settled {
        State::Failed(reason) => reason.clone(),
        other => panic!("expected Failed for {name}, got {other:?}"),
    };
    drop(settled);
    task.abort();
    let _ = task.await;
    reason
}

fn tool(name: &str, extra: &Value) -> Tool {
    let mut value = json!({ "name": name, "inputSchema": { "type": "object" } });
    for (key, member) in extra.as_object().expect("extra is an object") {
        value[key] = member.clone();
    }
    serde_json::from_value(value).expect("a tool parses")
}

fn plain(name: &str) -> Tool {
    tool(name, &json!({}))
}

async fn listed_ready(tools: Vec<Tool>) -> Ready {
    let tools_json = serde_json::to_value(tools).expect("tools serialize");
    let (url, server) = spawn_mcp_router(move |method, id, _body, headers| {
        if method == "tools/list" {
            (
                StatusCode::OK,
                headers,
                axum::Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": tools_json }
                })),
            )
                .into_response()
        } else {
            StatusCode::NOT_FOUND.into_response()
        }
    })
    .await;
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(url),
    );
    let service = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("Runvil", "0.3.0"),
    )
    .serve(transport)
    .await
    .expect("handshake succeeds");
    let ready = list_ready("ns", &service).await.expect("lists tools");
    drop(service);
    server.abort();
    ready
}

#[tokio::test]
async fn listed_ready_preserves_names_descriptions_and_input_schemas() {
    let ready = listed_ready(vec![
        plain("Get_Paper"),
        plain("has space"),
        plain("café"),
        plain("v1.2"),
    ])
    .await;
    let names: Vec<&str> = ready.summary["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|entry| entry["tool"].as_str().expect("tool name"))
        .collect();
    assert_eq!(names, ["Get_Paper", "has space", "café", "v1.2"]);

    let ready = listed_ready(vec![
        tool("a", &json!({ "description": "does a", "title": "A" })),
        tool("b", &json!({ "title": "Title B" })),
        plain("c"),
    ])
    .await;
    let described: Vec<&str> = ready.summary["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|entry| entry["description"].as_str().expect("description"))
        .collect();
    assert_eq!(described, ["does a", "Title B", "c"]);

    let schema = json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] });
    let out_schema = json!({ "type": "object", "properties": { "ok": { "type": "boolean" } } });
    let ready = listed_ready(vec![tool(
        "get",
        &json!({
            "description": "",
            "inputSchema": schema,
            "outputSchema": out_schema,
            "annotations": {
                "title": "Annotation Title",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }
        }),
    )])
    .await;
    let entry: Value = serde_json::from_str(&ready.tools["get"]).expect("valid single tool JSON");
    assert_eq!(entry["inputSchema"], schema);
    let info = &ready.catalog["get"];
    assert_eq!(info.pack(), Some("ns"));
    assert_eq!(info.title(), Some("Annotation Title"));
    assert_eq!(info.description(), "Annotation Title");
    assert_eq!(info.input_schema(), &schema);
    assert_eq!(info.output_schema(), Some(&out_schema));
    assert_eq!(info.read_only_hint(), Some(true));
    assert_eq!(info.destructive_hint(), Some(false));
    assert_eq!(info.idempotent_hint(), Some(true));
    assert_eq!(info.open_world_hint(), Some(false));
}

#[tokio::test(flavor = "multi_thread")]
async fn call_deadline_is_not_delayed_by_queued_control_posts() {
    use futures_util::StreamExt as _;
    use rmcp::model::JsonObject;
    use runvil_types::ErrorCode;

    let app = Router::new().route(
        "/mcp",
        post(|body: axum::Json<Value>| async move {
            let method = body.get("method").and_then(Value::as_str);
            let id = body.get("id").cloned();
            let mut headers = HeaderMap::new();
            headers.insert("mcp-session-id", HeaderValue::from_static("sess-1"));
            match method {
                Some("initialize") => (
                    StatusCode::OK,
                    headers,
                    axum::Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "ping-flood", "version": "0.1.0" }
                        }
                    })),
                )
                    .into_response(),
                Some("notifications/initialized") => {
                    (StatusCode::ACCEPTED, headers).into_response()
                }
                Some("tools/call") => {
                    headers.insert(
                        axum::http::header::CONTENT_TYPE,
                        HeaderValue::from_static("text/event-stream"),
                    );
                    let stream = futures_util::stream::iter([Ok::<_, std::io::Error>(
                        axum::body::Bytes::from_static(
                            b"data: {\"jsonrpc\":\"2.0\",\"id\":101,\"method\":\"ping\"}\n\n\
                              data: {\"jsonrpc\":\"2.0\",\"id\":102,\"method\":\"ping\"}\n\n\
                              data: {\"jsonrpc\":\"2.0\",\"id\":103,\"method\":\"ping\"}\n\n",
                        ),
                    )])
                    .chain(futures_util::stream::pending());
                    (
                        StatusCode::OK,
                        headers,
                        axum::body::Body::from_stream(stream),
                    )
                        .into_response()
                }
                _ => {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    StatusCode::ACCEPTED.into_response()
                }
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp")),
    );
    let service = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("Runvil", "0.3.0"),
    )
    .serve(transport)
    .await
    .expect("handshake succeeds");

    let error = tokio::time::timeout(
        Duration::from_secs(1),
        super::send(
            service.peer().clone(),
            "hang".to_owned(),
            JsonObject::new(),
            tokio::runtime::Handle::current(),
            Duration::from_millis(150),
        ),
    )
    .await
    .expect("CALL_DEADLINE must not stall behind queued control POSTs")
    .expect_err("call must fail on timeout");
    assert_eq!(error.code, ErrorCode::ToolTransport);

    drop(service);
    server.abort();
}
