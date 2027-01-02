use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use runvil_context::{Conversation, Record, TokenBudget};
use runvil_types::{ErrorFact, InferenceOptions, StreamDelta, ThinkingRequest, ToolReply};

use super::*;
use crate::Endpoint;
use crate::transport::DEFAULT_MAX_RESPONSE_BYTES;
use crate::transport::tests::spawn_mock;

#[path = "direct-tests-timeouts.rs"]
mod timeouts;

fn prompt(client: &Model, text: &str) -> InferenceRequest {
    InferenceRequest::prompt(client.model_id().clone(), text)
}

#[test]
fn known_workloads_and_reroutes_are_inspectable_but_not_chat_routes() {
    for (provider, name, reason) in [
        ("openai", "gpt-image-2.6-sunburst", "unsupported_workload"),
        ("gemini", "gemini-2.5-pro", "model_unavailable"),
        ("gemini", "gemini-2.5-flash", "model_unavailable"),
    ] {
        let spec = provider_by_name(provider).unwrap();
        let endpoint = Endpoint::from_provider(spec, None).unwrap();
        let model = Model::from_endpoint(endpoint, name).unwrap();
        let catalog = model.catalog();
        let info = catalog.get(model.model_id()).unwrap();
        if provider == "openai" {
            assert_eq!(info.kind(), Some(ModelWorkload::Image));
        } else {
            assert_eq!(info.deprecation().unwrap().status, "rerouted");
        }
        let borrowed =
            model.prepare_parts(&[SharedItem::user("hi")], &[], &InferenceOptions::default());
        let owned = model.prepare_request(prompt(&model, "hi"));
        for result in [borrowed, owned] {
            let err = result.err().expect("rejected before dispatch");
            assert_eq!(err.facts[&ErrorFact::Reason], reason);
            assert!(err.prose.contains(&format!("{provider}/{name}")));
        }
    }
}

#[tokio::test]
async fn provider_not_endpoint_id_or_model_name_selects_the_output_field() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let root = spawn_mock(Router::new().route(
        "/chat/completions",
        post(move |axum::Json(body): axum::Json<Value>| async move {
            tx.send(body).unwrap();
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
        }),
    )).await;
    let url = BaseUrl::new(&root).unwrap();
    let provider = provider_by_name("openai").unwrap();
    let compatible = Arc::new(ProviderSpec {
        name: "custom".into(),
        ..(*provider).clone()
    });
    for (id, spec, native) in [("office", provider, true), ("openai", compatible, false)] {
        let endpoint = Endpoint::new(id, spec, url.clone(), None).unwrap();
        let client = Model::from_endpoint(endpoint, "gpt-5.4-mini").unwrap();
        let options = InferenceOptions::default().with_max_tokens(NonZeroU32::new(8192).unwrap());
        let request = if native {
            prompt(&client, "hi").with_options(options.with_effort("highest"))
        } else {
            assert_eq!(client.model_info().thinking(), None);
            prompt(&client, "hi").with_options(options)
        };
        let response = InferenceBroker::infer(&client, request, None)
            .await
            .unwrap();
        let sent = rx.try_recv().unwrap();
        assert_eq!(response.model(), "gpt-5.4-mini");
        assert_eq!(response.visible_text(), "ok");
        assert!(response.raw().is_none());
        assert_eq!(sent["model"], "gpt-5.4-mini");
        assert_eq!(sent["messages"][0]["content"], "hi");
        if native {
            assert_eq!(sent["max_completion_tokens"], 8192);
            assert_eq!(sent["reasoning_effort"], "xhigh");
            assert!(sent.get("max_tokens").is_none());
        } else {
            assert_eq!(sent["max_tokens"], 8192);
            assert!(sent.get("max_completion_tokens").is_none());
            assert!(sent.get("reasoning_effort").is_none());
        }
        assert!(sent.get("chat_template_kwargs").is_none());
    }
}

#[tokio::test]
async fn reject_unknown_unsupported_and_changed_profiles_before_even_probing() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let root = spawn_mock(Router::new().fallback(move || async move {
        count.fetch_add(1, Ordering::SeqCst);
        StatusCode::BAD_REQUEST
    }))
    .await;
    let client = Model::with_endpoint(
        "custom",
        Dialect::OpenAi,
        &root,
        "gpt-5.4-mini",
        SecretString::new("key").unwrap(),
    )
    .unwrap();
    let selection =
        prompt(&client, "hi").with_options(InferenceOptions::default().with_effort("highest"));
    let error = InferenceBroker::infer(&client, selection.clone(), None)
        .await
        .unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "unknown_capability");
    let mut verified = client
        .model_info()
        .clone()
        .with_effort_levels(vec!["low".into(), "high".into()]);
    verified.thinking = Some(ThinkingSupport::Switchable);
    verified.context = NonZeroU32::new(32_768);
    let foreign = verified.clone().with_provider("openai");
    assert!(client.clone().with_model_info(foreign).is_err());
    let client = client
        .with_context_window(NonZeroU32::new(16_384).unwrap())
        .with_model_info(verified)
        .unwrap();
    assert_eq!(client.model_info().context(), NonZeroU32::new(16_384));
    let frozen = selection.resolve_for(client.model_info()).unwrap();
    assert_eq!(frozen.options().effort.as_ref().unwrap().as_str(), "high");
    let error = InferenceBroker::infer(&client, frozen.clone(), None)
        .await
        .unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "unsupported_setting");
    let revised = client
        .model_info()
        .clone()
        .with_effort_levels(vec!["low".into()]);
    let client = client.with_model_info(revised).unwrap();
    let error = InferenceBroker::infer(&client, frozen, None)
        .await
        .unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "requirement_conflict");
    assert!(!client.pacer().is_probed());
    assert_eq!(attempts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn only_a_verified_local_template_sends_the_exact_boolean_switch() {
    use serde_json::json;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new()
        .route("/models", get(|| async { axum::Json(json!({"data": [{
            "id":"team/model", "thinking":"switchable",
            "controls":{"verified_template_switch":true}
        }]})) }))
        .route("/chat/completions", post(move |axum::Json(body): axum::Json<Value>| async move {
            tx.send(body).unwrap();
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
        }));
    let client = Model::with_endpoint(
        "unsloth",
        Dialect::OpenAi,
        &spawn_mock(app).await,
        "team/model",
        SecretString::new("key").unwrap(),
    )
    .unwrap();
    let mut info = client.client.fetch_models().await.unwrap().remove(0);
    assert_eq!(info.thinking(), Some(ThinkingSupport::Switchable));
    assert!(!info.controls.verified_template_switch);
    let unverified = client.with_model_info(info.clone()).unwrap();
    let request = |options| prompt(&unverified, "hi").with_options(options);
    let options = InferenceOptions::default().with_max_tokens(NonZeroU32::new(512).unwrap());
    for mode in [ThinkingRequest::Enabled, ThinkingRequest::Disabled] {
        let turn = request(options.clone().with_thinking(mode));
        let error = InferenceBroker::infer(&unverified, turn, None)
            .await
            .unwrap_err();
        assert_eq!(error.facts[&ErrorFact::Reason], "unsupported_setting");
    }
    info.controls.verified_template_switch = true;
    let client = unverified.clone().with_model_info(info).unwrap();
    let frozen = request(options.clone().with_thinking(ThinkingRequest::Enabled))
        .resolve_for(client.model_info())
        .unwrap();
    let error = InferenceBroker::infer(&unverified, frozen, None)
        .await
        .unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "requirement_conflict");
    for invalid in [
        options.clone().with_thinking(ThinkingRequest::Adaptive),
        options.clone().with_effort("highest"),
        options.clone().with_thinking_budget(NonZeroU32::MIN),
    ] {
        let error = InferenceBroker::infer(&client, request(invalid), None)
            .await
            .unwrap_err();
        assert_eq!(error.facts[&ErrorFact::Reason], "unsupported_setting");
    }
    assert!(!client.pacer().is_probed());
    assert!(rx.try_recv().is_err());

    for mode in [
        None,
        Some(ThinkingRequest::Disabled),
        Some(ThinkingRequest::Enabled),
    ] {
        let mut selected = options.clone();
        selected.thinking = mode;
        let reply = InferenceBroker::infer(&client, request(selected), None)
            .await
            .unwrap();
        let mut expected = json!({
            "model":"team/model", "messages":[{"role":"user","content":"hi"}],
            "max_tokens":512, "stream":true, "stream_options":{"include_usage":true}
        });
        if let Some(mode) = mode {
            expected["chat_template_kwargs"] =
                json!({"enable_thinking":mode == ThinkingRequest::Enabled});
        }
        assert_eq!(rx.try_recv().unwrap(), expected);
        assert_eq!(reply.model(), "team/model");
        assert_eq!(reply.visible_text(), "ok");
    }
}

#[test]
fn discovered_effort_switch_distinguishes_omission_from_explicit_on() {
    let endpoint = Endpoint::from_provider(provider_by_name("openai").unwrap(), None).unwrap();
    let (models, _) = parse_direct_models_body(
        &endpoint,
        br#"{"data":[
            {"id":"single","effort_levels":["none","high"],"default_effort":"none"},
            {"id":"ambiguous","effort_levels":["off","low","high"],"default_effort":"off"},
            {"id":"unspecified","thinking":"switchable","effort_levels":["low","high"]},
            {"id":"gpt-5.4-mini","effort_levels":["none","medium","high"],"default_effort":"none"}
        ]}"#,
    )
    .unwrap();
    assert_eq!(models.len(), 4);
    for info in &models {
        assert_eq!(info.thinking(), Some(ThinkingSupport::Switchable));
        if info.id().name() != "unspecified" {
            assert_eq!(info.controls.default_thinking, Some(false));
        }
        let encode = |options| {
            let request = InferenceRequest::prompt(info.id().clone(), "hi").with_options(options);
            endpoint.encode_request(info, request)
        };
        let options = InferenceOptions::default();
        let omitted = encode(options.clone()).unwrap();
        assert!(omitted.get("reasoning_effort").is_none());
        assert!(omitted.get("thinking").is_none());
        let on = options.clone().with_thinking(ThinkingRequest::Enabled);
        match info.id().name() {
            "single" => assert_eq!(encode(on).unwrap()["reasoning_effort"], "high"),
            "gpt-5.4-mini" => assert_eq!(encode(on).unwrap()["reasoning_effort"], "medium"),
            _ => {
                let error = on.resolve_for(info, false).unwrap_err();
                assert_eq!(error.facts[&ErrorFact::Reason], "unknown_capability");
            }
        }
        assert_eq!(
            encode(options.with_effort("high")).unwrap()["reasoning_effort"],
            "high"
        );
    }
}

#[test]
fn moonshot_discovery_uses_effort_only_for_k3() {
    let endpoint = Endpoint::from_provider(provider_by_name("moonshot").unwrap(), None).unwrap();
    for model in [
        "kimi-k2.6",
        "kimi-k2.7-code",
        "kimi-k2.7-code-highspeed",
        "kimi-k3",
    ] {
        let data = serde_json::json!({"data":[{
            "id": model, "thinking":"switchable", "effort_levels":["none","high"], "default_effort":"none"
        }]});
        let (models, _) =
            parse_direct_models_body(&endpoint, &serde_json::to_vec(&data).unwrap()).unwrap();
        let info = &models[0];
        let req = InferenceRequest::prompt(info.id().clone(), "hi")
            .with_options(InferenceOptions::default().with_thinking(ThinkingRequest::Enabled));
        let body = endpoint.encode_request(info, req).unwrap();
        if model == "kimi-k3" {
            assert_eq!(body["reasoning_effort"], "high");
            assert!(body.get("thinking").is_none());
        } else {
            assert_eq!(body["thinking"]["type"], "enabled");
            assert!(body.get("reasoning_effort").is_none());
        }
    }
}

#[test]
fn discovered_efforts_do_not_replace_a_native_thinking_switch() {
    for (provider, model) in [("deepseek", "unlisted"), ("moonshot", "kimi-k2.6")] {
        let endpoint = Endpoint::from_provider(provider_by_name(provider).unwrap(), None).unwrap();
        let body = serde_json::json!({"data":[
            {"id":model,"effort_levels":["none","low","high"],"default_effort":"none"}
        ]});
        let (models, _) =
            parse_direct_models_body(&endpoint, &serde_json::to_vec(&body).unwrap()).unwrap();
        let info = &models[0];
        let request = InferenceRequest::prompt(info.id().clone(), "hi")
            .with_options(InferenceOptions::default().with_thinking(ThinkingRequest::Enabled));
        let body = endpoint.encode_request(info, request).unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");
        assert!(body.get("reasoning_effort").is_none());
    }
}

#[tokio::test]
async fn discovered_profile_is_installed_explicitly_and_drives_the_wire() {
    let app = Router::new()
        .route("/models", get(|| async { axum::Json(serde_json::json!({"data": [{
            "id":"gpt-5.4-mini", "provider":"other", "thinking":"switchable",
            "effort_levels":["high","none","low","medium"], "default_effort":"low",
            "context":32768, "max_output":4096, "controls":{"max_input":8192}
        }]})) }))
        .route("/chat/completions", post(|axum::Json(body): axum::Json<Value>| async move {
            assert_eq!(body["reasoning_effort"], "high");
            assert_eq!(body["max_completion_tokens"], 4096);
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
        }));
    let client = Model::with_endpoint(
        "openai",
        Dialect::OpenAi,
        &spawn_mock(app).await,
        "gpt-5.4-mini",
        SecretString::new("key").unwrap(),
    )
    .unwrap();
    let discovered = client.client.fetch_models().await.unwrap().remove(0);
    assert_eq!(discovered.provider(), Some("openai"));
    assert_eq!(discovered.effort_levels(), ["low", "medium", "high"]);
    assert_eq!(discovered.default_effort(), Some("low"));
    assert_eq!(discovered.context(), NonZeroU32::new(32_768));
    assert_eq!(discovered.max_output(), NonZeroU32::new(4096));
    assert_eq!(discovered.controls.max_input, NonZeroU32::new(8192));
    assert_eq!(client.model_info().effort_levels().last().unwrap(), "xhigh");
    let request = prompt(&client, "hi")
        .with_options(
            InferenceOptions::default()
                .with_effort("highest")
                .with_max_tokens(NonZeroU32::new(4096).unwrap()),
        )
        .resolve_for(&discovered)
        .unwrap();
    let client = client.with_model_info(discovered).unwrap();
    assert_eq!(
        InferenceBroker::infer(&client, request, None)
            .await
            .unwrap()
            .visible_text(),
        "ok"
    );
}

fn assert_endpoint_headers(headers: &HeaderMap, dialect: Dialect, keyed: bool) {
    let (auth, value) = match dialect {
        Dialect::OpenAi | Dialect::OpenAiResponses => ("authorization", "Bearer test-key"),
        Dialect::Anthropic => ("x-api-key", "test-key"),
        Dialect::Gemini => ("x-goog-api-key", "test-key"),
    };
    for header in ["authorization", "x-api-key", "x-goog-api-key"] {
        if keyed && header == auth {
            assert_eq!(headers[header], value);
        } else {
            assert!(!headers.contains_key(header), "{dialect:?} sent {header}");
        }
    }
    if dialect == Dialect::Anthropic {
        assert_eq!(headers["anthropic-version"], ANTHROPIC_VERSION);
    }
}

#[tokio::test]
async fn keyed_and_keyless_endpoints_scope_models_and_send_only_the_upstream_name() {
    for (dialect, path, model, stream) in [
        (
            Dialect::OpenAiResponses,
            "/v1/responses",
            "vendor/model",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"error\":null,\"output\":[{\"id\":\"msg\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n",
        ),
        (
            Dialect::OpenAi,
            "/v1/chat/completions",
            "vendor/model",
            concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            ),
        ),
        (
            Dialect::Anthropic,
            "/v1/messages",
            "vendor/model",
            concat!(
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\"}}\n\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ),
        ),
        (
            Dialect::Gemini,
            "/v1/models/{*action}",
            "gemini-2.5-pro",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
        ),
    ] {
        for keyed in [false, true] {
            check_endpoint_requests(dialect, path, model, stream, keyed).await;
        }
    }
}

async fn check_endpoint_requests(
    dialect: Dialect,
    path: &str,
    model: &'static str,
    stream: &'static str,
    keyed: bool,
) {
    let app = Router::new()
        .route(
            "/v1/models",
            get(move |headers: HeaderMap| async move {
                assert_endpoint_headers(&headers, dialect, keyed);
                axum::Json(match dialect {
                    Dialect::Gemini => {
                        serde_json::json!({"models": [{"name": format!("models/{model}")}]})
                    }
                    Dialect::OpenAi | Dialect::OpenAiResponses | Dialect::Anthropic => {
                        serde_json::json!({"data": [{"id": model}]})
                    }
                })
            }),
        )
        .route(
            path,
            post(
                move |headers: HeaderMap,
                      uri: axum::http::Uri,
                      axum::Json(body): axum::Json<Value>| async move {
                    assert_endpoint_headers(&headers, dialect, keyed);
                    if dialect == Dialect::OpenAiResponses {
                        assert_eq!(body["store"], false);
                        assert_eq!(body["stream"], true);
                    }
                    if dialect == Dialect::Gemini {
                        assert_eq!(
                            uri.path(),
                            format!("/v1/models/{model}:streamGenerateContent")
                        );
                    } else {
                        assert_eq!(body["model"], model);
                    }
                    stream
                },
            ),
        );
    let root = spawn_mock(app).await;
    let provider = Arc::new(ProviderSpec {
        name: "custom".into(),
        display_name: "Custom Service".into(),
        base_url: BaseUrl::new(&root).expect("default URL"),
        key_env: "CUSTOM_KEY".into(),
        dialect,
    });
    let endpoint = Endpoint::new(
        "office",
        Arc::clone(&provider),
        BaseUrl::new(&format!("{root}/v1/")).expect("override URL"),
        keyed.then(|| SecretString::new("test-key").expect("key")),
    )
    .expect("endpoint");
    let client = Model::from_endpoint(endpoint, model).expect("client");
    assert!(Arc::ptr_eq(client.endpoint().provider(), &provider));
    assert_eq!(client.provider(), "custom");
    let expected = ModelId::new("office", model).expect("id");
    assert_eq!(client.model_id(), &expected);
    let catalog = client.catalog();
    let configured = catalog.get(&expected).expect("endpoint model");
    let local = client.model_info();
    assert_eq!(local.id(), configured.id());
    assert_eq!(local.description(), configured.description());
    assert_eq!(local.context(), configured.context());
    assert_eq!(configured.provider(), Some("custom"));
    assert_eq!(configured.thinking(), None);
    assert_eq!(configured.context(), None);
    assert_eq!(configured.max_output(), None);
    assert_eq!(
        configured.description(),
        format!("Direct Custom Service model `{model}`")
    );
    let listed = client.client.fetch_models().await.expect("model list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id(), &expected);
    assert_eq!(listed[0].provider(), Some("custom"));
    assert_eq!(listed[0].thinking(), None);
    assert_eq!(listed[0].context(), None);
    let completion =
        InferenceBroker::infer(&client, InferenceRequest::prompt(expected, "Hi"), None)
            .await
            .expect("completion");
    assert_eq!(completion.visible_text(), "ok");
    assert_eq!(completion.model(), model);
}

#[tokio::test]
async fn one_discovery_request_yields_distinct_openai_profiles() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let root = spawn_mock(Router::new().route(
        "/models",
        get(move || async move {
            count.fetch_add(1, Ordering::SeqCst);
            axum::Json(serde_json::json!({"data":[{"id":"gpt-5.4"}]}))
        }),
    ))
    .await;
    let endpoint = Endpoint::new(
        "openai",
        provider_by_name("openai").unwrap(),
        BaseUrl::new(&root).unwrap(),
        None,
    )
    .unwrap();
    let client = Model::from_endpoint(endpoint, "gpt-5.4").unwrap();
    let models = client.client.fetch_route_models().await.unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id().server(), "openai");
    assert_eq!(models[1].id().server(), "openai-responses");
    assert_ne!(models[0].controls.tools, models[1].controls.tools);
}

#[tokio::test]
async fn responses_errors_do_not_repeat_private_input() {
    for (status, reply) in [
        (StatusCode::BAD_REQUEST, "PRIVATE context_length_exceeded"),
        (
            StatusCode::OK,
            "data: {\"type\":\"error\",\"message\":\"PRIVATE\"}\n\n",
        ),
        (
            StatusCode::OK,
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"PRIVATE\"}}}\n\n",
        ),
    ] {
        let root = spawn_mock(
            Router::new().route("/responses", post(move || async move { (status, reply) })),
        )
        .await;
        let client = Model::with_endpoint(
            "lab",
            Dialect::OpenAiResponses,
            &root,
            "m",
            SecretString::new("test-key").unwrap(),
        )
        .unwrap();
        let error = InferenceBroker::infer(&client, prompt(&client, "hello"), None)
            .await
            .unwrap_err();
        assert!(!format!("{error:?}").contains("PRIVATE"));
        if status == StatusCode::BAD_REQUEST {
            assert_eq!(error.code, ErrorCode::ContextOverflow);
        }
    }
}

#[tokio::test]
async fn direct_rejects_other_models_and_endpoints_before_dispatch() {
    let root = spawn_mock(Router::new().fallback(|| async { StatusCode::BAD_REQUEST })).await;
    let client = Model::with_endpoint(
        "openai",
        Dialect::OpenAi,
        &root,
        "gpt-5",
        SecretString::new("test-key").expect("key"),
    )
    .expect("client");
    for (server, model) in [("other", "gpt-5"), ("openai", "other")] {
        let id = ModelId::new(server, model).expect("id");
        let error = InferenceBroker::infer(&client, InferenceRequest::prompt(id, "hi"), None)
            .await
            .expect_err("unconfigured model");
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert!(!client.pacer().is_probed());
    }
}

#[tokio::test(start_paused = true)]
async fn direct_chat_tags_credential_rejections_by_status_without_echoing_the_request() {
    for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let app = Router::new().route(
            "/chat/completions",
            post(move |headers: HeaderMap| async move {
                time::sleep(Duration::from_secs(150)).await;
                let key = headers["authorization"].to_str().expect("authorization");
                let address = headers["host"].to_str().expect("address");
                (status, format!("rejected {key} at http://{address}"))
            }),
        );
        let root = spawn_mock(app).await;
        let endpoint = Endpoint::new(
            "alias",
            provider_by_name("openai").expect("provider"),
            BaseUrl::new(&root).expect("root"),
            Some(SecretString::new("private-test-key").expect("key")),
        )
        .expect("endpoint");
        let client = Model::from_endpoint(endpoint, "model")
            .expect("client")
            .with_request_limits(Duration::from_secs(300), NonZeroU64::MAX);
        let error = InferenceBroker::infer(&client, prompt(&client, "Hi"), None)
            .await
            .expect_err("rejected");
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(error.facts[&ErrorFact::Reason], "provider_rejected_key");
        assert_eq!(error.facts[&ErrorFact::HttpStatus], status.as_u16());
        assert_eq!(error.provider_rejection_status(), Some(status.as_u16()));
        assert_eq!(error.facts[&ErrorFact::Name], "OPENAI_API_KEY");
        assert!(!error.facts.contains_key(&ErrorFact::Path));
        let diagnostic = format!("{client:?} {error:?} {error}");
        assert!(!diagnostic.contains("private-test-key"));
        assert!(!diagnostic.contains(&root));
    }
}

#[tokio::test]
async fn fetch_models_reports_http_rejections_immediately_without_reading_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for status in [401_u16, 403_u16] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let root = format!("http://{addr}");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0_u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 {status} Rejected\r\nContent-Length: 64\r\nConnection: close\r\n\r\n"
                    );
                    if stream.write_all(head.as_bytes()).await.is_ok()
                        && stream.flush().await.is_ok()
                    {
                        time::sleep(Duration::from_secs(30)).await;
                    }
                });
            }
        });
        let endpoint = Endpoint::new(
            "openai",
            provider_by_name("openai").expect("provider"),
            BaseUrl::new(&root).expect("root"),
            Some(SecretString::new("private-list-key").expect("key")),
        )
        .expect("endpoint");
        let client = Client::new(endpoint)
            .expect("client")
            .with_request_limits(Duration::from_millis(500), NonZeroU64::MAX);
        for error in [
            client.fetch_models().await.expect_err("fetch_models"),
            client
                .fetch_route_models()
                .await
                .expect_err("fetch_route_models"),
        ] {
            assert_eq!(error.code, ErrorCode::Unavailable);
            assert_eq!(error.facts[&ErrorFact::Reason], "provider_rejected_key");
            assert_eq!(error.facts[&ErrorFact::HttpStatus], status);
            assert_eq!(error.provider_rejection_status(), Some(status));
            assert_eq!(error.facts[&ErrorFact::Name], "OPENAI_API_KEY");
            assert!(!error.facts.contains_key(&ErrorFact::Path));
            let diagnostic = format!("{client:?} {error:?} {error}");
            assert!(!diagnostic.contains("private-list-key"));
            assert!(!diagnostic.contains(&root));
        }
        server.abort();
    }
}

#[test]
fn slug_adapter_preserves_provider_key_and_nested_model() {
    let key = SecretString::new("test-only-secret").expect("key");
    let client = Model::from_slug("openrouter/vendor/model", key.clone()).expect("client");
    let endpoint = client.endpoint();
    assert_eq!(endpoint.id(), "openrouter");
    assert_eq!(endpoint.provider().display_name, "OpenRouter");
    assert_eq!(endpoint.base_url(), &endpoint.provider().base_url);
    assert_eq!(endpoint.key(), Some(&key));
    assert_eq!(client.model_id().name(), "vendor/model");
    assert!(!format!("{client:?}").contains("test-only-secret"));
    for model in ["", "bad\nname"] {
        assert_eq!(
            Model::from_endpoint(endpoint.clone(), model)
                .expect_err("invalid model")
                .code,
            ErrorCode::InvalidValue
        );
    }
}

fn format_rfc3339_utc(when: SystemTime) -> String {
    let dur = when.duration_since(UNIX_EPOCH).expect("post-epoch");
    let total_secs = i64::try_from(dur.as_secs()).expect("secs fit i64");
    let millis = dur.subsec_millis();
    let days = total_secs.div_euclid(86_400);
    let day_secs = total_secs.rem_euclid(86_400);
    let hour = day_secs / 3_600;
    let minute = (day_secs % 3_600) / 60;
    let second = day_secs % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).expect("non-negative doe");
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = i64::try_from(yoe).expect("yoe fits") + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

#[tokio::test]
async fn direct_anthropic_streams_text_and_sends_headers() {
    let captured = Arc::new(Mutex::new((String::new(), String::new(), Value::Null)));
    let captured_clone = Arc::clone(&captured);
    let app = Router::new().route(
        "/messages",
        post(move |headers: HeaderMap, body: Bytes| {
            let captured = Arc::clone(&captured_clone);
            async move {
                let key = headers
                    .get("x-api-key")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let version = headers
                    .get("anthropic-version")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                *captured.lock().expect("lock") = (key, version, parsed);
                concat!(
                    "event: message_start\n",
                    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":10}}}\n\n",
                    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello \"}}\n\n",
                    "event: content_block_delta\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Claude\"}}\n\n",
                    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\n",
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
                    "event: message_stop\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                )
            }
        }),
    );
    let base_url = spawn_mock(app).await;
    let client = Model::with_endpoint(
        "anthropic",
        Dialect::Anthropic,
        &base_url,
        "claude-sonnet-4-5",
        SecretString::new("sk-ant-test").expect("key"),
    )
    .expect("client");

    let deltas = Arc::new(Mutex::new(Vec::new()));
    let deltas_cb = Arc::clone(&deltas);
    let completion = InferenceBroker::infer(
        &client,
        prompt(&client, "Hi"),
        Some(Arc::new(move |event| {
            if let Some(StreamDelta::Text(text)) = event.into_delta() {
                deltas_cb.lock().expect("lock").push(text);
            }
        })),
    )
    .await
    .expect("anthropic completion");

    assert_eq!(completion.visible_text(), "Hello Claude");
    assert_eq!(deltas.lock().expect("lock").concat(), "Hello Claude");
    let timing = completion
        .metrics()
        .and_then(|m| m.client.as_ref())
        .expect("timing");
    assert!(timing.ttft_ms.is_some());
    assert!(timing.mean_itl_ms.is_some());

    let (key, version, body) = captured.lock().expect("lock").clone();
    assert_eq!(key, "sk-ant-test");
    assert_eq!(version, ANTHROPIC_VERSION);
    assert_eq!(body["model"], "claude-sonnet-4-5");
    assert_eq!(body["messages"][0]["content"][0]["text"], "Hi");
    assert_eq!(body["stream"], true);
    assert_eq!(completion.model(), "claude-sonnet-4-5");
}

const SIGNED_TURN: &str = r#"data: {"type":"message_start","message":{"id":"msg_1","role":"assistant","content":[]}}

data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}

data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-A"}}

data: {"type":"content_block_stop","index":0}

data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"I'll check VERSION."}}

data: {"type":"content_block_stop","index":1}

data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_7","name":"read_file","input":{}}}

data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"VERSION\"}"}}

data: {"type":"content_block_stop","index":2}

data: {"type":"message_delta","delta":{"stop_reason":"tool_use"}}

"#;

#[tokio::test(start_paused = true)]
async fn native_mixed_turn_preserves_signed_output_with_or_without_previews() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/messages",
        post(move |body: Bytes| async move {
            tx.send(body).unwrap();
            format!("{SIGNED_TURN}data: {{\"type\":\"message_stop\"}}\n\n")
        }),
    );
    let client = Model::with_endpoint(
        "anthropic",
        Dialect::Anthropic,
        &spawn_mock(app).await,
        "claude-opus-4-6",
        SecretString::new("test-key").expect("key"),
    )
    .expect("client");
    let expected: InferenceResponse = serde_json::from_str(include_str!(
        "../../../crates/runvil-types/tests/fixtures/signed-turn.json"
    ))
    .expect("signed turn");
    let request = prompt(&client, "Read VERSION").with_options(InferenceOptions {
        thinking: Some(ThinkingRequest::Adaptive),
        ..InferenceOptions::default()
    });
    let mut estimated_tokens = 0;
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    let sink: StreamEventSink = Arc::new(move |event| captured.lock().expect("events").push(event));
    for callback in [None, Some(sink)] {
        let reply = InferenceBroker::infer(&client, request.clone(), callback)
            .await
            .expect("mixed reply");
        assert_eq!(reply.output(), expected.output());
        assert_eq!(reply.stop_reason(), expected.stop_reason());
        assert_eq!(reply.pending_calls()[0].id(), "toolu_7");
        assert!(reply.raw().is_none());
        let sent = rx.try_recv().expect("request");
        let body: Value = serde_json::from_slice(&sent).expect("request JSON");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["messages"][0]["content"][0]["text"], "Read VERSION");
        estimated_tokens += estimate_wire_tokens(sent.len());
        assert_eq!(client.pacer().rolling_tokens(), estimated_tokens);
    }
    let events = events.lock().expect("events");
    assert!(events.iter().any(|event| matches!(event,
        StreamEvent::BlockDelta { at, piece: StreamDelta::Text(text) }
        if at.block == 1 && text == "I'll check VERSION."
    )));
    assert!(events.iter().any(|event| matches!(event,
        StreamEvent::BlockStart { at, kind: StreamBlockKind::ToolCall } if at.block == 2
    )));
}

#[tokio::test]
async fn native_eof_after_previews_fails_without_resubmission() {
    for (provider, dialect, model, body) in [
        ("anthropic", Dialect::Anthropic, "claude", SIGNED_TURN),
        (
            "gemini",
            Dialect::Gemini,
            "mock-pro",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"preview\"},{\"functionCall\":{\"name\":\"find\",\"args\":{}}}]}}]}\n\n",
        ),
    ] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let root = spawn_mock(Router::new().fallback(move || async move {
            count.fetch_add(1, Ordering::SeqCst);
            body
        }))
        .await;
        let client = Model::with_endpoint(
            provider,
            dialect,
            &root,
            model,
            SecretString::new("test-key").expect("key"),
        )
        .expect("client");
        let previews = Arc::new(AtomicUsize::new(0));
        let received = Arc::clone(&previews);
        let sink: StreamEventSink = Arc::new(move |event| {
            if let Some(StreamDelta::Text(_)) = event.into_delta() {
                received.fetch_add(1, Ordering::SeqCst);
            }
        });
        let error = InferenceBroker::infer(&client, prompt(&client, "hi"), Some(sink))
            .await
            .expect_err("missing terminal");
        assert_eq!(error.code, ErrorCode::MalformedResponse);
        assert_eq!(previews.load(Ordering::SeqCst), 1);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn dropping_a_native_read_after_a_preview_releases_its_callback() {
    let mut first = Some(Bytes::from_static(SIGNED_TURN.as_bytes()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    let mut stream = Box::pin(read_native_stream(
        async move || match first.take() {
            Some(chunk) => Ok(Some(chunk)),
            None => std::future::pending().await,
        },
        NativeStream::new(Dialect::Anthropic, "claude").expect("decoder"),
        DEFAULT_MAX_RESPONSE_BYTES,
        move |event| captured.lock().expect("events").push(event),
        Instant::now(),
    ));
    tokio::select! {
        biased;
        result = &mut stream => panic!("turn ended before the terminal event: {result:?}"),
        () = std::future::ready(()) => {}
    }
    drop(stream);
    let events = Arc::try_unwrap(events)
        .expect("callback released")
        .into_inner()
        .expect("events");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::BlockDelta { .. }))
    );
}

#[tokio::test]
async fn gemini_checks_the_whole_reply_at_every_byte_split() {
    let answer = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok 🦀\"}]},\"finishReason\":\"STOP\"}]}\n\n";
    let usage = "data: {\"usageMetadata\":{\"promptTokenCount\":2,\"candidatesTokenCount\":4,\"totalTokenCount\":6}}\n\n";
    let duplicate = "data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n";

    for tail in [usage, duplicate] {
        let body = Bytes::from(format!("{answer}{tail}"));
        for split in 0..=body.len() {
            let mut chunks = [body.slice(..split), body.slice(split..)].into_iter();
            let result = read_native_stream(
                async || Ok(chunks.next()),
                NativeStream::new(Dialect::Gemini, "m").unwrap(),
                body.len() as u64,
                |_| {},
                Instant::now(),
            )
            .await;
            if tail == usage {
                let reply = result.unwrap();
                assert_eq!(reply.visible_text(), "ok 🦀");
                assert_eq!(
                    reply.usage().map(|tokens| tokens.total_tokens),
                    Some(6),
                    "split at byte {split}"
                );
            } else {
                assert_eq!(
                    result.unwrap_err().code,
                    ErrorCode::MalformedResponse,
                    "split at byte {split}"
                );
            }
        }
    }
}

#[tokio::test]
async fn native_utf8_validation_includes_comments_and_unfinished_characters_at_eof() {
    let turn = Bytes::from(format!(
        "{SIGNED_TURN}data: {{\"type\":\"message_stop\"}}\n\n"
    ));
    for (tail, valid) in [
        (": 🦀\n\n".as_bytes(), true),
        (b": \xff\n\n", false),
        (b": \xf0\x9fX\n\n", false),
        (b": \xf0\x9f\xa6", false),
    ] {
        let mut chunks =
            std::iter::once(turn.clone()).chain(tail.chunks(1).map(Bytes::from_static));
        let result = read_native_stream(
            async || Ok(chunks.next()),
            NativeStream::new(Dialect::Anthropic, "claude").unwrap(),
            (turn.len() + tail.len()) as u64,
            |_| {},
            Instant::now(),
        )
        .await;
        if valid {
            assert_eq!(result.unwrap().visible_text(), "I'll check VERSION.");
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code, ErrorCode::MalformedResponse);
            assert!(error.prose.contains("provider stream was not UTF-8"));
        }
    }
}

#[tokio::test]
async fn native_stop_does_not_hide_a_late_read_error_or_byte_limit() {
    let turn = Bytes::from(format!(
        "{SIGNED_TURN}data: {{\"type\":\"message_stop\"}}\n\n"
    ));
    for (tail, expected) in [
        (Err(Error::phrased(ErrorCode::Timeout)), ErrorCode::Timeout),
        (Ok(Bytes::from_static(b"\n")), ErrorCode::MalformedResponse),
    ] {
        let mut chunks = [Ok(turn.clone()), tail].into_iter();
        let error = read_native_stream(
            async || chunks.next().transpose(),
            NativeStream::new(Dialect::Anthropic, "claude").unwrap(),
            turn.len() as u64,
            |_| {},
            Instant::now(),
        )
        .await
        .expect_err("the HTTP body must complete within the limits");
        assert_eq!(error.code, expected);
    }
}

#[tokio::test]
async fn native_byte_limit_counts_even_chunks_without_previews() {
    let ping = Bytes::from_static(b"data: {\"type\":\"ping\"}\n\n");
    let mut chunks = [ping.clone(), ping.clone()].into_iter();
    let error = read_native_stream(
        async move || Ok(chunks.next()),
        NativeStream::new(Dialect::Anthropic, "claude").expect("decoder"),
        ping.len() as u64,
        |_| panic!("ping produced a preview"),
        Instant::now(),
    )
    .await
    .expect_err("second ping exceeds wire limit");
    assert_eq!(error.code, ErrorCode::MalformedResponse);
    assert!(error.message.contains("byte limit"), "{error}");
}

#[tokio::test]
async fn direct_gemini_streams_text_and_sends_api_key_header() {
    let captured_key = Arc::new(Mutex::new(String::new()));
    let captured_clone = Arc::clone(&captured_key);
    let app = Router::new().route(
        "/models/{*rest}",
        post(move |headers: HeaderMap, _body: Bytes| {
            let captured = Arc::clone(&captured_clone);
            async move {
                *captured.lock().expect("lock") = headers
                    .get("x-goog-api-key")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hi Gemini\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2,\"totalTokenCount\":7}}\n\n"
            }
        }),
    );
    let base_url = spawn_mock(app).await;
    let client = Model::with_endpoint(
        "gemini",
        Dialect::Gemini,
        &base_url,
        "mock-pro",
        SecretString::new("gem-test-key").expect("key"),
    )
    .expect("client");

    let completion = InferenceBroker::infer(&client, prompt(&client, "Hi"), None)
        .await
        .expect("gemini completion");

    assert_eq!(completion.visible_text(), "Hi Gemini");
    assert_eq!(*captured_key.lock().expect("lock"), "gem-test-key");
}

#[test]
fn direct_client_catalog_returns_matching_model_id() {
    let client = Model::from_slug(
        "anthropic/claude-haiku-4-5-20251001",
        SecretString::new("sk-test").expect("key"),
    )
    .expect("client");
    let catalog = client.catalog();
    let expected = ModelId::new("anthropic", "claude-haiku-4-5-20251001").expect("id");
    let anthropic_info = catalog.get(&expected).expect("anthropic info");
    assert_eq!(anthropic_info.context(), NonZeroU32::new(200_000));
    assert_eq!(anthropic_info.max_output(), NonZeroU32::new(64_000));
    assert_eq!(anthropic_info.thinking(), Some(ThinkingSupport::Switchable));

    let gemini = Model::from_slug(
        "gemini/gemini-2.5-pro",
        SecretString::new("gem-test").expect("key"),
    )
    .expect("gemini client");
    let gemini_catalog = gemini.catalog();
    let gemini_id = ModelId::new("gemini", "gemini-2.5-pro").expect("gemini id");
    let gemini_info = gemini_catalog.get(&gemini_id).expect("gemini info");
    assert_eq!(
        gemini_info.context().map(NonZeroU32::get),
        Some(1_048_576),
        "Gemini 2.5 Pro input limit"
    );
    assert_eq!(
        gemini_info.max_output().map(NonZeroU32::get),
        Some(65_536),
        "Gemini 2.5 Pro output limit"
    );
    assert_eq!(gemini_info.thinking(), Some(ThinkingSupport::Always));
    assert_eq!(
        gemini_info.controls.context_kind,
        ContextWindowLayout::Independent
    );
}

#[tokio::test]
async fn direct_gemini_reports_thoughts_usage_and_rejects_truncated_or_malformed_streams() {
    let captured_body = Arc::new(Mutex::new(Value::Null));
    let captured_cb = Arc::clone(&captured_body);
    let usage_app = Router::new().route(
        "/models/{*rest}",
        post(move |body: Bytes| {
            let captured = Arc::clone(&captured_cb);
            async move {
                *captured.lock().expect("lock") =
                    serde_json::from_slice(&body).expect("request json");
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Answer\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":100,\"candidatesTokenCount\":15,\"thoughtsTokenCount\":25,\"cachedContentTokenCount\":64,\"totalTokenCount\":140}}\n\n"
            }
        }),
    );
    let usage_url = spawn_mock(usage_app).await;
    let client = Model::with_endpoint(
        "gemini",
        Dialect::Gemini,
        &usage_url,
        "gemini-2.5-flash-lite",
        SecretString::new("gem-key").expect("key"),
    )
    .expect("client");
    let completion = InferenceBroker::infer(
        &client,
        prompt(&client, "Hi").with_options(InferenceOptions {
            thinking: Some(ThinkingRequest::Disabled),
            ..InferenceOptions::default()
        }),
        None,
    )
    .await
    .expect("gemini usage completion");
    assert_eq!(
        captured_body.lock().expect("lock")["generationConfig"]["thinkingConfig"],
        serde_json::json!({"thinkingBudget": 0})
    );
    let usage = completion
        .metrics()
        .and_then(|m| m.usage.as_ref())
        .expect("usage");
    assert_eq!(usage.prompt_tokens, 100);
    assert_eq!(usage.completion_tokens, 40);
    assert_eq!(usage.total_tokens, 140);
    assert_eq!(usage.cached_tokens, Some(64));
    assert_eq!(usage.reasoning_tokens, Some(25));

    for stream_payload in [
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"find\",\"args\":{\"q\":\"x\"}}}]},\"finishReason\":\"MAX_TOKENS\"}]}\n\n",
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[]},\"finishReason\":\"MALFORMED_FUNCTION_CALL\"}]}\n\n",
        "data: {broken json\n\n",
    ] {
        let app = Router::new().route(
            "/models/{*rest}",
            post(move || async move { stream_payload }),
        );
        let url = spawn_mock(app).await;
        let bad_client = Model::with_endpoint(
            "gemini",
            Dialect::Gemini,
            &url,
            "mock-pro",
            SecretString::new("gem-key").expect("key"),
        )
        .expect("client");
        let err = InferenceBroker::infer(&bad_client, prompt(&bad_client, "Hi"), None)
            .await
            .expect_err("must reject broken Gemini stream");
        assert_eq!(
            err.code,
            ErrorCode::MalformedResponse,
            "payload {stream_payload:?}: {err:?}"
        );
    }
}

#[tokio::test]
async fn direct_gemini_replays_thought_signature_and_rejects_incompatible_routes() {
    use serde_json::json;

    let gemini_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let gemini_bodies_cb = Arc::clone(&gemini_bodies);
    let gemini_app = Router::new().route(
        "/models/{*rest}",
        post(move |body: Bytes| {
            let bodies = Arc::clone(&gemini_bodies_cb);
            async move {
                let parsed: Value = serde_json::from_slice(&body).expect("json");
                let round = {
                    let mut guard = bodies.lock().expect("lock");
                    guard.push(parsed);
                    guard.len()
                };
                if round == 1 {
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"find\",\"args\":{\"q\":\"rust\"}},\"thoughtSignature\":\"c2lnXzE=\"},{\"functionCall\":{\"name\":\"bare\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n"
                } else {
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"All done\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                }
            }
        }),
    );
    let gemini_url = spawn_mock(gemini_app).await;
    let gemini_client = Model::with_endpoint(
        "gemini",
        Dialect::Gemini,
        &gemini_url,
        "gemini-2.5-flash-lite",
        SecretString::new("gem-key").expect("key"),
    )
    .expect("client");

    let frozen = prompt(&gemini_client, "search")
        .with_options(
            InferenceOptions::default().with_thinking_budget(NonZeroU32::new(4096).unwrap()),
        )
        .resolve_for(gemini_client.model_info())
        .unwrap();
    let round1 = InferenceBroker::infer(&gemini_client, frozen.clone(), None)
        .await
        .expect("round 1");
    let calls = round1.pending_calls();
    assert_eq!(calls.len(), 2);
    let blocks = &round1.output()[0].blocks;
    assert!(blocks[0].replay.is_some());
    assert!(blocks[1].replay.is_none());

    let mut history = Conversation::default();
    history.push(Record::user("search")).unwrap();
    history
        .append_exchange(
            &round1,
            vec![
                ToolReply::text(calls[0], "found rust"),
                ToolReply::text(calls[1], "bare ok"),
            ],
        )
        .expect("paired results");
    let request = frozen
        .with_messages(history.project().unwrap())
        .expect("history");

    let round2 = InferenceBroker::infer(&gemini_client, request.clone(), None)
        .await
        .expect("round 2");
    assert_eq!(round2.visible_text(), "All done");

    let sent_gemini = gemini_bodies.lock().expect("lock")[1].clone();
    for sent in gemini_bodies.lock().unwrap().iter() {
        assert_eq!(
            sent["generationConfig"]["thinkingConfig"],
            json!({"thinkingBudget":4096})
        );
    }
    assert_eq!(
        sent_gemini["contents"][1],
        json!({
            "role": "model",
            "parts": [
                {"functionCall": {"name": "find", "args": {"q": "rust"}}, "thoughtSignature": "c2lnXzE="},
                {"functionCall": {"name": "bare", "args": {}}},
            ]
        })
    );

    // Silently dropping a foreign signature would corrupt the next turn.
    for (provider, dialect, model) in [
        ("openai", Dialect::OpenAi, "gpt-5"),
        ("anthropic", Dialect::Anthropic, "claude-sonnet-4-5"),
    ] {
        let contacted = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&contacted);
        let root = spawn_mock(Router::new().fallback(move || async move {
            count.fetch_add(1, Ordering::SeqCst);
            StatusCode::BAD_REQUEST
        }))
        .await;
        let client = Model::with_endpoint(
            provider,
            dialect,
            &root,
            model,
            SecretString::new("test-key").expect("key"),
        )
        .expect("client");
        let error = InferenceBroker::infer(
            &client,
            request
                .clone()
                .with_options(InferenceOptions::default())
                .with_model(client.model_id().clone())
                .unwrap(),
            None,
        )
        .await
        .expect_err("foreign replay");
        assert_eq!(error.code, ErrorCode::InvalidValue);
        assert_eq!(contacted.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn direct_gemini_retries_429_tpm_past_32_28s_and_fails_free_tier_limit_zero_immediately() {
    // 1. Transient Paid Tier 2 TPM 429 in wire key order (> 2,500 chars of quota/billing
    // boilerplate and violation descriptions BEFORE `Please retry in 32.28s.` and `RetryInfo`)
    // classifies as RateLimited, retries once, and succeeds.
    let tpm_attempts = Arc::new(AtomicUsize::new(0));
    let tpm_attempts_cb = Arc::clone(&tpm_attempts);
    let filler = "x".repeat(2600);
    let wire_tpm_body = format!(
        concat!(
            r#"{{"error":{{"code":429,"message":"You exceeded your current quota, please check "#,
            r#"your plan and billing details. For more information on this error, head to: "#,
            r#"https://ai.google.dev/gemini-api/docs/rate-limits ({filler}).\n"#,
            r#"* Quota exceeded for metric: generativelanguage.googleapis.com/"#,
            r#"generate_content_paid_tier_2_input_token_count, limit: 2000000, model: gemini-2.5-pro\n"#,
            r#"Please retry in 32.28s.","status":"RESOURCE_EXHAUSTED","details":["#,
            r#"{{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":["#,
            r#"{{"quotaMetric":"generativelanguage.googleapis.com/generate_content_paid_tier_2_input_token_count","#,
            r#""quotaId":"GenerateContentPaidTier2InputTokenCountPerModelPerMinute"}}]}},"#,
            r#"{{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"32s"}}]}}"#,
            r#"}}"#
        ),
        filler = filler,
    );
    assert!(wire_tpm_body.len() > 2800);
    assert!(wire_tpm_body[..2000].contains("quota") && wire_tpm_body[..2000].contains("billing"));
    assert!(!wire_tpm_body[..2000].to_lowercase().contains("retry"));
    assert!(!wire_tpm_body[..2000].to_lowercase().contains("minute"));

    let tpm_app = Router::new().route(
        "/models/{*rest}",
        post(move || {
            let count = Arc::clone(&tpm_attempts_cb);
            let body = wire_tpm_body.clone();
            async move {
                let call = count.fetch_add(1, Ordering::SeqCst) + 1;
                if call == 1 {
                    (StatusCode::TOO_MANY_REQUESTS, body).into_response()
                } else {
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Recovered\"}]},\"finishReason\":\"STOP\"}]}\n\n".into_response()
                }
            }
        }),
    );
    let tpm_url = spawn_mock(tpm_app).await;
    let tpm_client = Model::with_endpoint(
        "gemini",
        Dialect::Gemini,
        &tpm_url,
        "mock-pro",
        SecretString::new("gem-key").expect("key"),
    )
    .expect("client");

    let start = tokio::time::Instant::now();
    let completion = InferenceBroker::infer(&tpm_client, prompt(&tpm_client, "Hi"), None)
        .await
        .expect("TPM 429 should retry and succeed");
    let elapsed_ms = start.elapsed().as_millis();
    assert_eq!(tpm_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(completion.visible_text(), "Recovered");
    assert!(
        (32_530..=33_100).contains(&elapsed_ms),
        "expected 32.28s + 250..750ms safety pad, got {elapsed_ms}ms"
    );
    assert_eq!(tpm_client.pacer().learned_tpm(), Some(2_000_000));
    let ttft = completion
        .metrics()
        .and_then(|m| m.client.as_ref())
        .and_then(|c| c.ttft_ms)
        .expect("ttft measured");
    assert!(
        ttft < 500.0,
        "started Instant must reset on the winning attempt, got ttft={ttft}ms"
    );

    // 2. Free-Tier `limit: 0` fails immediately on attempt 1 as QuotaExhausted.
    let free_attempts = Arc::new(AtomicUsize::new(0));
    let free_attempts_cb = Arc::clone(&free_attempts);
    let free_app = Router::new().route(
        "/models/{*rest}",
        post(move || {
            let count = Arc::clone(&free_attempts_cb);
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                let body = serde_json::json!({
                    "error": {
                        "code": 429,
                        "message": "You exceeded your current quota, please check your plan and billing details.\n* Quota exceeded for metric: generativelanguage.googleapis.com/generate_content_free_tier_requests, limit: 0\nPlease retry in 32s.",
                        "status": "RESOURCE_EXHAUSTED",
                        "details": [{
                            "@type": "type.googleapis.com/google.rpc.RetryInfo",
                            "retryDelay": "32s"
                        }]
                    }
                })
                .to_string();
                (StatusCode::TOO_MANY_REQUESTS, body)
            }
        }),
    );
    let free_url = spawn_mock(free_app).await;
    let free_client = Model::with_endpoint(
        "gemini",
        Dialect::Gemini,
        &free_url,
        "mock-pro",
        SecretString::new("gem-key").expect("key"),
    )
    .expect("client");

    let free_start = tokio::time::Instant::now();
    let err = InferenceBroker::infer(&free_client, prompt(&free_client, "Hi"), None)
        .await
        .expect_err("limit: 0 must fail immediately");
    assert_eq!(err.code, ErrorCode::QuotaExhausted);
    assert_eq!(free_attempts.load(Ordering::SeqCst), 1);
    assert!(free_start.elapsed() < Duration::from_millis(50));
}

#[tokio::test(start_paused = true)]
async fn direct_openai_and_anthropic_200_headers_proactively_pace_without_hitting_429() {
    // 1. OpenAI `200 OK` headers (`x-ratelimit-remaining-tokens: 1`, `reset-tokens: 150ms`)
    // proactively delay the second request so the server never returns a 429, and
    // usage reconciliation replaces estimated bytes/4 with actual `prompt_tokens`.
    let openai_calls = Arc::new(AtomicUsize::new(0));
    let openai_calls_cb = Arc::clone(&openai_calls);
    let first_openai_at = Arc::new(Mutex::new(None::<tokio::time::Instant>));
    let first_openai_cb = Arc::clone(&first_openai_at);
    let openai_app = Router::new().route(
        "/chat/completions",
        post(move || {
            let calls = Arc::clone(&openai_calls_cb);
            let first_at = Arc::clone(&first_openai_cb);
            async move {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                let now = tokio::time::Instant::now();
                let body = concat!(
                    "data: {\"id\":\"1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"1\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"id\":\"1\",\"model\":\"gpt-5\",\"choices\":[],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":3,\"total_tokens\":45}}\n\n",
                    "data: [DONE]\n\n"
                );
                if n == 1 {
                    *first_at.lock().expect("lock") = Some(now);
                    let mut headers = HeaderMap::new();
                    headers.insert("x-ratelimit-limit-tokens", HeaderValue::from_static("10000"));
                    headers.insert("x-ratelimit-remaining-tokens", HeaderValue::from_static("1"));
                    headers.insert("x-ratelimit-reset-tokens", HeaderValue::from_static("150ms"));
                    (StatusCode::OK, headers, body).into_response()
                } else {
                    let prev = first_at.lock().expect("lock").expect("first call recorded");
                    if now.duration_since(prev) < Duration::from_millis(150) {
                        (StatusCode::TOO_MANY_REQUESTS, "unpaced burst").into_response()
                    } else {
                        (StatusCode::OK, body).into_response()
                    }
                }
            }
        }),
    );
    let openai_url = spawn_mock(openai_app).await;
    let openai_client = Model::with_endpoint(
        "openai",
        Dialect::OpenAi,
        &openai_url,
        "gpt-5",
        SecretString::new("sk-test").expect("key"),
    )
    .expect("client");

    let start = tokio::time::Instant::now();
    InferenceBroker::infer(&openai_client, prompt(&openai_client, "first"), None)
        .await
        .expect("first openai call");
    assert_eq!(openai_client.pacer().rolling_tokens(), 42);

    InferenceBroker::infer(&openai_client, prompt(&openai_client, "second"), None)
        .await
        .expect("second openai call paced without 429");
    assert_eq!(
        openai_calls.load(Ordering::SeqCst),
        2,
        "client proactively waited 150ms without triggering a 429 retry"
    );
    assert!(start.elapsed() >= Duration::from_millis(150));
    assert_eq!(openai_client.pacer().rolling_tokens(), 84);

    // 2. Anthropic `200 OK` headers with RFC 3339 reset timestamp proactively pace.
    let anth_calls = Arc::new(AtomicUsize::new(0));
    let anth_calls_cb = Arc::clone(&anth_calls);
    let first_anth_at = Arc::new(Mutex::new(None::<tokio::time::Instant>));
    let first_anth_cb = Arc::clone(&first_anth_at);
    let anth_app = Router::new().route(
        "/messages",
        post(move || {
            let calls = Arc::clone(&anth_calls_cb);
            let first_at = Arc::clone(&first_anth_cb);
            async move {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                let now = tokio::time::Instant::now();
                let body = concat!(
                    "event: message_start\n",
                    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":55}}}\n\n",
                    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\n",
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                    "event: message_stop\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                );
                if n == 1 {
                    *first_at.lock().expect("lock") = Some(now);
                    let reset_iso = format_rfc3339_utc(SystemTime::now() + Duration::from_millis(250));
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        "anthropic-ratelimit-input-tokens-limit",
                        HeaderValue::from_static("40000"),
                    );
                    headers.insert(
                        "anthropic-ratelimit-input-tokens-remaining",
                        HeaderValue::from_static("1"),
                    );
                    headers.insert(
                        "anthropic-ratelimit-input-tokens-reset",
                        HeaderValue::from_str(&reset_iso).expect("rfc3339 header"),
                    );
                    (StatusCode::OK, headers, body).into_response()
                } else {
                    let prev = first_at.lock().expect("lock").expect("first call recorded");
                    if now.duration_since(prev) < Duration::from_millis(200) {
                        (StatusCode::TOO_MANY_REQUESTS, "unpaced anthropic burst").into_response()
                    } else {
                        (StatusCode::OK, body).into_response()
                    }
                }
            }
        }),
    );
    let anth_url = spawn_mock(anth_app).await;
    let anth_client = Model::with_endpoint(
        "anthropic",
        Dialect::Anthropic,
        &anth_url,
        "claude-sonnet-4-5",
        SecretString::new("sk-ant").expect("key"),
    )
    .expect("client");

    InferenceBroker::infer(&anth_client, prompt(&anth_client, "first"), None)
        .await
        .expect("first anthropic call");
    assert_eq!(anth_client.pacer().rolling_tokens(), 55);

    InferenceBroker::infer(&anth_client, prompt(&anth_client, "second"), None)
        .await
        .expect("second anthropic call paced without 429");
    assert_eq!(anth_calls.load(Ordering::SeqCst), 2);
    assert_eq!(anth_client.pacer().learned_tpm(), Some(40_000));
    assert_eq!(anth_client.pacer().rolling_tokens(), 110);
}

#[tokio::test(start_paused = true)]
async fn direct_gemini_429_shares_cooldown_across_clones_and_paces_sliding_window() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    let cooldown_violation = Arc::new(AtomicUsize::new(0));
    let violation_cb = Arc::clone(&cooldown_violation);
    let throttled_at = Arc::new(Mutex::new(None::<tokio::time::Instant>));
    let throttled_cb = Arc::clone(&throttled_at);

    let app = Router::new().route(
        "/models/{*rest}",
        post(move || {
            let calls = Arc::clone(&calls_cb);
            let violations = Arc::clone(&violation_cb);
            let throttled = Arc::clone(&throttled_cb);
            async move {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                let now = tokio::time::Instant::now();
                if n == 1 {
                    *throttled.lock().expect("lock") = Some(now);
                    let body = serde_json::json!({
                        "error": {
                            "code": 429,
                            "message": "Resource has been exhausted. Please retry in 2s.",
                            "status": "RESOURCE_EXHAUSTED",
                            "details": [
                                {
                                    "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                                    "violations": [{
                                        "quotaMetric": "generativelanguage.googleapis.com/generate_content_paid_tier_1_input_token_count",
                                        "quotaId": "GenerateContentInputTokenCountPerModelPerMinute",
                                        "quotaValue": "1000"
                                    }]
                                },
                                {
                                    "@type": "type.googleapis.com/google.rpc.RetryInfo",
                                    "retryDelay": "2s"
                                }
                            ]
                        }
                    })
                    .to_string();
                    (StatusCode::TOO_MANY_REQUESTS, body).into_response()
                } else {
                    let first_429 = throttled.lock().expect("lock").expect("429 recorded");
                    if now.duration_since(first_429) < Duration::from_millis(2_200) {
                        violations.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::TOO_MANY_REQUESTS, "hit server during cooldown").into_response()
                    } else {
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":600,\"candidatesTokenCount\":5,\"totalTokenCount\":605}}\n\n".into_response()
                    }
                }
            }
        }),
    );

    let url = spawn_mock(app).await;
    let client = Model::with_endpoint(
        "gemini",
        Dialect::Gemini,
        &url,
        "mock-pro",
        SecretString::new("gem-key").expect("key"),
    )
    .expect("client");

    let start = tokio::time::Instant::now();
    let c1 = client.clone();
    let t1 = tokio::spawn(async move {
        InferenceBroker::infer(&c1, prompt(&c1, "arm 1"), None)
            .await
            .expect("arm 1 succeeds after retry");
        start.elapsed()
    });

    // Give arm 1 50ms to hit the initial 429 and publish the shared cooldown + 1,000 TPM limit.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let c2 = client.clone();
    let t2 = tokio::spawn(async move {
        InferenceBroker::infer(&c2, prompt(&c2, "arm 2"), None)
            .await
            .expect("arm 2 waits behind shared cooldown");
        start.elapsed()
    });

    let (e1, e2) = tokio::join!(t1, t2);
    let (e1, e2) = (e1.expect("join 1"), e2.expect("join 2"));
    assert_eq!(
        cooldown_violation.load(Ordering::SeqCst),
        0,
        "sibling clone must hold behind shared cooldown instead of stampeding"
    );
    assert!(e1 >= Duration::from_millis(2_250));
    assert!(
        e2 >= e1 + Duration::from_millis(950),
        "AIMD steps adaptive_min_gap from 0s to 1s on loopback after initial 429: e1={e1:?}, e2={e2:?}"
    );
    assert_eq!(client.pacer().learned_tpm(), Some(1_000));
    assert_eq!(
        client.pacer().rolling_tokens(),
        1_200,
        "both arms reconciled to 600 actual promptTokenCount each"
    );

    // A third call now sees rolling_tokens (1,200) + est > effective_tpm (800) and paces
    // until arm 1's 60-second sliding window entry expires (~62.5s from start).
    let third_start = tokio::time::Instant::now();
    InferenceBroker::infer(&client, prompt(&client, "arm 3"), None)
        .await
        .expect("arm 3 paced smoothly by sliding 60s window");
    assert!(
        third_start.elapsed() >= Duration::from_secs(57)
            && start.elapsed() >= Duration::from_secs(62),
        "expected sliding window wait until ~62.5s from start, got third_wait={:?}, total={:?}",
        third_start.elapsed(),
        start.elapsed()
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        4,
        "1 initial 429 + 3 successful completions with zero subsequent 429s"
    );
}

#[tokio::test(start_paused = true)]
async fn separate_direct_clients_isolate_cold_start_probes_and_wake_siblings_on_first_headers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Anthropic mock (raw TCP so headers flush at t=4s while SSE body finishes at t=7s):
    // proves BOTH per-provider isolation AND that Request #2 wakes as soon as Request #1
    // receives HTTP headers (at t=4s) BEFORE Request #1's SSE stream body finishes (at t=7s).
    let anth_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind anthropic");
    let anth_addr = anth_listener.local_addr().expect("addr");
    let anth_arrivals = Arc::new(Mutex::new(Vec::<u128>::new()));
    let anth_arrivals_cb = Arc::clone(&anth_arrivals);
    let t0 = tokio::time::Instant::now();

    tokio::spawn(async move {
        for call_idx in 0..2_usize {
            let Ok((mut sock, _)) = anth_listener.accept().await else {
                return;
            };
            let arrivals = Arc::clone(&anth_arrivals_cb);
            tokio::spawn(async move {
                sock.set_nodelay(true).expect("nodelay");
                let mut req_buf = Vec::new();
                let mut chunk = [0_u8; 1024];
                while let Ok(n @ 1..) = sock.read(&mut chunk).await {
                    req_buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = String::from_utf8_lossy(&req_buf).find("\r\n\r\n") {
                        let clen = String::from_utf8_lossy(&req_buf[..end])
                            .lines()
                            .filter_map(|l| l.split_once(':'))
                            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if req_buf.len() >= end + 4 + clen {
                            break;
                        }
                    }
                }
                arrivals
                    .lock()
                    .expect("lock")
                    .push(t0.elapsed().as_millis());
                if call_idx == 0 {
                    // Cold-start prefill takes 4s before HTTP 200 headers flush.
                    tokio::time::sleep(Duration::from_secs(4)).await;
                }
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
                if sock.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                if call_idx == 0 {
                    // Keep SSE body streaming for 3 more seconds (finishing at t=7s).
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
                let sse = concat!(
                    "event: message_start\n",
                    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":12}}}\n\n",
                    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"anth\"}}\n\n",
                    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\n",
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                    "event: message_stop\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                );
                let frame = format!("{:x}\r\n{sse}\r\n0\r\n\r\n", sse.len());
                sock.write_all(frame.as_bytes()).await.expect("write sse");
            });
        }
    });

    // Separate Gemini Model responds immediately with zero delay.
    let gemini_arrivals = Arc::new(Mutex::new(Vec::<u128>::new()));
    let gemini_arrivals_cb = Arc::clone(&gemini_arrivals);
    let gemini_app = Router::new().route(
        "/models/{*rest}",
        post(move || {
            let arrivals = Arc::clone(&gemini_arrivals_cb);
            async move {
                arrivals.lock().expect("lock").push(t0.elapsed().as_millis());
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"gem\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":8,\"candidatesTokenCount\":1,\"totalTokenCount\":9}}\n\n"
            }
        }),
    );
    let gemini_url = spawn_mock(gemini_app).await;

    let anth_client = Model::with_endpoint(
        "anthropic",
        Dialect::Anthropic,
        &format!("http://{anth_addr}"),
        "claude-sonnet-4-5",
        SecretString::new("sk-ant").expect("key"),
    )
    .expect("anthropic client");
    let gemini_client = Model::with_endpoint(
        "gemini",
        Dialect::Gemini,
        &gemini_url,
        "mock-pro",
        SecretString::new("gem-key").expect("key"),
    )
    .expect("gemini client");

    // Launch 2 Anthropic calls and 2 Gemini calls concurrently at t=0.
    let a1_client = anth_client.clone();
    let a1 = tokio::spawn(async move {
        InferenceBroker::infer(&a1_client, prompt(&a1_client, "a1"), None)
            .await
            .expect("a1");
        t0.elapsed().as_millis()
    });
    let a2_client = anth_client.clone();
    let a2 = tokio::spawn(async move {
        InferenceBroker::infer(&a2_client, prompt(&a2_client, "a2"), None)
            .await
            .expect("a2");
        t0.elapsed().as_millis()
    });
    let g1_client = gemini_client.clone();
    let g1 = tokio::spawn(async move {
        InferenceBroker::infer(&g1_client, prompt(&g1_client, "g1"), None)
            .await
            .expect("g1");
        t0.elapsed().as_millis()
    });
    let g2_client = gemini_client.clone();
    let g2 = tokio::spawn(async move {
        InferenceBroker::infer(&g2_client, prompt(&g2_client, "g2"), None)
            .await
            .expect("g2");
        t0.elapsed().as_millis()
    });

    let (a1_done, a2_done, g1_done, g2_done) = tokio::join!(a1, a2, g1, g2);
    let (a1_done, a2_done, g1_done, g2_done) = (
        a1_done.expect("a1"),
        a2_done.expect("a2"),
        g1_done.expect("g1"),
        g2_done.expect("g2"),
    );

    // Gemini completed both requests immediately on loopback, unblocked by Anthropic's 4s probe!
    let mut gem_seen = gemini_arrivals.lock().expect("lock").clone();
    gem_seen.sort_unstable();
    assert!(
        gem_seen[0] < 50,
        "Gemini #1 launched immediately: {gem_seen:?}"
    );
    assert!(
        gem_seen[1] < 50,
        "Gemini #2 launched without 1s gap on loopback while Anthropic probe was still cold: {gem_seen:?}"
    );
    assert!(g1_done < 50 && g2_done < 50);

    // Anthropic #1 arrived at ~0ms and finished streaming at ~7,000ms, while Anthropic #2
    // woke as soon as #1's HTTP headers arrived at ~4,000ms (3s BEFORE #1's stream finished!).
    let mut anth_seen = anth_arrivals.lock().expect("lock").clone();
    anth_seen.sort_unstable();
    assert!(
        anth_seen[0] < 50,
        "Anthropic #1 probe at ~0ms: {anth_seen:?}"
    );
    assert!(
        (3_950..=4_150).contains(&anth_seen[1]),
        "Anthropic #2 launched on #1's first headers (~4s), before #1 finished streaming (~7s): {anth_seen:?}"
    );
    assert!((6_950..=7_200).contains(&a1_done), "a1_done={a1_done}ms");
    assert!(
        (3_950..=4_200).contains(&a2_done),
        "Anthropic #2 even finished before #1's slow stream ended: a2_done={a2_done}ms"
    );
}

#[tokio::test(start_paused = true)]
async fn direct_fast_fails_x_should_retry_false_and_excludes_anthropic_cache_read_from_itpm() {
    // 1. `x-should-retry: FALSE` fast-fails a 429 on attempt 1 even when `retry-after: 1` is present.
    let no_retry_calls = Arc::new(AtomicUsize::new(0));
    let no_retry_cb = Arc::clone(&no_retry_calls);
    let no_retry_app = Router::new().route(
        "/chat/completions",
        post(move || {
            let calls = Arc::clone(&no_retry_cb);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let mut headers = HeaderMap::new();
                headers.insert("x-should-retry", HeaderValue::from_static("FALSE"));
                headers.insert("retry-after", HeaderValue::from_static("1"));
                (StatusCode::TOO_MANY_REQUESTS, headers, "policy rate limit")
            }
        }),
    );
    let no_retry_url = spawn_mock(no_retry_app).await;
    let no_retry_client = Model::with_endpoint(
        "openai",
        Dialect::OpenAi,
        &no_retry_url,
        "gpt-5",
        SecretString::new("sk-test").expect("key"),
    )
    .expect("client");

    let start = tokio::time::Instant::now();
    let err = InferenceBroker::infer(&no_retry_client, prompt(&no_retry_client, "hi"), None)
        .await
        .expect_err("x-should-retry: FALSE must fail without retrying");
    assert_eq!(err.code, ErrorCode::RateLimited);
    assert_eq!(no_retry_calls.load(Ordering::SeqCst), 1);
    assert!(start.elapsed() < Duration::from_millis(50));
    assert!(no_retry_client.pacer().is_probed());
    assert_eq!(
        no_retry_client.pacer().adaptive_min_gap(),
        Duration::from_secs(1),
        "non-retried 429 still records AIMD backoff (+1s from 0s loopback floor) and cooldown for sibling callers"
    );
    assert_eq!(
        no_retry_client.pacer().active_cooldown(),
        Some(Duration::from_secs(1))
    );

    // 2. Anthropic `cache_read_input_tokens` populates `TokenUsage.cached_tokens` and reconciles
    // pacer rolling ITPM tokens to `prompt_tokens - cached_tokens` (20 + 30 = 50 uncached).
    let cache_app = Router::new().route(
        "/messages",
        post(|| async move {
            concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m_c\",\"usage\":{\"input_tokens\":20,\"cache_creation_input_tokens\":30,\"cache_read_input_tokens\":4950}}}\n\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"cached\"}}\n\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            )
        }),
    );
    let cache_url = spawn_mock(cache_app).await;
    let cache_client = Model::with_endpoint(
        "anthropic",
        Dialect::Anthropic,
        &cache_url,
        "claude-sonnet-4-5",
        SecretString::new("sk-ant").expect("key"),
    )
    .expect("client");

    let completion =
        InferenceBroker::infer(&cache_client, prompt(&cache_client, "warm prefix"), None)
            .await
            .expect("anthropic cached completion");
    let usage = completion
        .metrics()
        .and_then(|m| m.usage.as_ref())
        .expect("usage");
    assert_eq!(usage.prompt_tokens, 5_000);
    assert_eq!(usage.cached_tokens, Some(4_950));
    assert_eq!(
        cache_client.pacer().rolling_tokens(),
        50,
        "ITPM ledger excludes 4,950 cached input tokens and retains 50 uncached tokens"
    );
}

#[test]
fn discovery_uses_only_reported_or_pinned_facts() {
    use serde_json::json;
    let parse = |provider, body: Value| {
        let endpoint = Endpoint::from_provider(provider_by_name(provider).unwrap(), None).unwrap();
        parse_direct_models_body(&endpoint, &serde_json::to_vec(&body).unwrap())
            .unwrap()
            .0
    };
    let anthropic = parse(
        "anthropic",
        json!({"data":[
            {"id":"claude-opus-4-6", "max_input_tokens":32768, "max_tokens":8192, "capabilities":{
                "thinking":{"supported":true,"types":{"adaptive":{"supported":true}, "enabled":{"supported":false}}},
                "effort":{"supported":true,"high":{"supported":true},"low":{"supported":true},
                    "medium":{"supported":true},"max":{"supported":false},"default":"medium"}
            }},
            {"id":"manual", "max_tokens":8192, "capabilities":{
                "thinking":{"supported":true,"types":{"adaptive":{"supported":false}, "enabled":{"supported":true}}}
            }},
            {"id":"claude-opus-4-7", "capabilities":{"thinking":{"supported":false},"effort":{"supported":false}}},
            {"id":"claude-opus-4-7-unlisted"},
            {"id":"mandatory", "capabilities":{"thinking":{"supported":true,
                "types":{"adaptive":{"supported":true},"disabled":{"supported":false}}}}},
            {"id":"unverified", "capabilities":{"thinking":{"supported":true}}}
        ]}),
    );
    assert_eq!(anthropic[0].context(), NonZeroU32::new(32_768));
    assert_eq!(anthropic[0].max_output(), NonZeroU32::new(8192));
    assert!(anthropic[0].adaptive_thinking());
    assert_eq!(anthropic[0].controls.budget_range, None);
    assert_eq!(anthropic[0].effort_levels(), ["low", "medium", "high"]);
    assert_eq!(anthropic[0].default_effort(), Some("medium"));
    assert!(!anthropic[1].adaptive_thinking());
    assert_eq!(
        anthropic[1].controls.budget_range,
        Some(NonZeroU32::new(1024).unwrap()..=NonZeroU32::new(8191).unwrap())
    );
    assert_eq!(anthropic[2].thinking(), Some(ThinkingSupport::Never));
    assert!(anthropic[2].effort_levels().is_empty());
    assert!(!anthropic[2].adaptive_thinking());
    assert_eq!(anthropic[3].thinking(), None);
    assert_eq!(anthropic[3].context(), None);
    assert_eq!(anthropic[4].thinking(), Some(ThinkingSupport::Always));
    assert!(
        InferenceOptions::default()
            .with_thinking(ThinkingRequest::Disabled)
            .resolve_for(&anthropic[4], false)
            .is_err()
    );
    assert_eq!(anthropic[5].thinking(), None);

    let gemini = parse(
        "gemini",
        json!({"models":[
            {"name":"models/gemini-2.5-pro-unlisted"},
            {"name":"models/gemini-2.5-flash","thinking":false,"inputTokenLimit":2048,"outputTokenLimit":4096},
            {"name":"models/gemini-4-carbon","thinking":true,"inputTokenLimit":32768},
            {"name":"models/gemini-embedding-001","supportedGenerationMethods":["predict"]},
            {"name":"models/gemini-embedding-2","supportedGenerationMethods":["generateContent"]},
            {"name":"models/gemini-4-neon","supportedGenerationMethods":["embedContent"]},
            {"name":"models/unknown","supportedGenerationMethods":["predict"]}
        ]}),
    );
    assert_eq!(gemini.len(), 6);
    for info in &gemini[3..] {
        assert_eq!(info.kind(), Some(ModelWorkload::Embedding));
        assert!(info.validate_chat().is_err());
    }
    assert_eq!(gemini[0].thinking(), None);
    assert_eq!(gemini[0].context(), None);
    assert_eq!(gemini[1].thinking(), Some(ThinkingSupport::Never));
    assert_eq!(gemini[1].controls.budget_range, None);
    assert_eq!(gemini[1].context(), NonZeroU32::new(2048));
    assert_eq!(gemini[1].max_output(), NonZeroU32::new(4096));
    assert_eq!(
        gemini[1].controls.context_kind,
        ContextWindowLayout::Independent
    );
    assert_eq!(gemini[2].effort_levels(), ["low", "medium", "high"]);
    assert_eq!(gemini[2].default_effort(), Some("medium"));
    assert_eq!(
        TokenBudget::new(&gemini[2], NonZeroU32::new(4096)).input_limit(),
        Some(32_768)
    );

    let router = parse(
        "openrouter",
        json!({"data":[
            {"id":"team/unlisted","context_length":131_072,"top_provider":{"context_length":32768,"max_completion_tokens":8192},
             "reasoning":{"supported_efforts":["xhigh","none","minimal","low","high","medium"],"default_effort":"medium"},
             "supported_parameters":["reasoning","max_tokens"]},
            {"id":"team/unlisted-2","supported_parameters":["reasoning","max_tokens"]},
            {"id":"anthropic/claude-opus-4.6", "reasoning":{"required":true,"supports_max_tokens":false}}
        ]}),
    );
    assert_eq!(router[0].context(), NonZeroU32::new(32_768));
    assert_eq!(router[0].max_output(), NonZeroU32::new(8192));
    assert_eq!(router[0].thinking(), Some(ThinkingSupport::Switchable));
    assert_eq!(
        router[0].effort_levels(),
        ["minimal", "low", "medium", "high", "xhigh"]
    );
    assert_eq!(router[0].default_effort(), Some("medium"));
    assert_eq!(router[0].controls.budget_range, None);
    assert_eq!(router[1].thinking(), None);
    assert_eq!(router[2].thinking(), Some(ThinkingSupport::Always));
    assert_eq!(router[2].controls.budget_range, None);
}

#[tokio::test]
async fn fetch_models_parses_openai_anthropic_and_gemini_lists_and_shares_pacer_across_models() {
    use axum::extract::Query;
    use std::collections::HashMap;

    let anth_app = Router::new().route(
        "/models",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            if q.get("after_id").map(String::as_str) == Some("claude-opus-4-6") {
                axum::Json(serde_json::json!({
                    "data": [
                        { "id": "claude-haiku-4-5", "display_name": "Claude Haiku 4.5", "max_input_tokens": 200_000, "max_tokens": 8_192, "capabilities": {"thinking": {"supported": false}} }
                    ],
                    "has_more": false,
                    "last_id": "claude-haiku-4-5"
                }))
            } else {
                axum::Json(serde_json::json!({
                    "data": [
                        { "id": "claude-opus-4-6", "display_name": "Claude Opus 4.6", "max_input_tokens": 200_000, "max_tokens": 32_768 }
                    ],
                    "has_more": true,
                    "last_id": "claude-opus-4-6"
                }))
            }
        }),
    );
    let anth_url = spawn_mock(anth_app).await;
    let opus = Model::with_endpoint(
        "anthropic",
        Dialect::Anthropic,
        &anth_url,
        "claude-opus-4-6",
        SecretString::new("sk-ant-same").expect("key"),
    )
    .expect("opus");
    let haiku = Model::with_endpoint(
        "anthropic",
        Dialect::Anthropic,
        &anth_url,
        "claude-haiku-4-5",
        SecretString::new("sk-ant-same").expect("key"),
    )
    .expect("haiku")
    .share_pacer_from(&opus);
    assert!(std::ptr::eq(opus.pacer(), haiku.pacer()));

    let anth_models = opus
        .client
        .fetch_models()
        .await
        .expect("anthropic fetch_models");
    assert_eq!(anth_models.len(), 2);
    assert_eq!(anth_models[0].id().server(), "anthropic");
    assert_eq!(anth_models[0].id().name(), "claude-opus-4-6");
    assert_eq!(anth_models[1].id().name(), "claude-haiku-4-5");
    assert_eq!(anth_models[0].thinking(), Some(ThinkingSupport::Switchable));
    assert_eq!(anth_models[1].thinking(), Some(ThinkingSupport::Never));

    let gem_app = Router::new().route(
        "/models",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            if q.get("pageToken").map(String::as_str) == Some("page-2") {
                axum::Json(serde_json::json!({
                    "models": [
                        {
                            "name": "models/gemini-2.5-flash",
                            "displayName": "Gemini 2.5 Flash",
                            "inputTokenLimit": 1_048_576,
                            "outputTokenLimit": 65_536,
                            "supportedGenerationMethods": ["generateContent"]
                        }
                    ]
                }))
            } else {
                axum::Json(serde_json::json!({
                    "models": [
                        {
                            "name": "models/gemini-2.5-pro",
                            "displayName": "Gemini 2.5 Pro",
                            "inputTokenLimit": 1_048_576,
                            "outputTokenLimit": 65_536,
                            "supportedGenerationMethods": ["generateContent"],
                            "thinking": true
                        }
                    ],
                    "nextPageToken": "page-2"
                }))
            }
        }),
    );
    let gem_url = spawn_mock(gem_app).await;
    let gem = Model::with_endpoint(
        "gemini",
        Dialect::Gemini,
        &gem_url,
        "gemini-2.5-pro",
        SecretString::new("AIza-test").expect("key"),
    )
    .expect("gem");
    let gem_models = gem
        .client
        .fetch_models()
        .await
        .expect("gemini fetch_models");
    assert_eq!(gem_models.len(), 2);
    assert_eq!(gem_models[0].id().name(), "gemini-2.5-pro");
    assert_eq!(gem_models[0].thinking(), Some(ThinkingSupport::Always));
    assert_eq!(gem_models[1].id().name(), "gemini-2.5-flash");
}

#[tokio::test]
async fn client_discovers_selects_and_switches_models_independently() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{Barrier, Notify};

    let list_calls = Arc::new(AtomicUsize::new(0));
    let fail_refresh = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let first_started = Arc::new(Barrier::new(2));
    let release_first = Arc::new(Notify::new());
    let sent_models = Arc::new(Mutex::new(Vec::<String>::new()));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let server_list_calls = Arc::clone(&list_calls);
    let server_fail = Arc::clone(&fail_refresh);
    let server_first_started = Arc::clone(&first_started);
    let server_release = Arc::clone(&release_first);
    let server_models = Arc::clone(&sent_models);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let list_calls = Arc::clone(&server_list_calls);
            let fail_flag = Arc::clone(&server_fail);
            let first_gate = Arc::clone(&server_first_started);
            let release_gate = Arc::clone(&server_release);
            let captured = Arc::clone(&server_models);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0_u8; 4096];
                let header_end = loop {
                    let Ok(n) = sock.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let req_line = head.lines().next().unwrap_or_default().to_owned();
                let content_len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + 4 + content_len {
                    let Ok(n) = sock.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let req_body = &buf[header_end + 4..header_end + 4 + content_len];
                if req_line.starts_with("GET /models") {
                    let count = list_calls.fetch_add(1, Ordering::SeqCst);
                    let resp = if fail_flag.load(Ordering::SeqCst) && count > 0 {
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndown".to_owned()
                    } else {
                        let body = r#"{"data":[{"id":"flash","context_length":16384},{"id":"pro","context_length":65536}]}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    sock.write_all(resp.as_bytes())
                        .await
                        .expect("write models response");
                    return;
                }
                let parsed: Value = serde_json::from_slice(req_body).unwrap();
                let model = parsed["model"].as_str().unwrap_or_default().to_owned();
                captured.lock().unwrap().push(model.clone());
                if model == "flash" {
                    let part1 =
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"from \"}}]}\n\n";
                    let part2 = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"flash\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        part1.len() + part2.len()
                    );
                    sock.write_all(headers.as_bytes())
                        .await
                        .expect("write headers");
                    sock.write_all(part1.as_bytes())
                        .await
                        .expect("write part 1");
                    first_gate.wait().await;
                    release_gate.notified().await;
                    sock.write_all(part2.as_bytes())
                        .await
                        .expect("write part 2");
                    return;
                }
                let body = format!(
                    "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"from {model}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes())
                    .await
                    .expect("write response");
            });
        }
    });

    let endpoint = Endpoint::new(
        "lab",
        provider_by_name("openrouter").unwrap(),
        BaseUrl::new(&root).unwrap(),
        Some(SecretString::new("tok").unwrap()),
    )
    .unwrap();
    let client = Client::new(endpoint)
        .unwrap()
        .with_request_limits(Duration::from_secs(10), NonZeroU64::new(64 * 1024).unwrap());

    // Direct selection without listing works.
    let direct_pro = client
        .model("pro")
        .unwrap()
        .with_max_output(NonZeroU32::new(128).unwrap())
        .with_max_output(NonZeroU32::new(512).unwrap());
    assert_eq!(direct_pro.model_info().max_output(), NonZeroU32::new(512));

    let choices = client.fetch_models().await.unwrap();
    assert_eq!(list_calls.load(Ordering::SeqCst), 1);
    let flash = client
        .model_from_info(choices[0].clone())
        .unwrap()
        .with_request_limits(Duration::from_secs(10), NonZeroU64::new(4096).unwrap());
    let pro = client.model_from_info(choices[1].clone()).unwrap();
    assert!(std::ptr::eq(flash.pacer(), pro.pacer()));
    assert_eq!(flash.model_info().context(), NonZeroU32::new(16_384));
    assert_eq!(pro.model_info().context(), NonZeroU32::new(65_536));
    assert_eq!(flash.request_limits().1, 4096);
    assert_eq!(pro.request_limits().1, 64 * 1024);

    // Failed refresh leaves existing handles usable.
    fail_refresh.store(true, Ordering::SeqCst);
    assert!(client.fetch_models().await.is_err());

    // Switch to pro while flash is in flight.
    let flash_call = tokio::spawn({
        let flash = flash.clone();
        async move { flash.infer("hi").await.unwrap().visible_text() }
    });
    first_started.wait().await;
    assert_eq!(pro.infer("hi").await.unwrap().visible_text(), "from pro");
    release_first.notify_one();
    assert_eq!(flash_call.await.unwrap(), "from flash");
    assert_eq!(list_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn model_from_info_rejects_non_chat_and_accepts_openai_responses_sibling() {
    let gem_root = spawn_mock(Router::new().route(
        "/models",
        get(|| async {
            axum::Json(serde_json::json!({"models": [
                {"name": "models/text-embedding-004", "supportedGenerationMethods": ["embedContent"]},
                {"name": "models/gemini-2.5-flash", "supportedGenerationMethods": ["generateContent"]}
            ]}))
        }),
    ))
    .await;
    let gem_client = Client::new(
        Endpoint::new(
            "gemini",
            provider_by_name("gemini").unwrap(),
            BaseUrl::new(&gem_root).unwrap(),
            Some(SecretString::new("gem-key").unwrap()),
        )
        .unwrap(),
    )
    .unwrap();
    let gem_models = gem_client.fetch_models().await.unwrap();
    assert_eq!(gem_models.len(), 2);
    assert!(gem_client.model_from_info(gem_models[0].clone()).is_err());
    assert!(gem_client.model_from_info(gem_models[1].clone()).is_ok());

    let seen_paths = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let paths = Arc::clone(&seen_paths);
    let oai_root = spawn_mock(Router::new()
        .route("/models", get(|| async {
            axum::Json(serde_json::json!({"data": [{"id": "gpt-5.4-mini"}]}))
        }))
        .route("/chat/completions", post({
            let paths = Arc::clone(&paths);
            move |headers: HeaderMap| async move {
                paths.lock().unwrap().push(("/chat/completions".into(), headers["authorization"].to_str().unwrap().into()));
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"chat\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            }
        }))
        .route("/responses", post({
            let paths = Arc::clone(&paths);
            move |headers: HeaderMap| async move {
                paths.lock().unwrap().push(("/responses".into(), headers["authorization"].to_str().unwrap().into()));
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"error\":null,\"output\":[{\"id\":\"msg\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"resp\"}]}]}}\n\n"
            }
        }))).await;
    let oai_client = Client::new(
        Endpoint::new(
            "openai",
            provider_by_name("openai").unwrap(),
            BaseUrl::new(&oai_root).unwrap(),
            Some(SecretString::new("oai-key").unwrap()),
        )
        .unwrap(),
    )
    .unwrap();
    let route_models = oai_client.fetch_route_models().await.unwrap();
    let chat = oai_client.model_from_info(route_models[0].clone()).unwrap();
    let resp = oai_client.model_from_info(route_models[1].clone()).unwrap();
    assert!(std::ptr::eq(chat.pacer(), resp.pacer()));
    drop(chat.infer("warm").into_future());
    assert!(oai_client.buffers.idle_capacity() > 0);
    assert_eq!(resp.client.buffers.idle_capacity(), 0);
    assert_eq!(chat.infer("hi").await.unwrap().visible_text(), "chat");
    assert_eq!(resp.infer("hi").await.unwrap().visible_text(), "resp");
    assert_eq!(
        *seen_paths.lock().unwrap(),
        [
            ("/chat/completions".into(), "Bearer oai-key".into()),
            ("/responses".into(), "Bearer oai-key".into()),
        ]
    );
    let foreign = ModelDescriptor::new(
        ModelId::new("other", "gpt-5.4-mini").unwrap(),
        "other",
        None,
        None,
    );
    assert!(oai_client.model_from_info(foreign).is_err());
}

#[tokio::test]
async fn share_pacer_from_preserves_endpoint_credentials_and_limits() {
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let app = |tag: &'static str, seen: Arc<Mutex<Vec<(String, String)>>>| {
        Router::new().route(
            "/chat/completions",
            post(move |headers: HeaderMap| {
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock().unwrap().push((
                        tag.into(),
                        headers["authorization"].to_str().unwrap().into(),
                    ));
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                }
            }),
        )
    };
    let root_a = spawn_mock(app("a", Arc::clone(&seen))).await;
    let root_b = spawn_mock(app("b", Arc::clone(&seen))).await;
    let client_a = Client::new(
        Endpoint::new(
            "a",
            provider_by_name("openai").unwrap(),
            BaseUrl::new(&root_a).unwrap(),
            Some(SecretString::new("key-a").unwrap()),
        )
        .unwrap(),
    )
    .unwrap()
    .with_request_limits(Duration::from_secs(10), NonZeroU64::new(1024).unwrap());
    let client_b = Client::new(
        Endpoint::new(
            "b",
            provider_by_name("openai").unwrap(),
            BaseUrl::new(&root_b).unwrap(),
            Some(SecretString::new("key-b").unwrap()),
        )
        .unwrap(),
    )
    .unwrap()
    .with_request_limits(Duration::from_secs(20), NonZeroU64::new(8).unwrap())
    .share_pacer_from(&client_a);

    assert!(std::ptr::eq(client_a.pacer(), client_b.pacer()));
    drop(client_a.model("m").unwrap().infer("warm").into_future());
    assert!(client_a.buffers.idle_capacity() > 0);
    assert_eq!(client_b.buffers.idle_capacity(), 0);
    assert_eq!(client_a.request_limits().1, 1024);
    assert_eq!(client_b.request_limits().1, 8);
    client_a.model("m").unwrap().infer("hi").await.unwrap();
    let err = client_b.model("m").unwrap().infer("hi").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    assert_eq!(
        *seen.lock().unwrap(),
        [
            ("a".into(), "Bearer key-a".into()),
            ("b".into(), "Bearer key-b".into()),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn direct_and_broker_uploads_reuse_the_client_buffer_after_the_last_retry_or_cancellation() {
    let endpoint = Endpoint::new(
        "openai",
        provider_by_name("openai").unwrap(),
        BaseUrl::new("http://127.0.0.1:8080").unwrap(),
        None,
    )
    .unwrap();
    let client = Client::new(endpoint).unwrap();
    let direct = client.model("gpt-5.4-mini").unwrap();
    let broker = client.clone().model("gpt-5.4").unwrap();
    let long = direct
        .prepare_parts(
            &[SharedItem::user("x".repeat(8192))],
            &[],
            &InferenceOptions::default(),
        )
        .unwrap();
    let retry = long.body_bytes.clone();
    let allocation = retry.as_ptr();
    drop(long);
    assert_eq!(client.buffers.idle_capacity(), 0);

    let overlap = broker.prepare_request(prompt(&broker, "hi")).unwrap();
    assert_ne!(overlap.body_bytes.as_ptr(), allocation);
    assert_eq!(retry.as_ptr(), allocation);
    drop(overlap);
    drop(retry);
    let capacity = client.buffers.idle_capacity();
    assert!(capacity >= 8192);

    let cancelled = direct.infer("cancelled").into_future();
    assert_eq!(client.buffers.idle_capacity(), 0);
    drop(cancelled);
    assert_eq!(client.buffers.idle_capacity(), capacity);
    let short = broker.prepare_request(prompt(&broker, "hi")).unwrap();
    assert_eq!(short.body_bytes.as_ptr(), allocation);
    let json: Value = serde_json::from_slice(&short.body_bytes).unwrap();
    assert_eq!(json["messages"][0]["content"], "hi");
    assert_eq!(
        short.est_prompt_tokens,
        estimate_wire_tokens(short.body_bytes.len())
    );
}

#[tokio::test]
async fn model_infer_matches_owned_broker_across_tool_rounds_and_checks_synchronously() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let counter = Arc::clone(&calls);
    let captured = Arc::clone(&seen_bodies);
    let root = spawn_mock(Router::new().route(
        "/chat/completions",
        post(move |axum::Json(body): axum::Json<Value>| {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            let captured = Arc::clone(&captured);
            async move {
                captured.lock().unwrap().push(body);
                if n.is_multiple_of(2) {
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"ping\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
                } else {
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                }
            }
        }),
    ))
    .await;
    let model = Model::with_endpoint(
        "openai",
        Dialect::OpenAi,
        &root,
        "gpt-5.4-mini",
        SecretString::new("tok").unwrap(),
    )
    .unwrap();
    let tools = vec![runvil_types::ToolOffer {
        name: "ping".into(),
        description: "Ping".into(),
        input_schema: serde_json::json!({"type": "object", "properties": {}}),
    }];
    let options = InferenceOptions::default().with_thinking(ThinkingRequest::Disabled);

    // Invalid history and duplicate tools fail synchronously at into_future without hitting HTTP.
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    let mut bad_history = model
        .infer(vec![SharedItem::tool("orphan", "x")])
        .into_future();
    let std::task::Poll::Ready(Err(history_err)) = bad_history.as_mut().poll(&mut cx) else {
        panic!("expected immediate history error");
    };
    assert_eq!(history_err.code, ErrorCode::InvalidValue);

    let dup_tools = [tools[0].clone(), tools[0].clone()];
    let mut bad_tools = model.infer("hi").tools(&dup_tools).into_future();
    let std::task::Poll::Ready(Err(tools_err)) = bad_tools.as_mut().poll(&mut cx) else {
        panic!("expected immediate duplicate-tool error");
    };
    assert_eq!(tools_err.code, ErrorCode::ToolSchemaInvalid);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Dropping an unpolled prepared future sends nothing.
    let pending = model.infer("unused").tools(&tools).into_future();
    drop(pending);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Borrowed path across two rounds.
    let mut history_a = Conversation::default();
    history_a.push(Record::user("go")).unwrap();
    let mut history_b = history_a.clone();
    let reply1 = model
        .infer(&history_a.project().unwrap())
        .tools(&tools)
        .options(options.clone())
        .await
        .unwrap();
    let call = reply1.pending_calls()[0];
    history_a
        .append_exchange(&reply1, vec![ToolReply::text(call, "pong")])
        .unwrap();
    let reply2 = model
        .infer(&history_a.project().unwrap())
        .tools(&tools)
        .options(options.clone())
        .await
        .unwrap();
    assert_eq!(reply2.visible_text(), "done");

    // Owned trait path across two rounds.
    let req1 = InferenceRequest::new(
        model.model_id().clone(),
        history_b.project().unwrap(),
        tools.clone(),
        options.clone(),
    )
    .unwrap();
    let reply1 = InferenceBroker::infer(&model, req1, None).await.unwrap();
    let call = reply1.pending_calls()[0];
    history_b
        .append_exchange(&reply1, vec![ToolReply::text(call, "pong")])
        .unwrap();
    let req2 = InferenceRequest::new(
        model.model_id().clone(),
        history_b.project().unwrap(),
        tools,
        options,
    )
    .unwrap();
    let reply2 = InferenceBroker::infer(&model, req2, None).await.unwrap();
    assert_eq!(reply2.visible_text(), "done");

    let bodies = seen_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 4);
    assert_eq!(bodies[0], bodies[2]);
    assert_eq!(bodies[1], bodies[3]);
}

#[tokio::test]
async fn model_resolve_switches_between_anthropic_and_openrouter() {
    let seen = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
    let anth_root = spawn_mock(Router::new().route(
        "/messages",
        post({
            let seen = Arc::clone(&seen);
            move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
                seen.lock().unwrap().push((
                    "/messages".into(),
                    headers["x-api-key"].to_str().unwrap().into(),
                    body,
                ));
                concat!(
                    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\"}}\n\n",
                    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"anth\"}}\n\n",
                    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                )
            }
        }),
    ))
    .await;
    let or_root = spawn_mock(Router::new().route(
        "/chat/completions",
        post({
            let seen = Arc::clone(&seen);
            move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
                seen.lock().unwrap().push((
                    "/chat/completions".into(),
                    headers["authorization"].to_str().unwrap().into(),
                    body,
                ));
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"or\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            }
        }),
    ))
    .await;
    let endpoints = vec![
        Endpoint::new(
            "anthropic",
            provider_by_name("anthropic").unwrap(),
            BaseUrl::new(&anth_root).unwrap(),
            Some(SecretString::new("anth-key").unwrap()),
        )
        .unwrap(),
        Endpoint::new(
            "openrouter",
            provider_by_name("openrouter").unwrap(),
            BaseUrl::new(&or_root).unwrap(),
            Some(SecretString::new("or-key").unwrap()),
        )
        .unwrap(),
    ];
    let direct = Model::resolve(&endpoints, "anthropic/claude-sonnet-4-6").unwrap();
    let routed = Model::resolve(&endpoints, "openrouter/anthropic/claude-sonnet-4-6").unwrap();
    assert_eq!(direct.infer("hi").await.unwrap().visible_text(), "anth");
    assert_eq!(routed.infer("hi").await.unwrap().visible_text(), "or");

    let calls = seen.lock().unwrap();
    assert_eq!(calls[0].0, "/messages");
    assert_eq!(calls[0].1, "anth-key");
    assert_eq!(calls[0].2["model"], "claude-sonnet-4-6");
    assert_eq!(calls[1].0, "/chat/completions");
    assert_eq!(calls[1].1, "Bearer or-key");
    assert_eq!(calls[1].2["model"], "anthropic/claude-sonnet-4-6");

    assert!(Model::resolve(&endpoints, "missing/model").is_err());
}

fn pagination_case_body(case: &str, token: Option<&str>) -> serde_json::Value {
    match case {
        "repeat" => serde_json::json!({
            "models": [{"name": "models/m1", "supportedGenerationMethods": ["generateContent"]}],
            "nextPageToken": "same"
        }),
        "cycle" => match token {
            None => serde_json::json!({
                "models": [{"name": "models/a", "supportedGenerationMethods": ["generateContent"]}],
                "nextPageToken": "t1"
            }),
            Some("t1") => serde_json::json!({
                "models": [{"name": "models/b", "supportedGenerationMethods": ["generateContent"]}],
                "nextPageToken": "t2"
            }),
            Some(_) => serde_json::json!({
                "models": [{"name": "models/c", "supportedGenerationMethods": ["generateContent"]}],
                "nextPageToken": "t1"
            }),
        },
        "anth-missing" => serde_json::json!({
            "data": [{"id": "claude-a"}],
            "has_more": true
        }),
        "anth-blank" => serde_json::json!({
            "data": [{"id": "claude-a"}],
            "has_more": true,
            "last_id": "   "
        }),
        "openai-more" => serde_json::json!({
            "data": [{"id": "gpt-a"}],
            "has_more": true,
            "last_id": "gpt-a"
        }),
        "openai-cursor" => serde_json::json!({
            "data": [{"id": "gpt-a"}],
            "next_page_token": "p2"
        }),
        "gem-data-envelope" => match token {
            None => serde_json::json!({
                "models": [{"name": "models/g1", "supportedGenerationMethods": ["generateContent"]}],
                "nextPageToken": "p2"
            }),
            Some(_) => serde_json::json!({ "data": [{"id": "wrong-dialect"}] }),
        },
        "gem-dup" => match token {
            None => serde_json::json!({
                "models": [{"name": "models/m", "supportedGenerationMethods": ["generateContent"]}],
                "nextPageToken": "p2"
            }),
            Some(_) => serde_json::json!({
                "models": [{"name": "m", "supportedGenerationMethods": ["generateContent"]}]
            }),
        },
        "gem-blank-token" => serde_json::json!({
            "models": [{"name": "models/g1", "supportedGenerationMethods": ["generateContent"]}],
            "nextPageToken": "   "
        }),
        "page32-ok" | "page32-more" => {
            let page: usize = token
                .and_then(|s| s.strip_prefix('p'))
                .and_then(|s| s.parse().ok())
                .unwrap_or(1);
            let mut out = serde_json::json!({
                "models": [{"name": format!("models/g{page}"), "supportedGenerationMethods": ["generateContent"]}]
            });
            if page < 32 || case == "page32-more" {
                out["nextPageToken"] = serde_json::json!(format!("p{}", page + 1));
            }
            out
        }
        "healthy" => serde_json::json!({"data": [{"id": "gpt-ok"}]}),
        other => panic!("unexpected case {other}"),
    }
}

#[tokio::test]
async fn fetch_models_rejects_incomplete_or_duplicate_pagination_while_healthy_provider_succeeds() {
    use axum::extract::{Path, Query};
    use std::collections::HashMap;

    let app = Router::new().route(
        "/{case}/models",
        get(
            |Path(case): Path<String>, Query(q): Query<HashMap<String, String>>| async move {
                axum::Json(pagination_case_body(
                    &case,
                    q.get("pageToken").map(String::as_str),
                ))
            },
        ),
    );
    let root = spawn_mock(app).await;
    let client = |id: &str, dialect: Dialect, case: &str| {
        let ep = Endpoint::new(
            id,
            provider_by_name(match dialect {
                Dialect::OpenAi => "openai",
                Dialect::Anthropic => "anthropic",
                Dialect::Gemini => "gemini",
                Dialect::OpenAiResponses => "openai-responses",
            })
            .unwrap(),
            BaseUrl::new(&format!("{root}/{case}")).unwrap(),
            Some(SecretString::new("test-key").unwrap()),
        )
        .unwrap();
        Client::new(ep).unwrap()
    };

    for (id, dialect, case) in [
        ("gemini", Dialect::Gemini, "repeat"),
        ("gemini", Dialect::Gemini, "cycle"),
        ("anthropic", Dialect::Anthropic, "anth-missing"),
        ("anthropic", Dialect::Anthropic, "anth-blank"),
        ("openai", Dialect::OpenAi, "openai-more"),
        ("openai", Dialect::OpenAi, "openai-cursor"),
        ("gemini", Dialect::Gemini, "gem-data-envelope"),
        ("gemini", Dialect::Gemini, "gem-dup"),
        ("gemini", Dialect::Gemini, "gem-blank-token"),
        ("gemini", Dialect::Gemini, "page32-more"),
    ] {
        let err = client(id, dialect, case).fetch_models().await.unwrap_err();
        assert_eq!(err.code, ErrorCode::MalformedResponse, "case={case}");
    }

    let ok_32 = client("gemini", Dialect::Gemini, "page32-ok")
        .fetch_models()
        .await
        .unwrap();
    assert_eq!(ok_32.len(), 32);

    let route_err = client("openai", Dialect::OpenAi, "openai-more")
        .fetch_route_models()
        .await
        .unwrap_err();
    assert_eq!(route_err.code, ErrorCode::MalformedResponse);

    let healthy = client("openai", Dialect::OpenAi, "healthy")
        .fetch_route_models()
        .await
        .unwrap();
    assert_eq!(healthy.len(), 2);
    assert_eq!(healthy[0].id().server(), "openai");
    assert_eq!(healthy[1].id().server(), "openai-responses");
}

#[tokio::test]
async fn fetch_models_maps_unknown_thinking_mode_to_none_without_failing_catalog() {
    let app = Router::new().route(
        "/models",
        get(|| async {
            axum::Json(serde_json::json!({
                "data": [
                    { "id": "known-switchable", "thinking": "switchable" },
                    { "id": "unknown-adaptive", "thinking": "adaptive" },
                    { "id": "known-never", "thinking": "never" },
                    { "id": "known-always", "thinking": "always" },
                    { "id": "omitted-thinking" }
                ]
            }))
        }),
    );
    let root = spawn_mock(app).await;
    let ep = Endpoint::new(
        "openai",
        provider_by_name("openai").unwrap(),
        BaseUrl::new(&root).unwrap(),
        Some(SecretString::new("test-key").unwrap()),
    )
    .unwrap();
    let models = Client::new(ep).unwrap().fetch_models().await.unwrap();
    let thinking_by_id: Vec<(&str, Option<ThinkingSupport>)> = models
        .iter()
        .map(|model| (model.id().name(), model.thinking()))
        .collect();
    assert_eq!(
        thinking_by_id,
        vec![
            ("known-switchable", Some(ThinkingSupport::Switchable)),
            ("unknown-adaptive", None),
            ("known-never", Some(ThinkingSupport::Never)),
            ("known-always", Some(ThinkingSupport::Always)),
            ("omitted-thinking", None),
        ]
    );
}
