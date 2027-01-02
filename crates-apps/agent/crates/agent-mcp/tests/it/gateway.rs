//! End-to-end integration tests for single-port `/v1/models`,
//! `/runvil/v1/infer`, `/runvil/v1/probe-tools`, `/runvil/v1/search`, and `/runvil/v1/shutdown`:
//! `GatewayBroker`, live credential reload, shared `BrokerPool` pacing with
//! `/mcp`, shared per-key Brave Search RPS pacing, SSE cancellation on client
//! disconnect, and idle-aware graceful shutdown.

use std::io::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_auth::{CredentialStore, Dialect};
use agent_mcp::{ServeOptions, start_server};
use runvil_context::{InferenceBroker as _, InferenceRequest};
use runvil_host::client::{
    GatewayBroker, GatewayConfig, GatewayErrorResponse, ROUTE_INFER, ROUTE_MODELS, ROUTE_SEARCH,
    SearchRequest, SearchResults,
};
use runvil_host::daemon::ROUTE_SHUTDOWN;
use runvil_types::{ErrorCode, ErrorFact, ModelId, SecretString, StreamDelta, StreamEvent};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{MockHttp, call_tool, http_ok, init_session, loopback_client, read_req};

const PROBE: &str = "/runvil/v1/probe-tools";

fn isolated(test: &str) -> bool {
    isolated_with_env(test, &[])
}

fn isolated_with_env(test: &str, extra_env: &[(&str, &str)]) -> bool {
    if std::env::var_os("RUNVIL_TEST_GATEWAY_ISOLATED").is_some() {
        return true;
    }
    let home = TempDir::new().expect("isolated home");
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("test binary"));
    cmd.args(["--exact", &format!("gateway::{test}")])
        .env_clear()
        .envs(
            [
                "PATH",
                "SystemRoot",
                "TEMP",
                "TMP",
                "TMPDIR",
                "LD_LIBRARY_PATH",
                "DYLD_FALLBACK_LIBRARY_PATH",
            ]
            .into_iter()
            .filter_map(|k| std::env::var_os(k).map(|v| (k, v))),
        )
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("RUNVIL_TEST_GATEWAY_ISOLATED", "1")
        .env("NO_PROXY", "*");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let child = cmd.output().expect("isolated gateway test");
    assert!(child.status.success(), "{child:?}");
    false
}

fn header_value<'a>(raw_req: &'a str, name: &str) -> Option<&'a str> {
    let head = raw_req.split("\r\n\r\n").next().unwrap_or(raw_req);
    head.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn openai_sse_body(chunks: &[&str], prompt_tokens: u64, completion_tokens: u64) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for chunk in chunks {
        let payload = json!({
            "id": "chatcmpl-1",
            "choices": [{
                "index": 0,
                "delta": { "content": chunk },
                "finish_reason": null
            }]
        });
        let _ = write!(out, "data: {payload}\n\n");
    }
    out.push_str(
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    );
    let usage = json!({
        "id": "chatcmpl-1",
        "choices": [],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens
        }
    });
    let _ = write!(out, "data: {usage}\n\n");
    out.push_str("data: [DONE]\n\n");
    out
}

#[tokio::test]
async fn gateway_broker_connect_streaming_non_streaming_and_live_credential_reload() {
    const KEY_A: &str = "sk-gateway-initial-aaa";
    const KEY_B: &str = "sk-gateway-rotated-bbb";
    const KEY_C: &str = "sk-gateway-second-ccc";

    if !isolated("gateway_broker_connect_streaming_non_streaming_and_live_credential_reload") {
        return;
    }

    let seen_models = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let seen_chats = Arc::new(Mutex::new(Vec::<(String, Option<String>, String)>::new()));
    let models_log = Arc::clone(&seen_models);
    let chats_log = Arc::clone(&seen_chats);

    let llm_mock = MockHttp::start(move |mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        let first_line = raw.lines().next().unwrap_or("");
        let auth = header_value(&raw, "authorization").map(str::to_owned);
        if first_line.starts_with("GET /custom/v1/models ") {
            models_log
                .lock()
                .expect("models lock")
                .push(("/custom/v1/models".into(), auth));
            let body = r#"{"data":[{"id":"alpha"}]}"#;
            let _ = stream.write_all(&http_ok("application/json", body));
        } else if first_line.starts_with("GET /custom2/v1/models ") {
            models_log
                .lock()
                .expect("models lock")
                .push(("/custom2/v1/models".into(), auth));
            let body = r#"{"data":[{"id":"beta"}]}"#;
            let _ = stream.write_all(&http_ok("application/json", body));
        } else if first_line.starts_with("POST /custom/v1/chat/completions ")
            || first_line.starts_with("POST /custom2/v1/chat/completions ")
        {
            let path = first_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_owned();
            let body = raw.split_once("\r\n\r\n").map_or("", |(_, b)| b);
            let parsed: Value = serde_json::from_str(body).expect("chat body JSON");
            let prompt = parsed["messages"][0]["content"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            chats_log
                .lock()
                .expect("chats lock")
                .push((path, auth, prompt));
            let sse = openai_sse_body(&["Hello ", "Gateway!"], 10, 5);
            let _ = stream.write_all(&http_ok("text/event-stream", &sse));
        } else {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });

    let temp = TempDir::new().expect("tempdir");
    let creds_dir = temp.path().join("creds");
    let store = CredentialStore::open_vault_only(creds_dir.clone());
    store
        .upsert_custom_endpoint(
            "mock-ep",
            "Mock Ep",
            &format!("http://{}/custom/v1", llm_mock.addr),
            Dialect::OpenAi,
            Some(KEY_A),
        )
        .expect("initial endpoint");
    store
        .set_default_model(Some("mock-ep/alpha"))
        .expect("default model");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    let token = SecretString::new(handle.daemon_token()).expect("token");
    let broker = GatewayBroker::connect(
        GatewayConfig::from_url(&handle.base_url())
            .expect("gateway url")
            .with_token(token),
    )
    .await
    .expect("GatewayBroker::connect");

    let alpha_id = ModelId::new("mock-ep", "alpha").expect("alpha id");
    assert!(
        broker
            .catalog()
            .models()
            .iter()
            .any(|m| m.id() == &alpha_id)
    );
    assert_eq!(
        broker.model_selection().selected_model,
        Some(alpha_id.clone())
    );

    // Non-streaming inference via GatewayBroker.
    let reply = broker
        .infer(
            InferenceRequest::prompt(alpha_id.clone(), "non-stream"),
            None,
        )
        .await
        .expect("non-streaming infer");
    assert_eq!(reply.visible_text(), "Hello Gateway!");
    assert_eq!(reply.usage().map(|u| u.prompt_tokens), Some(10));
    assert_eq!(reply.usage().map(|u| u.completion_tokens), Some(5));

    // Streaming inference via GatewayBroker delivers live preview events + terminal response.
    let deltas = Arc::new(Mutex::new(Vec::<String>::new()));
    let deltas_sink = Arc::clone(&deltas);
    let stream_reply = broker
        .infer(
            InferenceRequest::prompt(alpha_id.clone(), "streaming"),
            Some(Arc::new(move |ev| {
                if let StreamEvent::BlockDelta {
                    piece: StreamDelta::Text(chunk),
                    ..
                } = ev
                {
                    deltas_sink.lock().expect("deltas").push(chunk);
                }
            })),
        )
        .await
        .expect("streaming infer");
    assert_eq!(stream_reply.visible_text(), "Hello Gateway!");
    assert_eq!(*deltas.lock().expect("deltas"), vec!["Hello ", "Gateway!"]);

    // Live credential reload WITHOUT restarting runvil serve:
    // rotate mock-ep key to KEY_B, add mock-ep2 with KEY_C, update default model.
    store
        .upsert_custom_endpoint(
            "mock-ep",
            "Mock Ep",
            &format!("http://{}/custom/v1", llm_mock.addr),
            Dialect::OpenAi,
            Some(KEY_B),
        )
        .expect("rotate key");
    store
        .upsert_custom_endpoint(
            "mock-ep2",
            "Mock Ep 2",
            &format!("http://{}/custom2/v1", llm_mock.addr),
            Dialect::OpenAi,
            Some(KEY_C),
        )
        .expect("add second endpoint");
    store
        .set_default_model(Some("mock-ep2/beta"))
        .expect("updated default model");

    // 1. Live filtered discovery picks up new endpoint immediately.
    let ep2_models = broker
        .fetch_models(Some("mock-ep2"), Some(true))
        .await
        .expect("fetch mock-ep2");
    assert_eq!(ep2_models.data.len(), 1);
    assert_eq!(ep2_models.data[0].id, "mock-ep2/beta");

    // 2. discover=false returns updated default selection and local descriptors with zero new /models calls.
    let models_count_before = seen_models.lock().expect("models").len();
    let offline_list = broker
        .fetch_models(None, Some(false))
        .await
        .expect("discover=false");
    assert_eq!(
        seen_models.lock().expect("models").len(),
        models_count_before
    );
    let (_, selection) = offline_list.into_parts().expect("valid list");
    let beta_id = ModelId::new("mock-ep2", "beta").expect("beta id");
    assert_eq!(selection.selected_model.as_ref(), Some(&beta_id));
    assert_eq!(
        selection.roles["default"].as_scalar().map(|m| &m.id),
        Some(&beta_id)
    );

    // 3. Subsequent inference uses rotated KEY_B on mock-ep and KEY_C on mock-ep2.
    let rotated = broker
        .infer(InferenceRequest::prompt(alpha_id, "after-rotate"), None)
        .await
        .expect("infer after rotate");
    assert_eq!(rotated.visible_text(), "Hello Gateway!");

    let second = broker
        .infer(InferenceRequest::prompt(beta_id, "second-ep"), None)
        .await
        .expect("infer second endpoint");
    assert_eq!(second.visible_text(), "Hello Gateway!");

    handle.shutdown().await;
    llm_mock.stop();

    let chats = seen_chats.lock().expect("chats");
    assert_eq!(chats.len(), 4);
    assert_eq!(
        chats[0],
        (
            "/custom/v1/chat/completions".into(),
            Some(format!("Bearer {KEY_A}")),
            "non-stream".into()
        )
    );
    assert_eq!(
        chats[1],
        (
            "/custom/v1/chat/completions".into(),
            Some(format!("Bearer {KEY_A}")),
            "streaming".into()
        )
    );
    assert_eq!(
        chats[2],
        (
            "/custom/v1/chat/completions".into(),
            Some(format!("Bearer {KEY_B}")),
            "after-rotate".into()
        )
    );
    assert_eq!(
        chats[3],
        (
            "/custom2/v1/chat/completions".into(),
            Some(format!("Bearer {KEY_C}")),
            "second-ep".into()
        )
    );
}

#[tokio::test]
async fn gateway_auth_dns_rebinding_validation_and_body_limits() {
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");
    let client = loopback_client();
    let base = handle.base_url();
    let token = handle.daemon_token().to_owned();

    // Missing and invalid bearer tokens must fail before body parsing.
    for auth in [None, Some("Bearer wrong-token")] {
        let mut req = client.get(format!("{base}{ROUTE_MODELS}"));
        if let Some(h) = auth {
            req = req.header("authorization", h);
        }
        let resp = req.send().await.expect("models 401");
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
        let env: GatewayErrorResponse = resp.json().await.expect("gateway error json");
        assert!(env.error.message.contains("bearer token"));
        assert_eq!(
            env.error.facts.get(&ErrorFact::HttpStatus),
            Some(&json!(401))
        );

        for route in [ROUTE_INFER, PROBE, ROUTE_SEARCH] {
            let mut req = client.post(format!("{base}{route}")).json(&json!({}));
            if let Some(h) = auth {
                req = req.header("authorization", h);
            }
            let resp = req.send().await.expect("post 401");
            assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED, "{route}");
            let _: GatewayErrorResponse = resp.json().await.expect("gateway error json");
        }

        let mut shutdown_req = client.post(format!("{base}{ROUTE_SHUTDOWN}"));
        if let Some(h) = auth {
            shutdown_req = shutdown_req.header("authorization", h);
        }
        let resp = shutdown_req.send().await.expect("shutdown 401");
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    // DNS-rebinding guards reject non-loopback Origin or Host across all routes.
    for (method, route) in [
        (reqwest::Method::GET, ROUTE_MODELS),
        (reqwest::Method::POST, ROUTE_INFER),
        (reqwest::Method::POST, PROBE),
        (reqwest::Method::POST, ROUTE_SEARCH),
        (reqwest::Method::POST, ROUTE_SHUTDOWN),
    ] {
        let bad_origin = client
            .request(method.clone(), format!("{base}{route}"))
            .bearer_auth(&token)
            .header("origin", "https://evil.example.com")
            .send()
            .await
            .expect("bad origin");
        assert_eq!(
            bad_origin.status(),
            reqwest::StatusCode::FORBIDDEN,
            "{route}"
        );

        let bad_host = client
            .request(method, format!("{base}{route}"))
            .bearer_auth(&token)
            .header("host", "evil.example.com:8190")
            .send()
            .await
            .expect("bad host");
        assert_eq!(bad_host.status(), reqwest::StatusCode::FORBIDDEN, "{route}");
    }

    // Invalid query parameters on /v1/models -> 400 + GatewayErrorResponse.
    for query in ["discover=maybe", "provider=%20", "unexpected=1"] {
        let resp = client
            .get(format!("{base}{ROUTE_MODELS}?{query}"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("bad models query");
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "{query}");
        let _: GatewayErrorResponse = resp.json().await.expect("gateway error json");
    }

    // Invalid JSON bodies on /runvil/v1/infer and /runvil/v1/search -> 400 + GatewayErrorResponse.
    let bad_infer = client
        .post(format!("{base}{ROUTE_INFER}"))
        .bearer_auth(&token)
        .json(&json!({"unknown_field": true}))
        .send()
        .await
        .expect("bad infer");
    assert_eq!(bad_infer.status(), reqwest::StatusCode::BAD_REQUEST);
    let _: GatewayErrorResponse = bad_infer.json().await.expect("gateway error json");

    let bad_search = client
        .post(format!("{base}{ROUTE_SEARCH}"))
        .bearer_auth(&token)
        .json(&json!({"query": "   "}))
        .send()
        .await
        .expect("bad search");
    assert_eq!(bad_search.status(), reqwest::StatusCode::BAD_REQUEST);
    let _: GatewayErrorResponse = bad_search.json().await.expect("gateway error json");

    // Oversized /runvil/v1/search (> 1 MiB) -> 413 Payload Too Large + GatewayErrorResponse.
    let oversized_search = client
        .post(format!("{base}{ROUTE_SEARCH}"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .body(format!(
            "{{\"query\":\"{}\"}}",
            "x".repeat(1024 * 1024 + 64)
        ))
        .send()
        .await
        .expect("oversized search");
    assert_eq!(
        oversized_search.status(),
        reqwest::StatusCode::PAYLOAD_TOO_LARGE
    );
    let _: GatewayErrorResponse = oversized_search.json().await.expect("gateway error json");

    // Legacy /internal/shutdown is gone (404).
    let legacy = client
        .post(format!("{base}/internal/shutdown"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("legacy shutdown");
    assert_eq!(legacy.status(), reqwest::StatusCode::NOT_FOUND);

    handle.shutdown().await;
}

#[tokio::test]
async fn probe_client_never_resubmits_or_exposes_private_replies() {
    use agent_host::{ProbeConsent, RoleBindingSpec};
    use agent_service::DaemonInfo;

    let binding: RoleBindingSpec =
        serde_json::from_value(json!({"model":"runpod/deployment/team/reviewer","effort":"low"}))
            .expect("binding");
    for (status, body) in [
        ("307 Temporary Redirect", "private-body"),
        ("429 Too Many Requests", "private-body"),
        ("503 Service Unavailable", "private-body"),
        ("200 OK", "private-body"),
        ("200 OK", "oversized"),
        ("", ""),
    ] {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&sent);
        let server = MockHttp::start(move |mut stream| {
            let Some(raw) = read_req(&mut stream) else {
                return;
            };
            captured.lock().expect("requests").push(raw);
            if !status.is_empty() {
                let body = if body == "oversized" {
                    "x".repeat(128 * 1024 + 1)
                } else {
                    body.to_owned()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nLocation: /private-path\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let daemon = DaemonInfo {
            process_start_time: DaemonInfo::current_start_time(),
            port: server.addr.port(),
            token: "private-token".into(),
            pid: 1,
            version: String::new(),
            build_id: String::new(),
            started_at: String::new(),
        };
        let err = agent_mcp::probe_tools(&daemon, &binding, ProbeConsent::AllowCharge)
            .await
            .expect_err("no tool check result");
        assert!(!format!("{err:?}").contains("private-"));
        if body == "oversized" {
            assert!(err.message.contains("128 KiB"), "{err}");
        }
        server.stop();
        let requests = sent.lock().expect("requests");
        assert_eq!(requests.len(), 1, "{status}");
        let request = &requests[0];
        assert!(request.starts_with("POST /runvil/v1/probe-tools "));
        assert_eq!(
            header_value(request, "authorization"),
            Some("Bearer private-token")
        );
        let (_, body) = request.split_once("\r\n\r\n").expect("body");
        assert_eq!(
            serde_json::from_str::<Value>(body).expect("payload"),
            json!({
                "model": "runpod/deployment/team/reviewer", "effort":"low", "allow_charge":true
            })
        );
    }
}

async fn probe_server(mock: &MockHttp, home: &TempDir) -> agent_mcp::ServerHandle {
    let dir = home.path().join("creds");
    CredentialStore::open_vault_only(dir.clone())
        .upsert_custom_endpoint(
            "lab",
            "Lab",
            &format!("http://{}/v1", mock.addr),
            Dialect::OpenAi,
            Some("fixture-key"),
        )
        .expect("fixture endpoint");
    start_server(ServeOptions {
        port: 0,
        credentials_dir: Some(dir),
        publish_daemon_file: false,
        ..Default::default()
    })
    .await
    .expect("daemon")
}

#[tokio::test]
async fn probe_tools_distinguishes_local_refusals_from_provider_rejections() {
    if !isolated("probe_tools_distinguishes_local_refusals_from_provider_rejections") {
        return;
    }
    let hits = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::clone(&hits);
    let mock = MockHttp::start(move |mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
        assert!(raw.starts_with("POST /v1/chat/completions "));
        let status = if attempt == 0 {
            "403 Forbidden"
        } else {
            "404 Not Found"
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    });
    let home = TempDir::new().expect("home");
    let handle = probe_server(&mock, &home).await;
    let client = loopback_client();
    let request = |model: &str| {
        client
            .post(format!("{}{PROBE}", handle.base_url()))
            .bearer_auth(handle.daemon_token())
            .json(&json!({"model":model,"allow_charge":true}))
    };

    for (header, value) in [
        ("host", "other.example.com"),
        ("origin", "https://other.example.com"),
    ] {
        let response = request("lab/reviewer")
            .header(header, value)
            .send()
            .await
            .expect("loopback check");
        assert_eq!(response.status(), 403, "{header}");
        assert!(response.bytes().await.expect("body").is_empty(), "{header}");
    }
    let unknown = request("missing/reviewer").send().await.expect("endpoint");
    assert_eq!(unknown.status(), 400);
    let local: GatewayErrorResponse = unknown.json().await.expect("configuration error");
    assert_eq!(local.error.code, ErrorCode::InvalidValue);
    assert_eq!(local.error.facts[&ErrorFact::Reason], "provider_config");
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let forbidden = request("lab/reviewer").send().await.expect("provider 403");
    assert_eq!(forbidden.status(), 403);
    let denied: GatewayErrorResponse = forbidden.json().await.expect("credential error");
    assert_eq!(denied.error.code, ErrorCode::Unavailable);
    assert_eq!(
        denied.error.facts[&ErrorFact::Reason],
        "provider_rejected_key"
    );
    assert_eq!(denied.error.facts[&ErrorFact::HttpStatus], 403);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let missing = request("lab/absent").send().await.expect("provider 404");
    assert_eq!(missing.status(), 400);
    let rejected: GatewayErrorResponse = missing.json().await.expect("provider error");
    assert_eq!(rejected.error.code, ErrorCode::Rejected);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    handle.shutdown().await;
    mock.stop();
}

#[tokio::test]
async fn probe_tools_checks_thinking_locally_even_after_discovery() {
    if !isolated("probe_tools_checks_thinking_locally_even_after_discovery") {
        return;
    }
    let hits = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::clone(&hits);
    let mock = MockHttp::start(move |mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        attempts.fetch_add(1, Ordering::SeqCst);
        if raw.starts_with("GET /v1/models ") {
            let body = r#"{"data":[{"id":"reviewer","thinking":"switchable"}]}"#;
            let _ = stream.write_all(&http_ok("application/json", body));
        }
    });
    let home = TempDir::new().expect("home");
    let handle = probe_server(&mock, &home).await;
    let client = loopback_client();
    let base = handle.base_url();
    let listing = client
        .get(format!("{base}{ROUTE_MODELS}?provider=lab&discover=true"))
        .bearer_auth(handle.daemon_token())
        .send()
        .await
        .expect("discover models");
    assert_eq!(listing.status(), 200);
    let models: Value = listing.json().await.expect("models");
    let entry = &models["data"][0];
    assert_eq!(entry["id"], "lab/reviewer");
    assert_eq!(entry["runvil"]["thinking"], "switchable");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let response = client
        .post(format!("{base}{PROBE}"))
        .bearer_auth(handle.daemon_token())
        .json(&json!({"model":entry["id"],"thinking":false,"allow_charge":true}))
        .send()
        .await
        .expect("check thinking off");
    assert_eq!(response.status(), 400);
    let refusal: GatewayErrorResponse = response.json().await.expect("settings error");
    assert_eq!(
        refusal.error.facts[&ErrorFact::Reason],
        "unknown_capability"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1, "only the discovery GET");
    handle.shutdown().await;
    mock.stop();
}

#[tokio::test]
async fn probe_tools_rejects_ambiguous_consent_and_invalid_settings_before_dispatch() {
    if !isolated("probe_tools_rejects_ambiguous_consent_and_invalid_settings_before_dispatch") {
        return;
    }
    let hits = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::clone(&hits);
    let mock = MockHttp::start(move |mut stream| {
        if read_req(&mut stream).is_some() {
            attempts.fetch_add(1, Ordering::SeqCst);
            let reply = json!({"choices":[{"index":0, "delta":{"tool_calls":[{
                "index":0,"id":"c1","type":"function","function":{"name":"ping","arguments":"{}"}
            }]}, "finish_reason":"tool_calls"}]});
            let _ = stream.write_all(&http_ok(
                "text/event-stream",
                &format!("data: {reply}\n\ndata: [DONE]\n\n"),
            ));
        }
    });
    let home = TempDir::new().expect("home");
    let handle = probe_server(&mock, &home).await;
    let client = loopback_client();
    let url = format!("{}{PROBE}", handle.base_url());
    let submit = |body: &str| {
        client
            .post(&url)
            .bearer_auth(handle.daemon_token())
            .header("content-type", "application/json")
            .body(body.to_owned())
            .send()
    };
    let valid = r#"{"model":"lab/reviewer","allow_charge":true}"#;
    let unauthorized = client
        .post(&url)
        .bearer_auth("invalid")
        .body(valid)
        .send()
        .await
        .expect("unauthorized");
    assert_eq!(unauthorized.status(), 401);
    for body in [
        "not JSON",
        "[]",
        r#"{"allow_charge":true}"#,
        r#"{"model":"lab/reviewer"}"#,
        r#"{"model":["lab/reviewer"],"allow_charge":true}"#,
        r#"{"model":"lab/reviewer","allow_charge":false}"#,
        r#"{"model":"lab/reviewer","allow_charge":1}"#,
        r#"{"model":"lab/reviewer","allow_charge":"true"}"#,
        r#"{"model":"lab/reviewer","allow_charge":false,"allow_charge":true}"#,
        r#"{"model":"lab/reviewer","allow_charge":true,"allow_\u0063harge":true}"#,
        r#"{"model":"lab/other","model":"lab/reviewer","allow_charge":true}"#,
        r#"{"model":"lab/reviewer","max_tokens":4,"max_tokens":8,"allow_charge":true}"#,
        r#"{"model":"lab/reviewer","max_tokens":null,"allow_charge":true}"#,
        r#"{"model":"lab/reviewer","max_tokens":0,"allow_charge":true}"#,
        r#"{"model":"lab/reviewer","thinking":false,"thinking_budget":1,"allow_charge":true}"#,
        r#"{"model":"lab/reviewer","allow_charge":true,"private-marker":1}"#,
        r#"{"model":"lab/reviewer","allow_charge":true,"offline":true}"#,
    ] {
        let res = submit(body).await.expect("invalid payload");
        assert_eq!(res.status(), 400, "{body}");
        assert!(!res.text().await.expect("error").contains("private-marker"));
    }
    assert_eq!(
        submit(&"x".repeat(65_537))
            .await
            .expect("oversize")
            .status(),
        413
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    for cached in [false, true] {
        let report: Value = submit(valid)
            .await
            .expect("submit")
            .json()
            .await
            .expect("report");
        assert_eq!(report["outcome"], "supported", "{report}");
        assert_eq!(report["cached"], cached);
        assert_eq!(
            submit(r#"{"model":"lab/reviewer"}"#)
                .await
                .expect("missing consent")
                .status(),
            400
        );
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    handle.shutdown().await;
    mock.stop();
}

#[tokio::test]
async fn disconnected_probe_blocks_idle_shutdown_and_explicit_stop_releases_waiters() {
    use std::io::Read as _;
    use tokio::time::timeout;

    if !isolated("disconnected_probe_blocks_idle_shutdown_and_explicit_stop_releases_waiters") {
        return;
    }
    let (started, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let (stopped, mut closed) = tokio::sync::mpsc::unbounded_channel();
    let mock = MockHttp::start(move |mut stream| {
        if read_req(&mut stream).is_none() {
            return;
        }
        // Release the pacer's first-headers gate but hold both bodies open.
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .expect("response headers");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
        let _ = started.send(());
        // An explicit stop should close the provider socket before HTTP drain.
        match stream.read(&mut [0]) {
            Ok(0) => (),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => (),
            _ => return,
        }
        let _ = stopped.send(());
    });
    let home = TempDir::new().expect("home");
    let handle = probe_server(&mock, &home).await;
    let client = loopback_client();
    let base = handle.base_url();
    let submit = |model: &str| {
        tokio::spawn(
            client
                .post(format!("{base}{PROBE}"))
                .bearer_auth(handle.daemon_token())
                .json(&json!({"model":model,"allow_charge":true}))
                .send(),
        )
    };
    let deadline = Duration::from_secs(5);
    let disconnected = submit("lab/first");
    timeout(deadline, entered.recv())
        .await
        .expect("first request")
        .expect("started");
    let health = || client.get(format!("{base}/health")).send();
    let before: Value = health().await.expect("health").json().await.expect("body");
    assert_eq!(before["active_jobs"], 1);
    disconnected.abort();
    assert!(
        disconnected
            .await
            .expect_err("dropped caller")
            .is_cancelled()
    );
    let conflict = client
        .post(format!("{base}{ROUTE_SHUTDOWN}"))
        .bearer_auth(handle.daemon_token())
        .header("x-runvil-if-idle", "1")
        .send()
        .await
        .expect("shutdown");
    assert_eq!(conflict.status(), 409);
    let waiting = submit("lab/second");
    timeout(deadline, entered.recv())
        .await
        .expect("second request")
        .expect("started");
    let after: Value = health().await.expect("health").json().await.expect("body");
    assert_eq!(after["active_jobs"], 2);
    timeout(deadline, handle.shutdown())
        .await
        .expect("daemon shutdown");
    let response = waiting.await.expect("waiter").expect("shutdown reply");
    assert!(!response.status().is_success());
    for _ in 0..2 {
        timeout(deadline, closed.recv())
            .await
            .expect("cancelled upstream")
            .expect("closed");
    }
    mock.stop();
}

#[tokio::test]
async fn concurrent_mcp_and_gateway_infer_share_port_and_broker_pool_pacer() {
    if !isolated("concurrent_mcp_and_gateway_infer_share_port_and_broker_pool_pacer") {
        return;
    }

    let first_429_at = Arc::new(Mutex::new(None::<Instant>));
    let ok_arrivals = Arc::new(Mutex::new(Vec::<(Instant, String)>::new()));
    let hit_count = Arc::new(AtomicUsize::new(0));
    let first_429_srv = Arc::clone(&first_429_at);
    let ok_srv = Arc::clone(&ok_arrivals);
    let count_srv = Arc::clone(&hit_count);

    let llm_mock = MockHttp::start(move |mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        let body = raw.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        let parsed: Value = serde_json::from_str(body).expect("chat json");
        let prompt = parsed["messages"][0]["content"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let n = count_srv.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            *first_429_srv.lock().expect("429 ts") = Some(Instant::now());
            let body = r#"{"error":{"message":"rate limited"}}"#;
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            return;
        }
        ok_srv.lock().expect("ok ts").push((Instant::now(), prompt));
        let sse = openai_sse_body(&["SHARED_OK"], 8, 2);
        let _ = stream.write_all(&http_ok("text/event-stream", &sse));
    });

    let temp = TempDir::new().expect("tempdir");
    let creds_dir = temp.path().join("creds");
    let store = CredentialStore::open_vault_only(creds_dir.clone());
    store
        .upsert_custom_endpoint(
            "mock-ep",
            "Mock Ep",
            &format!("http://{}/custom/v1", llm_mock.addr),
            Dialect::OpenAi,
            Some("sk-shared-pool-key"),
        )
        .expect("endpoint");
    store
        .set_default_model(Some("mock-ep/pro"))
        .expect("default");

    let prompt_file = temp.path().join("shared.md");
    std::fs::write(
        &prompt_file,
        "---\nname: shared\ndescription: Shared pool\nrunvil: 0\n---\n\n\
         ## Ask\n\n```lua\nreturn models.infer(models.get('default'), 'from-mcp')\n```\n",
    )
    .expect("write prompt");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;
    let broker = GatewayBroker::new(
        GatewayConfig::from_url(&handle.base_url())
            .expect("url")
            .with_token(SecretString::new(handle.daemon_token()).expect("token")),
    )
    .expect("gateway broker");

    let mcp_fut = call_tool(
        &client,
        &handle,
        &sid,
        10,
        "runvil_run",
        json!({ "prompt": prompt_file, "wait_seconds": 30 }),
    );
    let model_id = ModelId::new("mock-ep", "pro").expect("model id");
    let gateway_fut = broker.infer(
        InferenceRequest::prompt(model_id, "from-gateway"),
        Some(Arc::new(|_| {})),
    );

    let (mcp_reply, gateway_reply) = tokio::join!(mcp_fut, gateway_fut);
    assert_eq!(
        mcp_reply["result"]["structuredContent"]["output"], "SHARED_OK",
        "{mcp_reply}"
    );
    assert_eq!(
        gateway_reply.expect("gateway infer").visible_text(),
        "SHARED_OK"
    );

    handle.shutdown().await;
    llm_mock.stop();

    let t0 = first_429_at
        .lock()
        .expect("429 ts")
        .expect("first request hit 429");
    let arrivals = ok_arrivals.lock().expect("ok arrivals");
    assert_eq!(
        arrivals.len(),
        2,
        "expected both MCP and gateway calls to succeed"
    );
    for (at, prompt) in arrivals.iter() {
        let elapsed = at.saturating_duration_since(t0);
        assert!(
            elapsed >= Duration::from_millis(800),
            "expected shared BrokerPool Retry-After cooldown (>=800ms) for `{prompt}`, got {elapsed:?}"
        );
    }
}

#[tokio::test]
async fn concurrent_gateway_search_shares_brave_rps_pacer_and_reloads_credentials() {
    const KEY_1: &str = "BSA-gateway-search-111";
    const KEY_2: &str = "BSA-gateway-search-222";

    if !isolated("concurrent_gateway_search_shares_brave_rps_pacer_and_reloads_credentials") {
        return;
    }

    let arrivals = Arc::new(Mutex::new(Vec::<(Instant, String)>::new()));
    let arrivals_srv = Arc::clone(&arrivals);
    let brave_mock = MockHttp::start(move |mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        let token = header_value(&raw, "x-subscription-token")
            .unwrap_or("")
            .to_owned();
        arrivals_srv
            .lock()
            .expect("arrivals")
            .push((Instant::now(), token));
        let body = r#"{"web":{"results":[{"title":"Runvil Search","url":"https://example.com/search","description":"Cleaned snippet"}]}}"#;
        let _ = stream.write_all(&http_ok("application/json", body));
    });

    let temp = TempDir::new().expect("tempdir");
    let creds_dir = temp.path().join("creds");
    let store = CredentialStore::open_vault_only(creds_dir.clone());
    store.set("brave", KEY_1).expect("brave key");
    store
        .set_base_url("brave", Some(&format!("http://{}", brave_mock.addr)))
        .expect("brave url");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        search_rps: Some(5.0),
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    let client = loopback_client();
    let url = format!("{}{ROUTE_SEARCH}", handle.base_url());
    let token = handle.daemon_token().to_owned();

    let mut set = tokio::task::JoinSet::new();
    for idx in 0..5 {
        let c = client.clone();
        let u = url.clone();
        let t = token.clone();
        set.spawn(async move {
            let mut req = SearchRequest::new(format!("runvil query {idx}"));
            req.count = Some(1);
            let resp = c
                .post(&u)
                .bearer_auth(&t)
                .json(&req)
                .send()
                .await
                .expect("send search");
            assert_eq!(resp.status(), reqwest::StatusCode::OK);
            resp.json::<SearchResults>().await.expect("search results")
        });
    }

    while let Some(res) = set.join_next().await {
        let results = res.expect("join");
        assert_eq!(results.results.len(), 1);
        assert_eq!(results.results[0].title, "Runvil Search");
    }

    // Rotate Brave key in credentials_dir without restarting runvil serve.
    store.set("brave", KEY_2).expect("rotate brave key");
    let after_resp = client
        .post(&url)
        .bearer_auth(&token)
        .json(&SearchRequest::new("after reload"))
        .send()
        .await
        .expect("search after reload");
    assert_eq!(after_resp.status(), reqwest::StatusCode::OK);
    let after_results: SearchResults = after_resp.json().await.expect("results");
    assert_eq!(after_results.results.len(), 1);

    handle.shutdown().await;
    brave_mock.stop();

    let log = arrivals.lock().expect("arrivals");
    assert_eq!(log.len(), 6);
    for (_, key) in &log[..5] {
        assert_eq!(key, KEY_1);
    }
    assert_eq!(log[5].1, KEY_2);

    let span = log[4].0.saturating_duration_since(log[0].0);
    assert!(
        span >= Duration::from_millis(700),
        "expected shared 5 RPS Brave spacing (>=700ms across 5 calls), got {span:?}"
    );
}

#[tokio::test]
async fn shutdown_enforces_if_idle_during_active_gateway_stream_cancels_on_drop_and_drains() {
    if !isolated(
        "shutdown_enforces_if_idle_during_active_gateway_stream_cancels_on_drop_and_drains",
    ) {
        return;
    }

    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_srv = Arc::clone(&entered);
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);

    let llm_mock = MockHttp::start(move |mut stream| {
        if read_req(&mut stream).is_none() {
            return;
        }
        entered_srv.notify_one();
        // Hold the upstream response open until released or timed out.
        let _ = release_rx
            .lock()
            .expect("release lock")
            .recv_timeout(Duration::from_secs(10));
        let sse = openai_sse_body(&["LATE"], 2, 1);
        let _ = stream.write_all(&http_ok("text/event-stream", &sse));
    });

    let temp = TempDir::new().expect("tempdir");
    let creds_dir = temp.path().join("creds");
    let store = CredentialStore::open_vault_only(creds_dir.clone());
    store
        .upsert_custom_endpoint(
            "mock-ep",
            "Mock Ep",
            &format!("http://{}/custom/v1", llm_mock.addr),
            Dialect::OpenAi,
            Some("sk-stream-cancel"),
        )
        .expect("endpoint");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    let client = loopback_client();
    let base = handle.base_url();
    let token = handle.daemon_token().to_owned();

    // Start a streaming /runvil/v1/infer request that blocks on the mock upstream.
    let stream_resp = client
        .post(format!("{base}{ROUTE_INFER}"))
        .bearer_auth(&token)
        .json(&json!({
            "model": {"server": "mock-ep", "name": "slow"},
            "messages": [{"role": "user", "blocks": [{"type": "text", "text": "hold"}]}],
            "stream": true
        }))
        .send()
        .await
        .expect("open SSE stream");
    assert_eq!(stream_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        stream_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("upstream entered");

    // /health must report active_jobs == 1 while the SSE stream is in flight.
    let health: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health")
        .json()
        .await
        .expect("health json");
    assert_eq!(health["active_jobs"], 1, "{health}");

    // POST /runvil/v1/shutdown with X-Runvil-If-Idle must reject with 409 Conflict!
    let conflict = client
        .post(format!("{base}{ROUTE_SHUTDOWN}"))
        .bearer_auth(&token)
        .header("x-runvil-if-idle", "1")
        .send()
        .await
        .expect("if-idle shutdown while busy");
    assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);

    // Dropping the SSE client response must abort the in-flight inference task
    // and release the active_gateway_calls guard even before the mock unblocks!
    drop(stream_resp);

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let health: Value = client
                .get(format!("{base}/health"))
                .send()
                .await
                .expect("health poll")
                .json()
                .await
                .expect("health json");
            if health["active_jobs"] == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("active_jobs must return to 0 after client drop");

    // Now idle: POST /runvil/v1/shutdown with X-Runvil-If-Idle succeeds and drains cleanly.
    let ok = client
        .post(format!("{base}{ROUTE_SHUTDOWN}"))
        .bearer_auth(&token)
        .header("x-runvil-if-idle", "1")
        .send()
        .await
        .expect("if-idle shutdown when idle");
    assert_eq!(ok.status(), reqwest::StatusCode::OK);
    let body: Value = ok.json().await.expect("shutdown json");
    assert_eq!(body["status"], "shutting_down");

    tokio::time::timeout(Duration::from_secs(5), handle.wait())
        .await
        .expect("daemon drained cleanly");

    let _ = release_tx.send(());
    llm_mock.stop();
}

#[tokio::test]
async fn gateway_search_honors_runvil_search_rps_env_when_cli_flag_is_unset() {
    if !isolated_with_env(
        "gateway_search_honors_runvil_search_rps_env_when_cli_flag_is_unset",
        &[("RUNVIL_SEARCH_RPS", "5")],
    ) {
        return;
    }

    let arrivals = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let arrivals_srv = Arc::clone(&arrivals);
    let brave_mock = MockHttp::start(move |mut stream| {
        if read_req(&mut stream).is_none() {
            return;
        }
        arrivals_srv.lock().expect("arrivals").push(Instant::now());
        let body = r#"{"web":{"results":[{"title":"Env RPS","url":"https://example.com","description":"ok"}]}}"#;
        let _ = stream.write_all(&http_ok("application/json", body));
    });

    let temp = TempDir::new().expect("tempdir");
    let creds_dir = temp.path().join("creds");
    let store = CredentialStore::open_vault_only(creds_dir.clone());
    store.set("brave", "BSA-env-rps-key").expect("brave key");
    store
        .set_base_url("brave", Some(&format!("http://{}", brave_mock.addr)))
        .expect("brave url");

    // Note: search_rps is None here so the daemon must fall back to RUNVIL_SEARCH_RPS=5.
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        search_rps: None,
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    let client = loopback_client();
    let url = format!("{}{ROUTE_SEARCH}", handle.base_url());
    let token = handle.daemon_token().to_owned();

    let mut set = tokio::task::JoinSet::new();
    for idx in 0..5 {
        let c = client.clone();
        let u = url.clone();
        let t = token.clone();
        set.spawn(async move {
            let mut req = SearchRequest::new(format!("env rps {idx}"));
            req.count = Some(1);
            let resp = c
                .post(&u)
                .bearer_auth(&t)
                .json(&req)
                .send()
                .await
                .expect("send search");
            assert_eq!(resp.status(), reqwest::StatusCode::OK);
            resp.json::<SearchResults>().await.expect("search results")
        });
    }
    while let Some(res) = set.join_next().await {
        assert_eq!(res.expect("join").results.len(), 1);
    }

    handle.shutdown().await;
    brave_mock.stop();

    let log = arrivals.lock().expect("arrivals");
    assert_eq!(log.len(), 5);
    let span = log[4].saturating_duration_since(log[0]);
    assert!(
        span >= Duration::from_millis(700),
        "expected RUNVIL_SEARCH_RPS=5 spacing (>=700ms across 5 calls), got {span:?}"
    );
}

#[tokio::test]
async fn models_discovery_counts_as_active_work_for_health_and_if_idle_shutdown() {
    if !isolated("models_discovery_counts_as_active_work_for_health_and_if_idle_shutdown") {
        return;
    }

    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_srv = Arc::clone(&entered);
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);

    let llm_mock = MockHttp::start(move |mut stream| {
        if read_req(&mut stream).is_none() {
            return;
        }
        entered_srv.notify_one();
        let _ = release_rx
            .lock()
            .expect("release lock")
            .recv_timeout(Duration::from_secs(10));
        let body = r#"{"data":[{"id":"slow-model"}]}"#;
        let _ = stream.write_all(&http_ok("application/json", body));
    });

    let temp = TempDir::new().expect("tempdir");
    let creds_dir = temp.path().join("creds");
    let store = CredentialStore::open_vault_only(creds_dir.clone());
    store
        .upsert_custom_endpoint(
            "mock-ep",
            "Mock Ep",
            &format!("http://{}/custom/v1", llm_mock.addr),
            Dialect::OpenAi,
            Some("sk-models-guard"),
        )
        .expect("endpoint");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    let client = loopback_client();
    let base = handle.base_url();
    let token = handle.daemon_token().to_owned();

    let models_client = client.clone();
    let models_url = format!("{base}{ROUTE_MODELS}?discover=true");
    let models_token = token.clone();
    let models_task = tokio::spawn(async move {
        models_client
            .get(&models_url)
            .bearer_auth(&models_token)
            .send()
            .await
            .expect("models request")
    });

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("mock /models entered");

    let health: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health")
        .json()
        .await
        .expect("health json");
    assert_eq!(health["active_jobs"], 1, "{health}");

    let conflict = client
        .post(format!("{base}{ROUTE_SHUTDOWN}"))
        .bearer_auth(&token)
        .header("x-runvil-if-idle", "1")
        .send()
        .await
        .expect("if-idle shutdown during models discovery");
    assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);

    let _ = release_tx.send(());
    let models_resp = models_task.await.expect("models task join");
    assert_eq!(models_resp.status(), reqwest::StatusCode::OK);

    let health_after: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health after")
        .json()
        .await
        .expect("health after json");
    assert_eq!(health_after["active_jobs"], 0, "{health_after}");

    let ok = client
        .post(format!("{base}{ROUTE_SHUTDOWN}"))
        .bearer_auth(&token)
        .header("x-runvil-if-idle", "1")
        .send()
        .await
        .expect("if-idle shutdown after models discovery");
    assert_eq!(ok.status(), reqwest::StatusCode::OK);

    tokio::time::timeout(Duration::from_secs(5), handle.wait())
        .await
        .expect("daemon drained cleanly");
    llm_mock.stop();
}

#[tokio::test]
async fn gateway_serves_100_models_with_zero_or_default_roles_and_routes_daemon_only_endpoint() {
    if !isolated(
        "gateway_serves_100_models_with_zero_or_default_roles_and_routes_daemon_only_endpoint",
    ) {
        return;
    }

    let models_json = serde_json::json!({
        "object": "list",
        "data": (0..100).map(|i| json!({"id": format!("model-{i:03}")})).collect::<Vec<_>>()
    })
    .to_string();

    let llm_mock = MockHttp::start(move |mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        let first_line = raw.lines().next().unwrap_or("");
        if first_line.contains("/models") {
            let _ = stream.write_all(&http_ok("application/json", &models_json));
            return;
        }
        let body = raw.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        let parsed: Value = serde_json::from_slice(body.as_bytes()).unwrap_or(Value::Null);
        let model = parsed["model"].as_str().unwrap_or("unknown");
        if parsed["stream"].as_bool().unwrap_or(false) {
            let chunk = json!({
                "id": "chatcmpl-gw-100",
                "object": "chat.completion.chunk",
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant", "content": format!("gw:{model}")},
                    "finish_reason": "stop"
                }]
            })
            .to_string();
            let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            let _ = stream.write_all(&http_ok("text/event-stream", &sse));
        } else {
            let reply = json!({
                "id": "chatcmpl-gw-100",
                "object": "chat.completion",
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": format!("gw:{model}")},
                    "finish_reason": "stop"
                }]
            })
            .to_string();
            let _ = stream.write_all(&http_ok("application/json", &reply));
        }
    });

    let temp = TempDir::new().expect("tempdir");
    let creds_dir = temp.path().join("creds");
    let store = CredentialStore::open_vault_only(creds_dir.clone());
    // Register a custom endpoint that exists ONLY in the daemon's credential store.
    store
        .upsert_custom_endpoint(
            "mock-hundred",
            "Mock Hundred",
            &format!("http://{}/v1", llm_mock.addr),
            Dialect::OpenAi,
            Some("sk-hundred-secret"),
        )
        .expect("custom endpoint");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    let base_url = handle.base_url();
    let token = SecretString::new(handle.daemon_token()).expect("token");

    // 1. GatewayBroker::connect with ZERO roles bound still exposes all 100 discovered models.
    let broker = GatewayBroker::connect(
        GatewayConfig::from_url(&base_url)
            .expect("url")
            .with_token(token.clone()),
    )
    .await
    .expect("connect");
    assert_eq!(broker.catalog().models().len(), 100);
    assert!(broker.model_selection().selected_model.is_none());
    assert!(broker.model_selection().roles.is_empty());

    let pick_id = ModelId::new("mock-hundred", "model-077").expect("model id");
    let reply = broker
        .infer(InferenceRequest::prompt(pick_id, "hello"), None)
        .await
        .expect("gateway infer on catalog handle");
    assert_eq!(reply.visible_text(), "gw:model-077");

    // 2. Gateway-routed agent-host runs (with local no_keyring so `mock-hundred` lives ONLY on daemon):
    let gw_url = base_url.clone();
    let gw_token = token.clone();
    let runtime = agent_host::SharedRuntime::new()
        .with_run_credentials(true, None)
        .with_gateway_connector(move || {
            let url = gw_url.clone();
            let tok = gw_token.clone();
            Box::pin(async move { Ok(GatewayConfig::from_url(&url)?.with_token(tok)) })
        });

    let catalog_slugs: Vec<String> = (0..100)
        .map(|i| format!("mock-hundred/model-{i:03}"))
        .collect();

    for count in [0, 1, 100] {
        let mut request = agent_host::RunRequest::source(
            "---\nname: panel\ndescription: Gateway choices\nrunvil: 0\nmodels:\n  clerks: {multiple: true, min: 0}\n---\n\n\
             ## Run\n\n```lua\nlocal panel = models.get_all('clerks')\n\
             for i, c in ipairs(panel) do assert(c.model_id == string.format('model-%03d', 100-i)) end\n\
             if #panel == 0 then return 'empty' end\nreturn #panel .. ':' .. models.infer(panel[#panel], 'ping')\n```\n",
        );
        request.plugins.no_default = true;
        let members = catalog_slugs
            .iter()
            .rev()
            .take(count)
            .cloned()
            .map(Into::into)
            .collect();
        request
            .model
            .role_models
            .insert("clerks".into(), agent_host::RoleAssignment::List(members));
        let agent_host::RunOutcome::Completed { output, .. } =
            runtime.execute(request).await.unwrap()
        else {
            panic!("expected gateway panel completion");
        };
        let expected = if count == 0 {
            "empty".to_owned()
        } else {
            format!("{count}:gw:model-{:03}", 100 - count)
        };
        assert_eq!(output, Some(expected));
    }

    let explicit_prompt = temp.path().join("explicit.md");
    std::fs::write(
        &explicit_prompt,
        "---\nname: explicit\ndescription: Gateway 100\nrunvil: 0\n---\n\n## Run\n\n```lua\nlocal all = models.available()\nassert(#all == 100, 'expected 100, got ' .. #all)\nreturn models.infer(all[42], 'ping')\n```\n",
    )
    .expect("write explicit");
    let implicit_prompt = temp.path().join("implicit.md");
    std::fs::write(
        &implicit_prompt,
        "---\nname: implicit\ndescription: Gateway implicit\nrunvil: 0\n---\n\n## Run\n\n```lua\nlocal all = models.available()\nassert(#all == 100)\nreturn models.infer('ping')\n```\n",
    )
    .expect("write implicit");

    // 2a. Zero roles bound + 100 catalog models on daemon-only custom endpoint: explicit handle works.
    let mut zero_req = agent_host::RunRequest::file(&explicit_prompt);
    zero_req.plugins.no_default = true;
    zero_req.model.catalog_models = catalog_slugs.clone();
    let agent_host::RunOutcome::Completed { output, .. } =
        runtime.execute(zero_req).await.expect("zero-role explicit")
    else {
        panic!("expected gateway completion");
    };
    assert_eq!(output.as_deref(), Some("gw:model-041"));

    // 2b. Zero roles bound + 100 catalog models: implicit `models.infer` fails cleanly at call site.
    let mut zero_implicit = agent_host::RunRequest::file(&implicit_prompt);
    zero_implicit.plugins.no_default = true;
    zero_implicit.model.catalog_models = catalog_slugs.clone();
    let err = runtime
        .execute(zero_implicit)
        .await
        .expect_err("implicit infer without default must fail");
    assert!(
        matches!(err.kind(), agent_host::HostError::Runtime { error, .. } if error.code == runvil_types::ErrorCode::ModelRequired),
        "{err:?}"
    );

    // 2c. Only `default` bound on daemon-only custom endpoint + 100 catalog models: succeeds.
    store
        .set_default_model(Some("mock-hundred/model-005"))
        .expect("set default model");
    let mut default_req = agent_host::RunRequest::file(&implicit_prompt);
    default_req.plugins.no_default = true;
    default_req.model.catalog_models = catalog_slugs;
    let agent_host::RunOutcome::Completed { output, .. } = runtime
        .execute(default_req)
        .await
        .expect("default-only gateway run")
    else {
        panic!("expected gateway completion with default");
    };
    assert_eq!(output.as_deref(), Some("gw:model-005"));

    handle.shutdown().await;
    llm_mock.stop();
}

#[tokio::test]
async fn declared_custom_jobs_writer_and_judge_route_over_gateway_v1_models() {
    let models_json = serde_json::json!({
        "object": "list",
        "data": [
            { "id": "writer-m", "object": "model" },
            { "id": "judge-m", "object": "model" }
        ]
    })
    .to_string();

    let llm_mock = MockHttp::start(move |mut stream| {
        let Some(raw) = read_req(&mut stream) else {
            return;
        };
        let first_line = raw.lines().next().unwrap_or("");
        if first_line.contains("/models") {
            let _ = stream.write_all(&http_ok("application/json", &models_json));
            return;
        }
        let body = raw.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        let parsed: Value = serde_json::from_slice(body.as_bytes()).unwrap_or(Value::Null);
        let model = parsed["model"].as_str().unwrap_or("unknown");
        let reply_text = format!("served:{model}");
        if parsed["stream"].as_bool() == Some(true) {
            let sse = openai_sse_body(&[&reply_text], 4, 2);
            let _ = stream.write_all(&http_ok("text/event-stream", &sse));
        } else {
            let reply = json!({
                "id": "chatcmpl-jobs",
                "object": "chat.completion",
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": reply_text},
                    "finish_reason": "stop"
                }]
            })
            .to_string();
            let _ = stream.write_all(&http_ok("application/json", &reply));
        }
    });

    let temp = TempDir::new().expect("tempdir");
    let creds_dir = temp.path().join("creds");
    let store = CredentialStore::open_vault_only(creds_dir.clone());
    store
        .upsert_custom_endpoint(
            "mock-jobs",
            "Mock Jobs",
            &format!("http://{}/v1", llm_mock.addr),
            Dialect::OpenAi,
            Some("sk-custom-jobs"),
        )
        .expect("custom endpoint");
    store
        .set_default_model(Some("mock-jobs/writer-m"))
        .expect("default model");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start daemon");

    // 1. GET /v1/models advertises both models and the stored default binding.
    let client = loopback_client();
    let response = client
        .get(format!("{}/v1/models", handle.base_url()))
        .bearer_auth(handle.daemon_token())
        .send()
        .await
        .expect("GET /v1/models");
    assert_eq!(response.headers()["runvil-model-identity"], "selector-v1");
    let models_resp: Value = response.json().await.expect("models json");
    assert_eq!(
        models_resp["selection"]["role_models"]["default"],
        json!({"server": "mock-jobs", "name": "writer-m"})
    );

    // 2. Run a prompt declaring custom `writer` and `judge` roles over the gateway.
    let prompt_file = temp.path().join("review.md");
    std::fs::write(
        &prompt_file,
        "---\nname: review\ndescription: Writer and judge\nrunvil: 0\n\
         models:\n  writer: {}\n  judge: {}\n---\n\n\
         ## Run\n\n```lua\n\
         local draft = models.infer(models.get('writer'), 'draft')\n\
         local verdict = models.infer(models.get('judge'), 'grade')\n\
         return draft .. '|' .. verdict\n```\n",
    )
    .expect("write prompt");

    let base_url = handle.base_url();
    let token = SecretString::new(handle.daemon_token()).expect("token");
    let runtime = agent_host::SharedRuntime::new()
        .with_run_credentials(true, None)
        .with_gateway_connector(move || {
            let base_url = base_url.clone();
            let token = token.clone();
            Box::pin(async move { Ok(GatewayConfig::from_url(&base_url)?.with_token(token)) })
        });

    let mut req = agent_host::RunRequest::file(&prompt_file);
    req.plugins.no_default = true;
    req.model.role_models.insert(
        "writer".into(),
        runvil_types::RoleAssignment::Scalar("mock-jobs/writer-m".into()),
    );
    req.model.role_models.insert(
        "judge".into(),
        runvil_types::RoleAssignment::Scalar("mock-jobs/judge-m".into()),
    );
    let agent_host::RunOutcome::Completed { output, .. } =
        runtime.execute(req).await.expect("gateway run")
    else {
        panic!("expected gateway completion");
    };
    assert_eq!(output.as_deref(), Some("served:writer-m|served:judge-m"));

    handle.shutdown().await;
    llm_mock.stop();
}
