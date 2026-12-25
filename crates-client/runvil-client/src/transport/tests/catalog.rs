//! Tests for model catalog fetching and `InferenceBroker::models` against an
//! axum mock gateway: body bounds, failure causes kept in the message, entry
//! filtering, and failure prose that carries no Gateway-supplied text.

use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use runvil_types::{
    Error, ErrorCode, InferenceBroker, ModelCatalog, ModelId, ModelKind, Temperature, ThinkingMode,
};
use serde_json::{Value, json};

use super::*;

/// The text the fetch appended to `err`'s message after its prose: the
/// provider detail or the cause, which the prose never holds.
fn appended(err: &Error) -> &str {
    err.message
        .strip_prefix(err.prose.as_str())
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or_else(|| panic!("the message extends the prose: {err:?}"))
}

fn models_app(data: &Value) -> axum::Router {
    let list = json!({ "object": "list", "data": data });
    let handler = move || {
        let list = list.clone();
        async move { axum::Json(list) }
    };
    axum::Router::new()
        .route("/v1/models", axum::routing::get(handler.clone()))
        .route("/models", axum::routing::get(handler))
}

async fn fetch_model_catalog(data: &Value) -> Result<ModelCatalog, Error> {
    let client = client_for(models_app(data)).await;
    client.models().await
}

#[tokio::test]
async fn fetch_models_on_a_disabled_client_is_unavailable() {
    let client = GatewayClient::disabled();
    assert_eq!(
        client.fetch_models().await.expect_err("disabled").code,
        ErrorCode::Unavailable
    );
    assert_eq!(
        client.models().await.expect_err("disabled").code,
        ErrorCode::Unavailable
    );
}

#[tokio::test]
async fn fetch_model_catalog_bounds_and_reports_non_success_body() {
    use axum::Router;
    use axum::routing::get;

    async fn models() -> (axum::http::StatusCode, String) {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "e".repeat(MAX_ERROR_BODY_CHARS * 4),
        )
    }
    let app = Router::new().route("/v1/models", get(models));
    let client = client_for(app).await;

    let err = client
        .fetch_models()
        .await
        .expect_err("a 500 response must surface as an error");
    assert_eq!(err.code, ErrorCode::ServerError);
    assert_eq!(
        err.prose,
        "the model backend reported a fault of its own (status 500)"
    );
    let detail = appended(&err);
    assert!(
        detail.len() < MAX_ERROR_BODY_CHARS + 128,
        "the error-path body must be bounded, got {} bytes",
        detail.len()
    );
}

#[tokio::test]
async fn fetch_model_catalog_bounds_an_oversized_success_body() {
    use axum::Router;
    use axum::routing::get;

    async fn models() -> (axum::http::StatusCode, String) {
        let oversized = usize::try_from(DEFAULT_MAX_RESPONSE_BYTES).unwrap() + 1;
        (axum::http::StatusCode::OK, "e".repeat(oversized))
    }
    let app = Router::new().route("/v1/models", get(models));
    let client = client_for(app).await;

    let err = client
        .fetch_models()
        .await
        .expect_err("an oversized success body must be refused");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    assert!(
        err.to_string().contains("exceeds"),
        "the bound must report the size limit, got {err:?}"
    );
    assert_eq!(
        err.message, err.prose,
        "our own wording is not provider text"
    );
}

#[tokio::test]
async fn fetch_model_catalog_keeps_the_json_decode_error_in_the_message() {
    use axum::Router;
    use axum::routing::get;

    async fn models() -> (axum::http::StatusCode, String) {
        (axum::http::StatusCode::OK, "{ this is not json".to_owned())
    }
    let app = Router::new().route("/v1/models", get(models));
    let client = client_for(app).await;

    let err = client
        .fetch_models()
        .await
        .expect_err("an undecodable body must surface as an error");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    let decode = serde_json::from_slice::<ModelsListResponse>(b"{ this is not json")
        .expect_err("the body is not JSON")
        .to_string();
    assert_eq!(appended(&err), decode);
    assert!(!err.prose.contains(&decode), "got {err:?}");
}

#[tokio::test]
async fn fetch_model_catalog_keeps_a_body_read_failure_in_the_message() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let header = "HTTP/1.1 500 Internal Server Error\r\n\
                 Content-Length: 1000000\r\n\r\n";
            if sock.write_all(header.as_bytes()).await.is_ok() {
                let _sent = sock.write_all(b"abc").await.is_ok();
            }
        }
    });

    let client = keyed_client(&format!("http://{addr}/v1"));
    let err = client
        .fetch_models()
        .await
        .expect_err("a truncated error body must surface as an error");
    assert_eq!(err.code, ErrorCode::Transport);
    assert_eq!(err.prose, "the connection to the model backend failed");
    assert!(
        !appended(&err).is_empty(),
        "the message holds the reqwest read error, got {err:?}"
    );
}

#[tokio::test]
async fn discovery_keeps_sparse_entries_that_the_inference_catalog_skips() {
    let client = client_for(models_app(&json!([
        {"id": "sparse", "kind": "chat"},
        {"id": "ready", "context": 4096, "thinking": "never"}
    ])))
    .await;
    let listed = client.fetch_models().await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id().name(), "sparse");
    assert_eq!(listed[0].context(), None);
    assert_eq!(listed[0].thinking(), None);
    let catalog = client.models().await.unwrap();
    assert_eq!(catalog.models(), &listed[1..]);
}

#[tokio::test]
async fn fetch_model_catalog_skips_entries_without_context_and_reads_optional_provider() {
    let catalog = fetch_model_catalog(&json!([
        {
            "id": "chat-model",
            "object": "model",
            "kind": "chat",
            "description": "a chat model",
            "context": 1_000_000,
            "thinking": "switchable",
            "provider": "xai",
            "max_output": 64_000,
            "default_temperature": 0.7,
            "images": true,
            "parallel_tool_calls": true,
            "effort_levels": ["high", "none", "low"],
            "default_effort": "low",
            "adaptive_thinking": true,
            "controls": {
                "context_kind": "independent",
                "max_input": 32000,
                "budget_range": {"start": 1024, "end": 8192},
                "effort_with_budget": true
            },
            "voices": ["alloy"]
        },
        { "id": "local-model", "object": "model", "kind": "chat",
          "description": "local", "context": 4096, "thinking": "never" },
        { "id": "whisper-base-en", "object": "model", "kind": "transcription" },
        { "id": "whisper-small-en", "object": "model", "kind": "transcription" }
    ]))
    .await
    .expect("transcription entries must not fail the inference catalog");
    assert_eq!(catalog.models().len(), 2);
    let chat = catalog
        .get(&ModelId::gateway("chat-model").expect("valid id"))
        .expect("the inference model survives the filter");
    assert_eq!(chat.kind(), Some(ModelKind::Chat));
    assert_eq!(
        chat.context(),
        Some(NonZeroU32::new(1_000_000).expect("non-zero"))
    );
    assert_eq!(chat.thinking(), Some(ThinkingMode::Switchable));
    assert_eq!(chat.provider(), Some("xai"));
    assert_eq!(
        chat.max_output(),
        Some(NonZeroU32::new(64_000).expect("non-zero"))
    );
    assert_eq!(
        chat.default_temperature(),
        Some(Temperature::new(0.7).expect("valid temperature"))
    );
    assert!(chat.images());
    assert!(chat.parallel_tool_calls());
    assert_eq!(chat.effort_levels(), ["low", "high"]);
    assert_eq!(chat.default_effort(), Some("low"));
    assert!(chat.adaptive_thinking());
    assert_eq!(chat.controls.context_kind, crate::ContextKind::Independent);
    assert_eq!(chat.input_limit(NonZeroU32::new(4096)), Some(32_000));
    let effective = crate::InferenceOptions::default()
        .with_effort("highest")
        .with_thinking_budget(NonZeroU32::new(1024).unwrap())
        .resolve_for(chat, false)
        .unwrap();
    assert_eq!(effective.effort.unwrap().as_str(), "high");
    assert_eq!(chat.voices(), ["alloy"]);
    let local = catalog
        .get(&ModelId::gateway("local-model").expect("valid id"))
        .expect("local model");
    assert_eq!(local.kind(), Some(ModelKind::Chat));
    assert_eq!(local.provider(), None);
    assert_eq!(local.max_output(), None);
    assert_eq!(local.default_temperature(), None);
    assert!(!local.images());
    assert!(!local.parallel_tool_calls());
    assert!(local.effort_levels().is_empty());
    assert_eq!(local.default_effort(), None);
    assert!(!local.adaptive_thinking());
    assert!(local.voices().is_empty());

    let only_transcription = fetch_model_catalog(&json!([
        { "id": "whisper-base-en", "object": "model", "kind": "transcription" },
        { "id": "bge-large", "object": "model", "kind": "embedding" }
    ]))
    .await
    .expect("all-non-inference catalog succeeds as empty");
    assert!(only_transcription.models().is_empty());
}

#[tokio::test]
async fn fetch_model_catalog_rejects_malformed_entries_and_bounds_detail_outside_prose() {
    for (label, data, expected_detail) in [
        (
            "zero context",
            json!([{ "id": "broken", "object": "model", "kind": "chat", "description": "d", "context": 0, "thinking": "never" }]),
            "broken",
        ),
        (
            "zero max_output",
            json!([{ "id": "zero-out", "object": "model", "kind": "chat", "description": "d", "context": 4096, "thinking": "never", "max_output": 0 }]),
            "zero-out",
        ),
        (
            "invalid default_temperature",
            json!([{ "id": "hot", "object": "model", "kind": "chat", "description": "d", "context": 4096, "thinking": "never", "default_temperature": 5.0 }]),
            "hot",
        ),
        (
            "missing thinking",
            json!([{ "id": "thoughtless", "object": "model", "kind": "chat", "description": "d", "context": 4096 }]),
            "thoughtless",
        ),
        (
            "duplicate id",
            json!([
                { "id": "twin", "object": "model", "kind": "chat", "description": "d", "context": 4096, "thinking": "never" },
                { "id": "twin", "object": "model", "kind": "chat", "description": "d", "context": 4096, "thinking": "never" }
            ]),
            "gateway/twin",
        ),
    ] {
        let err = fetch_model_catalog(&data).await.expect_err(label);
        assert_eq!(err.code, ErrorCode::MalformedResponse, "{label}");
        assert!(!err.prose.contains(expected_detail), "{label}: {err:?}");
        assert!(appended(&err).contains(expected_detail), "{label}: {err:?}");
    }

    let long = "n".repeat(MAX_ERROR_BODY_CHARS * 4);
    let entry = |context: u32, thinking: Option<&str>| json!({ "id": long, "object": "model", "kind": "chat", "description": "d", "context": context, "thinking": thinking });
    for data in [
        json!([entry(0, Some("never"))]),
        json!([entry(4096, None)]),
        json!([entry(4096, Some("never")), entry(4096, Some("never"))]),
    ] {
        let err = fetch_model_catalog(&data).await.expect_err("malformed");
        assert_eq!(err.code, ErrorCode::MalformedResponse);
        assert!(appended(&err).chars().count() <= MAX_ERROR_BODY_CHARS);
    }

    let err = fetch_model_catalog(&json!([
        { "id": "smuggled\u{7}id", "object": "model", "kind": "chat", "description": "d", "context": 4096, "thinking": "never" }
    ]))
    .await
    .expect_err("invalid id");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    let message = err.to_string();
    assert!(!message.contains("smuggled") && !message.contains('\u{7}'));
}

#[test]
fn catalog_from_entries_builds_a_large_catalog_in_linear_time() {
    let count = 25_000_usize;
    let entries: Vec<ModelsListEntry> = (0..count)
        .map(|i| ModelsListEntry {
            id: format!("model-{i:06}"),
            kind: Some(ModelKind::Chat),
            description: "d".to_owned(),
            context: Some(4096),
            thinking: Some(ThinkingMode::Never),
            ..ModelsListEntry::default()
        })
        .collect();
    let started = Instant::now();
    let catalog = catalog_from_entries(entries).expect("distinct models build catalog");
    let elapsed = started.elapsed();
    assert_eq!(catalog.models().len(), count);
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
}
