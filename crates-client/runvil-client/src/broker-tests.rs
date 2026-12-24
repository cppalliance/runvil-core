use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use serde_json::json;

use super::*;
use crate::transport::tests::spawn_mock;
use crate::{ModelInvocation, ReplyOrigin, RoundId, SecretString, provider_by_name};

fn endpoint(id: &str, url: &str, key: Option<&str>) -> Endpoint {
    let mut provider = (*provider_by_name("openai").unwrap()).clone();
    provider.name = id.into();
    Endpoint::new(
        id,
        Arc::new(provider),
        BaseUrl::new(url).unwrap(),
        key.map(|v| SecretString::new(v).unwrap()),
    )
    .unwrap()
}

fn request(
    broker: &Broker,
    server: &str,
    name: &str,
) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
    let binding = ModelBinding::new(
        "default",
        "",
        ModelId::new(server, name).unwrap(),
        ModelInvocation::new(),
        None,
    );
    let options = binding.completion_options();
    broker.chat(
        binding,
        vec![Message::user("hi")],
        vec![],
        options,
        Round::new(RoundId::new(0), ReplyOrigin::Chat),
        None,
    )
}

#[test]
fn reuse_only_matching_snapshots_in_the_same_pool() {
    let pool = BrokerPool::default();
    let config = |key| {
        BrokerConfig::new(vec![endpoint("a", "https://example.org", key)])
            .with_model("a/pro")
            .with_role(ModelRole::Fast, "a/flash")
    };
    let original = config(Some("old"));
    let active = pool.prepare(original.clone(), None).unwrap();
    let next = |input| pool.clone().prepare(input, Some(&active)).unwrap();
    assert!(Arc::ptr_eq(&active, &next(original.clone())));
    assert!(pool.prepare(config(None), Some(&active)).is_err());
    for changed in [
        config(Some("rotated")),
        original.clone().with_role(ModelRole::Fast, "a/pro"),
        original.clone().with_model("a/flash"),
        original
            .clone()
            .with_request_limits(Duration::from_secs(300), NonZeroU64::MAX),
    ] {
        assert!(!Arc::ptr_eq(&active, &next(changed)));
    }
    let other = BrokerPool::default()
        .prepare(original, Some(&active))
        .unwrap();
    assert!(!Arc::ptr_eq(&active, &other));
}

#[test]
fn reject_invalid_selections_but_ignore_unselected_endpoints() {
    let remote = endpoint("gemini", "https://invalid.test/private-route", None);
    let local = endpoint("unsloth", "http://localhost:9999/v1", None);
    let config = BrokerConfig::new(vec![remote, local]);
    assert!(Broker::new(config.clone()).is_err());
    assert!(Broker::new(config.clone().with_model("unknown/other")).is_err());
    let error = Broker::new(config.clone().with_model("google/model")).unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "provider_auth");
    assert_eq!(error.facts[&ErrorFact::Path], "google/model");
    assert!(!format!("{config:?} {error:?}").contains("private-route"));
    let broker =
        Broker::new(config.with_role(ModelRole::Fast, "unsloth-desktop/team/model")).unwrap();
    let selection = broker.model_selection();
    assert!(selection.selected_model.is_none());
    assert_eq!(selection.role_models[&ModelRole::Fast].server(), "unsloth");
    assert_eq!(selection.role_models[&ModelRole::Fast].name(), "team/model");
}

#[test]
fn reject_ambiguous_aliases_and_runpod_deployments_before_dispatch() {
    let alias = BrokerConfig::new(vec![
        endpoint("gemini", "http://localhost:8888", None),
        endpoint("google", "http://localhost:8889", None),
    ]);
    assert!(Broker::new(alias.with_model("google/x")).is_err());
    let config = BrokerConfig::new(vec![endpoint(
        "runpod",
        "https://api.runpod.ai/v2",
        Some("dummy"),
    )])
    .with_model("runpod/a/team/m");
    let same = Broker::new(config.clone().with_role(ModelRole::Fast, "runpod/a/team/m")).unwrap();
    assert_eq!(same.routes().count(), 1);
    let (selector, id, ep) = same.routes().next().unwrap();
    assert_eq!(selector, "runpod/a/team/m");
    assert_eq!(id.name(), "team/m");
    assert_eq!(ep.base_url().url(), "https://api.runpod.ai/v2/a/openai/v1");
    let error =
        Broker::new(config.clone().with_role(ModelRole::Fast, "runpod/b/team/m")).unwrap_err();
    assert!(error.message.contains("multiple deployments"));
    for invalid in ["runpod/m", "runpod/../m", "runpod/a%2Fb/m", "runpod/a/"] {
        assert!(Broker::new(config.clone().with_model(invalid)).is_err());
    }
    let configured = BrokerConfig::new(vec![endpoint("runpod", "http://localhost:8888/v1", None)]);
    assert_eq!(
        configured.resolve_model("runpod/team/m").unwrap().1.name(),
        "team/m"
    );
    assert!(configured.resolve_model("runpod/bad\nmodel").is_err());
}

#[tokio::test(start_paused = true)]
async fn dispatch_uses_full_id_and_rotation_preserves_in_flight_configuration() {
    let (send, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route("/{route}/chat/completions", post(
        move |axum::extract::Path(route): axum::extract::Path<String>, headers: HeaderMap,
              axum::Json(body): axum::Json<serde_json::Value>| {
            send.send((route, headers["authorization"].to_str().unwrap().to_owned(), body["model"].clone())).unwrap();
            async {
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            }
        }
    ));
    let root = spawn_mock(app).await;
    let config = |key| {
        BrokerConfig::new(vec![
            endpoint("a", &format!("{root}/a"), Some(key)),
            endpoint("b", &format!("{root}/b"), Some("other")),
        ])
        .with_model("a/team/m")
        .with_role(ModelRole::Fast, "b/team/m")
    };
    let old = Broker::new(config("old")).unwrap();
    let outstanding = request(&old, "a", "team/m");
    assert!(old.reconfigured(BrokerConfig::new(Vec::new())).is_err());
    let new = old.reconfigured(config("new")).unwrap();
    assert!(request(&new, "a", "unlisted").await.is_err());
    assert!(request(&new, "c", "team/m").await.is_err());
    assert!(seen.try_recv().is_err());
    outstanding.await.unwrap();
    request(&new, "b", "team/m").await.unwrap();
    request(&new, "a", "team/m").await.unwrap();
    request(&old, "a", "team/m").await.unwrap();
    for (route, key) in [("a", "old"), ("b", "other"), ("a", "new"), ("a", "old")] {
        assert_eq!(
            seen.try_recv().unwrap(),
            (route.into(), format!("Bearer {key}"), json!("team/m"))
        );
    }
    assert!(seen.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn delayed_rejection_preserves_the_configured_timeout_and_original_selector() {
    let root = spawn_mock(Router::new().route(
        "/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_secs(150)).await;
            (StatusCode::FORBIDDEN, "secret-echo")
        }),
    ))
    .await;
    let config = BrokerConfig::new(vec![endpoint("office", &root, Some("secret-echo"))])
        .with_model("OFFICE/team/model");
    let default = Broker::new(config.clone()).unwrap();
    let timed_out = request(&default, "office", "team/model").await.unwrap_err();
    assert_eq!(timed_out.code, ErrorCode::Timeout);
    let broker = default
        .reconfigured(config.with_request_limits(Duration::from_secs(300), NonZeroU64::MAX))
        .unwrap();
    let error = request(&broker, "office", "team/model").await.unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "provider_rejected_key");
    assert_eq!(error.facts[&ErrorFact::Name], "OPENAI_API_KEY");
    assert_eq!(error.facts[&ErrorFact::Path], "OFFICE/team/model");
    assert!(!format!("{error:?} {broker:?}").contains("secret-echo"));
}
