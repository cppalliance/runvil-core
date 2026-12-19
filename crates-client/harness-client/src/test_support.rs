#![cfg(test)]
//! The mock-gateway helpers the request round-trip tests share: a loopback
//! server, shared `GatewayBroker` and `ModelBinding` constructors, and SSE
//! helpers.

use std::num::NonZeroU32;

use runvil::model::{ModelBinding, ModelId, ModelInvocation};
use serde_json::{Value, json};

use crate::{GatewayBroker, GatewayEndpoint, SecretString};

/// The bearer key every mock gateway here is keyed with.
pub(crate) const TEST_KEY: &str = "tok";

/// Serves `app` on a loopback port and returns its `/v1` root.
pub(crate) async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1")
}

/// Serves `app` on a loopback port and returns a [`GatewayBroker`] keyed for its `/v1` root.
pub(crate) async fn broker_for(app: axum::Router) -> GatewayBroker {
    GatewayBroker::new(
        GatewayEndpoint::new(&serve(app).await).expect("valid test endpoint"),
        SecretString::new(TEST_KEY).expect("non-empty test key"),
    )
}

/// A binding for a test round; the broker runs the round under the effect's
/// frozen options, so the binding's own fields are inert.
pub(crate) fn binding() -> ModelBinding {
    ModelBinding::new(
        "writer",
        "the round's model",
        ModelId::gateway("m").expect("a literal model name is valid"),
        ModelInvocation::new(),
        NonZeroU32::new(4096).expect("4096 is non-zero"),
    )
}

/// Renders `events` as SSE `data:` lines closed by the `[DONE]` sentinel.
pub(crate) fn sse_body(events: &[Value]) -> String {
    let mut body = String::new();
    for event in events {
        body.push_str("data: ");
        body.push_str(&event.to_string());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body
}

/// One streamed chunk with a content fragment.
pub(crate) fn content_chunk(text: &str) -> Value {
    json!({
        "model": "qwen3-30b",
        "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": null }]
    })
}
