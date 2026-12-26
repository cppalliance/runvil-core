//! Tests for configured clients, Brave Search resources and the stock tokio timer.

use std::cell::Cell;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, header};
use axum::routing::post;
use axum::{Json, Router};
use runvil::harness::{
    BrokerSource, FindTextPrompt, HostResources, MemoryRecorder, Record, RecordKind, Timer,
};
use runvil::{Harness, Host, RunSetup};
use runvil_types::{
    ErrorCode, ErrorFact, InferenceBroker, ModelId, OfflineInferenceBroker, SecretString,
    StreamDelta,
};
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify};
use tokio::time::Instant;

use super::{
    BaseUrl, DEFAULT_BRAVE_BASE_URL, DirectClient, Endpoint, RateLimit, TokioTimer, WEB_SEARCH,
    WebSearchResource, provide_web_search, provider_by_name, web_search_entry,
};
use crate::test_support::{openai_body, serve};

const MODEL: &str = "vendor/family/model";
const BYTE_LIMIT: NonZeroU64 = NonZeroU64::new(512).unwrap();
const TIMEOUT: Duration = Duration::from_secs(10);

fn chat(setup: RunSetup, text: &str, pieces: &Arc<Mutex<Vec<StreamDelta>>>) -> Harness {
    let source = format!(
        "---\nname: chat\ndescription: Chat.\nrunvil: 0\n---\n\n## Ask\n\n```lua\n\
         assert(models.current().context == 8192)\n\
         messages:user('{text}')\nmodels.loop()\n\
         if '{text}' == 'left' then return models.infer('hold') end\n\
         return messages[#messages].content\n```\n"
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
        DirectClient::from_endpoint(endpoint, MODEL)
            .unwrap()
            .with_context_window(NonZeroU32::new(8192).unwrap())
            .with_request_limits(TIMEOUT, BYTE_LIMIT),
    );
    assert!(client.supports_streaming());
    let [limited, left, right] = std::array::from_fn(|_| {
        let setup = RunSetup::new(
            Arc::new(MemoryRecorder::new()),
            Arc::clone(&client),
            Arc::new(TokioTimer),
        )
        .selected_model(model.clone());
        let BrokerSource::Ready(broker) = &setup.broker else {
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
    // Cancel only once both requests are in flight. Finish the other reply after cancellation.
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
    let context = std::num::NonZeroU32::new(8192).expect("context");
    let client = DirectClient::from_endpoint(endpoint, "gemini-2.5-pro")
        .expect("client")
        .with_context_window(context);
    let id = client.model_id().clone();
    assert_eq!(id.server(), "work");
    assert!(client.supports_streaming());
    let catalog = client.models().await.expect("catalog");
    let info = catalog.get(&id).expect("configured model");
    assert_eq!(info.provider(), Some("gemini"));
    assert_eq!(info.context(), Some(context));
    assert_eq!(
        info.max_output().map(std::num::NonZeroU32::get),
        Some(65_536)
    );
}

const KEY: &str = "brave-key-7f3a";
const SHOWN: &str = r#"HostResources { names: ["runvil/web-search"] }"#;

fn key(text: &str) -> SecretString {
    SecretString::new(text).expect("non-empty test key")
}

fn counted_search(
    asked: &Arc<AtomicU32>,
) -> impl Fn() -> Option<WebSearchResource> + Send + Sync + 'static {
    let asked = Arc::clone(asked);
    move || {
        asked.fetch_add(1, Ordering::SeqCst);
        Some(WebSearchResource::brave(key(KEY)))
    }
}

#[test]
fn each_read_asks_for_the_current_search_settings() {
    let asked = Cell::new(0_u32);
    let current = || {
        asked.set(asked.get() + 1);
        let api_root = format!("http://127.0.0.1:{}/v1", 52_000 + asked.get());
        (asked.get() != 3).then(|| {
            WebSearchResource::brave(key(&format!("synthetic-{}", asked.get())))
                .with_base_url(&api_root)
                .unwrap()
        })
    };
    let url_now = || {
        web_search_entry(&current).map(|entry| {
            let expected = format!("synthetic-{}", asked.get());
            assert!(entry["api_key"].as_str().is_some_and(|k| k == expected));
            entry["base_url"].clone()
        })
    };

    assert_eq!(asked.get(), 0, "nothing is asked before a read");
    assert_eq!(url_now(), Some(json!("http://127.0.0.1:52001/v1")));
    assert_eq!(url_now(), Some(json!("http://127.0.0.1:52002/v1")));
    assert_eq!(url_now(), None);
    assert_eq!(url_now(), Some(json!("http://127.0.0.1:52004/v1")));
    assert_eq!(asked.get(), 4, "each read asks once");
}

#[test]
fn a_second_offer_on_the_same_resources_is_refused() {
    let asked = Arc::new(AtomicU32::new(0));
    let mut resources = HostResources::new();
    provide_web_search(&mut resources, counted_search(&asked))
        .expect("the first offer takes the name");

    let error = provide_web_search(&mut resources, counted_search(&asked))
        .expect_err("the name is offered already");
    assert_eq!(error.code, ErrorCode::InvalidValue, "{error:?}");
    assert_eq!(
        error.facts.get(&ErrorFact::Reason),
        Some(&Value::from("duplicate_name")),
        "{error:?}"
    );
    assert_eq!(
        error.facts.get(&ErrorFact::Name),
        Some(&Value::from(WEB_SEARCH)),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "resource `runvil/web-search` is already offered"
    );
    assert!(!format!("{error:?}").contains(KEY), "{error:?}");
    assert_eq!(
        format!("{resources:?}"),
        SHOWN,
        "the resources stay as they were"
    );
    assert_eq!(
        asked.load(Ordering::SeqCst),
        0,
        "registering a reader must not read a key"
    );
}

#[test]
fn the_debug_of_the_resources_shows_the_name_and_never_the_key() {
    let asked = Arc::new(AtomicU32::new(0));
    let mut resources = HostResources::new();
    provide_web_search(&mut resources, counted_search(&asked)).expect("the name is free");

    let shown = format!("{resources:?}");
    assert_eq!(shown, SHOWN);
    assert!(!shown.contains(KEY), "{shown}");
    assert_eq!(
        asked.load(Ordering::SeqCst),
        0,
        "debug formatting must not read a key"
    );
}

#[test]
fn the_web_search_entry_matches_the_plugin_contract() {
    let brave_default =
        web_search_entry(&|| Some(WebSearchResource::brave(key("bsa-direct-secret"))))
            .expect("brave default entry");
    assert_eq!(
        brave_default,
        json!({
            "version": 1,
            "provider": "brave",
            "base_url": DEFAULT_BRAVE_BASE_URL,
            "api_key": "bsa-direct-secret",
        })
    );
    let round_tripped =
        WebSearchResource::from_resources_json(&json!({ WEB_SEARCH: brave_default }).to_string())
            .expect("brave entry parses back");
    assert_eq!(round_tripped.rate_limit(), None);
    assert!(!format!("{round_tripped:?}").contains("bsa-direct-secret"));

    let brave_custom = web_search_entry(&|| {
        Some(
            WebSearchResource::brave(key("bsa-custom-secret"))
                .with_base_url("http://127.0.0.1:9911/res/v1/")
                .expect("base_url")
                .with_max_rps(2.5)
                .expect("max_rps"),
        )
    })
    .expect("brave custom entry");
    assert_eq!(
        brave_custom,
        json!({
            "version": 1,
            "provider": "brave",
            "base_url": "http://127.0.0.1:9911/res/v1",
            "api_key": "bsa-custom-secret",
            "max_rps": 2.5,
        })
    );
    let parsed_custom =
        WebSearchResource::from_resources_json(&json!({ WEB_SEARCH: brave_custom }).to_string())
            .expect("custom brave entry parses back");
    assert_eq!(
        parsed_custom.rate_limit(),
        Some(RateLimit::per_second(2.5).expect("2.5 rps"))
    );

    assert_eq!(web_search_entry(&|| None), None);
}

/// One hour, far longer than a test may wait in real time.
const HOUR: Duration = Duration::from_secs(3600);

#[tokio::test(start_paused = true)]
async fn a_sleep_ends_once_tokios_clock_has_advanced_by_its_duration() {
    let start = Instant::now();
    TokioTimer.sleep(HOUR).await;
    let slept = start.elapsed();
    assert!(slept >= HOUR, "the sleep ended early: {slept:?}");
    assert!(
        slept < Duration::from_secs(3601),
        "the sleep ended late: {slept:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_sleep_is_still_pending_one_second_before_its_duration_ends() {
    let early = tokio::time::timeout(Duration::from_secs(3599), TokioTimer.sleep(HOUR)).await;
    assert!(
        early.is_err(),
        "a sleep of one hour ended within 59 minutes and 59 seconds"
    );
}

/// The name the test's Host finds its prompt by.
const PROMPT: &str = "waits.md";

/// A prompt whose main section waits one hour for a task that waits
/// on its inbox, so the wait's timer fires first. The main section
/// then sends the task its message and waits for it again, untimed.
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

/// Whether `record` is the effect record of a timer.
fn is_timer_effect(record: &Record) -> bool {
    record.kind == RecordKind::Effect && record.payload.get("Timer").is_some()
}

#[tokio::test(start_paused = true)]
async fn a_prompts_timed_wait_ends_on_the_stock_timer_of_its_run() {
    let host = Host::builder(FindTextPrompt::new(PROMPT, WAITS_AN_HOUR)).build();
    let prompt = host.parse(PROMPT).expect("the prompt parses");
    let recorder = Arc::new(MemoryRecorder::new());
    let setup = RunSetup::new(
        recorder.clone(),
        Arc::new(OfflineInferenceBroker),
        Arc::new(TokioTimer),
    );
    let start = Instant::now();

    let report = Harness::new(host, prompt, setup)
        .run()
        .await
        .expect("the recorder takes the run");

    assert_eq!(
        report.result,
        Ok("true|true|go".to_owned()),
        "the timed wait returns nil when its timer fires first, and the untimed wait \
         then takes the task"
    );
    let waited = start.elapsed();
    assert!(
        waited >= HOUR,
        "the run ended before tokio's clock advanced by the wait's hour: {waited:?}"
    );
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
    assert_eq!(
        answer.payload,
        json!("Timer"),
        "a fired timer is answered as a timer, not dropped"
    );
}
