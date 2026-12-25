//! A signed tool exchange reaches Anthropic unchanged across routing and replay.

#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::routing::{get, post};
use axum::{Json, Router};
use harness_client::TokioTimer;
use runvil::event::Event;
use runvil::harness::{
    Delta, FindTextPrompt, InferenceBroker, LiveServices, MemoryRecorder, Record, RunId,
};
use runvil::model::ModelId;
use runvil::{BoxFuture, Error, Harness, Host, RunSetup};
use runvil_client::gateway_protocol::{decode_request, error, event, response};
use runvil_client::{Dialect, DirectClient, GatewayClient, GatewayEndpoint, SecretString};
use runvil_journal::{ForkPoint, Journal, Launch, RecordObserver, RunStatus, StopCondition};
use serde_json::{Value, json};

const MODEL: &str = "claude-sonnet-4-5";
const SELECTOR: &str = "writer";
const PROMPT: &str = "version.md";
const SOURCE: &str = r#"---
name: version
description: Read the version
runvil: 0
models: { default: { thinking: true } }
---

## Ask

```lua
local reads = 0
tools.offer(tools.adhoc({name='read_file', description='Read a file', parameters={path='string'}}, function(args)
    assert(args.path == 'VERSION')
    reads = reads + 1
    log('read VERSION')
    return '1.2.3'
end))
messages:user('What version?', {secret='local-only'})
models.loop()
assert(reads == 1 and #messages == 4)
local assistant = messages[2]
assert(assistant.content == "I'll check VERSION.")
assert(not assistant.replay and not assistant.output and not assistant.blocks)
local fields = {}
for k, v in pairs(assistant) do fields[k] = v end
local view = json.encode(fields)
assert(not view:find('signature', 1, true) and not view:find('sig-A', 1, true))
assert(#assistant.tool_calls == 1 and assistant.tool_calls[1].id == 'toolu_7')
assert(messages[3].tool_call_id == 'toolu_7' and messages[3].content == '1.2.3')
return messages[4].content
```
"#;

const FIRST: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":18,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-A"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"I'll check VERSION."}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_7","name":"read_file","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"VERSION\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":2}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":22}}

event: message_stop
data: {"type":"message_stop"}

"#;

const SECOND: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_2","type":"message","role":"assistant","content":[],"usage":{"input_tokens":45,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Version 1.2.3."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}

event: message_stop
data: {"type":"message_stop"}

"#;

fn expected_second_request() -> Value {
    json!({
        "model": MODEL,
        "max_tokens": 4096,
        "stream": true,
        "thinking": {"type":"enabled","budget_tokens":1024},
        "tools": [{
            "name":"read_file", "description":"Read a file",
            "input_schema":{
                "type":"object", "properties":{"path":{"type":"string"}}, "required":["path"]
            }
        }],
        "tool_choice":{"type":"auto"},
        "messages":[
            {"role":"user","content":[{"type":"text","text":"What version?"}]},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"","signature":"sig-A"},
                {"type":"text","text":"I'll check VERSION."},
                {"type":"tool_use","id":"toolu_7","name":"read_file","input":{"path":"VERSION"}}
            ]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"toolu_7","content":"1.2.3"}
            ]}
        ]
    })
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1")
}

const SSE: [(&str, &str); 1] = [("content-type", "text/event-stream")];

#[derive(Default)]
struct Anthropic(Mutex<Vec<Value>>);

impl Anthropic {
    async fn start(self: &Arc<Self>) -> String {
        let native = self.clone();
        serve(Router::new().route(
            "/v1/messages",
            post(move |Json(body): Json<Value>| async move {
                let mut requests = native.0.lock().unwrap();
                requests.push(body);
                (SSE, if requests.len() == 1 { FIRST } else { SECOND })
            }),
        ))
        .await
    }

    fn check(&self) {
        let requests = self.0.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["messages"].as_array().unwrap().len(), 1);
        assert_eq!(requests[1], expected_second_request());
    }
}

fn direct(root: &str) -> DirectClient {
    DirectClient::with_endpoint(
        "anthropic",
        Dialect::Anthropic,
        root,
        MODEL,
        SecretString::new("test").unwrap(),
    )
    .unwrap()
}

async fn gateway(client: DirectClient) -> GatewayClient {
    let app = Router::new()
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({"data":[{
                    "id":SELECTOR, "context":200_000, "thinking":"switchable", "provider":"anthropic"
                }]}))
            }),
        )
        .route(
            "/v1/infer",
            post(move |body: Bytes| async move {
                let request = decode_request(&body).unwrap();
                assert_eq!(request.model(), &ModelId::gateway(SELECTOR).unwrap());
                let request = request.with_model(client.model_id().clone()).unwrap();
                let frames = Arc::new(Mutex::new(String::new()));
                let sink = frames.clone();
                let reply = client
                    .infer(
                        request,
                        Some(Arc::new(move |preview| {
                            sink.lock().unwrap().push_str(&event(&preview).unwrap());
                        })),
                    )
                    .await
                    .and_then(|reply| reply.with_model(SELECTOR));
                let terminal = match reply {
                    Ok(reply) => response(&reply),
                    Err(failure) => error(&failure),
                }
                .unwrap();
                let mut stream = std::mem::take(&mut *frames.lock().unwrap());
                stream.push_str(&terminal);
                (SSE, stream)
            }),
        );
    GatewayClient::keyless(GatewayEndpoint::new(&serve(app).await).unwrap())
}

fn program(setup: RunSetup) -> Harness {
    let host = Host::builder(FindTextPrompt::new(PROMPT, SOURCE)).build();
    let prompt = host.parse(PROMPT).unwrap();
    Harness::new(host, prompt, setup)
}

async fn finish(mut setup: RunSetup, streaming: bool, expected: &[&str]) -> RunId {
    let pieces = Arc::new(Mutex::new(Vec::new()));
    if streaming {
        let sink = pieces.clone();
        setup = setup.streaming(move |_, piece| sink.lock().unwrap().push(piece));
    }
    let report = program(setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "Version 1.2.3.");
    if streaming {
        assert_eq!(
            *pieces.lock().unwrap(),
            expected
                .iter()
                .map(|s| Delta::Text((*s).into()))
                .collect::<Vec<_>>()
        );
    }
    report.run_id
}

async fn uninterrupted(broker: Arc<dyn InferenceBroker>, model: ModelId, streaming: bool) {
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        broker,
        Arc::new(TokioTimer),
    )
    .selected_model(model);
    finish(setup, streaming, &["I'll check VERSION.", "Version 1.2.3."]).await;
}

#[tokio::test]
async fn direct_preserves_the_signed_exchange() {
    for streaming in [false, true] {
        let native = Arc::new(Anthropic::default());
        let client = direct(&native.start().await);
        let model = client.model_id().clone();
        uninterrupted(Arc::new(client), model, streaming).await;
        native.check();
    }
}

#[tokio::test]
async fn gateway_preserves_the_signed_exchange() {
    for streaming in [false, true] {
        let native = Arc::new(Anthropic::default());
        let client = gateway(direct(&native.start().await)).await;
        uninterrupted(
            Arc::new(client),
            ModelId::gateway(SELECTOR).unwrap(),
            streaming,
        )
        .await;
        native.check();
    }
}

struct Deferred {
    root: String,
    steps: Mutex<Vec<&'static str>>,
}

impl RecordObserver for Deferred {
    fn on_record(&self, _: RunId, _: u64, record: &Record, event: Option<&Event>, replayed: bool) {
        if record.payload.pointer("/Chat/Ok").is_some() {
            self.steps.lock().unwrap().push(if replayed {
                "replayed answer"
            } else {
                "live answer"
            });
        }
        if matches!(event, Some(Event::Lua { message, .. }) if message == "read VERSION") {
            self.steps.lock().unwrap().push("read");
        }
    }
}

impl LiveServices for Deferred {
    fn resolve_broker<'a>(
        &'a self,
        model: &'a ModelId,
    ) -> BoxFuture<'a, Result<Arc<dyn InferenceBroker>, Error>> {
        self.steps.lock().unwrap().push("resolve");
        assert_eq!(model, &ModelId::new("anthropic", MODEL).unwrap());
        Box::pin(async move { Ok(Arc::new(direct(&self.root)) as Arc<dyn InferenceBroker>) })
    }
}

#[tokio::test]
async fn reopened_fork_replays_the_first_answer_before_resolving_the_second_round() {
    static FOLDERS: AtomicUsize = AtomicUsize::new(0);
    let folder = std::env::temp_dir().join(format!(
        "reopened-signed-turn-{}-{}",
        std::process::id(),
        FOLDERS.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&folder).unwrap();
    let path = folder.join("journal.db");
    let native = Arc::new(Anthropic::default());
    let services = Arc::new(Deferred {
        root: native.start().await,
        steps: Mutex::default(),
    });
    let parent = {
        let journal = Journal::open(&path).await.unwrap();
        let session = journal.start(Launch {
            prompt: PROMPT.into(),
            args: "{}".into(),
            model: None,
        });
        session.set_observer(services.clone());
        session.set_stop_condition(StopCondition::NextEffect { task_id: None });
        let client = direct(&services.root);
        let model = client.model_id().clone();
        let setup = session
            .setup(Arc::new(client), Arc::new(TokioTimer))
            .unwrap()
            .selected_model(model);
        let report = program(setup).run().await.unwrap();
        assert!(report.result.is_err());
        let hit = session.breakpoint_hit().unwrap();
        assert!(hit.reason.contains("chat"), "{}", hit.reason);
        assert_eq!(
            journal.run_info(report.run_id).await.unwrap().status,
            RunStatus::Paused
        );
        assert_eq!(native.0.lock().unwrap().len(), 1);
        assert_eq!(*services.steps.lock().unwrap(), ["live answer"]);
        report.run_id
    };
    {
        let journal = Journal::open(&path).await.unwrap();
        let fork = journal
            .fork(parent, ForkPoint::PauseOrEnd, None)
            .await
            .unwrap();
        fork.set_observer(services.clone());
        let setup = fork
            .setup_deferred(services.clone(), Arc::new(TokioTimer))
            .unwrap();
        let child = finish(setup, true, &["Version 1.2.3."]).await;
        let usage = journal.usage_report(child, None, None).await.unwrap();
        assert_eq!((usage.replayed_calls, usage.live_calls), (1, 1));
    }
    std::fs::remove_dir_all(folder).unwrap();
    assert_eq!(
        *services.steps.lock().unwrap(),
        [
            "live answer",
            "replayed answer",
            "read",
            "resolve",
            "live answer"
        ]
    );
    native.check();
}
