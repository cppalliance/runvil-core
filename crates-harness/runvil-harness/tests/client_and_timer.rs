//! Mixed integration tests for `runvil-host` clients, `provide_web_search`,
//! and callable `tokio::time::sleep` timers driving `runvil-harness` runs.

#![cfg(test)]

use std::fmt::Write as _;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, header};
use axum::routing::post;
use axum::{Json, Router};
use runvil_context::{InferenceBroker, OfflineBroker};
use runvil_harness::harness::{
    FindTextPrompt, HostResources, MemoryRecorder, Record, RecordKind, Timer,
};
use runvil_harness::{Harness, Host, RunSetup};
use runvil_host::client::{BaseUrl, Endpoint, Model, WebSearchResource, provider_by_name};
use runvil_host::provide_web_search;
use runvil_types::{ErrorCode, ModelId, SecretString, StreamDelta};
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify};
use tokio::time::Instant;

const MODEL: &str = "vendor/family/model";
const BYTE_LIMIT: NonZeroU64 = NonZeroU64::new(512).unwrap();
const TIMEOUT: Duration = Duration::from_secs(10);

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1")
}

fn openai_body(model: &str, pieces: &[&str]) -> String {
    let mut body = String::new();
    for text in pieces {
        let event = json!({
            "model": model,
            "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": null }]
        });
        write!(body, "data: {event}\n\n").unwrap();
    }
    let stop = json!({
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
    });
    write!(body, "data: {stop}\n\ndata: [DONE]\n\n").unwrap();
    body
}

fn chat(setup: RunSetup, text: &str, pieces: &Arc<Mutex<Vec<StreamDelta>>>) -> Harness {
    let source = format!(
        "---\nname: chat\ndescription: Chat.\nrunvil: 0\n---\n\n## Ask\n\n```lua\n\
         assert(models.current().context == 8192)\n\
         context:user('{text}')\nlocal answer = models.loop()\n\
         if '{text}' == 'left' then return models.infer('hold') end\n\
         return answer\n```\n"
    );
    let host = Host::builder(FindTextPrompt::new("chat", source)).build();
    let prompt = host.parse("chat").unwrap();
    let pieces = Arc::clone(pieces);
    Harness::new(
        host,
        prompt,
        setup.streaming(move |_, piece| pieces.lock().unwrap().push(piece)),
    )
}

#[tokio::test]
async fn configured_direct_client_serves_two_hosts() {
    let model = ModelId::new("office", MODEL).unwrap();
    let pending = Arc::new(Barrier::new(3));
    let release = Arc::new(Notify::new());
    let app = Router::new().route(
        "/v1/chat/completions",
        post({
            let pending = Arc::clone(&pending);
            let release = Arc::clone(&release);
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                assert!(!headers.contains_key("authorization"));
                assert_eq!(body["model"], MODEL);
                let text = body["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let reply = match text.as_str() {
                    "large" => "x".repeat(513),
                    "hold" => {
                        pending.wait().await;
                        std::future::pending().await
                    }
                    "right" => {
                        pending.wait().await;
                        release.notified().await;
                        text
                    }
                    _ => text,
                };
                let stream = openai_body(MODEL, &[&reply, "!"]);
                ([(header::CONTENT_TYPE, "text/event-stream")], stream)
            }
        }),
    );
    let endpoint = Endpoint::new(
        "office",
        provider_by_name("openrouter").unwrap(),
        BaseUrl::new(&serve(app).await).unwrap(),
        None,
    )
    .unwrap();
    let client: Arc<dyn InferenceBroker> = Arc::new(
        Model::from_endpoint(endpoint, MODEL)
            .unwrap()
            .with_context_window(NonZeroU32::new(8192).unwrap())
            .with_request_limits(TIMEOUT, BYTE_LIMIT),
    );
    assert!(client.supports_streaming());
    let [limited, left, right] = std::array::from_fn(|_| {
        let setup = RunSetup::new(
            Arc::new(MemoryRecorder::new()),
            Arc::clone(&client),
            Arc::new(tokio::time::sleep),
        )
        .selected_model(model.clone());
        let Ok(broker) = setup.broker() else {
            panic!("a fresh run uses its configured broker");
        };
        assert!(Arc::ptr_eq(broker, &client));
        setup
    });

    let error = chat(limited, "large", &Arc::default())
        .run()
        .await
        .unwrap()
        .result
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::MalformedResponse);
    assert!(error.message.contains("512-byte limit"), "{error:?}");

    let left_pieces = Arc::default();
    let right_pieces = Arc::default();
    let left = chat(left, "left", &left_pieces);
    let right = chat(right, "right", &right_pieces);
    let control = left.control();
    let (canceled, completed, ()) = tokio::time::timeout(TIMEOUT, async {
        tokio::join!(
            async {
                let report = left.run().await.unwrap();
                release.notify_one();
                report.result
            },
            right.run(),
            async {
                pending.wait().await;
                control.cancel();
            }
        )
    })
    .await
    .expect("both Hosts reached the mock");
    assert!(canceled.unwrap_err().is_canceled());
    assert_eq!(completed.unwrap().result.unwrap(), "right!");
    for (pieces, text) in [(left_pieces, "left"), (right_pieces, "right")] {
        assert_eq!(
            *pieces.lock().unwrap(),
            [
                StreamDelta::Text(text.into()),
                StreamDelta::Text("!".into())
            ]
        );
    }
}

#[tokio::test]
async fn direct_client_lists_the_endpoint_model_with_its_provider_and_limits() {
    let endpoint = Endpoint::new(
        "work",
        provider_by_name("google").expect("Gemini"),
        BaseUrl::new("http://localhost:8888/v1beta").expect("URL"),
        None,
    )
    .expect("endpoint");
    let context = NonZeroU32::new(8192).expect("context");
    let client = Model::from_endpoint(endpoint, "gemini-2.5-pro")
        .expect("client")
        .with_context_window(context);
    let id = client.model_id().clone();
    assert_eq!(id.server(), "work");
    assert!(client.supports_streaming());
    let catalog = client.catalog();
    let info = catalog.get(&id).expect("configured model");
    assert_eq!(info.provider(), Some("gemini"));
    assert_eq!(info.context(), Some(context));
    assert_eq!(info.max_output().map(NonZeroU32::get), Some(65_536));
}

#[test]
fn provide_web_search_registers_on_shared_host_resources() {
    let mut resources = HostResources::new();
    provide_web_search(&mut resources, || {
        Some(WebSearchResource::brave(
            SecretString::new("bsa-key").unwrap(),
        ))
    })
    .expect("registers web search resource");
    assert_eq!(
        format!("{resources:?}"),
        r#"HostResources { names: ["runvil/web-search"] }"#
    );
}

const HOUR: Duration = Duration::from_secs(3600);

#[tokio::test(start_paused = true)]
async fn a_sleep_ends_once_tokios_clock_has_advanced_by_its_duration() {
    let timer: Arc<dyn Timer> = Arc::new(tokio::time::sleep);
    let start = Instant::now();
    timer.sleep(HOUR).await;
    let slept = start.elapsed();
    assert!(slept >= HOUR, "the sleep ended early: {slept:?}");
    assert!(
        slept < Duration::from_secs(3601),
        "the sleep ended late: {slept:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_sleep_is_still_pending_one_second_before_its_duration_ends() {
    let timer: Arc<dyn Timer> = Arc::new(tokio::time::sleep);
    let early = tokio::time::timeout(Duration::from_secs(3599), timer.sleep(HOUR)).await;
    assert!(
        early.is_err(),
        "a sleep of one hour ended within 59 minutes and 59 seconds"
    );
}

const PROMPT: &str = "waits.md";
const WAITS_AN_HOUR: &str = "---\nname: waits\ndescription: waits one hour for a task\n\
    runvil: 0\n---\n\n\
    ## Main\n\n```lua\n\
    local t = tasks.spawn('../Child')\n\
    local first = tasks.join_any({ t }, { timeout = 3600 })\n\
    tasks.send(t, 'go')\n\
    local _task, ok, result = tasks.join_any({ t })\n\
    return tostring(first == nil) .. '|' .. tostring(ok) .. '|' .. result\n\
    ```\n\n\
    ## Child\n\n```lua\nreturn tasks.receive()\n```\n";

fn is_timer_effect(record: &Record) -> bool {
    record.kind == RecordKind::Effect && record.payload.get("Timer").is_some()
}

#[tokio::test(start_paused = true)]
async fn a_prompts_timed_wait_ends_on_the_callable_timer_of_its_run() {
    let host = Host::builder(FindTextPrompt::new(PROMPT, WAITS_AN_HOUR)).build();
    let prompt = host.parse(PROMPT).expect("the prompt parses");
    let recorder = Arc::new(MemoryRecorder::new());
    let setup = RunSetup::new(
        recorder.clone(),
        Arc::new(OfflineBroker),
        Arc::new(tokio::time::sleep),
    );
    let start = Instant::now();

    let report = Harness::new(host, prompt, setup)
        .run()
        .await
        .expect("the recorder takes the run");

    assert_eq!(report.result, Ok("true|true|go".to_owned()));
    let waited = start.elapsed();
    assert!(waited >= HOUR, "waited: {waited:?}");
    let records = recorder.records(report.run_id);
    let timers: Vec<&Record> = records
        .iter()
        .filter(|record| is_timer_effect(record))
        .collect();
    let [timer] = timers.as_slice() else {
        panic!("the timed wait issues one timer effect: {timers:?}");
    };
    assert_eq!(timer.payload, json!({ "Timer": { "seconds": 3600.0 } }));
    let answer = records
        .iter()
        .find(|record| record.kind == RecordKind::Answer && record.effect_id == timer.effect_id)
        .expect("the timer effect is answered");
    assert_eq!(answer.payload, json!("Timer"));
}

#[tokio::test]
async fn truncated_tool_call_batch_exposes_finish_reason_without_invoking_tools() {
    let model = ModelId::new("office", MODEL).unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            let mode = body["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .to_owned();
            let stream = if mode == "malformed_body" {
                "data: {\"choices\":{}}\n\ndata: [DONE]\n\n".to_owned()
            } else {
                let finish = match mode.as_str() {
                    "length" => Value::String("length".to_owned()),
                    "content_filter" => Value::String("content_filter".to_owned()),
                    "no_finish" => Value::Null,
                    other => panic!("unexpected test mode: {other}"),
                };
                let calls = json!({
                    "model": MODEL,
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "first",
                                        "arguments": "{\"value\":\"ok\"}"
                                    }
                                },
                                {
                                    "index": 1,
                                    "id": "call_2",
                                    "type": "function",
                                    "function": {
                                        "name": "second",
                                        "arguments": "{\"value\":\"cut"
                                    }
                                }
                            ]
                        },
                        "finish_reason": null
                    }]
                });
                let stop = json!({
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": finish
                    }]
                });
                format!("data: {calls}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
            };
            ([(header::CONTENT_TYPE, "text/event-stream")], stream)
        }),
    );
    let endpoint = Endpoint::new(
        "office",
        provider_by_name("openrouter").unwrap(),
        BaseUrl::new(&serve(app).await).unwrap(),
        None,
    )
    .unwrap();
    let client: Arc<dyn InferenceBroker> = Arc::new(
        Model::from_endpoint(endpoint, MODEL)
            .unwrap()
            .with_context_window(NonZeroU32::new(8192).unwrap()),
    );

    for (mode, expected_reason) in [
        ("length", "length"),
        ("content_filter", "content_filter"),
        ("no_finish", "nil"),
        ("malformed_body", "nil"),
    ] {
        let source = format!(
            "---\nname: truncated\ndescription: Check truncated tool batches.\nrunvil: 0\n---\n\n\
             ## Ask\n\n```lua\n\
             local first_calls = 0\n\
             local first = tools.adhoc({{\n\
               name = 'first', description = 'First tool', parameters = {{ value = 'string' }}\n\
             }}, function(args)\n\
               first_calls = first_calls + 1\n\
               return args.value\n\
             end)\n\
             local second = tools.adhoc({{\n\
               name = 'second', description = 'Second tool', parameters = {{ value = 'string' }}\n\
             }}, function(args)\n\
               return args.value\n\
             end)\n\
             tools.offer(first)\n\
             tools.offer(second)\n\
             context:user('{mode}')\n\
             local ok, err = pcall(models.loop)\n\
             assert(not ok, 'truncated or malformed batch must fail')\n\
             return err.kind .. '|' .. err.code .. '|' .. tostring(err.finish_reason) .. '|' .. tostring(first_calls)\n\
             ```\n"
        );
        let host = Host::builder(FindTextPrompt::new("truncated", source)).build();
        let prompt = host.parse("truncated").unwrap();
        let setup = RunSetup::new(
            Arc::new(MemoryRecorder::new()),
            Arc::clone(&client),
            Arc::new(tokio::time::sleep),
        )
        .selected_model(model.clone());
        let report = Harness::new(host, prompt, setup)
            .run()
            .await
            .expect("the run completes after catching the model failure");
        assert_eq!(
            report.result,
            Ok(format!(
                "model_failure|malformed_response|{expected_reason}|0"
            )),
            "mode {mode}"
        );
    }
}
