#![cfg(test)]
//! The gateway client against an axum mock gateway: environment loading,
//! the bearer on the wire, the streamed round, the catalog fetch, and the
//! bounds.

use runvil_types::{CompletionOptions, Error, ErrorCode, ErrorFact};
use serde_json::Value;

use super::*;

mod catalog;
mod env;
mod limits;
mod streaming;

impl GatewayClient {
    /// Whether this client presents a bearer key; a test seam, because the
    /// client never exposes the key itself.
    pub(crate) fn has_key(&self) -> bool {
        self.key.is_some()
    }
}

/// Asserts `error` is a setup error for `reason`, naming `variable` when one
/// is given, whose prose is its message.
#[track_caller]
pub(crate) fn assert_setup_error(error: &Error, reason: &str, variable: Option<&str>) {
    assert_eq!(error.code, ErrorCode::InvalidValue, "{error:?}");
    assert_eq!(
        error.facts.get(&ErrorFact::Reason).and_then(Value::as_str),
        Some(reason),
        "{error:?}"
    );
    assert_eq!(
        error.facts.get(&ErrorFact::Name).and_then(Value::as_str),
        variable,
        "{error:?}"
    );
    assert_eq!(error.prose, error.message, "{error:?}");
}

/// Serves `app` on a loopback port and returns its `http://127.0.0.1:<port>` origin.
pub(crate) async fn spawn_mock(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

/// Serves `app` on a loopback port and returns its `/v1` root.
pub(crate) async fn serve(app: axum::Router) -> String {
    format!("{}/v1", spawn_mock(app).await)
}

/// Serves `app` on a loopback port and returns a keyed client pointed at
/// its `/v1` root.
async fn client_for(app: axum::Router) -> GatewayClient {
    keyed_client(&serve(app).await)
}

/// Renders `events` as SSE `data:` lines without the closing `[DONE]` sentinel.
pub(crate) fn sse_events(events: &[Value]) -> String {
    let mut body = String::new();
    for event in events {
        body.push_str("data: ");
        body.push_str(&event.to_string());
        body.push_str("\n\n");
    }
    body
}

/// Renders `events` as SSE `data:` lines closed by the `[DONE]` sentinel.
pub(crate) fn sse_body(events: &[Value]) -> String {
    let mut body = sse_events(events);
    body.push_str("data: [DONE]\n\n");
    body
}

/// A mock gateway that answers every completion with the given SSE body.
pub(crate) fn sse_app(body: String) -> axum::Router {
    use axum::Router;
    use axum::routing::post;

    Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let body = body.clone();
            async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
            }
        }),
    )
}

/// A client pointed at a mock gateway that answers every completion with
/// the given SSE body.
async fn sse_client(body: String) -> GatewayClient {
    client_for(sse_app(body)).await
}

/// One streamed chunk with a content fragment.
pub(crate) fn content_chunk(text: &str) -> Value {
    serde_json::json!({
        "model": "qwen3-30b",
        "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": null }]
    })
}

/// The minimal stop-finished stream: one content chunk and a finish chunk.
fn ok_stream() -> String {
    sse_body(&[
        content_chunk("ok"),
        serde_json::json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        }),
    ])
}

fn openai_options() -> CompletionOptions {
    CompletionOptions::new("m")
}

/// Spawns a gateway that answers `/v1/chat/completions` with a fixed status
/// and raw body, returning its `/v1` base.
async fn spawn_raw_gateway(status: axum::http::StatusCode, body: &'static str) -> String {
    use axum::Router;
    use axum::routing::post;

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || async move { (status, body) }),
    );
    serve(app).await
}

/// A keyed client pointed at the `/v1` base `base`.
fn keyed_client(base: &str) -> GatewayClient {
    GatewayClient::new(
        GatewayEndpoint::new(base).expect("valid endpoint"),
        SecretString::new("tok").expect("non-empty test key"),
    )
}
