//! Exercise the Rust caller against one local provider, including lost waiters.

use std::num::NonZeroU32;
use std::time::Duration;

use runvil_host::keys::KeyStore;
use runvil_types::{ModelBindingOptions, SecretString, ThinkingSupport};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::{PluginOptions, Startup};

const CONSENT: ProbeConsent = ProbeConsent::AllowCharge;

fn model() -> RoleBindingSpec {
    RoleBindingSpec::model_only("lab/reviewer")
}

async fn runtime(listener: &TcpListener) -> SharedRuntime {
    let store = KeyStore::in_memory();
    store
        .upsert_custom_endpoint(
            "lab",
            "Probe",
            &format!("http://{}/private-route", listener.local_addr().unwrap()),
            Dialect::OpenAi,
            Some("fixture-secret"),
        )
        .unwrap();
    let options = ModelOptions {
        endpoints: store
            .resolver()
            .with_environment(|_| None)
            .resolve()
            .unwrap()
            .endpoints,
        ..ModelOptions::default()
    };
    SharedRuntime::new()
        .start(
            PluginOptions {
                no_default: true,
                ..PluginOptions::default()
            },
            options,
            Startup::Continuation,
        )
        .await
        .unwrap()
}

async fn receive(listener: &TcpListener) -> TcpStream {
    let (socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(n.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).await.unwrap();
    let request: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(request["model"], "reviewer");
    assert_eq!(request["tools"][0]["function"]["name"], "ping");
    reader.into_inner()
}

async fn reply(listener: &TcpListener, calls: bool) {
    let mut stream = receive(listener).await;
    let mut delta = json!({"content":"ping"});
    if calls {
        delta["tool_calls"] = json!([{
            "index":0, "id":"first", "type":"function",
            "function":{"name":"ping","arguments":"{}"}
        }]);
    }
    let reason = if calls { "tool_calls" } else { "stop" };
    let chunk = json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
    let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn concurrent_callers_share_one_attempt_and_only_definitive_results_survive() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<SharedRuntime>();
    send_sync::<ToolProbeReport>();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = runtime(&listener).await;
    let other = host.clone();
    let attempt = async {
        tokio::join!(
            host.probe_tools(model(), CONSENT),
            other.probe_tools(model(), CONSENT),
            reply(&listener, true)
        )
    };
    let (left, right, ()) = tokio::time::timeout(Duration::from_secs(5), attempt)
        .await
        .unwrap();
    let report = left.unwrap();
    assert_eq!(report, right.unwrap());
    assert!(!report.cached);
    assert_eq!(report.outcome, ToolProbeOutcome::Supported);
    assert_eq!(report.model, "lab/reviewer");
    assert!(!format!("{report:?}").contains("private-route"));
    assert!(!format!("{report:?}").contains("fixture-secret"));
    let cached = other.probe_tools(model(), CONSENT).await.unwrap();
    assert!(cached.cached);
    assert_eq!(cached.effective_settings, report.effective_settings);

    let restarted = runtime(&listener).await;
    for (calls, expected) in [
        (false, ToolProbeOutcome::Inconclusive),
        (true, ToolProbeOutcome::Supported),
    ] {
        let (result, ()) = tokio::join!(
            restarted.probe_tools(model(), CONSENT),
            reply(&listener, calls)
        );
        let report = result.unwrap();
        assert!(!report.cached);
        assert_eq!(report.outcome, expected);
    }
}

#[test]
fn probe_keys_distinguish_deployments_profiles_and_provider_apis() {
    let upstream = |dialect| {
        Model::with_endpoint(
            "runpod",
            dialect,
            "http://127.0.0.1:8080/v1",
            "reviewer",
            SecretString::new("fixture").unwrap(),
        )
        .unwrap()
    };
    let model = upstream(Dialect::OpenAi);
    let first = ModelId::new("runpod", "a/reviewer").unwrap();
    let second = ModelId::new("runpod", "b/reviewer").unwrap();
    let settings = InferenceOptions::default();
    let saved = Key::new(&model, &first, &settings);
    assert!(saved != Key::new(&model, &second, &settings));

    let renamed = model.model_info().clone().with_display_name("Review Lab");
    let renamed = model.clone().with_model_info(renamed).unwrap();
    assert!(saved == Key::new(&renamed, &first, &settings));
    let limited = model.clone().with_max_output(NonZeroU32::new(42).unwrap());
    assert!(saved != Key::new(&limited, &first, &settings));

    let responses = upstream(Dialect::OpenAiResponses)
        .with_model_info(model.model_info().clone())
        .unwrap();
    assert!(model.model_info().same_route(responses.model_info()));
    assert!(saved != Key::new(&responses, &first, &settings));
}

#[tokio::test]
async fn only_equivalent_effort_levels_share_the_same_provider_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model = Model::with_endpoint(
        "openai",
        Dialect::OpenAi,
        &format!("http://{}", listener.local_addr().unwrap()),
        "reviewer",
        SecretString::new("fixture").unwrap(),
    )
    .unwrap();
    let mut info = model
        .model_info()
        .clone()
        .with_effort_levels(vec!["low".into(), "high".into()]);
    info.thinking = Some(ThinkingSupport::Switchable);
    let model = model.with_model_info(info).unwrap();
    let cache = ProbeCache::default();
    let check = |effort: &str| {
        let profile = model.model_info();
        let settings = InferenceOptions::default()
            .with_effort(effort.to_owned())
            .resolve_for(profile, true)
            .unwrap();
        let key = Key::new(&model, profile.id(), &settings);
        cache.join_or_start(model.clone(), key, CONSENT).unwrap()
    };
    for (literal, relative) in [("low", "lowest"), ("high", "highest")] {
        let (mut result, cached) = check(literal);
        assert!(!cached);
        tokio::select! {
            () = reply(&listener, true) => {}
            sent = result.changed() => panic!("check ended before reply: {sent:?} {:?}", result.borrow()),
        }
        let outcome = result.wait_for(Option::is_some).await.unwrap();
        assert!(matches!(*outcome, Some(Ok(ToolProbeOutcome::Supported))));
        assert!(check(relative).1);
    }
}

#[tokio::test]
async fn a_disconnected_waiter_leaves_one_attempt_until_the_provider_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = runtime(&listener).await;
    let client = host.clone();
    let first = tokio::spawn(async move { client.probe_tools(model(), CONSENT).await });
    let socket = receive(&listener).await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    let second = host.probe_tools(model(), CONSENT);
    tokio::pin!(second);
    tokio::select! {
        biased;
        result = &mut second => panic!("the provider has not replied: {result:?}"),
        () = std::future::ready(()) => {}
    }
    assert_eq!(active_tool_probes(&host), 1);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(121)).await;
    let report = second.await.unwrap();
    tokio::time::resume();
    drop(socket);
    assert_eq!(report.outcome, ToolProbeOutcome::Inconclusive);
    assert!(!report.cached);
    let (next, ()) = tokio::join!(host.probe_tools(model(), CONSENT), reply(&listener, true));
    assert_eq!(next.unwrap().outcome, ToolProbeOutcome::Supported);
}

#[tokio::test]
async fn a_shared_rate_limit_is_an_error_and_fresh_consent_can_try_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = runtime(&listener).await;
    let reject = async {
        let mut stream = receive(&listener).await;
        stream
            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 14\r\n\r\nfixture-secret")
            .await
            .unwrap();
    };
    let (first, second, ()) = tokio::join!(
        host.probe_tools(model(), CONSENT),
        host.probe_tools(model(), CONSENT),
        reject
    );
    for result in [first, second] {
        let error = result.unwrap_err();
        assert_eq!(error.code, ErrorCode::RateLimited);
        assert!(!format!("{error:?}").contains("fixture-secret"));
    }
    let (next, ()) = tokio::join!(host.probe_tools(model(), CONSENT), reply(&listener, true));
    let report = next.unwrap();
    assert_eq!(report.outcome, ToolProbeOutcome::Supported);
    assert!(!report.cached);
}

#[tokio::test]
async fn offline_startup_and_invalid_settings_refuse_before_sending() {
    let offline = SharedRuntime::new()
        .start(
            PluginOptions {
                no_default: true,
                ..PluginOptions::default()
            },
            ModelOptions::default(),
            Startup::Offline,
        )
        .await
        .unwrap();
    assert!(offline.probe_tools(model(), CONSENT).await.is_err());
    assert!(
        gateway_probe_tools(&offline, model(), CONSENT)
            .await
            .is_err()
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = runtime(&listener).await;
    let invalid = RoleBindingSpec::new(
        "lab/reviewer",
        ModelBindingOptions::new().with_effort("high"),
    )
    .unwrap();
    assert!(host.probe_tools(invalid, CONSENT).await.is_err());
    shutdown_probes(&host).await;
    assert_eq!(
        host.probe_tools(model(), CONSENT).await.unwrap_err().code,
        ErrorCode::Canceled
    );
    assert_eq!(active_tool_probes(&host), 0);
}
