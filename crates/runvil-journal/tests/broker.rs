//! A configured broker routes ordinary and journaled Hosts to the same Gemini service.

#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, Method, Uri};
use runvil_harness::harness::{BrokerSource, FindTextPrompt, MemoryRecorder};
use runvil_harness::{Harness, Host, RunSetup};
use runvil_host::client::{BaseUrl, Broker, BrokerConfig, Endpoint, provider_by_name};
use runvil_journal::{Journal, Launch};
use runvil_types::{InferenceBroker, ModelDescriptor, ModelId, ModelRole, SecretString};
use serde_json::json;

const PRO: &str = "gemini-2.5-pro";
const FLASH: &str = "gemini-2.5-flash";
const KEY: &str = "test-gemini-key";
const PROMPT: &str = "---\nname: roles\ndescription: Select two models\nrunvil: 0\n---\n\n\
    ## Draft\n\n```lua\nvar.draft = models.infer('draft')\n```\n\n\
    ## Check\n\n```lua\nreturn var.draft .. ':' .. models.infer(models.get('fast'), 'check')\n```\n";

#[derive(Debug)]
struct Call {
    peer: SocketAddr,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
}

type Calls = Arc<Mutex<Vec<Call>>>;

// Record every path, including discovery, and echo the model the client actually addressed.
async fn reply(
    State(calls): State<Calls>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    _: Bytes,
) -> String {
    let model = uri
        .path()
        .strip_prefix("/v1beta/models/")
        .and_then(|action| action.strip_suffix(":streamGenerateContent"))
        .unwrap_or("unexpected");
    let event =
        json!({"candidates": [{"content": {"parts": [{"text": model}]}, "finishReason": "STOP"}]});
    calls.lock().expect("record requests").push(Call {
        peer,
        method,
        uri,
        headers,
    });
    format!("data: {event}\n\n")
}

async fn gemini() -> (BrokerConfig, Calls) {
    let calls = Calls::default();
    let app = Router::new().fallback(reply).with_state(Arc::clone(&calls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("mock address");
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve mock");
    });
    let endpoint = Endpoint::new(
        "gemini",
        provider_by_name("gemini").expect("Gemini"),
        BaseUrl::new(&format!("http://{addr}/v1beta")).expect("mock URL"),
        Some(SecretString::new(KEY).expect("mock credential")),
    )
    .expect("mock endpoint");
    let config = BrokerConfig::new(vec![endpoint])
        .with_model("gemini/gemini-2.5-pro")
        .with_role(ModelRole::Fast, "gemini/gemini-2.5-flash");
    (config, calls)
}

fn assert_calls(calls: &Calls, models: &[&str]) {
    let calls = calls.lock().expect("read requests");
    assert_eq!(calls.len(), models.len(), "{calls:?}");
    for (call, model) in calls.iter().zip(models) {
        assert_eq!(call.peer, calls[0].peer, "reuse the HTTP connection");
        assert_eq!(call.method, Method::POST);
        assert_eq!(call.headers["x-goog-api-key"], KEY);
        assert_eq!(
            call.uri.to_string(),
            format!("/v1beta/models/{model}:streamGenerateContent?alt=sse")
        );
    }
}

fn id(name: &str) -> ModelId {
    ModelId::new("gemini", name).expect("model ID")
}

async fn run(setup: RunSetup) -> String {
    let host = Host::builder(FindTextPrompt::new("roles.md", PROMPT)).build();
    let prompt = host.parse("roles.md").expect("role prompt");
    let report = Harness::new(host, prompt, setup)
        .run()
        .await
        .expect("run prompt");
    report.result.expect("role replies")
}

#[tokio::test]
async fn ordinary_and_journaled_hosts_share_routes_and_a_connection_without_discovery() {
    let (config, calls) = gemini().await;
    let broker = Arc::new(Broker::new(config).unwrap());
    let ordinary = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        broker.clone(),
        Arc::new(tokio::time::sleep),
    );
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let recorded = journal
        .start(Launch {
            prompt: "roles.md".into(),
            args: "{}".into(),
            model: None,
        })
        .setup(broker.clone(), Arc::new(tokio::time::sleep));
    assert!(matches!(
        (&ordinary.broker, &recorded.broker),
        (BrokerSource::Ready(a), BrokerSource::Ready(b)) if Arc::ptr_eq(a, b)
    ));
    let catalog = broker.models().await.unwrap();
    let ids: Vec<_> = catalog.models().iter().map(ModelDescriptor::id).collect();
    assert_eq!(ids, [&id(FLASH), &id(PRO)]);
    assert!(calls.lock().unwrap().is_empty());

    for setup in [ordinary, recorded] {
        assert_eq!(setup.selected_model, Some(id(PRO)));
        assert_eq!(
            setup.role_models,
            BTreeMap::from([(ModelRole::Fast, id(FLASH))])
        );
        assert_eq!(run(setup).await, format!("{PRO}:{FLASH}"));
    }
    assert_calls(&calls, &[PRO, FLASH, PRO, FLASH]);
}

#[tokio::test]
async fn a_configured_default_role_takes_precedence_over_the_selected_model() {
    let (config, calls) = gemini().await;
    let config = config.with_role(ModelRole::Default, "gemini/gemini-2.5-flash");
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(Broker::new(config).unwrap()),
        Arc::new(tokio::time::sleep),
    );
    assert_eq!(setup.selected_model, Some(id(PRO)));
    assert_eq!(setup.role_models[&ModelRole::Default], id(FLASH));
    assert_eq!(run(setup).await, format!("{FLASH}:{FLASH}"));
    assert_calls(&calls, &[FLASH, FLASH]);
}
