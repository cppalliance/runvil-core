//! End-to-end check from saving a local server in `KeyStore` through
//! discovery, selection, broker refresh, and local validation.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use host_client::{Broker, BrokerPool};
use host_keys::{KeyStore, ModelSourceState};
use runvil_context::InferenceRequest;
use runvil_types::{ErrorCode, InferenceOptions};

#[tokio::test]
async fn saved_local_server_discovery_and_refresh_enforce_latest_limit() {
    let list_calls = Arc::new(AtomicUsize::new(0));
    let chat_calls = Arc::new(AtomicUsize::new(0));
    let reported_max = Arc::new(AtomicUsize::new(8_192));

    let app = Router::new()
        .route(
            "/models",
            get({
                let list_calls = Arc::clone(&list_calls);
                let reported_max = Arc::clone(&reported_max);
                move || async move {
                    list_calls.fetch_add(1, Ordering::SeqCst);
                    let max_output = reported_max.load(Ordering::SeqCst);
                    let body = format!(
                        r#"{{"data":[{{"id":"summary","context_length":32768,"max_completion_tokens":{max_output}}}]}}"#
                    );
                    (
                        StatusCode::OK,
                        [("content-type", "application/json")],
                        body,
                    )
                        .into_response()
                }
            }),
        )
        .fallback({
            let chat_calls = Arc::clone(&chat_calls);
            move || async move {
                chat_calls.fetch_add(1, Ordering::SeqCst);
                StatusCode::BAD_REQUEST
            }
        });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let store = KeyStore::in_memory();
    let unsloth = store.provider("unsloth").unwrap();
    unsloth.set_base_url(Some(&root)).unwrap();

    let sources = store
        .resolver()
        .with_environment(|_| None)
        .model_sources()
        .unwrap();
    let endpoint = sources
        .into_iter()
        .find(|source| source.entry.id == "unsloth")
        .and_then(|source| match source.state {
            ModelSourceState::Ready(endpoint) => Some(endpoint),
            ModelSourceState::Unconfigured | ModelSourceState::Invalid(_) => None,
        })
        .expect("saved local endpoint should be ready for discovery");

    let nz = |n| NonZeroU32::new(n).unwrap();
    let pool = BrokerPool::default();
    let client = pool.client(endpoint).unwrap();

    // First listing reports 8,192 tokens; app limits replies to 1,024.
    let first_list = client.fetch_models().await.unwrap();
    let first_model = client
        .model_from_info(first_list[0].clone())
        .unwrap()
        .with_max_output(nz(1_024));
    let id = first_model.model_id().clone();
    let first_broker = pool
        .prepare(Broker::builder().with_model(first_model), None)
        .unwrap();

    // Second listing reports 2,048 tokens; app still limits replies to 1,024.
    reported_max.store(2_048, Ordering::SeqCst);
    let second_list = client.fetch_models().await.unwrap();
    let second_model = client
        .model_from_info(second_list[0].clone())
        .unwrap()
        .with_max_output(nz(1_024));
    let next_broker = pool
        .prepare(
            Broker::builder().with_model(second_model),
            Some(&first_broker),
        )
        .unwrap();
    assert!(!Arc::ptr_eq(&first_broker, &next_broker));

    // Raise local cap on a retrieved copy to 4,096: server max of 2,048 still wins.
    let copy = next_broker.model(&id).unwrap().with_max_output(nz(4_096));
    assert_eq!(copy.model_info().max_output(), Some(nz(2_048)));
    assert!(
        InferenceRequest::prompt(id.clone(), "Summarize this report.")
            .with_options(InferenceOptions::default().with_max_tokens(nz(2_048)))
            .resolve_for(copy.model_info())
            .is_ok()
    );
    let err = copy
        .infer("Summarize this report.")
        .options(InferenceOptions::default().with_max_tokens(nz(4_096)))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidValue);

    assert_eq!(list_calls.load(Ordering::SeqCst), 2);
    assert_eq!(chat_calls.load(Ordering::SeqCst), 0);
}
