//! Public configuration constructors return universal `runvil_types::Error`, so a
//! Host depending only on `runvil-harness` and `harness-client` can propagate
//! setup errors with `?` without naming `runvil-client`.

use host_client::{BaseUrl, Dialect, Model};
use runvil_types::{Error, ErrorCode, ErrorFact, SecretString};

fn build_client(url: &str, key: &str) -> Result<Model, Error> {
    Model::with_endpoint(
        "local",
        Dialect::OpenAi,
        url,
        "test",
        SecretString::new(key)?,
    )
}

#[test]
fn invalid_endpoint_and_empty_secret_return_universal_runvil_error() {
    let bad_url = build_client("not-a-url", "tok").expect_err("bad URL fails");
    assert_eq!(bad_url.code, ErrorCode::InvalidValue, "{bad_url:?}");

    let bad_try = BaseUrl::try_from("ftp://example.com").expect_err("non-http fails");
    assert_eq!(bad_try.code, ErrorCode::InvalidValue, "{bad_try:?}");

    let empty_key = build_client("http://127.0.0.1:8080/v1", "").expect_err("empty key fails");
    assert_eq!(empty_key.code, ErrorCode::InvalidValue, "{empty_key:?}");
    assert!(
        empty_key.facts.contains_key(&ErrorFact::Reason) || !empty_key.message.is_empty(),
        "{empty_key:?}"
    );
}

#[test]
fn valid_endpoint_and_secret_preserve_helpers_and_redaction() {
    const SECRET: &str = "ghp_super_secret_token_42";
    let endpoint = BaseUrl::new("http://127.0.0.1:8080/v1").expect("valid");
    assert_eq!(endpoint.url(), "http://127.0.0.1:8080/v1");
    assert!(endpoint.is_loopback());

    let secret = SecretString::new(SECRET).expect("non-empty");
    assert!(!format!("{secret:?}").contains(SECRET));
    assert!(!format!("{secret}").contains(SECRET));

    let client = build_client(endpoint.url(), SECRET).expect("valid client");
    assert!(!format!("{client:?}").contains(SECRET));
}

#[tokio::test]
async fn external_caller_can_drop_borrowed_inputs_before_polling() {
    use std::future::IntoFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::routing::post;
    use host_client::{Broker, BrokerPool, Client, Endpoint, provider_by_name};
    use runvil_context::{InferenceBroker, InferenceRequest, SharedItem};
    use runvil_types::ToolOffer;
    use serde_json::{Value, json};

    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(None::<Value>));
    let app = Router::new().route(
        "/chat/completions",
        post({
            let calls = Arc::clone(&calls);
            let seen = Arc::clone(&seen);
            move |axum::Json(body): axum::Json<Value>| async move {
                calls.fetch_add(1, Ordering::SeqCst);
                *seen.lock().unwrap() = Some(body);
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let endpoint = Endpoint::new(
        "office",
        provider_by_name("openai").unwrap(),
        BaseUrl::new(&root).unwrap(),
        Some(SecretString::new("tok").unwrap()),
    )
    .unwrap();
    let pool = BrokerPool::default();
    let client: Client = pool.client(endpoint).unwrap();
    let model = client.model("gpt-5.4-mini").unwrap();
    let messages = vec![SharedItem::user("hello")];
    let tools = vec![ToolOffer {
        name: "ping".into(),
        description: "Ping".into(),
        input_schema: json!({"type": "object", "properties": {}}),
    }];

    // Prepare synchronously, drop borrowed inputs immediately, then await.
    let pending = model.infer(&messages).tools(&tools).into_future();
    drop(messages);
    drop(tools);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let reply = pending.await.unwrap();
    assert_eq!(reply.visible_text(), "ok");
    let body = seen.lock().unwrap().take().unwrap();
    assert_eq!(body["messages"][0]["content"], "hello");
    assert_eq!(body["tools"][0]["function"]["name"], "ping");

    // Dropping an unpolled prepared future sends nothing.
    let unpolled = model.infer("never sent").into_future();
    drop(unpolled);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Explicit trait dispatch works on a concrete Model and via Broker.
    let request = InferenceRequest::prompt(model.model_id().clone(), "via trait");
    let reply = InferenceBroker::infer(&model, request, None).await.unwrap();
    assert_eq!(reply.visible_text(), "ok");

    let broker = pool
        .prepare(Broker::builder().with_model(model), None)
        .unwrap();
    let retrieved = broker.model(broker.routes().next().unwrap().1).unwrap();
    assert_eq!(
        retrieved
            .infer("via broker model")
            .await
            .unwrap()
            .visible_text(),
        "ok"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}
