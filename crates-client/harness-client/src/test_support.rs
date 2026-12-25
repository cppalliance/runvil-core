#![cfg(test)]
//! Loopback servers for both clients and OpenAI-compatible stream fixtures.

use std::fmt::Write as _;

use serde_json::json;

/// Serves `app` on a loopback port and returns its `/v1` root.
pub(crate) async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1")
}

/// Streams the text fragments, a stop chunk and OpenAI's `[DONE]` sentinel.
pub(crate) fn openai_body(model: &str, pieces: &[&str]) -> String {
    let mut body = String::new();
    for text in pieces {
        let event = json!({
            "model": model,
            "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": null }]
        });
        write!(body, "data: {event}\n\n").unwrap();
    }
    let stop = json!({
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
    });
    write!(body, "data: {stop}\n\ndata: [DONE]\n\n").unwrap();
    body
}
