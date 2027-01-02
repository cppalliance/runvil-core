//! Unit tests and byte-identical Turn 2+ acceptance tests for `/runvil/v1/infer`,
//! `/v1/models`, and [`GatewayBroker`].

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Query;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use runvil_context::{Conversation, InferenceBroker, InferenceRequest, InferenceResponse, Record};
use runvil_types::{
    Error, ErrorCode, ErrorFact, InferenceOptions, ModelCatalog, ModelDescriptor, ModelId,
    ModelRole, ModelRoleMember, ModelSelection, RoleAssignment, SecretString, StreamBlockKind,
    StreamBlockPosition, StreamDelta, StreamEvent, ThinkingSupport, TokenUsage, ToolOffer,
    ToolReply,
};
use serde_json::{Value, json};

use super::*;
use crate::transport::tests::spawn_mock;
use crate::{Broker, BrokerPool, Dialect, Endpoint, Model};

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn gateway_types_are_send_and_sync() {
    assert_send_sync::<GatewayConfig>();
    assert_send_sync::<GatewayBroker>();
}

fn sample_descriptor(server: &str, name: &str, provider: &str) -> ModelDescriptor {
    ModelDescriptor::new(
        ModelId::new(server, name).expect("valid model id"),
        format!("Sample {name}"),
        NonZeroU32::new(65_536),
        ThinkingSupport::Switchable,
    )
    .with_provider(provider)
    .with_effort_levels(vec!["low".into(), "high".into()])
    .with_default_effort("high")
}

#[test]
fn wire_request_and_sse_frames_round_trip_and_reject_invalid_inputs() {
    let model = ModelId::new("anthropic", "claude-sonnet-4-5").expect("id");
    let req = InferenceRequest::prompt(model.clone(), "hi");
    let wire = InferWireRequest::new(req.clone(), true);
    let raw = serde_json::to_value(&wire).expect("wire request serializes");
    assert_eq!(raw["stream"], true);
    assert!(raw.get("tools").is_none());
    assert!(raw.get("options").is_none());
    let decoded: InferWireRequest = serde_json::from_value(raw).expect("wire request decodes");
    assert_eq!(decoded, wire);

    // Omitting `stream` defaults to false.
    let omitted = json!({
        "model": {"server": "anthropic", "name": "claude-sonnet-4-5"},
        "messages": [{"role": "user", "blocks": [{"type": "text", "text": "hi"}]}]
    });
    let decoded_omitted: InferWireRequest =
        serde_json::from_value(omitted).expect("omitted stream defaults to false");
    assert!(!decoded_omitted.stream);
    assert_eq!(decoded_omitted.request, req);

    // Unknown field rejected.
    let unknown = json!({
        "model": {"server": "anthropic", "name": "claude-sonnet-4-5"},
        "messages": [{"role": "user", "blocks": [{"type": "text", "text": "hi"}]}],
        "unexpected": true
    });
    assert!(serde_json::from_value::<InferWireRequest>(unknown).is_err());

    // SSE frame encode/decode round-trip for all variants.
    let event_frame = InferWireEvent::Event(StreamEvent::BlockDelta {
        at: StreamBlockPosition {
            message: 0,
            block: 0,
        },
        piece: StreamDelta::Text("hello".into()),
    });
    let response_frame = InferWireEvent::Response(Box::new(
        InferenceResponse::text("claude-sonnet-4-5", "hello").expect("ok"),
    ));
    let error_frame = InferWireEvent::Error(Error::phrased(ErrorCode::RateLimited));

    for frame in [event_frame, response_frame, error_frame] {
        let encoded = encode_sse_event(&frame).expect("encodes");
        assert!(encoded.starts_with(&format!("event: {}\ndata: ", frame.event_name())));
        assert!(encoded.ends_with("\n\n"));
        let decoded = decode_sse_event(encoded.as_bytes())
            .expect("decodes")
            .expect("non-empty frame");
        assert_eq!(decoded, frame);
    }

    // Comment-only keep-alive returns Ok(None).
    assert_eq!(
        decode_sse_event(b": keep-alive\n\n").expect("comment"),
        None
    );

    // Mismatched SSE event header is rejected.
    let bad_header = b"event: response\ndata: {\"type\":\"error\",\"data\":{\"code\":\"unavailable\",\"message\":\"m\",\"prose\":\"p\"}}\n\n";
    assert_eq!(
        decode_sse_event(bad_header).expect_err("mismatch").code,
        ErrorCode::MalformedResponse
    );

    // Invalid UTF-8 is rejected.
    assert_eq!(
        decode_sse_event(&[0xff, b'\n', b'\n'])
            .expect_err("bad utf8")
            .code,
        ErrorCode::MalformedResponse
    );
}

#[test]
fn models_list_response_round_trips_catalog_and_selection_and_validates() {
    let claude = sample_descriptor("anthropic", "claude-sonnet-4-5", "anthropic");
    let flash = sample_descriptor("gemini", "gemini-2.5-flash", "gemini");
    let catalog = ModelCatalog::new([claude.clone(), flash.clone()]).expect("catalog");
    let selection = ModelSelection {
        selected_model: Some(claude.id().clone()),
        roles: BTreeMap::from([
            (
                ModelRole::new("writer").expect("role"),
                RoleAssignment::Scalar(ModelRoleMember {
                    id: claude.id().clone(),
                    options: runvil_types::ModelBindingOptions::new(),
                }),
            ),
            (
                ModelRole::new("judge").expect("role"),
                RoleAssignment::Scalar(ModelRoleMember {
                    id: flash.id().clone(),
                    options: runvil_types::ModelBindingOptions::new(),
                }),
            ),
        ]),
    };

    let wire = ModelsListResponse::from_catalog(&catalog).with_selection(selection.clone());
    let json_val = serde_json::to_value(&wire).expect("models list serializes");
    assert_eq!(json_val["object"], "list");
    assert_eq!(json_val["data"][0]["id"], "anthropic/claude-sonnet-4-5");
    assert_eq!(json_val["data"][0]["object"], "model");
    assert_eq!(json_val["data"][0]["owned_by"], "anthropic");
    assert!(json_val["selection"].get("role_lists").is_none());

    let decoded: ModelsListResponse = serde_json::from_value(json_val).expect("decodes");
    let (restored_catalog, restored_selection) = decoded.into_parts().expect("valid");
    assert_eq!(restored_catalog, catalog);
    assert_eq!(restored_selection, selection);

    let mut mixed = selection;
    let members = ["low", "high"].map(|effort| ModelRoleMember {
        id: flash.id().clone(),
        options: runvil_types::ModelBindingOptions::new().with_effort(effort),
    });
    mixed.roles.insert(
        ModelRole::new("clerks").unwrap(),
        RoleAssignment::List(members.into()),
    );
    let response = ModelsListResponse::from_catalog(&catalog).with_selection(mixed.clone());
    let mut payload = serde_json::to_value(response).unwrap();
    assert_eq!(
        payload["selection"]["role_lists"]["clerks"][1]["options"]["effort"],
        "high"
    );
    let decoded: ModelsListResponse = serde_json::from_value(payload.clone()).unwrap();
    assert_eq!(decoded.into_parts().unwrap(), (catalog.clone(), mixed));
    payload["selection"]["role_lists"]["writer"] = json!([]);
    assert!(serde_json::from_value::<ModelsListResponse>(payload).is_err());

    // Reject wrong envelope object.
    let mut bad_envelope = ModelsListResponse::from_catalog(&catalog);
    bad_envelope.object = "models".into();
    assert_eq!(
        bad_envelope.validate().expect_err("bad object").code,
        ErrorCode::MalformedResponse
    );

    // Reject mismatched entry id.
    let mut bad_id = ModelsListResponse::from_catalog(&catalog);
    bad_id.data[0].id = "wrong/id".into();
    assert_eq!(
        bad_id.validate().expect_err("bad entry id").code,
        ErrorCode::MalformedResponse
    );

    // Reject duplicate model ids.
    let dup = ModelsListResponse {
        object: "list".into(),
        data: vec![
            ModelsListEntry::from_descriptor(claude.clone()),
            ModelsListEntry::from_descriptor(claude),
        ],
        selection: None,
    };
    assert_eq!(
        dup.into_catalog().expect_err("dup").code,
        ErrorCode::MalformedResponse
    );
}

#[cfg(feature = "schema")]
#[test]
fn gateway_wire_json_schemas_generate_cleanly() {
    let wire_req =
        serde_json::to_value(schemars::schema_for!(InferWireRequest)).expect("wire req schema");
    assert_eq!(wire_req["title"], "InferWireRequest");
    assert_eq!(wire_req["additionalProperties"], false);

    for (name, schema) in [
        (
            "InferWireEvent",
            serde_json::to_value(schemars::schema_for!(InferWireEvent)).expect("schema"),
        ),
        (
            "ModelsListResponse",
            serde_json::to_value(schemars::schema_for!(ModelsListResponse)).expect("schema"),
        ),
        (
            "ModelsListEntry",
            serde_json::to_value(schemars::schema_for!(ModelsListEntry)).expect("schema"),
        ),
        (
            "GatewayErrorResponse",
            serde_json::to_value(schemars::schema_for!(GatewayErrorResponse)).expect("schema"),
        ),
    ] {
        assert_eq!(schema["title"], name);
    }
}

/// Spawns an in-process axum gateway serving `POST /runvil/v1/infer` and
/// `GET /v1/models` backed directly by `broker`.
async fn spawn_gateway_for(broker: Arc<Broker>, expected_token: Option<&str>) -> String {
    let expected = expected_token.map(str::to_owned);
    let infer_broker = Arc::clone(&broker);
    let infer_token = expected.clone();
    let models_broker = Arc::clone(&broker);
    let models_token = expected;

    let app = Router::new()
        .route(
            ROUTE_INFER,
            post(move |headers: HeaderMap, body: Bytes| {
                let broker = Arc::clone(&infer_broker);
                let expected = infer_token.clone();
                async move {
                    if let Some(secret) = expected {
                        let auth = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok());
                        if auth != Some(&format!("Bearer {secret}")) {
                            let err = Error::from_text(
                                ErrorCode::Unavailable,
                                "gateway bearer token rejected",
                            );
                            return (
                                StatusCode::UNAUTHORIZED,
                                axum::Json(GatewayErrorResponse::new(err)),
                            )
                                .into_response();
                        }
                    }
                    let wire: InferWireRequest = match serde_json::from_slice(&body) {
                        Ok(wire) => wire,
                        Err(err) => {
                            let error =
                                Error::invalid_request("invalid wire request").with_cause(&err);
                            return (
                                StatusCode::BAD_REQUEST,
                                axum::Json(GatewayErrorResponse::new(error)),
                            )
                                .into_response();
                        }
                    };
                    if wire.stream {
                        let recorded = Arc::new(Mutex::new(Vec::<StreamEvent>::new()));
                        let sink_recorded = Arc::clone(&recorded);
                        let sink: StreamEventSink = Arc::new(move |ev| {
                            sink_recorded.lock().expect("lock").push(ev);
                        });
                        let outcome = broker.infer(wire.request, Some(sink)).await;
                        let mut sse = String::new();
                        for ev in recorded.lock().expect("lock").drain(..) {
                            sse.push_str(
                                &encode_sse_event(&InferWireEvent::Event(ev)).expect("sse"),
                            );
                        }
                        match outcome {
                            Ok(reply) => {
                                sse.push_str(
                                    &encode_sse_event(&InferWireEvent::Response(Box::new(reply)))
                                        .expect("sse"),
                                );
                            }
                            Err(err) => {
                                sse.push_str(
                                    &encode_sse_event(&InferWireEvent::Error(err)).expect("sse"),
                                );
                            }
                        }
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from(sse))
                            .expect("response")
                    } else {
                        match broker.infer(wire.request, None).await {
                            Ok(reply) => (StatusCode::OK, axum::Json(reply)).into_response(),
                            Err(err) => (
                                StatusCode::BAD_GATEWAY,
                                axum::Json(GatewayErrorResponse::new(err)),
                            )
                                .into_response(),
                        }
                    }
                }
            }),
        )
        .route(
            ROUTE_MODELS,
            get(move |headers: HeaderMap| {
                let broker = Arc::clone(&models_broker);
                let expected = models_token.clone();
                async move {
                    if let Some(secret) = expected {
                        let auth = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok());
                        if auth != Some(&format!("Bearer {secret}")) {
                            let err = Error::from_text(
                                ErrorCode::Unavailable,
                                "gateway bearer token rejected",
                            );
                            return (
                                StatusCode::UNAUTHORIZED,
                                axum::Json(GatewayErrorResponse::new(err)),
                            )
                                .into_response();
                        }
                    }
                    let list = ModelsListResponse::from_catalog(&broker.catalog())
                        .with_selection(broker.model_selection());
                    (StatusCode::OK, axum::Json(list)).into_response()
                }
            }),
        );

    spawn_mock(app).await
}

#[tokio::test]
async fn runpod_identity_must_be_verified_before_catalog_publication() {
    let model = sample_descriptor("runpod", "team/m", "runpod");
    let member = ModelRoleMember {
        id: model.id().clone(),
        options: runvil_types::ModelBindingOptions::new(),
    };
    let listed = ModelsListResponse::from_catalog(&ModelCatalog::new([model]).unwrap());
    let empty = ModelsListResponse::from_catalog(&ModelCatalog::empty());
    let mut malformed = vec![
        listed.clone(),
        empty.clone().with_selection(ModelSelection {
            selected_model: Some(member.id.clone()),
            ..Default::default()
        }),
    ];
    for assignment in [
        RoleAssignment::Scalar(member.clone()),
        RoleAssignment::List(vec![member.clone()]),
    ] {
        malformed.push(empty.clone().with_selection(ModelSelection {
            roles: [(ModelRole::new("writer").unwrap(), assignment)].into(),
            ..Default::default()
        }));
    }
    let seed = ModelCatalog::new([sample_descriptor("local", "good", "local")]).unwrap();
    for payload in malformed {
        let app = Router::new().route(
            ROUTE_MODELS,
            get(move || async move { axum::Json(payload) }),
        );
        let url = spawn_mock(app).await;
        let broker = GatewayConfig::from_url(&url)
            .unwrap()
            .with_catalog(seed.clone())
            .build()
            .unwrap();
        let error = broker.refresh_catalog().await.unwrap_err();
        assert_eq!(error.code, ErrorCode::MalformedResponse);
        assert!(error.message.contains("RunPod"));
        assert_eq!(broker.catalog(), seed);
        assert_eq!(broker.model_selection(), ModelSelection::default());
    }
    let app = Router::new().route(
        ROUTE_MODELS,
        get(move || async move {
            (
                [("runvil-model-identity", "selector-v1")],
                axum::Json(listed),
            )
        }),
    );
    let url = spawn_mock(app).await;
    let broker = GatewayBroker::connect(GatewayConfig::from_url(&url).unwrap())
        .await
        .unwrap();
    assert!(broker.catalog().contains(&member.id));
}

#[tokio::test]
async fn mixed_listing_keeps_other_models_without_publishing_unverified_runpod_ids() {
    let safe = sample_descriptor("local", "good", "local");
    let alias = sample_descriptor("remote", "team/m", "RunPod");
    let catalog = ModelCatalog::new([
        sample_descriptor("runpod", "team/m", "runpod"),
        safe.clone(),
        alias.clone(),
    ])
    .unwrap();
    let mut selection = ModelSelection {
        selected_model: Some(safe.id().clone()),
        ..Default::default()
    };
    let payload = ModelsListResponse::from_catalog(&catalog).with_selection(selection.clone());
    let app = Router::new().route(
        ROUTE_MODELS,
        get(move || async move { axum::Json(payload) }),
    );
    let url = spawn_mock(app).await;
    let broker = GatewayBroker::connect(GatewayConfig::from_url(&url).unwrap())
        .await
        .unwrap();
    assert_eq!(broker.catalog().models(), &[safe]);
    assert_eq!(broker.model_selection(), selection);

    selection.selected_model = Some(alias.id().clone());
    let payload = ModelsListResponse::from_catalog(&catalog).with_selection(selection);
    let app = Router::new().route(
        ROUTE_MODELS,
        get(move || async move { axum::Json(payload) }),
    );
    let url = spawn_mock(app).await;
    let error = GatewayBroker::connect(GatewayConfig::from_url(&url).unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::MalformedResponse);
    assert!(error.message.contains("RunPod"));
}

#[tokio::test]
async fn gateway_broker_handles_non_streaming_streaming_models_and_redacts_token() {
    let secret_str = "super-secret-gateway-token-999";
    let query_seen = Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>)>::new()));
    let query_seen_cb = Arc::clone(&query_seen);

    let claude = sample_descriptor("anthropic", "claude-sonnet-4-5", "anthropic");
    let catalog = ModelCatalog::new([claude.clone()]).expect("catalog");
    let selection = ModelSelection {
        selected_model: Some(claude.id().clone()),
        roles: BTreeMap::from([(
            ModelRole::default_role(),
            RoleAssignment::Scalar(ModelRoleMember {
                id: claude.id().clone(),
                options: runvil_types::ModelBindingOptions::new(),
            }),
        )]),
    };
    let list_payload = ModelsListResponse::from_catalog(&catalog).with_selection(selection.clone());

    let app = Router::new()
        .route(
            ROUTE_MODELS,
            get(
                move |headers: HeaderMap, Query(params): Query<BTreeMap<String, String>>| {
                    let seen = Arc::clone(&query_seen_cb);
                    let list_payload = list_payload.clone();
                    async move {
                        assert_eq!(
                            headers
                                .get(header::AUTHORIZATION)
                                .and_then(|v| v.to_str().ok()),
                            Some(format!("Bearer {secret_str}").as_str())
                        );
                        seen.lock().expect("lock").push((
                            params.get("provider").cloned(),
                            params.get("discover").cloned(),
                        ));
                        axum::Json(list_payload)
                    }
                },
            ),
        )
        .route(
            ROUTE_INFER,
            post(move |headers: HeaderMap, body: Bytes| async move {
                assert_eq!(
                    headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok()),
                    Some(format!("Bearer {secret_str}").as_str())
                );
                let wire: InferWireRequest = serde_json::from_slice(&body).expect("wire");
                let usage = TokenUsage::new(10, 5, 15);
                let reply = InferenceResponse::text(wire.request.model().name(), "Hello world")
                    .expect("reply")
                    .with_metrics(runvil_types::InferenceMetrics::new().with_usage(Some(usage)));
                if wire.stream {
                    let mut sse = String::from(": heartbeat\n\n");
                    sse.push_str(
                        &encode_sse_event(&InferWireEvent::Event(StreamEvent::MessageStart {
                            index: 0,
                            role: runvil_types::MessageRole::Assistant,
                        }))
                        .expect("sse"),
                    );
                    sse.push_str(
                        &encode_sse_event(&InferWireEvent::Event(StreamEvent::BlockStart {
                            at: StreamBlockPosition {
                                message: 0,
                                block: 0,
                            },
                            kind: StreamBlockKind::Text,
                        }))
                        .expect("sse"),
                    );
                    sse.push_str(
                        &encode_sse_event(&InferWireEvent::Event(StreamEvent::BlockDelta {
                            at: StreamBlockPosition {
                                message: 0,
                                block: 0,
                            },
                            piece: StreamDelta::Text("Hello ".into()),
                        }))
                        .expect("sse"),
                    );
                    sse.push_str(
                        &encode_sse_event(&InferWireEvent::Event(StreamEvent::BlockDelta {
                            at: StreamBlockPosition {
                                message: 0,
                                block: 0,
                            },
                            piece: StreamDelta::Text("world".into()),
                        }))
                        .expect("sse"),
                    );
                    sse.push_str(
                        &encode_sse_event(&InferWireEvent::Response(Box::new(reply))).expect("sse"),
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                        .body(Body::from(sse))
                        .expect("resp")
                } else {
                    axum::Json(reply).into_response()
                }
            }),
        );

    let root = spawn_mock(app).await;
    let config = GatewayConfig::from_url(&root)
        .expect("url")
        .with_token(SecretString::new(secret_str).expect("secret"));
    assert!(!format!("{config:?}").contains(secret_str));

    let broker = GatewayBroker::connect(config).await.expect("connect");
    assert!(!format!("{broker:?}").contains(secret_str));
    assert!(broker.supports_streaming());
    assert_eq!(broker.catalog(), catalog);
    assert_eq!(broker.model_selection(), selection);

    // Explicit query params on fetch_models.
    let fetched = broker
        .fetch_models(Some("anthropic"), Some(true))
        .await
        .expect("fetch_models");
    assert_eq!(fetched.data.len(), 1);
    let recorded_queries = query_seen.lock().expect("lock").clone();
    assert_eq!(
        recorded_queries,
        vec![
            (None, None),
            (Some("anthropic".to_owned()), Some("true".to_owned())),
        ]
    );

    // Non-streaming call.
    let req = InferenceRequest::prompt(claude.id().clone(), "say hi");
    let non_stream = broker.infer(req.clone(), None).await.expect("non-stream");
    assert_eq!(non_stream.visible_text(), "Hello world");
    assert_eq!(non_stream.usage().expect("usage").total_tokens, 15);

    // Streaming call.
    let seen_deltas = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_cb = Arc::clone(&seen_deltas);
    let streamed = broker
        .infer(
            req,
            Some(Arc::new(move |ev| {
                if let Some(StreamDelta::Text(t)) = ev.into_delta() {
                    seen_cb.lock().expect("lock").push(t);
                }
            })),
        )
        .await
        .expect("stream");
    assert_eq!(streamed.visible_text(), "Hello world");
    assert_eq!(seen_deltas.lock().expect("lock").concat(), "Hello world");
    assert_eq!(streamed, non_stream);
}

#[tokio::test]
async fn gateway_broker_reports_stream_truncation_mid_stream_errors_http_errors_and_byte_caps() {
    let secret_str = "hidden-bearer-token-abc";

    // 1. Truncated stream (no terminal Response or Error frame) -> MalformedResponse.
    let truncated_app = Router::new().route(
        ROUTE_INFER,
        post(|| async {
            let sse = encode_sse_event(&InferWireEvent::Event(StreamEvent::MessageStart {
                index: 0,
                role: runvil_types::MessageRole::Assistant,
            }))
            .expect("sse");
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(sse))
                .expect("resp")
        }),
    );
    let broker = GatewayBroker::new(
        GatewayConfig::from_url(&spawn_mock(truncated_app).await)
            .expect("url")
            .with_token(SecretString::new(secret_str).expect("secret")),
    )
    .expect("broker");
    let req = InferenceRequest::prompt(ModelId::new("a", "m").expect("id"), "hi");
    let err = broker
        .infer(req.clone(), Some(Arc::new(|_| {})))
        .await
        .expect_err("truncated stream must fail");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    assert!(!err.message.contains(secret_str));

    // 2. Mid-stream Error frame -> preserves exact ErrorCode & facts.
    let mid_err_app = Router::new().route(
        ROUTE_INFER,
        post(|| async {
            let mut err = Error::phrased(ErrorCode::ContextOverflow);
            err.facts.insert(ErrorFact::Limit, Value::from(8192));
            let sse = encode_sse_event(&InferWireEvent::Error(err)).expect("sse");
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(sse))
                .expect("resp")
        }),
    );
    let broker =
        GatewayBroker::new(GatewayConfig::from_url(&spawn_mock(mid_err_app).await).expect("url"))
            .expect("broker");
    let err = broker
        .infer(req.clone(), Some(Arc::new(|_| {})))
        .await
        .expect_err("mid-stream error");
    assert_eq!(err.code, ErrorCode::ContextOverflow);
    assert_eq!(err.facts.get(&ErrorFact::Limit), Some(&Value::from(8192)));

    // 3. HTTP 401 (plain text), 429 (with Retry-After), and 500 handling.
    let http_err_app = Router::new()
        .route(
            "/u401/runvil/v1/infer",
            post(|| async { (StatusCode::UNAUTHORIZED, "unauthorized") }),
        )
        .route(
            "/u429/runvil/v1/infer",
            post(|| async {
                let mut headers = HeaderMap::new();
                headers.insert("retry-after", HeaderValue::from_static("5"));
                (StatusCode::TOO_MANY_REQUESTS, headers, "slow down")
            }),
        )
        .route(
            "/u500/runvil/v1/infer",
            post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        );
    let root = spawn_mock(http_err_app).await;
    for (prefix, expected_code) in [
        ("u401", ErrorCode::Unavailable),
        ("u429", ErrorCode::RateLimited),
        ("u500", ErrorCode::ServerError),
    ] {
        let cfg = GatewayConfig::from_url(&format!("{root}/{prefix}"))
            .expect("url")
            .with_token(SecretString::new(secret_str).expect("secret"));
        let broker = BrokerPool::default().gateway(cfg).expect("broker");
        let err = broker.infer(req.clone(), None).await.expect_err("http err");
        assert_eq!(err.code, expected_code, "prefix {prefix}");
        assert!(!err.message.contains(secret_str));
        assert!(!err.prose.contains(secret_str));
    }

    // 4. Response byte-cap enforcement on both JSON and SSE.
    let huge_app = Router::new()
        .route(
            ROUTE_INFER,
            post(|body: Bytes| async move {
                let wire: InferWireRequest = serde_json::from_slice(&body).expect("wire");
                let text = "x".repeat(512);
                let reply = InferenceResponse::text("m", text).expect("reply");
                if wire.stream {
                    let sse =
                        encode_sse_event(&InferWireEvent::Response(Box::new(reply))).expect("sse");
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(sse))
                        .expect("resp")
                } else {
                    axum::Json(reply).into_response()
                }
            }),
        )
        .route(
            ROUTE_MODELS,
            get(|| async {
                let desc = sample_descriptor("a", "m", "a");
                let catalog = ModelCatalog::new([desc]).expect("catalog");
                axum::Json(ModelsListResponse::from_catalog(&catalog))
            }),
        );
    let cap_root = spawn_mock(huge_app).await;
    let capped = GatewayBroker::new(
        GatewayConfig::from_url(&cap_root)
            .expect("url")
            .with_request_limits(Duration::from_secs(5), NonZeroU64::new(64).expect("64")),
    )
    .expect("capped");
    assert_eq!(
        capped
            .infer(req.clone(), None)
            .await
            .expect_err("json cap")
            .code,
        ErrorCode::MalformedResponse
    );
    assert_eq!(
        capped
            .infer(req, Some(Arc::new(|_| {})))
            .await
            .expect_err("sse cap")
            .code,
        ErrorCode::MalformedResponse
    );
    assert_eq!(
        capped
            .fetch_models(None, None)
            .await
            .expect_err("models cap")
            .code,
        ErrorCode::MalformedResponse
    );
}

#[tokio::test]
async fn gateway_broker_sanitizes_remote_errors_and_validates_models_inputs_and_content_type() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let raw_msg = format!(
        "bad\u{001b}[31m\n{}",
        "m".repeat(MAX_ERROR_BODY_CHARS + 500)
    );
    let raw_prose = format!(
        "oops\r\n\u{001b}[0m{}",
        "p".repeat(MAX_ERROR_BODY_CHARS + 500)
    );
    let span = runvil_types::SourceSpan::line("prompt.md", NonZeroU32::new(3).expect("3"));

    let mut dirty = Error::new(ErrorCode::ServerError, raw_msg.clone(), raw_prose);
    dirty.at = Some(span.clone());
    dirty
        .facts
        .insert(ErrorFact::Reason, Value::from("upstream_fault"));

    let mut blank_prose = Error::new(ErrorCode::RateLimited, "msg\t\u{0007}ok", "   \n\t  ");
    blank_prose
        .facts
        .insert(ErrorFact::HttpStatus, Value::from(429));

    let dirty_http = dirty.clone();
    let blank_http = blank_prose.clone();
    let dirty_sse = dirty;
    let blank_sse = blank_prose;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_cb = Arc::clone(&hits);

    let app = Router::new()
        .route(
            "/dirty-http/runvil/v1/infer",
            post(move || {
                let err = dirty_http.clone();
                async move {
                    (
                        StatusCode::BAD_GATEWAY,
                        axum::Json(GatewayErrorResponse::new(err)),
                    )
                }
            }),
        )
        .route(
            "/blank-http/runvil/v1/infer",
            post(move || {
                let err = blank_http.clone();
                async move {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        axum::Json(GatewayErrorResponse::new(err)),
                    )
                }
            }),
        )
        .route(
            "/dirty-sse/runvil/v1/infer",
            post(move || {
                let err = dirty_sse.clone();
                async move {
                    let sse = encode_sse_event(&InferWireEvent::Error(err)).expect("sse");
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(sse))
                        .expect("resp")
                }
            }),
        )
        .route(
            "/blank-sse/runvil/v1/infer",
            post(move || {
                let err = blank_sse.clone();
                async move {
                    let sse = encode_sse_event(&InferWireEvent::Error(err)).expect("sse");
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(sse))
                        .expect("resp")
                }
            }),
        )
        .route(
            "/html-models/v1/models",
            get(move || {
                let hits = Arc::clone(&hits_cb);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                        .body(Body::from("<html>ok</html>"))
                        .expect("resp")
                }
            }),
        );

    let root = spawn_mock(app).await;
    let req = InferenceRequest::prompt(ModelId::new("a", "m").expect("id"), "hi");

    // Verify control escaping, length bounding, and metadata preservation for both HTTP and SSE.
    for (prefix, stream) in [("dirty-http", false), ("dirty-sse", true)] {
        let broker =
            GatewayBroker::new(GatewayConfig::from_url(&format!("{root}/{prefix}")).expect("url"))
                .expect("broker");
        let sink = stream.then(|| Arc::new(|_| {}) as StreamEventSink);
        let err = broker
            .infer(req.clone(), sink)
            .await
            .expect_err("dirty error");
        assert_eq!(err.code, ErrorCode::ServerError, "{prefix}");
        assert_eq!(err.at, Some(span.clone()), "{prefix}");
        assert_eq!(
            err.facts.get(&ErrorFact::Reason),
            Some(&Value::from("upstream_fault")),
            "{prefix}"
        );
        assert!(
            !err.message.chars().any(char::is_control),
            "{prefix}: message had control char"
        );
        assert!(
            !err.prose.chars().any(char::is_control),
            "{prefix}: prose had control char"
        );
        assert!(err.message.contains("\\u{1b}") && err.message.contains("\\n"));
        assert!(err.prose.contains("\\u{1b}") && err.prose.contains("\\r\\n"));
        assert!(err.message.len() < raw_msg.len());
        assert!(err.prose.len() < MAX_ERROR_BODY_CHARS + 32);
    }

    // Verify blank/whitespace remote prose falls back to phrase(code) for both HTTP and SSE.
    for (prefix, stream) in [("blank-http", false), ("blank-sse", true)] {
        let broker =
            GatewayBroker::new(GatewayConfig::from_url(&format!("{root}/{prefix}")).expect("url"))
                .expect("broker");
        let sink = stream.then(|| Arc::new(|_| {}) as StreamEventSink);
        let err = broker
            .infer(req.clone(), sink)
            .await
            .expect_err("blank prose error");
        assert_eq!(err.code, ErrorCode::RateLimited, "{prefix}");
        assert_eq!(
            err.prose,
            runvil_types::phrase(ErrorCode::RateLimited),
            "{prefix}"
        );
        assert_eq!(
            err.facts.get(&ErrorFact::HttpStatus),
            Some(&Value::from(429)),
            "{prefix}"
        );
        assert!(!err.message.chars().any(char::is_control));
    }

    // Verify blank and control-char `provider` filter is rejected locally without HTTP.
    let models_broker =
        GatewayBroker::new(GatewayConfig::from_url(&format!("{root}/html-models")).expect("url"))
            .expect("broker");
    for bad_provider in ["", "   ", "openai\n", "bad\u{0000}id"] {
        let err = models_broker
            .fetch_models(Some(bad_provider), None)
            .await
            .expect_err("bad provider filter");
        assert_eq!(err.code, ErrorCode::InvalidValue, "{bad_provider:?}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // Verify non-JSON 200 OK on GET /v1/models is rejected as MalformedResponse.
    let err = models_broker
        .fetch_models(None, None)
        .await
        .expect_err("html content-type");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn gateway_broker_resolves_sse_immediately_on_terminal_response_even_if_server_holds_connection_open()
 {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let release = Arc::new(Notify::new());
    let release_srv = Arc::clone(&release);

    let reply = InferenceResponse::text("m", "Done immediately").expect("reply");
    let mut sse = encode_sse_event(&InferWireEvent::Event(StreamEvent::BlockDelta {
        at: StreamBlockPosition {
            message: 0,
            block: 0,
        },
        piece: StreamDelta::Text("Done immediately".into()),
    }))
    .expect("encode event");
    sse.push_str(
        &encode_sse_event(&InferWireEvent::Response(Box::new(reply))).expect("encode resp"),
    );

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut req_buf = [0_u8; 4096];
        let _ = sock.read(&mut req_buf).await.expect("read req");
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{sse}\r\n",
            sse.len()
        );
        sock.write_all(head.as_bytes()).await.expect("write sse");
        sock.flush().await.expect("flush sse");
        // Hold the SSE connection open (no closing `0\r\n\r\n` and no EOF).
        release_srv.notified().await;
        drop(sock);
    });

    let broker = GatewayBroker::new(
        GatewayConfig::from_url(&format!("http://{addr}"))
            .expect("url")
            .with_request_limits(
                Duration::from_secs(10),
                NonZeroU64::new(1024 * 1024).expect("1 MiB"),
            ),
    )
    .expect("broker");
    let req = InferenceRequest::prompt(ModelId::new("a", "m").expect("id"), "hi");

    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_cb = Arc::clone(&seen);
    let got = tokio::time::timeout(
        Duration::from_secs(2),
        broker.infer(
            req.clone(),
            Some(Arc::new(move |ev| {
                if let Some(StreamDelta::Text(t)) = ev.into_delta() {
                    seen_cb.lock().expect("lock").push(t);
                }
            })),
        ),
    )
    .await
    .expect("must resolve immediately without waiting for EOF")
    .expect("valid terminal response");

    assert_eq!(got.visible_text(), "Done immediately");
    assert_eq!(seen.lock().expect("lock").concat(), "Done immediately");

    release.notify_one();
    server.await.expect("server join");

    // Trailing frame after terminal response in the same chunk is still rejected.
    let trailing_app = Router::new().route(
        ROUTE_INFER,
        post(|| async {
            let reply = InferenceResponse::text("m", "first").expect("reply");
            let mut body =
                encode_sse_event(&InferWireEvent::Response(Box::new(reply))).expect("resp");
            body.push_str(
                &encode_sse_event(&InferWireEvent::Event(StreamEvent::MessageStart {
                    index: 0,
                    role: runvil_types::MessageRole::Assistant,
                }))
                .expect("extra"),
            );
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(body))
                .expect("resp")
        }),
    );
    let trailing_broker =
        GatewayBroker::new(GatewayConfig::from_url(&spawn_mock(trailing_app).await).expect("url"))
            .expect("broker");
    let err = trailing_broker
        .infer(req, Some(Arc::new(|_| {})))
        .await
        .expect_err("data after terminal must fail");
    assert_eq!(err.code, ErrorCode::MalformedResponse);
}

/// Runs a 2-turn tool-calling exchange against `broker` and returns the final
/// text plus any streamed events observed on turn 1.
async fn run_two_turn_exchange(
    broker: &dyn InferenceBroker,
    model_id: &ModelId,
    prompt_text: &str,
    tools: Vec<ToolOffer>,
    options: InferenceOptions,
    tool_outputs: &[&str],
    stream: bool,
) -> (String, Vec<StreamEvent>) {
    let mut history = Conversation::default();
    history.push(Record::user(prompt_text)).expect("user");
    let turn1_req = InferenceRequest::new(
        model_id.clone(),
        history.project().expect("project"),
        tools,
        options,
    )
    .expect("turn 1 request");

    let events = Arc::new(Mutex::new(Vec::<StreamEvent>::new()));
    let sink = stream.then(|| {
        let events = Arc::clone(&events);
        Arc::new(move |ev| {
            events.lock().expect("lock").push(ev);
        }) as StreamEventSink
    });
    let turn1 = broker.infer(turn1_req.clone(), sink).await.expect("turn 1");
    let calls = turn1.pending_calls();
    assert_eq!(calls.len(), tool_outputs.len());
    let replies = calls
        .into_iter()
        .zip(tool_outputs.iter())
        .map(|(call, out)| ToolReply::text(call, *out))
        .collect();
    history
        .append_exchange(&turn1, replies)
        .expect("append exchange");

    let turn2_req = turn1_req
        .with_messages(history.project().expect("project turn 2"))
        .expect("turn 2 request");
    let turn2 = broker.infer(turn2_req, None).await.expect("turn 2");
    let captured_events = events.lock().expect("lock").clone();
    (turn2.visible_text(), captured_events)
}

#[tokio::test]
async fn anthropic_turn_2_upstream_request_is_byte_identical_between_direct_and_gateway() {
    let captured = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let captured_cb = Arc::clone(&captured);

    let anthropic_app = Router::new().route(
        "/messages",
        post(move |body: Bytes| {
            let captured = Arc::clone(&captured_cb);
            async move {
                let is_turn1 = {
                    let mut guard = captured.lock().expect("lock");
                    guard.push(body.to_vec());
                    guard.len() % 2 == 1
                };
                if is_turn1 {
                    // Empty signed thinking block + redacted_thinking opaque block + visible text + tool_use.
                    concat!(
                        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":20}}}\n\n",
                        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig-A\"}}\n\n",
                        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"enc-redacted-1\"}}\n\n",
                        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"I'll check VERSION.\"}}\n\n",
                        "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
                        "data: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_7\",\"name\":\"read_file\",\"input\":{}}}\n\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"VERSION\\\"}\"}}\n\n",
                        "data: {\"type\":\"content_block_stop\",\"index\":3}\n\n",
                        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":12}}\n\n",
                        "data: {\"type\":\"message_stop\"}\n\n"
                    )
                } else {
                    concat!(
                        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":30}}}\n\n",
                        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"We ship 1.4.0.\"}}\n\n",
                        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":6}}\n\n",
                        "data: {\"type\":\"message_stop\"}\n\n"
                    )
                }
            }
        }),
    );

    let mock_url = spawn_mock(anthropic_app).await;
    let model = Model::with_endpoint(
        "anthropic",
        Dialect::Anthropic,
        &mock_url,
        "claude-haiku-4-5-20251001",
        SecretString::new("sk-ant-test").expect("key"),
    )
    .expect("model");
    let model_id = model.model_id().clone();
    let direct_broker = Arc::new(Broker::builder().with_model(model).build().expect("broker"));
    let gateway_url = spawn_gateway_for(Arc::clone(&direct_broker), Some("gw-tok")).await;
    let gateway_broker = GatewayBroker::connect(
        GatewayConfig::from_url(&gateway_url)
            .expect("url")
            .with_token(SecretString::new("gw-tok").expect("token")),
    )
    .await
    .expect("connect");

    let tools = vec![ToolOffer {
        name: "read_file".into(),
        description: "Read a file.".into(),
        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
    }];
    let options = InferenceOptions::default()
        .with_max_tokens(NonZeroU32::new(4096).expect("4096"))
        .with_thinking_budget(NonZeroU32::new(1024).expect("1024"));

    let (direct_ans, direct_events) = run_two_turn_exchange(
        direct_broker.as_ref(),
        &model_id,
        "Which version do we ship?",
        tools.clone(),
        options.clone(),
        &["1.4.0"],
        true,
    )
    .await;
    let (gw_stream_ans, gw_events) = run_two_turn_exchange(
        &gateway_broker,
        &model_id,
        "Which version do we ship?",
        tools.clone(),
        options.clone(),
        &["1.4.0"],
        true,
    )
    .await;
    let (gw_json_ans, _) = run_two_turn_exchange(
        &gateway_broker,
        &model_id,
        "Which version do we ship?",
        tools,
        options,
        &["1.4.0"],
        false,
    )
    .await;

    assert_eq!(direct_ans, "We ship 1.4.0.");
    assert_eq!(gw_stream_ans, direct_ans);
    assert_eq!(gw_json_ans, direct_ans);
    assert_eq!(gw_events, direct_events);

    let bodies = captured.lock().expect("lock").clone();
    assert_eq!(bodies.len(), 6);
    // Turn 1 byte-identical across direct, gateway SSE, and gateway JSON.
    assert_eq!(bodies[0], bodies[2]);
    assert_eq!(bodies[0], bodies[4]);
    // Turn 2 byte-identical across direct, gateway SSE, and gateway JSON!
    assert_eq!(bodies[1], bodies[3]);
    assert_eq!(bodies[1], bodies[5]);

    // Sanity-check Turn 2 payload structure.
    let turn2_json: Value = serde_json::from_slice(&bodies[3]).expect("json");
    assert_eq!(
        turn2_json["messages"][1]["content"],
        json!([
            {"type": "thinking", "thinking": "", "signature": "sig-A"},
            {"type": "redacted_thinking", "data": "enc-redacted-1"},
            {"type": "text", "text": "I'll check VERSION."},
            {"type": "tool_use", "id": "toolu_7", "name": "read_file", "input": {"path": "VERSION"}}
        ])
    );
}

#[tokio::test]
async fn gemini_turn_2_upstream_request_is_byte_identical_between_direct_and_gateway() {
    let captured = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let captured_cb = Arc::clone(&captured);

    let gemini_app = Router::new().route(
        "/models/{*rest}",
        post(move |body: Bytes| {
            let captured = Arc::clone(&captured_cb);
            async move {
                let is_turn1 = {
                    let mut guard = captured.lock().expect("lock");
                    guard.push(body.to_vec());
                    guard.len() % 2 == 1
                };
                if is_turn1 {
                    // thoughtSignature on a non-thinking text part AND on a functionCall part.
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Checking\",\"thoughtSignature\":\"c2lnX3RleHQ=\"},{\"functionCall\":{\"name\":\"find\",\"args\":{\"q\":\"rust\"}},\"thoughtSignature\":\"c2lnXzE=\"},{\"functionCall\":{\"name\":\"bare\",\"args\":{}}}]},\"finishReason\":\"STOP\"}]}\n\n"
                } else {
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"All done\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                }
            }
        }),
    );

    let mock_url = spawn_mock(gemini_app).await;
    let model = Model::with_endpoint(
        "gemini",
        Dialect::Gemini,
        &mock_url,
        "gemini-2.5-flash-lite",
        SecretString::new("gem-key").expect("key"),
    )
    .expect("model");
    let model_id = model.model_id().clone();
    let direct_broker = Arc::new(Broker::builder().with_model(model).build().expect("broker"));
    let gateway_url = spawn_gateway_for(Arc::clone(&direct_broker), None).await;
    let gateway_broker =
        GatewayBroker::connect(GatewayConfig::from_url(&gateway_url).expect("url"))
            .await
            .expect("connect");

    let tools = vec![
        ToolOffer {
            name: "find".into(),
            description: "Search".into(),
            input_schema: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
        },
        ToolOffer {
            name: "bare".into(),
            description: "No-arg check".into(),
            input_schema: json!({"type": "object", "properties": {}}),
        },
    ];
    let options =
        InferenceOptions::default().with_thinking_budget(NonZeroU32::new(4096).expect("4096"));

    let (direct_ans, direct_events) = run_two_turn_exchange(
        direct_broker.as_ref(),
        &model_id,
        "search",
        tools.clone(),
        options.clone(),
        &["found rust", "bare ok"],
        true,
    )
    .await;
    let (gw_ans, gw_events) = run_two_turn_exchange(
        &gateway_broker,
        &model_id,
        "search",
        tools,
        options,
        &["found rust", "bare ok"],
        true,
    )
    .await;

    assert_eq!(direct_ans, "All done");
    assert_eq!(gw_ans, direct_ans);
    assert_eq!(gw_events, direct_events);

    let bodies = captured.lock().expect("lock").clone();
    assert_eq!(bodies.len(), 4);
    assert_eq!(bodies[0], bodies[2]);
    assert_eq!(bodies[1], bodies[3]);

    let turn2_json: Value = serde_json::from_slice(&bodies[3]).expect("json");
    assert_eq!(
        turn2_json["contents"][1],
        json!({
            "role": "model",
            "parts": [
                {"text": "Checking", "thoughtSignature": "c2lnX3RleHQ="},
                {"functionCall": {"name": "find", "args": {"q": "rust"}}, "thoughtSignature": "c2lnXzE="},
                {"functionCall": {"name": "bare", "args": {}}}
            ]
        })
    );
}

#[tokio::test]
async fn openai_responses_turn_2_upstream_request_is_byte_identical_between_direct_and_gateway() {
    let captured = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let captured_cb = Arc::clone(&captured);

    let turn1_body = json!({
        "id": "resp_1",
        "model": "gpt-5.4-mini",
        "status": "completed",
        "error": null,
        "output": [
            {
                "type": "reasoning",
                "id": "rs_1",
                "encrypted_content": "PRIVATE_ENC_1",
                "summary": [{"type": "summary_text", "text": "checking version"}]
            },
            {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_a",
                "name": "read_file",
                "arguments": "{ \"path\": \"VERSION\" }",
                "status": "completed"
            },
            {
                "type": "message",
                "id": "msg_1",
                "role": "assistant",
                "phase": "commentary",
                "status": "completed",
                "content": [{
                    "type": "output_text",
                    "text": "Checking source.",
                    "annotations": [{
                        "type": "url_citation",
                        "url": "https://example.test/version",
                        "title": "Version Doc",
                        "start_index": 0,
                        "end_index": 8
                    }]
                }]
            }
        ],
        "usage": {
            "input_tokens": 12,
            "output_tokens": 9,
            "total_tokens": 21,
            "input_tokens_details": {"cached_tokens": 3},
            "output_tokens_details": {"reasoning_tokens": 4}
        }
    });
    let turn2_body = json!({
        "id": "resp_2",
        "model": "gpt-5.4-mini",
        "status": "completed",
        "error": null,
        "output": [{
            "type": "message",
            "id": "msg_2",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": "Version is 1.4.0.", "annotations": []}]
        }],
        "usage": {"input_tokens": 20, "output_tokens": 5, "total_tokens": 25}
    });

    let responses_app = Router::new().route(
        "/responses",
        post(move |body: Bytes| {
            let captured = Arc::clone(&captured_cb);
            let turn1_body = turn1_body.clone();
            let turn2_body = turn2_body.clone();
            async move {
                let is_turn1 = {
                    let mut guard = captured.lock().expect("lock");
                    guard.push(body.to_vec());
                    guard.len() % 2 == 1
                };
                if is_turn1 {
                    format!(
                        "data: {}\n\ndata: {}\n\ndata: {}\n\n",
                        json!({"type": "response.created", "response": {"model": "gpt-5.4-mini"}}),
                        json!({"type": "response.output_text.delta", "output_index": 2, "content_index": 0, "delta": "Checking source."}),
                        json!({"type": "response.completed", "response": turn1_body}),
                    )
                } else {
                    format!(
                        "data: {}\n\n",
                        json!({"type": "response.completed", "response": turn2_body}),
                    )
                }
            }
        }),
    );

    let mock_url = spawn_mock(responses_app).await;
    let provider = crate::provider_by_name("openai").expect("openai provider");
    let endpoint = Endpoint::new(
        "openai",
        provider,
        BaseUrl::new(&mock_url).expect("url"),
        Some(SecretString::new("sk-openai-test").expect("key")),
    )
    .expect("endpoint")
    .responses_sibling()
    .expect("responses sibling");
    let model = Model::from_endpoint(endpoint, "gpt-5.4-mini").expect("model");
    let model_id = model.model_id().clone();
    let direct_broker = Arc::new(Broker::builder().with_model(model).build().expect("broker"));
    let gateway_url = spawn_gateway_for(Arc::clone(&direct_broker), Some("gw-resp")).await;
    let gateway_broker = GatewayBroker::connect(
        GatewayConfig::from_url(&gateway_url)
            .expect("url")
            .with_token(SecretString::new("gw-resp").expect("tok")),
    )
    .await
    .expect("connect");

    let tools = vec![ToolOffer {
        name: "read_file".into(),
        description: "Read a file.".into(),
        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    }];
    let options = InferenceOptions::default().with_effort("high");

    let (direct_ans, direct_events) = run_two_turn_exchange(
        direct_broker.as_ref(),
        &model_id,
        "Which version?",
        tools.clone(),
        options.clone(),
        &["1.4.0"],
        true,
    )
    .await;
    let (gw_ans, gw_events) = run_two_turn_exchange(
        &gateway_broker,
        &model_id,
        "Which version?",
        tools,
        options,
        &["1.4.0"],
        true,
    )
    .await;

    assert_eq!(direct_ans, "Version is 1.4.0.");
    assert_eq!(gw_ans, direct_ans);
    assert_eq!(gw_events, direct_events);

    let bodies = captured.lock().expect("lock").clone();
    assert_eq!(bodies.len(), 4);
    assert_eq!(bodies[0], bodies[2]);
    assert_eq!(bodies[1], bodies[3]);

    let turn2_json: Value = serde_json::from_slice(&bodies[3]).expect("json");
    assert_eq!(turn2_json["input"][1]["encrypted_content"], "PRIVATE_ENC_1");
    assert_eq!(
        turn2_json["input"][2]["arguments"],
        "{ \"path\": \"VERSION\" }"
    );
    assert_eq!(turn2_json["input"][3]["phase"], "commentary");
    assert_eq!(
        turn2_json["input"][3]["content"][0]["annotations"][0]["url"],
        "https://example.test/version"
    );
}

#[tokio::test]
async fn gateway_broker_preserves_100_model_catalog_with_zero_or_default_selection() {
    let descriptors: Vec<ModelDescriptor> = (0..100)
        .map(|i| sample_descriptor("local", &format!("model-{i:03}"), "openai"))
        .collect();
    let catalog = ModelCatalog::new(descriptors).expect("100 unique descriptors");
    let first_id = catalog.models()[0].id().clone();

    for selection in [
        ModelSelection::default(),
        ModelSelection {
            selected_model: Some(first_id.clone()),
            roles: BTreeMap::from([(
                ModelRole::default_role(),
                RoleAssignment::Scalar(ModelRoleMember {
                    id: first_id.clone(),
                    options: runvil_types::ModelBindingOptions::new(),
                }),
            )]),
        },
    ] {
        let payload = ModelsListResponse::from_catalog(&catalog).with_selection(selection.clone());
        let app = Router::new().route(
            ROUTE_MODELS,
            get(move || {
                let payload = payload.clone();
                async move { axum::Json(payload) }
            }),
        );
        let url = spawn_mock(app).await;
        let broker = GatewayBroker::connect(GatewayConfig::from_url(&url).expect("url"))
            .await
            .expect("connect");
        assert_eq!(broker.catalog().models().len(), 100);
        assert_eq!(broker.model_selection(), selection);
    }
}
