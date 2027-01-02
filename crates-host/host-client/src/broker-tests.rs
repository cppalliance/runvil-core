use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use runvil_types::{
    InferenceOptions, ModelControls, SecretString, ThinkingRequest, ThinkingSupport,
};
use serde_json::json;

use super::*;
use crate::transport::tests::spawn_mock;
use crate::{Client, provider_by_name};

fn role(name: &str) -> ModelRole {
    ModelRole::new(name).unwrap()
}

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
) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
    let model = ModelId::new(server, name).unwrap();
    broker.infer(InferenceRequest::prompt(model, "hi"), None)
}

#[test]
fn reuse_compares_shape_order_and_member_options_without_duplicating_routes() {
    let pool = BrokerPool::default();
    let base = BrokerConfig::new(vec![endpoint("a", "http://localhost:8000", None)]);
    let list = |members| base.clone().with_role_list(role("clerks"), members);
    let low = ("a/m", ModelBindingOptions::new().with_effort("low"));
    let high = ("a/m", ModelBindingOptions::new().with_effort("high"));
    let config = list(vec![low.clone(), high.clone()]);
    let current = pool.prepare(config.clone(), None).unwrap();
    assert_eq!(current.routes().count(), 1);
    assert!(Arc::ptr_eq(
        &current,
        &pool.prepare(config, Some(&current)).unwrap()
    ));
    for changed in [
        list(vec![high.clone(), low.clone()]),
        list(vec![low.clone(), low.clone()]),
    ] {
        assert!(!Arc::ptr_eq(
            &current,
            &pool.prepare(changed, Some(&current)).unwrap()
        ));
    }
    let single = pool.prepare(list(vec![low.clone()]), None).unwrap();
    let scalar = base
        .clone()
        .with_role_options(role("clerks"), low.0, low.1.clone());
    assert!(!Arc::ptr_eq(
        &single,
        &pool.prepare(scalar, Some(&single)).unwrap()
    ));
    for n in [0, 1, 100] {
        let config = list(vec![low.clone(); n]);
        let broker = config.clone().build().unwrap();
        assert_eq!(
            config.local_models().unwrap(),
            (broker.model_selection(), broker.catalog())
        );
        assert!(
            matches!(&broker.model_selection().roles["clerks"], RoleAssignment::List(v) if v.len() == n)
        );
    }
    let bad = list(vec![low.clone(), ("missing/b", ModelBindingOptions::new())]);
    assert!(bad.build().unwrap_err().message.contains("clerks[2]"));
    assert!(
        base.with_role_list(ModelRole::default_role(), [low])
            .build()
            .is_err()
    );
}

#[test]
fn keyless_roles_share_one_model_across_aliases_and_match_the_live_broker() {
    let config = Broker::builder()
        .with_role(ModelRole::default_role(), "google/gemini-2.5-pro")
        .with_role(role("fast"), "GEMINI/gemini-2.5-pro");
    let (selection, catalog) = config.local_models().unwrap();
    let id = ModelId::new("gemini", "gemini-2.5-pro").unwrap();
    assert!(selection.selected_model.is_none());
    assert_eq!(
        selection.roles[&ModelRole::default_role()]
            .as_scalar()
            .unwrap()
            .id,
        id
    );
    assert_eq!(selection.roles[&role("fast")].as_scalar().unwrap().id, id);
    assert_eq!(catalog.models().len(), 1);
    assert_eq!(catalog.get(&id).unwrap().provider(), Some("gemini"));

    let provider = provider_by_name("gemini").unwrap();
    let keyless = config.clone().with_endpoints(vec![
        Endpoint::from_provider(provider.clone(), None).unwrap(),
    ]);
    assert_eq!(keyless.local_models().unwrap().1, catalog);
    let error = keyless.resolve_model("google/gemini-2.5-pro").unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "provider_auth");
    let error = keyless.build().unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "provider_auth");
    assert_eq!(error.facts[&ErrorFact::Path], "google/gemini-2.5-pro");

    let remote =
        Endpoint::from_provider(provider, Some(SecretString::new("dummy").unwrap())).unwrap();
    let broker = config.with_endpoints(vec![remote]).build().unwrap();
    assert_eq!(broker.model_selection().roles, selection.roles);
    assert_eq!(broker.catalog(), catalog);
    let model = broker.model(&id).unwrap();
    assert_eq!(model.catalog(), catalog);
}

#[test]
fn local_defaults_distinguish_openai_routes_without_registering_live_endpoints() {
    let config = Broker::builder()
        .with_model("openai-responses/gpt-5.4-mini")
        .with_role(role("fast"), "openai/gpt-5.4-mini");
    let (selection, catalog) = config.local_models().unwrap();
    let responses = selection.selected_model.unwrap();
    let chat = &selection.roles[&role("fast")].as_scalar().unwrap().id;
    assert_eq!(responses.server(), "openai-responses");
    assert_eq!(chat.server(), "openai");
    assert_ne!(
        catalog.get(&responses).unwrap().controls.tools,
        catalog.get(chat).unwrap().controls.tools
    );
    assert!(config.build().is_err());
}

#[test]
fn reuse_only_matching_snapshots_in_the_same_pool() {
    let pool = BrokerPool::default();
    let config = |key| {
        BrokerConfig::new(vec![endpoint("a", "https://example.org", key)])
            .with_model("a/pro")
            .with_role(role("fast"), "a/flash")
    };
    let original = config(Some("old"));
    let active = pool.prepare(original.clone(), None).unwrap();
    let next = |input| pool.clone().prepare(input, Some(&active)).unwrap();
    assert!(Arc::ptr_eq(&active, &next(original.clone())));
    assert!(pool.prepare(config(None), Some(&active)).is_err());
    for changed in [
        config(Some("rotated")),
        original.clone().with_role(role("fast"), "a/pro"),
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

#[tokio::test]
async fn deployment_facts_and_caps_are_local_per_route_and_invalidate_reuse() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = calls.clone();
    let root = spawn_mock(Router::new().fallback(move || async move {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        StatusCode::BAD_REQUEST
    }))
    .await;
    let config = BrokerConfig::new(vec![endpoint("unsloth", &root, None)])
        .with_model("unsloth-desktop/team/model")
        .with_role(role("fast"), "unsloth/team/other");
    let id = config.resolve_model("unsloth/team/model").unwrap().1;
    let info = ModelDescriptor::new(
        id.clone(),
        "loaded",
        NonZeroU32::new(32_768),
        ThinkingSupport::Switchable,
    )
    .with_max_output(NonZeroU32::new(8192));
    let capped = config
        .clone()
        .with_context_window(id.clone(), NonZeroU32::new(65_536).unwrap())
        .with_max_output(id.clone(), NonZeroU32::new(4096).unwrap())
        .with_model_info(info.clone());
    let pool = BrokerPool::default();
    let original = pool.prepare(capped.clone(), None).unwrap();
    let models = original.catalog();
    assert_eq!(capped.local_models().unwrap().1, models);
    let profile = models.get(&id).unwrap();
    assert_eq!(profile.context(), NonZeroU32::new(32_768));
    assert_eq!(profile.max_output(), NonZeroU32::new(4096));
    assert_eq!(profile.thinking(), Some(ThinkingSupport::Switchable));
    assert_eq!(profile.provider(), Some("unsloth"));
    let other = models
        .get(&ModelId::new("unsloth", "team/other").unwrap())
        .unwrap();
    assert_eq!(other.context(), None);
    assert_eq!(other.thinking(), None);
    assert!(Arc::ptr_eq(
        &original,
        &pool.prepare(capped.clone(), Some(&original)).unwrap()
    ));
    let frozen = InferenceRequest::prompt(id.clone(), "hi")
        .resolve_for(profile)
        .unwrap();
    let smaller = capped
        .clone()
        .with_context_window(id.clone(), NonZeroU32::new(16_384).unwrap());
    let fresh = pool.prepare(smaller, Some(&original)).unwrap();
    assert!(!Arc::ptr_eq(&original, &fresh));
    assert_eq!(
        fresh.catalog().get(&id).unwrap().context(),
        NonZeroU32::new(16_384)
    );
    let error = fresh.infer(frozen, None).await.unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "requirement_conflict");
    // A reported switch does not identify an Unsloth chat template.
    let error = original
        .infer(
            InferenceRequest::prompt(id.clone(), "hi")
                .with_options(InferenceOptions::default().with_thinking(ThinkingRequest::Enabled)),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "unsupported_setting");
    for change in [
        config,
        capped
            .clone()
            .with_model_info(info.clone().with_images(true)),
        capped
            .clone()
            .with_model_info(info.clone().with_controls(ModelControls {
                default_thinking: Some(true),
                ..Default::default()
            })),
        capped
            .clone()
            .with_max_output(id.clone(), NonZeroU32::new(2048).unwrap()),
    ] {
        assert!(!Arc::ptr_eq(
            &original,
            &pool.prepare(change, Some(&original)).unwrap()
        ));
    }
    let error = original
        .infer(
            InferenceRequest::prompt(id, "too long").with_options(
                InferenceOptions::default()
                    .with_max_tokens(NonZeroU32::new(4097).unwrap())
                    .with_thinking(ThinkingRequest::Enabled),
            ),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "invalid_value");
    assert!(Broker::new(capped.with_model_info(info.with_provider("openai"))).is_err());
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn template_opt_in_requires_a_compatible_switch_only_profile() {
    for name in ["unsloth", "openai"] {
        let config = BrokerConfig::new(vec![endpoint(name, "http://localhost/v1", None)])
            .with_model(format!("{name}/model"));
        let mut info = ModelDescriptor::new(ModelId::new(name, "model").unwrap(), "", None, None);
        info.controls.verified_template_switch = true;
        for mode in [
            None,
            Some(ThinkingSupport::Never),
            Some(ThinkingSupport::Always),
        ] {
            info.thinking = mode;
            let err = Broker::new(config.clone().with_model_info(info.clone())).unwrap_err();
            assert_eq!(err.facts[&ErrorFact::Reason], "provider_config");
        }
        info.thinking = Some(ThinkingSupport::Switchable);
        let mut budget = info.clone();
        budget.controls.budget_range = Some(NonZeroU32::MIN..=NonZeroU32::MAX);
        for invalid in [
            budget,
            info.clone().with_adaptive_thinking(true),
            info.clone().with_effort_levels(vec!["low".into()]),
        ] {
            assert!(Broker::new(config.clone().with_model_info(invalid)).is_err());
        }
        assert_eq!(
            Broker::new(config.with_model_info(info)).is_ok(),
            name == "unsloth"
        );
    }
}

#[tokio::test]
async fn template_verification_follows_the_selected_model_across_local_aliases() {
    let root = spawn_mock(Router::new().route(
        "/chat/completions",
        post(|axum::Json(body): axum::Json<serde_json::Value>| async move {
            assert_eq!(body["model"], "team/model");
            assert_eq!(body["chat_template_kwargs"], json!({"enable_thinking":false}));
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
        }),
    )).await;
    let config = BrokerConfig::new(vec![endpoint("unsloth", &root, None)])
        .with_model("unsloth-desktop/team/model")
        .with_role(role("fast"), "unsloth/team/other");
    let id = config.resolve_model("unsloth-studio/team/model").unwrap().1;
    let mut info = ModelDescriptor::new(id.clone(), "", None, ThinkingSupport::Switchable);
    let pool = BrokerPool::default();
    let original = pool
        .prepare(config.clone().with_model_info(info.clone()), None)
        .unwrap();
    info.controls.verified_template_switch = true;
    let broker = pool
        .prepare(config.with_model_info(info), Some(&original))
        .unwrap();
    assert!(!Arc::ptr_eq(&original, &broker));
    let models = broker.catalog();
    assert!(models.get(&id).unwrap().controls.verified_template_switch);
    let other = ModelId::new("unsloth", "team/other").unwrap();
    assert!(
        !models
            .get(&other)
            .unwrap()
            .controls
            .verified_template_switch
    );
    let turn = InferenceRequest::prompt(id, "hi")
        .with_options(InferenceOptions::default().with_thinking(ThinkingRequest::Disabled));
    assert_eq!(broker.infer(turn, None).await.unwrap().visible_text(), "ok");
}

#[test]
fn reject_invalid_selections_but_ignore_unselected_endpoints() {
    let remote = endpoint("gemini", "https://invalid.test/private-route", None);
    let local = endpoint("unsloth", "http://localhost:9999/v1", None);
    let config = BrokerConfig::new(vec![remote, local]);
    let (empty_selection, empty_catalog) = config.local_models().unwrap();
    assert!(empty_selection.selected_model.is_none());
    assert!(empty_selection.roles.is_empty());
    assert!(empty_catalog.models().is_empty());
    let empty_broker = Broker::new(config.clone()).unwrap();
    assert!(empty_broker.catalog().models().is_empty());
    assert!(empty_broker.model_selection().selected_model.is_none());
    assert!(empty_broker.model_selection().roles.is_empty());
    assert!(
        config
            .clone()
            .with_model("unknown/other")
            .local_models()
            .is_err()
    );
    assert!(Broker::new(config.clone().with_model("unknown/other")).is_err());
    let error = Broker::new(config.clone().with_model("google/model")).unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "provider_auth");
    assert_eq!(error.facts[&ErrorFact::Path], "google/model");
    assert!(!format!("{config:?} {error:?}").contains("private-route"));
    let broker = Broker::new(config.with_role(role("fast"), "unsloth-desktop/team/model")).unwrap();
    let selection = broker.model_selection();
    assert!(selection.selected_model.is_none());
    assert_eq!(
        selection.roles[&role("fast")]
            .as_scalar()
            .unwrap()
            .id
            .server(),
        "unsloth"
    );
    assert_eq!(
        selection.roles[&role("fast")]
            .as_scalar()
            .unwrap()
            .id
            .name(),
        "team/model"
    );
}

#[test]
fn reject_ambiguous_aliases_and_runpod_deployments_before_dispatch() {
    let alias = BrokerConfig::new(vec![
        endpoint("gemini", "http://localhost:8888", None),
        endpoint("google", "http://localhost:8889", None),
    ])
    .with_model("google/x");
    assert!(alias.local_models().is_err());
    assert!(Broker::new(alias).is_err());
    let config = BrokerConfig::new(vec![endpoint(
        "runpod",
        "https://api.runpod.ai/v2",
        Some("dummy"),
    )])
    .with_model("runpod/a/team/m");
    let same = Broker::new(config.clone().with_role(role("fast"), "RUNPOD/a/team/m")).unwrap();
    assert_eq!(same.routes().count(), 1);
    let (selector, id, ep) = same.routes().next().unwrap();
    assert_eq!(selector, "runpod/a/team/m");
    assert_eq!(id.name(), "team/m");
    assert_eq!(ep.base_url().url(), "https://api.runpod.ai/v2/a/openai/v1");
    let conflict = config.clone().with_role(role("fast"), "runpod/b/team/m");
    assert!(conflict.local_models().is_err());
    let error = Broker::new(conflict).unwrap_err();
    assert!(error.message.contains("multiple deployments"));
    for invalid in ["runpod/m", "runpod/../m", "runpod/a%2Fb/m", "runpod/a/"] {
        let invalid = config.clone().with_model(invalid);
        assert!(invalid.local_models().is_err());
        assert!(Broker::new(invalid).is_err());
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
    let (release, replies) = tokio::sync::watch::channel(false);
    let app = Router::new().route(
        "/{route}/chat/completions",
        post(
            move |axum::extract::Path(route): axum::extract::Path<String>,
                  headers: HeaderMap,
                  axum::Json(body): axum::Json<serde_json::Value>| {
                let auth = headers["authorization"].to_str().unwrap().to_owned();
                send.send((route, auth, body["model"].clone())).unwrap();
                let mut replies = replies.clone();
                async move {
                    replies.wait_for(|ready| *ready).await.unwrap();
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                }
            },
        ),
    );
    let root = spawn_mock(app).await;
    let service = |key| endpoint("a", &format!("{root}/a"), Some(key));
    let fixed = Model::from_endpoint(service("old"), "team/fixed").unwrap();
    let config = |key| {
        BrokerConfig::new(vec![
            service(key),
            endpoint("b", &format!("{root}/b"), Some("other")),
        ])
        .with_model("a/team/m")
        .with_role(role("fast"), "b/team/m")
        .with_role(role("strong"), fixed.clone())
    };
    let old = Broker::new(config("old")).unwrap();
    let mut outstanding = request(&old, "a", "team/m");
    let first = tokio::select! {
        captured = seen.recv() => captured.unwrap(),
        result = &mut outstanding => panic!("request ended before rotation: {result:?}"),
    };
    assert_eq!(first, ("a".into(), "Bearer old".into(), json!("team/m")));
    assert!(
        old.reconfigured(BrokerConfig::new(Vec::new()).with_model("missing/model"))
            .is_err()
    );
    let new = old.reconfigured(config("new")).unwrap();
    assert!(request(&new, "a", "unlisted").await.is_err());
    assert!(request(&new, "c", "team/m").await.is_err());
    assert!(seen.try_recv().is_err());
    release.send(true).unwrap();
    outstanding.await.unwrap();
    request(&new, "b", "team/m").await.unwrap();
    request(&new, "a", "team/m").await.unwrap();
    request(&new, "a", "team/fixed").await.unwrap();
    request(&old, "a", "team/m").await.unwrap();
    for (route, key, model) in [
        ("b", "other", "team/m"),
        ("a", "new", "team/m"),
        ("a", "old", "team/fixed"),
        ("a", "old", "team/m"),
    ] {
        assert_eq!(
            seen.try_recv().unwrap(),
            (route.into(), format!("Bearer {key}"), json!(model))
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
    assert_eq!(error.facts[&ErrorFact::HttpStatus], 403);
    assert_eq!(error.provider_rejection_status(), Some(403));
    assert_eq!(error.facts[&ErrorFact::Name], "OPENAI_API_KEY");
    assert_eq!(error.facts[&ErrorFact::Path], "OFFICE/team/model");
    assert!(!format!("{error:?} {broker:?}").contains("secret-echo"));
}

#[tokio::test]
async fn broker_builder_combines_models_and_strings_and_reuses_effective_defaults() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(
        String,
        String,
        serde_json::Value,
    )>::new()));
    let root = spawn_mock(Router::new().route(
        "/{route}/chat/completions",
        post({
            let seen = Arc::clone(&seen);
            move |axum::extract::Path(route): axum::extract::Path<String>,
                  headers: HeaderMap,
                  axum::Json(body): axum::Json<serde_json::Value>| async move {
                if route == "deny" {
                    return (StatusCode::FORBIDDEN, "nope").into_response();
                }
                seen.lock().unwrap().push((
                    route,
                    headers["authorization"].to_str().unwrap().into(),
                    body["model"].clone(),
                ));
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                    .into_response()
            }
        }),
    ))
    .await;

    let ep_a = endpoint("a", &format!("{root}/a"), Some("key-a"));
    let ep_b = endpoint("b", &format!("{root}/b"), Some("key-b"));
    let ep_deny = endpoint("deny", &format!("{root}/deny"), Some("key-deny"));

    let pro = Client::new(ep_a.clone())
        .unwrap()
        .model("pro")
        .unwrap()
        .with_context_window(NonZeroU32::new(32_768).unwrap())
        .with_max_output(NonZeroU32::new(4096).unwrap())
        .with_request_limits(Duration::from_secs(90), NonZeroU64::new(2048).unwrap());
    let fast_id = ModelId::new("b", "flash").unwrap();
    let pool = BrokerPool::default();

    // HTTP defaults apply only to selectors. Token caps follow the exact ID.
    let broker = pool
        .prepare(
            Broker::builder()
                .with_endpoints(vec![ep_b.clone()])
                .with_model(pro.clone())
                .with_role(role("fast"), "b/flash")
                .with_request_limits(Duration::from_secs(45), NonZeroU64::new(8192).unwrap())
                .with_context_window(pro.model_id().clone(), NonZeroU32::new(16_384).unwrap())
                .with_max_output(fast_id.clone(), NonZeroU32::new(1024).unwrap()),
            None,
        )
        .unwrap();
    let retrieved_pro = broker.model(pro.model_id()).unwrap();
    let retrieved_fast = broker.model(&fast_id).unwrap();
    assert_eq!(
        retrieved_pro.model_info().context(),
        NonZeroU32::new(16_384)
    );
    assert_eq!(
        retrieved_pro.model_info().max_output(),
        NonZeroU32::new(4096)
    );
    assert_eq!(
        retrieved_pro.request_limits(),
        (Duration::from_secs(90), 2048)
    );
    assert_eq!(retrieved_fast.model_info().context(), None);
    assert_eq!(
        retrieved_fast.model_info().max_output(),
        NonZeroU32::new(1024)
    );
    assert_eq!(
        retrieved_fast.request_limits(),
        (Duration::from_secs(45), 8192)
    );
    let unknown = ModelId::new("c", "missing").unwrap();
    assert_eq!(
        broker.model(&unknown).unwrap_err().code,
        ErrorCode::Unavailable
    );

    // Identical configured Model may share a route across model and role.
    let shared = Broker::builder()
        .with_model(pro.clone())
        .with_role(role("strong"), pro.clone())
        .build()
        .unwrap();
    assert_eq!(shared.routes().count(), 1);

    // Conflicting configurations for the same ModelId are rejected.
    let conflicting = pro
        .clone()
        .with_context_window(NonZeroU32::new(8192).unwrap());
    assert!(
        Broker::builder()
            .with_model(pro.clone())
            .with_role(role("strong"), conflicting)
            .build()
            .is_err()
    );

    // Standalone keyless remote Model is rejected by Broker::builder.
    let keyless_remote =
        Model::from_endpoint(endpoint("remote", "https://example.org/v1", None), "m").unwrap();
    let keyless = Broker::builder().with_model(keyless_remote.clone());
    assert_eq!(keyless.local_models().unwrap().1, keyless_remote.catalog());
    let err = keyless.build().unwrap_err();
    assert_eq!(err.facts[&ErrorFact::Reason], "provider_auth");

    // Retrieved models use their own upstream names and credentials.
    assert_eq!(
        retrieved_pro.infer("hi").await.unwrap().visible_text(),
        "ok"
    );
    assert_eq!(
        retrieved_fast.infer("hi").await.unwrap().visible_text(),
        "ok"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [
            ("a".into(), "Bearer key-a".into(), json!("pro")),
            ("b".into(), "Bearer key-b".into(), json!("flash")),
        ]
    );

    // Retrieved model preserves original selector on HTTP 403.
    let deny_broker = Broker::builder()
        .with_endpoints(vec![ep_deny])
        .with_model("DENY/model")
        .build()
        .unwrap();
    let deny_model = deny_broker
        .model(&ModelId::new("deny", "model").unwrap())
        .unwrap();
    let deny_err = deny_model.infer("hi").await.unwrap_err();
    assert_eq!(deny_err.facts[&ErrorFact::Reason], "provider_rejected_key");
    assert_eq!(deny_err.facts[&ErrorFact::HttpStatus], 403);
    assert_eq!(deny_err.provider_rejection_status(), Some(403));
    assert_eq!(deny_err.facts[&ErrorFact::Path], "DENY/model");

    // Same selector for model and Default role with a custom profile shares one route.
    let profile = ModelDescriptor::new(
        fast_id.clone(),
        "picked",
        NonZeroU32::new(32_768),
        ThinkingSupport::Never,
    );
    let picked = Broker::builder()
        .with_endpoints(vec![ep_b.clone()])
        .with_model("b/flash")
        .with_role(ModelRole::default_role(), "b/flash")
        .with_model_info(profile)
        .build()
        .unwrap();
    assert_eq!(picked.routes().count(), 1);
    assert_eq!(
        picked.model(&fast_id).unwrap().model_info().context(),
        NonZeroU32::new(32_768)
    );

    // Mixing a configured Model and a selector string for the same ModelId is order-independent.
    let model_first = Broker::builder()
        .with_endpoints(vec![ep_a.clone()])
        .with_model(pro.clone())
        .with_role(role("strong"), "a/pro")
        .build();
    let selector_first = Broker::builder()
        .with_endpoints(vec![ep_a.clone()])
        .with_model("a/pro")
        .with_role(role("strong"), pro.clone())
        .build();
    assert!(model_first.is_err());
    assert!(selector_first.is_err());

    // Omitted limits reuse broker prepared with explicit 120s / 16 MiB defaults.
    let omitted = pool
        .prepare(
            Broker::builder()
                .with_endpoints(vec![ep_b.clone()])
                .with_model("b/flash"),
            None,
        )
        .unwrap();
    let explicit_defaults = pool
        .prepare(
            Broker::builder()
                .with_endpoints(vec![ep_b])
                .with_model("b/flash")
                .with_request_limits(
                    Duration::from_secs(120),
                    NonZeroU64::new(16 * 1024 * 1024).unwrap(),
                ),
            Some(&omitted),
        )
        .unwrap();
    assert!(Arc::ptr_eq(&omitted, &explicit_defaults));
}

#[tokio::test]
async fn refresh_and_duplicates_compare_underlying_limits_and_descriptions() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let root = spawn_mock(Router::new().fallback(move || async move {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        StatusCode::BAD_REQUEST
    }))
    .await;
    let ep = endpoint("local", &root, None);
    let pool = BrokerPool::default();
    let client = pool.client(ep.clone()).unwrap();
    let id = ModelId::new("local", "summary").unwrap();
    let nz = |n| NonZeroU32::new(n).unwrap();

    let model_with = |context, max_output| {
        ModelDescriptor::new(id.clone(), "summary", Some(nz(context)), None)
            .with_max_output(Some(nz(max_output)))
    };
    let build = |context, max_output, local_context, local_output| {
        let m = client
            .model_from_info(model_with(context, max_output))
            .unwrap()
            .with_context_window(nz(local_context))
            .with_max_output(nz(local_output));
        Broker::builder().with_model(m)
    };

    // 1. Server lowers max_output from 8,192 to 2,048 beneath a 1,024 app cap.
    let current = pool
        .prepare(build(32_768, 8_192, 16_384, 1_024), None)
        .unwrap();
    let updated = build(32_768, 2_048, 16_384, 1_024);
    let next = pool.prepare(updated.clone(), Some(&current)).unwrap();
    let fresh = pool.prepare(updated, None).unwrap();
    assert!(!Arc::ptr_eq(&current, &next));
    assert_eq!(
        next.model(&id).unwrap().model_info().max_output(),
        Some(nz(1_024))
    );
    assert_eq!(
        fresh.model(&id).unwrap().model_info().max_output(),
        Some(nz(1_024))
    );

    let raised_next = next.model(&id).unwrap().with_max_output(nz(4_096));
    let raised_fresh = fresh.model(&id).unwrap().with_max_output(nz(4_096));
    assert_eq!(raised_next.model_info().max_output(), Some(nz(2_048)));
    assert_eq!(raised_fresh.model_info().max_output(), Some(nz(2_048)));
    let ok_2048 = InferenceRequest::prompt(id.clone(), "Summarize this report.")
        .with_options(InferenceOptions::default().with_max_tokens(nz(2_048)))
        .resolve_for(raised_next.model_info());
    assert!(ok_2048.is_ok());
    let err = raised_next
        .infer("Summarize this report.")
        .options(InferenceOptions::default().with_max_tokens(nz(4_096)))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidValue);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    // 2. Reverse case: server is 2,048; app cap rises from 4,096 to 8,192.
    let low_server = pool
        .prepare(build(32_768, 2_048, 16_384, 4_096), None)
        .unwrap();
    let raised_cap = pool
        .prepare(build(32_768, 2_048, 16_384, 8_192), Some(&low_server))
        .unwrap();
    assert!(!Arc::ptr_eq(&low_server, &raised_cap));
    let widened = raised_cap
        .model(&id)
        .unwrap()
        .with_model_info(model_with(32_768, 16_384))
        .unwrap();
    assert_eq!(widened.model_info().max_output(), Some(nz(8_192)));

    // 3. Same checks for context_window.
    let ctx_current = pool
        .prepare(build(65_536, 4_096, 8_192, 2_048), None)
        .unwrap();
    let ctx_lowered = pool
        .prepare(build(16_384, 4_096, 8_192, 2_048), Some(&ctx_current))
        .unwrap();
    assert!(!Arc::ptr_eq(&ctx_current, &ctx_lowered));
    assert_eq!(
        ctx_lowered
            .model(&id)
            .unwrap()
            .with_context_window(nz(32_768))
            .model_info()
            .context(),
        Some(nz(16_384))
    );
    let ctx_cap_low = pool
        .prepare(build(8_192, 4_096, 16_384, 2_048), None)
        .unwrap();
    let ctx_cap_high = pool
        .prepare(build(8_192, 4_096, 32_768, 2_048), Some(&ctx_cap_low))
        .unwrap();
    assert!(!Arc::ptr_eq(&ctx_cap_low, &ctx_cap_high));
    assert_eq!(
        ctx_cap_high
            .model(&id)
            .unwrap()
            .with_model_info(model_with(65_536, 4_096))
            .unwrap()
            .model_info()
            .context(),
        Some(nz(32_768))
    );

    // 4. Conflicting hidden descriptions under one ModelId fail in both orders.
    let model_a = client
        .model_from_info(model_with(32_768, 8_192))
        .unwrap()
        .with_max_output(nz(1_024));
    let model_b = client
        .model_from_info(model_with(32_768, 2_048))
        .unwrap()
        .with_max_output(nz(1_024));
    assert!(
        Broker::builder()
            .with_model(model_a.clone())
            .with_role(role("fast"), model_b.clone())
            .build()
            .is_err()
    );
    assert!(
        Broker::builder()
            .with_model(model_b)
            .with_role(role("fast"), model_a)
            .build()
            .is_err()
    );

    // Equivalent choices under different spellings share a single route.
    let alias_ep = endpoint("unsloth", &root, None);
    let equiv = Broker::builder()
        .with_endpoints(vec![alias_ep])
        .with_model("unsloth-desktop/team/m")
        .with_role(role("fast"), "unsloth/team/m")
        .build()
        .unwrap();
    assert_eq!(equiv.routes().count(), 1);
    assert_eq!(equiv.routes().next().unwrap().0, "unsloth-desktop/team/m");
}

#[test]
fn catalog_models_register_independently_of_roles_and_invalidate_pool_reuse() {
    let pool = BrokerPool::default();
    let local = endpoint("unsloth", "http://localhost:9999/v1", None);
    let slugs: Vec<String> = (0..100).map(|i| format!("unsloth/model-{i:03}")).collect();

    // 100 catalog models with zero bound roles.
    let zero_roles = BrokerConfig::new(vec![local.clone()]).with_catalog_models(slugs.iter());
    let (local_sel, local_cat) = zero_roles.local_models().unwrap();
    assert!(local_sel.selected_model.is_none());
    assert!(local_sel.roles.is_empty());
    assert_eq!(local_cat.models().len(), 100);
    let broker_zero = pool.prepare(zero_roles.clone(), None).unwrap();
    assert_eq!(broker_zero.catalog().models().len(), 100);
    assert!(broker_zero.model_selection().selected_model.is_none());
    assert!(broker_zero.model_selection().roles.is_empty());
    assert!(Arc::ptr_eq(
        &broker_zero,
        &pool
            .prepare(zero_roles.clone(), Some(&broker_zero))
            .unwrap()
    ));

    // Adding one catalog entry invalidates BrokerPool snapshot reuse.
    let expanded = zero_roles.clone().with_catalog_model("unsloth/extra");
    let broker_expanded = pool.prepare(expanded, Some(&broker_zero)).unwrap();
    assert!(!Arc::ptr_eq(&broker_zero, &broker_expanded));
    assert_eq!(broker_expanded.catalog().models().len(), 101);

    // 100 catalog models with only `default` bound deduplicates cleanly and
    // preserves the role selector spelling.
    let default_only = BrokerConfig::new(vec![local.clone()])
        .with_role(ModelRole::default_role(), "unsloth-desktop/model-000")
        .with_catalog_models(slugs.iter());
    let broker_default = pool.prepare(default_only, None).unwrap();
    assert_eq!(broker_default.catalog().models().len(), 100);
    assert_eq!(broker_default.model_selection().roles.len(), 1);
    assert_eq!(
        broker_default.model_selection().roles[&ModelRole::default_role()]
            .as_scalar()
            .unwrap()
            .id,
        ModelId::new("unsloth", "model-000").unwrap()
    );
    let first_route = broker_default.routes().next().unwrap();
    assert_eq!(first_route.0, "unsloth-desktop/model-000");

    // Conflicting deployment settings between a role and a catalog entry fail.
    let conflict = BrokerConfig::new(vec![endpoint(
        "runpod",
        "https://api.runpod.ai/v2",
        Some("dummy"),
    )])
    .with_role(role("fast"), "runpod/a/team/m")
    .with_catalog_model("runpod/b/team/m");
    assert!(conflict.local_models().is_err());
    assert!(Broker::new(conflict).is_err());
}

#[test]
fn standalone_model_broker_exposes_itself_in_model_selection() {
    let ep = endpoint("unsloth", "http://localhost:9999/v1", None);
    let model = Model::from_endpoint(ep, "solo").unwrap();
    let selection = model.model_selection();
    assert_eq!(selection.selected_model, Some(model.model_id().clone()));
    assert!(selection.roles.is_empty());
}

#[test]
fn arbitrary_declared_roles_bind_and_preserve_lexicographic_order() {
    let local = endpoint("unsloth", "http://localhost:9999/v1", None);
    let config = BrokerConfig::new(vec![local.clone()])
        .with_role(role("writer"), "unsloth/writer-7b")
        .with_role(role("judge"), "unsloth/judge-32b")
        .with_role(ModelRole::default_role(), "unsloth/default-14b");
    let (local_sel, local_cat) = config.local_models().unwrap();
    assert_eq!(local_cat.models().len(), 3);
    let keys: Vec<&str> = local_sel.roles.keys().map(ModelRole::as_str).collect();
    assert_eq!(keys, ["default", "judge", "writer"]);
    assert_eq!(
        local_sel.roles["writer"].as_scalar().unwrap().id.name(),
        "writer-7b"
    );
    assert_eq!(
        local_sel.roles["judge"].as_scalar().unwrap().id.name(),
        "judge-32b"
    );
    assert_eq!(
        local_sel.roles["default"].as_scalar().unwrap().id.name(),
        "default-14b"
    );
    assert!(
        local_sel
            .roles
            .values()
            .all(|a| a.as_scalar().unwrap().options.is_empty())
    );

    let broker = Broker::new(config).unwrap();
    assert_eq!(broker.model_selection(), local_sel);
    assert_eq!(broker.catalog(), local_cat);

    // `with_role_options` populates the member defaults and invalidates
    // `BrokerPool::prepare` reuse when only `role_options` changes.
    let pool = BrokerPool::default();
    let plain_cfg = BrokerConfig::new(vec![local.clone()]).with_role(role("writer"), "unsloth/m1");
    let low_opts = runvil_types::ModelBindingOptions::new().with_effort("low");
    let high_opts = runvil_types::ModelBindingOptions::new().with_effort("high");
    let low_cfg = BrokerConfig::new(vec![local.clone()]).with_role_options(
        role("writer"),
        "unsloth/m1",
        low_opts.clone(),
    );
    let high_cfg = BrokerConfig::new(vec![local]).with_role_options(
        role("writer"),
        "unsloth/m1",
        high_opts.clone(),
    );

    let b_plain = pool.prepare(plain_cfg, None).unwrap();
    let b_low = pool.prepare(low_cfg.clone(), Some(&b_plain)).unwrap();
    assert!(!Arc::ptr_eq(&b_plain, &b_low));
    assert_eq!(
        b_low.model_selection().roles["writer"]
            .as_scalar()
            .map(|m| &m.options),
        Some(&low_opts)
    );

    let b_low_reused = pool.prepare(low_cfg, Some(&b_low)).unwrap();
    assert!(Arc::ptr_eq(&b_low, &b_low_reused));

    let b_high = pool.prepare(high_cfg, Some(&b_low)).unwrap();
    assert!(!Arc::ptr_eq(&b_low, &b_high));
    assert_eq!(
        b_high.model_selection().roles["writer"]
            .as_scalar()
            .map(|m| &m.options),
        Some(&high_opts)
    );
}
