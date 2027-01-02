//! Stop at provider encoding so even stock deployment roots stay offline.

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::mpsc;

use runvil_harness::harness::FindTextPrompt;
use runvil_harness::{Harness, Host, RunReport};
use runvil_harness_journal::{ForkPoint, Journal, Launch, Session};
use runvil_host::client::{InferWireEvent, InferWireRequest, encode_sse_event};
use runvil_host::keys::KeyStore;
use runvil_types::ModelBindingOptions;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::*;
use crate::runner::{CredentialPolicy, SharedRuntime, gateway, routing_tests};

const FIRST: &str = "runpod/a/m";
const SECOND: &str = "runpod/b/a/m";

fn isolated(test: &str, vars: &[(&str, &str)]) -> bool {
    routing_tests::isolated_test(&format!("runner::broker::deployment_tests::{test}"), vars)
}

fn options(slug: &str, cap: u32) -> ModelOptions {
    let member = RoleBindingSpec::new(
        slug,
        ModelBindingOptions::new().with_max_tokens(NonZeroU32::new(cap)),
    )
    .unwrap();
    ModelOptions {
        endpoints: KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|name| (name == "RUNPOD_API_KEY").then(|| "fake-key".into()))
            .resolve()
            .unwrap()
            .endpoints,
        role_models: BTreeMap::from([
            ("writer".into(), RoleAssignment::Scalar(member.clone())),
            ("clerks".into(), RoleAssignment::List(vec![member])),
        ]),
        ..Default::default()
    }
}

struct Dispatch {
    logical: ModelId,
    root: String,
    body: Value,
}

fn encode(broker: &Broker, logical: ModelId, request: InferenceRequest) -> Dispatch {
    let model = broker.model(request.model()).unwrap();
    let endpoint = model.endpoint();
    Dispatch {
        logical,
        root: endpoint.base_url().url().to_owned(),
        body: endpoint
            .encode_request(model.model_info(), request)
            .unwrap(),
    }
}

struct CaptureDirect {
    broker: Arc<DirectBroker>,
    calls: mpsc::Sender<Dispatch>,
}

impl InferenceBroker for CaptureDirect {
    fn model_selection(&self) -> ModelSelection {
        self.broker.model_selection()
    }

    fn catalog(&self) -> ModelCatalog {
        self.broker.catalog()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let logical = request.model().clone();
        let request = self.broker.provider_request(request).unwrap();
        self.calls
            .send(encode(&self.broker.inner, logical, request))
            .unwrap();
        Box::pin(std::future::ready(InferenceResponse::text("m", "ok")))
    }
}

async fn capture_gateway(listener: TcpListener, calls: mpsc::Sender<Dispatch>) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(socket);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("POST /runvil/v1/infer "));
    let mut length = None;
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.unwrap()];
    stream.read_exact(&mut body).await.unwrap();
    let wire: InferWireRequest = serde_json::from_slice(&body).unwrap();
    let logical = wire.request.model().clone();
    let policy = CredentialPolicy {
        no_keyring: true,
        vault: None,
    };
    let (broker, request, _) =
        gateway::prepare_gateway_inference(Some(&policy), &SharedRuntime::new(), wire.request)
            .unwrap();
    calls.send(encode(&broker, logical, request)).unwrap();
    let response = InferenceResponse::text("m", "ok").unwrap();
    let (mime, payload) = if wire.stream {
        (
            "text/event-stream",
            encode_sse_event(&InferWireEvent::Response(Box::new(response))).unwrap(),
        )
    } else {
        (
            "application/json",
            serde_json::to_string(&response).unwrap(),
        )
    };
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(reply.as_bytes()).await.unwrap();
}

async fn run(
    session: &Session,
    source: &str,
    options: &ModelOptions,
    gateway: bool,
) -> (RunReport, Vec<Dispatch>) {
    let runtime = SharedRuntime::new();
    let mut redactor = Redactor::default();
    let (calls, received) = mpsc::channel();
    let mut server = None;
    let broker: Arc<dyn InferenceBroker> = if gateway {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        server = Some(tokio::spawn(capture_gateway(listener, calls)));
        resolve_gateway_broker(
            options,
            &gateway_bindings(options, None, &ModelSelection::default()).unwrap(),
            None,
            &mut redactor,
            &runtime.pool,
            GatewayConfig::from_url(&url).unwrap(),
            &ModelCatalog::default(),
        )
        .unwrap()
        .broker
    } else {
        Arc::new(CaptureDirect {
            broker: prepare_broker(options, None, &mut redactor, &runtime, None).unwrap(),
            calls,
        })
    };
    let host = Host::builder(FindTextPrompt::new("pin.md", source)).build();
    let parsed = host.parse("pin.md").unwrap();
    let setup = session.setup(broker, Arc::new(tokio::time::sleep));
    let report = Harness::new(host, parsed, setup).run().await.unwrap();
    if let Some(server) = server {
        server.abort();
    }
    (report, received.try_iter().collect())
}

fn check_dispatch(
    journal: &Journal,
    report: &RunReport,
    calls: &[Dispatch],
    slug: &str,
    cap: Option<u32>,
) {
    assert_eq!(report.result.as_deref(), Ok("ok"));
    let [call] = calls else {
        panic!("expected one dispatch, got {}", calls.len())
    };
    let (_, name) = slug.split_once('/').unwrap();
    let (deployment, upstream) = name.split_once('/').unwrap();
    assert_eq!(call.logical, ModelId::new("runpod", name).unwrap());
    assert_eq!(
        call.root,
        format!("https://api.runpod.ai/v2/{deployment}/openai/v1")
    );
    assert_eq!(call.body["model"], upstream);
    let rows = journal.stored_records(report.run_id).unwrap();
    let saved = rows
        .iter()
        .find_map(|row| row.answer.as_ref()?.get("attribution"))
        .unwrap();
    assert_eq!(saved["slug"], slug);
    assert_eq!(saved["effective"]["max_tokens"], serde_json::json!(cap));
    assert_eq!(call.body["max_tokens"], serde_json::json!(cap));
}

#[tokio::test]
async fn cross_mode_forks_match_exact_pins_and_reassign_scalars() {
    if !isolated(
        "cross_mode_forks_match_exact_pins_and_reassign_scalars",
        &[("RUNPOD_API_KEY", "fake-key")],
    ) {
        return;
    }
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    for gateway in [false, true] {
        for (target, pinned, cap) in [
            ("models.get_all('clerks')[1]", true, Some(21)),
            ("models.available()[1]", true, None),
            ("models.get('writer')", false, Some(21)),
        ] {
            let source = format!(
                "---\nname: pin\ndescription: Pin a deployment\nrunvil: 0\n\
                 models:\n  clerks: {{ multiple: true }}\n  writer: {{}}\n---\n\n\
                 ## Run\n\n```lua\nlocal saved = {target}\nreturn models.infer(saved, 'go')\n```\n"
            );
            let session = journal.start(Launch {
                prompt: "pin.md".into(),
                args: "{}".into(),
                model: None,
            });
            let (parent, calls) = run(&session, &source, &options(FIRST, 21), gateway).await;
            check_dispatch(&journal, &parent, &calls, FIRST, cap);
            let cut = journal
                .records(parent.run_id)
                .unwrap()
                .iter()
                .position(|row| row.payload.pointer("/Chat/Ok").is_some())
                .unwrap();
            for present in [true, false] {
                let mut next = options(SECOND, 37);
                if present {
                    next.catalog_models.push(FIRST.into());
                }
                let child = journal
                    .fork(parent.run_id, ForkPoint::Record(cut), None)
                    .unwrap();
                let (report, calls) = run(&child, &source, &next, !gateway).await;
                match (pinned, present) {
                    (false, _) => check_dispatch(&journal, &report, &calls, SECOND, Some(37)),
                    (true, true) => check_dispatch(&journal, &report, &calls, FIRST, cap),
                    (true, false) => {
                        let error = report.result.unwrap_err();
                        assert_eq!(error.code, ErrorCode::RequirementsUnmet);
                        assert_eq!(error.facts[&ErrorFact::Reason], "model_absent");
                        assert!(calls.is_empty());
                    }
                }
            }
        }
    }
}

fn check_nested_route(root: &str, upstream: &str) {
    let mut options = ModelOptions {
        model: Some("RUNPOD/a/team/m".into()),
        ..Default::default()
    };
    options
        .resolve_credentials(&KeyStore::in_memory(), true)
        .unwrap();
    let runtime = SharedRuntime::new();
    let mut redactor = Redactor::default();
    let direct = prepare_broker(&options, None, &mut redactor, &runtime, None).unwrap();
    let id = ModelId::new("runpod", "a/team/m").unwrap();
    let catalog = direct.catalog();
    let info = catalog.get(&id).unwrap();
    let request = InferenceRequest::prompt(id.clone(), "hi")
        .resolve_for(info)
        .unwrap();
    let local = direct.provider_request(request.clone()).unwrap();
    let policy = CredentialPolicy {
        no_keyring: true,
        vault: None,
    };
    let (daemon, remote, _) =
        gateway::prepare_gateway_inference(Some(&policy), &runtime, request).unwrap();
    for dispatch in [
        encode(&direct.inner, id.clone(), local),
        encode(&daemon, id, remote),
    ] {
        assert_eq!(dispatch.root, root);
        assert_eq!(dispatch.body["model"], upstream);
    }
    let public = format!("{catalog:?} {:?}", direct.model_selection());
    assert!(!public.contains("fake-key"));
    assert!(!public.contains("private-path"));
}

#[test]
fn configured_root_keeps_the_complete_upstream_name() {
    let root = "https://example.invalid/private-path/v1";
    if isolated(
        "configured_root_keeps_the_complete_upstream_name",
        &[("RUNPOD_API_KEY", "fake-key"), ("RUNPOD_BASE_URL", root)],
    ) {
        check_nested_route(root, "a/team/m");
    }
}

#[tokio::test]
async fn daemon_default_and_mixed_routes_keep_the_complete_selector() {
    if !isolated(
        "daemon_default_and_mixed_routes_keep_the_complete_selector",
        &[
            ("RUNPOD_API_KEY", "fake-key"),
            ("RUNVIL_MODEL", "RUNPOD/a/team/m"),
        ],
    ) {
        return;
    }
    check_nested_route("https://api.runpod.ai/v2/a/openai/v1", "team/m");
    let (catalog, daemon) = SharedRuntime::new()
        .with_run_credentials(true, None)
        .gateway_models(None, false)
        .await
        .unwrap()
        .into_parts()
        .unwrap();
    let expected = ModelId::new("runpod", "a/team/m").unwrap();
    assert_eq!(daemon.selected_model.as_ref(), Some(&expected));
    assert_eq!(catalog.models()[0].id(), &expected);

    // The client has a local alias and no RunPod key. The daemon lists the
    // default but the other remote deployment needs a local descriptor.
    let options = ModelOptions {
        endpoints: KeyStore::in_memory()
            .resolver()
            .environment_only()
            .with_environment(|_| None)
            .resolve()
            .unwrap()
            .endpoints,
        role_models: BTreeMap::from([(
            "clerks".into(),
            RoleAssignment::List(vec![
                "runpod/b/other".into(),
                "UNSLOTH-DESKTOP/m".into(),
                "runpod/a/team/m".into(),
            ]),
        )]),
        ..Default::default()
    };
    let bindings = gateway_bindings(&options, None, &daemon).unwrap();
    assert!(
        fresh_config(&options, bindings.all_slugs())
            .unwrap()
            .resolve_model("runpod/b/other")
            .is_err()
    );
    let (selection, models) = resolve_gateway_snapshot(
        &options,
        &bindings,
        &catalog,
        &mut Redactor::default(),
        &BrokerPool::default(),
    )
    .unwrap();
    assert_eq!(selection.selected_model, daemon.selected_model);
    let Selection::List(members) = &selection.roles["clerks"] else {
        panic!("expected list")
    };
    assert_eq!(members[0].id, ModelId::new("runpod", "b/other").unwrap());
    assert_eq!(members[1].id, ModelId::new("unsloth", "m").unwrap());
    assert_eq!(members[2].id, expected);
    assert_eq!(models.models().len(), 3);
    for member in members {
        assert!(models.contains(&member.id));
    }
}

#[test]
fn direct_translation_rejects_changed_profiles_and_upstream_only_matches() {
    let runtime = SharedRuntime::new();
    let direct = |slug| {
        prepare_broker(
            &options(slug, 21),
            None,
            &mut Redactor::default(),
            &runtime,
            None,
        )
        .unwrap()
    };
    let first = direct(FIRST);
    let id = ModelId::new("runpod", "a/m").unwrap();
    let changed = first
        .catalog
        .get(&id)
        .unwrap()
        .clone()
        .with_max_output(NonZeroU32::new(42));
    let request = InferenceRequest::prompt(id.clone(), "hi")
        .resolve_for(&changed)
        .unwrap();
    let error = first.provider_request(request).unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Reason], "requirement_conflict");
    let stale = InferenceRequest::prompt(id, "hi");
    assert_eq!(
        direct(SECOND).provider_request(stale).unwrap_err().code,
        ErrorCode::Unavailable
    );
}
