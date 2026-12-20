use std::num::NonZeroU32;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use runvil::effect::Round;
use runvil::event::Event;
use runvil::harness::{
    FindTextPrompt, InferenceBroker, PieceSink, Record, RecordKind, RunId, RunMeta, Timer,
};
use runvil::model::{
    Completion, CompletionOptions, CompletionResult, Message, ModelBinding, ModelCatalog, ModelId,
    ModelInfo, ThinkingMode,
};
use runvil::packs::PackId;
use runvil::plugin::{Pack, PackInfo, ToolContext};
use runvil::{BoxFuture, Error, Harness, Host, Timestamp, ToolId, ToolInfo, ToolOutput};
use runvil_journal::{Journal, Launch, RecordObserver, StopCondition};
use serde_json::{Value, json};

use crate::support::{MODEL, journal_path, remove};

struct CountingBroker {
    calls: Arc<AtomicUsize>,
}

impl CountingBroker {
    fn new() -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                calls: Arc::clone(&calls),
            }),
            calls,
        )
    }
}

impl InferenceBroker for CountingBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let window = NonZeroU32::new(131_072).unwrap();
        let catalog = ModelCatalog::new([ModelInfo::new(
            ModelId::gateway(MODEL).unwrap(),
            "stub",
            window,
            ThinkingMode::Never,
        )]);
        Box::pin(async move { catalog })
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn chat(
        &self,
        _binding: ModelBinding,
        messages: Vec<Message>,
        _tools: Vec<Arc<ToolInfo>>,
        _options: CompletionOptions,
        _round: Round,
        _on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let prompt_hint = messages
            .last()
            .map(|msg| msg.content().to_owned())
            .unwrap_or_default();
        Box::pin(async move {
            let reply = format!("reply-{n}:{prompt_hint}");
            Completion::from_result(CompletionResult::Text(reply), MODEL).map(Box::new)
        })
    }
}

struct EchoPack {
    calls: Arc<AtomicUsize>,
    info: ToolInfo,
}

impl Pack for EchoPack {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![self.info.clone()]
    }

    fn call<'a>(
        &'a self,
        _cx: ToolContext<'a>,
        args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            let val = args["v"].as_str().unwrap_or("");
            Ok(ToolOutput::trusted(format!("echo-{n}:{val}")))
        })
    }
}

struct FixedTimer;

impl Timer for FixedTimer {
    fn sleep(&self, _duration: std::time::Duration) -> BoxFuture<'static, ()> {
        Box::pin(std::future::ready(()))
    }

    fn now(&self) -> Timestamp {
        Timestamp::from_unix_millis(1_700_000_000_000)
    }
}

type ObservedRow = (u64, String, bool, Option<String>);

#[derive(Default)]
struct RecordingObserver {
    seen: Mutex<Vec<ObservedRow>>,
    started: AtomicUsize,
    ended: AtomicUsize,
}

impl RecordObserver for RecordingObserver {
    fn on_run_start(&self, _run: RunId, _meta: &RunMeta) {
        self.started.fetch_add(1, Ordering::SeqCst);
    }

    fn on_record(
        &self,
        _run: RunId,
        seq: u64,
        record: &Record,
        event: Option<&Event>,
        replayed: bool,
    ) {
        let section = event.map(|ev| ev.section().to_owned());
        self.seen
            .lock()
            .unwrap()
            .push((seq, record.kind.as_str().to_owned(), replayed, section));
    }

    fn on_run_end(&self, _run: RunId, _result: &Result<String, Error>) {
        self.ended.fetch_add(1, Ordering::SeqCst);
    }
}

const THREE_STEP_PIPELINE: &str = "\
---
name: pipe
description: Three step pipeline
runvil: 0
---

## Step1

```lua
local r1 = models.infer('s1')
store.write('s1.md', r1)
var.s1 = r1
```

## Step2

```lua
local r2 = models.infer('s2:' .. var.s1)
store.write('s2.md', r2)
var.s2 = r2
```

## Step3

```lua
local r3 = models.infer('s3:' .. var.s2)
store.write('s3.md', r3)
return r3
```
";

const FANOUT_PROMPT: &str = "\
---
name: fan
description: Fanout test
runvil: 0
---

## Main

```lua
local results = tasks.fanout('../Worker', { 'alpha', 'beta', 'gamma' })
local out = {}
for i, r in ipairs(results) do
  out[i] = r.text
end
return table.concat(out, ',')
```

## Worker

```lua
local reply = models.infer('work:' .. item)
store.write('arm_' .. tostring(sys.index) .. '.md', reply)
return reply
```
";

#[tokio::test]
async fn stop_before_and_after_section_halt_before_next_llm_call() {
    let path = journal_path("debug_before_after");
    let journal = Journal::open(&path).await.unwrap();

    // Stop before Step3: Step1 and Step2 run (2 LLM calls), Step3 never hits broker.
    let first_session = journal.start(Launch {
        prompt: String::from("pipe.md"),
        args: String::from("{}"),
        model: None,
    });
    first_session.set_stop_condition(StopCondition::BeforeSection {
        section: String::from("Step3"),
        task_id: None,
    });
    let observer = Arc::new(RecordingObserver::default());
    first_session.set_observer(Arc::clone(&observer) as Arc<dyn RecordObserver>);

    let (broker, llm_calls) = CountingBroker::new();
    let setup = first_session.setup(broker, Arc::new(FixedTimer)).unwrap();
    let wrap_first = first_session.clone();
    let host = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |registry| wrap_first.wrap_packs(registry))
        .build();
    let parsed = host.parse("pipe.md").unwrap();
    let harness = Harness::new(host, parsed, setup);
    first_session.bind_control(harness.control()).unwrap();

    let report = harness.run().await.unwrap();
    assert!(report.result.is_err());
    assert_eq!(llm_calls.load(Ordering::SeqCst), 2);
    let hit = first_session
        .breakpoint_hit()
        .expect("breakpoint should trigger");
    assert_eq!(
        hit.condition,
        StopCondition::BeforeSection {
            section: String::from("Step3"),
            task_id: None,
        }
    );
    assert_eq!(hit.section.as_deref(), Some("Step3"));
    assert_eq!(observer.started.load(Ordering::SeqCst), 1);
    assert_eq!(observer.ended.load(Ordering::SeqCst), 1);
    assert!(!observer.seen.lock().unwrap().is_empty());

    // Stop after Step1 on a second run: only Step1 runs (1 LLM call).
    let second_session = journal.start(Launch {
        prompt: String::from("pipe.md"),
        args: String::from("{}"),
        model: None,
    });
    second_session.set_stop_condition(StopCondition::AfterSection {
        section: String::from("Step1"),
        task_id: None,
    });
    let (second_broker, second_calls) = CountingBroker::new();
    let second_setup = second_session
        .setup(second_broker, Arc::new(FixedTimer))
        .unwrap();
    let wrap_second = second_session.clone();
    let second_host = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |registry| wrap_second.wrap_packs(registry))
        .build();
    let second_parsed = second_host.parse("pipe.md").unwrap();
    let second_harness = Harness::new(second_host, second_parsed, second_setup);
    second_session
        .bind_control(second_harness.control())
        .unwrap();

    let second_report = second_harness.run().await.unwrap();
    assert!(second_report.result.is_err());
    assert_eq!(second_calls.load(Ordering::SeqCst), 1);
    let second_hit = second_session
        .breakpoint_hit()
        .expect("after Step1 should hit");
    assert_eq!(second_hit.section.as_deref(), Some("Step1"));

    drop(first_session);
    drop(second_session);
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn fanout_task_filter_breakpoint_targets_specific_arm() {
    let path = journal_path("debug_fanout_task");
    let journal = Journal::open(&path).await.unwrap();

    let session = journal.start(Launch {
        prompt: String::from("fan.md"),
        args: String::from("{}"),
        model: None,
    });
    session.set_stop_condition(StopCondition::BeforeSection {
        section: String::from("Worker"),
        task_id: Some(String::from("0.1")),
    });

    let (broker, _llm_calls) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer)).unwrap();
    let wrap = session.clone();
    let host = Host::builder(FindTextPrompt::new("fan.md", FANOUT_PROMPT))
        .with_rust_plugin(move |registry| wrap.wrap_packs(registry))
        .build();
    let parsed = host.parse("fan.md").unwrap();
    let harness = Harness::new(host, parsed, setup);
    session.bind_control(harness.control()).unwrap();

    let report = harness.run().await.unwrap();
    assert!(report.result.is_err());
    let hit = session
        .breakpoint_hit()
        .expect("arm 0.1 breakpoint should hit");
    assert_eq!(hit.task_id, "0.1");
    assert_eq!(hit.section.as_deref(), Some("Worker"));

    drop(session);
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn wrap_packs_wraps_previously_registered_plugins_and_records_tool_calls() {
    let path = journal_path("debug_wrap_packs");
    let journal = Journal::open(&path).await.unwrap();
    let session = journal.start(Launch {
        prompt: String::from("tool.md"),
        args: String::from("{}"),
        model: None,
    });

    let tool_calls = Arc::new(AtomicUsize::new(0));
    let tool_calls_for_pack = Arc::clone(&tool_calls);
    let source = "\
---
name: tool
description: Calls custom pack
runvil: 0
uses:
  - acme/echo
---

## Run

```lua
return tools.call('echo/say', { v = 'hi' })
```
";
    let wrap = session.clone();
    let host = Host::builder(FindTextPrompt::new("tool.md", source))
        .with_rust_plugin(move |registry| {
            let calls = Arc::clone(&tool_calls_for_pack);
            registry.insert(PackInfo::new("acme/echo"), move |pack_id: &PackId| {
                let info = ToolId::parse(&format!("{pack_id}/say"))
                    .unwrap()
                    .into_tool_info(
                        "Echo",
                        json!({ "type": "object", "properties": { "v": { "type": "string" } } }),
                    );
                Ok(Arc::new(EchoPack {
                    calls: Arc::clone(&calls),
                    info,
                }) as Arc<dyn Pack>)
            })
        })
        .with_rust_plugin(move |registry| wrap.wrap_packs(registry))
        .build();

    let (broker, _) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer)).unwrap();
    let parsed = host.parse("tool.md").unwrap();
    let harness = Harness::new(host, parsed, setup);
    session.bind_control(harness.control()).unwrap();

    let report = harness.run().await.unwrap();
    assert_eq!(report.result.unwrap(), "echo-1:hi");
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);

    let records = journal.records(report.run_id).await.unwrap();
    assert!(
        records
            .iter()
            .any(|r| r.kind == RecordKind::Answer && r.payload.get("ToolCall").is_some())
    );

    drop(session);
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn next_effect_breakpoint_stops_after_first_live_answer() {
    let path = journal_path("debug_next_effect");
    let journal = Journal::open(&path).await.unwrap();
    let session = journal.start(Launch {
        prompt: String::from("pipe.md"),
        args: String::from("{}"),
        model: None,
    });
    session.set_stop_condition(StopCondition::NextEffect { task_id: None });

    let (broker, llm_calls) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer)).unwrap();
    let wrap = session.clone();
    let host = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |registry| wrap.wrap_packs(registry))
        .build();
    let parsed = host.parse("pipe.md").unwrap();
    let harness = Harness::new(host, parsed, setup);
    session.bind_control(harness.control()).unwrap();

    let report = harness.run().await.unwrap();
    assert!(report.result.is_err());
    assert_eq!(llm_calls.load(Ordering::SeqCst), 1);
    let hit = session.breakpoint_hit().expect("first effect should pause");
    assert!(hit.reason.contains("chat"), "{}", hit.reason);

    drop(session);
    drop(journal);
    remove(&path);
}
