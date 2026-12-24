use std::borrow::Cow;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use runvil::effect::Round;
use runvil::event::Event;
use runvil::harness::{
    FindTextPrompt, InferenceBroker, OfflineBroker, PieceSink, Record, RecordKind, RunId, RunMeta,
    Timer,
};
use runvil::metrics::{CallMetrics, ClientTiming, Usage};
use runvil::model::{
    Completion, CompletionOptions, CompletionResult, Message, ModelBinding, ModelCatalog, ModelId,
    ModelInfo, ThinkingMode,
};
use runvil::packs::PackId;
use runvil::plugin::{Pack, PackFactory, PackInfo, ToolContext};
use runvil::{
    BoxFuture, Error, ErrorCode, Harness, Host, PluginSet, Timestamp, ToolId, ToolInfo, ToolOutput,
};
use runvil_journal::{
    ForkPoint, Journal, JournalError, Launch, RecordObserver, RunStatus, Session, StopCondition,
    section_timeline,
};
use serde_json::{Value, json};
use tokio::sync::Barrier;
use tokio::time::timeout;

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

const ECHO: &str = "\
---
name: tool
description: Calls a custom Pack
runvil: 0
uses:
  - acme/echo
---

## Run

```lua
return tools.call('echo/say', { v = args.text })
```
";

struct EchoFactory {
    calls: Arc<AtomicUsize>,
    barrier: Arc<Barrier>,
}

impl PackFactory for EchoFactory {
    fn new_pack(&self, id: &PackId) -> Result<Arc<dyn Pack>, Error> {
        Ok(Arc::new(EchoPack {
            calls: Arc::clone(&self.calls),
            barrier: Arc::clone(&self.barrier),
            info: echo_tool(id)?,
        }))
    }

    fn tool_info(&self, id: &PackId) -> Result<Vec<ToolInfo>, Error> {
        Ok(vec![echo_tool(id)?])
    }

    fn help(&self, _id: &PackId) -> Result<Option<Cow<'static, str>>, Error> {
        Ok(Some(Cow::Borrowed("# Echo Pack notes")))
    }

    fn tool_help(&self, _id: &PackId, tool: &str) -> Result<Option<Cow<'static, str>>, Error> {
        Ok(Some(Cow::Owned(format!("# Notes for {tool}"))))
    }
}

fn echo_tool(id: &PackId) -> Result<ToolInfo, Error> {
    Ok(ToolId::parse(&format!("{id}/say"))?.into_tool_info(
        "Echo the input",
        json!({ "type": "object", "properties": { "v": { "type": "string" } } }),
    ))
}

struct EchoPack {
    calls: Arc<AtomicUsize>,
    barrier: Arc<Barrier>,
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
        Box::pin(async move {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            self.barrier.wait().await;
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

fn echo_launch(text: &str) -> Launch {
    Launch {
        prompt: String::from("tool.md"),
        args: json!({ "text": text }).to_string(),
        model: None,
    }
}

#[tokio::test]
async fn shared_host_records_and_replays_concurrent_sessions_independently() {
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = EchoFactory {
        calls: Arc::clone(&calls),
        barrier: Arc::new(Barrier::new(2)),
    };
    let (plugins, _) = PluginSet::builder()
        .with_rust_plugin(move |registry| registry.insert(PackInfo::new("acme/echo"), factory))
        .build();
    let host = Host::builder(FindTextPrompt::new("tool.md", ECHO))
        .with_plugins(plugins)
        .build();
    let prompt = host.parse("tool.md").unwrap();
    let run = |session: &Session| {
        let setup = session
            .setup(CountingBroker::new().0, Arc::new(FixedTimer))
            .unwrap();
        assert!(setup.pack_wrapper.is_none());
        let harness = Harness::new(
            Arc::clone(&host),
            Arc::clone(&prompt),
            setup.pack_wrapper(session.pack_wrapper()),
        );
        session.bind_control(harness.control()).unwrap();
        harness.run()
    };
    let left = Journal::open(Path::new(":memory:")).await.unwrap();
    let right = Journal::open(Path::new(":memory:")).await.unwrap();
    let a = left.start(echo_launch("left"));
    let b = right.start(echo_launch("right"));
    let (first, second) = timeout(Duration::from_secs(10), async {
        tokio::join!(run(&a), run(&b))
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    for (journal, report, text) in [(left, first, "left"), (right, second, "right")] {
        let report = report.unwrap();
        let output = report.result.unwrap();
        assert!(output.ends_with(&format!(":{text}")));
        let records = journal.records(report.run_id).await.unwrap();
        let answers = records
            .iter()
            .filter(|r| r.kind == RecordKind::Answer)
            .filter_map(|r| r.payload.pointer("/ToolCall/Ok/text"))
            .collect::<Vec<_>>();
        assert_eq!(answers, [&json!(output)]);
        let replay = journal
            .fork(report.run_id, ForkPoint::PauseOrEnd, None)
            .await
            .unwrap();
        let replayed = timeout(Duration::from_secs(10), run(&replay))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replayed.result.unwrap(), output);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn wrap_packs_wraps_previously_registered_plugins_and_records_tool_calls() {
    let path = journal_path("debug_wrap_packs");
    let journal = Journal::open(&path).await.unwrap();
    let session = journal.start(echo_launch("hi"));
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let factory = EchoFactory {
        calls: Arc::clone(&tool_calls),
        barrier: Arc::new(Barrier::new(1)),
    };
    let wrap = session.clone();
    let host = Host::builder(FindTextPrompt::new("tool.md", ECHO))
        .with_rust_plugin(move |registry| registry.insert(PackInfo::new("acme/echo"), factory))
        .with_rust_plugin(move |registry| wrap.wrap_packs(registry))
        .build();
    assert!(
        host.help(&["echo".into()])
            .unwrap()
            .contains("Echo Pack notes")
    );
    let tool_help = host.help(&["echo/say".into()]).unwrap();
    assert!(tool_help.contains("Echo the input"));
    assert!(tool_help.contains("Notes for say"));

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
async fn next_effect_identifies_a_prompt_store_write() {
    let path = journal_path("debug_store_effect");
    let journal = Journal::open(&path).await.unwrap();
    let session = journal.start(Launch {
        prompt: String::from("store.md"),
        args: String::from("{}"),
        model: None,
    });
    session.set_stop_condition(StopCondition::NextEffect { task_id: None });
    let (broker, _) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer)).unwrap();
    let source = r#"---
name: store
description: Step a write
runvil: 0
---

## Write

```lua
store.write("msg", "hello")
return "done"
```
"#;
    let host = Host::builder(FindTextPrompt::new("store.md", source)).build();
    let parsed = host.parse("store.md").unwrap();
    let harness = Harness::new(host, parsed, setup);
    session.bind_control(harness.control()).unwrap();
    let report = harness.run().await.unwrap();
    assert!(report.result.is_err());
    let hit = session.breakpoint_hit().expect("write should pause");
    assert!(
        hit.reason.starts_with("stepped vfs effect "),
        "{}",
        hit.reason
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

#[tokio::test]
async fn fork_replays_steps_1_and_2_then_runs_edited_step_3_live() {
    let path = journal_path("debug_fork_edit_step3");
    let journal = Journal::open(&path).await.unwrap();

    // Run 1: run the full 3-step pipeline (3 live LLM calls).
    let session1 = journal.start(Launch {
        prompt: String::from("pipe.md"),
        args: String::from("{}"),
        model: None,
    });
    let (broker1, calls1) = CountingBroker::new();
    let setup1 = session1.setup(broker1, Arc::new(FixedTimer)).unwrap();
    let wrap1 = session1.clone();
    let host1 = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |registry| wrap1.wrap_packs(registry))
        .build();
    let parsed1 = host1.parse("pipe.md").unwrap();
    let harness1 = Harness::new(host1, parsed1, setup1);
    session1.bind_control(harness1.control()).unwrap();

    let report1 = harness1.run().await.unwrap();
    let out1 = report1.result.unwrap();
    assert_eq!(calls1.load(Ordering::SeqCst), 3);
    assert!(out1.contains("s3:"), "{out1}");
    let run1_records = journal.records(report1.run_id).await.unwrap();

    // Now edit Step3 so it reads both Step1 and Step2 store files and sends a new prompt.
    let edited_pipeline = "\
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
local from_s1 = store.read('s1.md')
local from_s2 = store.read('s2.md')
local r3 = models.infer('EDITED-s3')
store.write('s3.md', r3)
return from_s1 .. '|' .. from_s2 .. '|' .. r3
```
";

    // Run 2: fork Run 1 after Step2. Steps 1 and 2 must replay with 0 LLM calls; Step3 runs live.
    let session2 = journal
        .fork(
            report1.run_id,
            ForkPoint::AfterSection {
                section: String::from("Step2"),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .await
        .unwrap();
    let observer2 = Arc::new(RecordingObserver::default());
    session2.set_observer(Arc::clone(&observer2) as Arc<dyn RecordObserver>);

    let (broker2, calls2) = CountingBroker::new();
    let setup2 = session2.setup(broker2, Arc::new(FixedTimer)).unwrap();
    let wrap2 = session2.clone();
    let host2 = Host::builder(FindTextPrompt::new("pipe.md", edited_pipeline))
        .with_rust_plugin(move |registry| wrap2.wrap_packs(registry))
        .build();
    let parsed2 = host2.parse("pipe.md").unwrap();
    let harness2 = Harness::new(host2, parsed2, setup2);
    session2.bind_control(harness2.control()).unwrap();

    let report2 = harness2.run().await.unwrap();
    let out2 = report2.result.unwrap();
    assert_ne!(report2.run_id, report1.run_id);
    assert_eq!(calls2.load(Ordering::SeqCst), 1);
    assert_eq!(out2, "reply-1:s1|reply-2:s2:reply-1:s1|reply-1:EDITED-s3");

    // Observer saw replayed prefix records followed by live records.
    {
        let seen = observer2.seen.lock().unwrap();
        assert!(seen.iter().any(|(_, _, replayed, _)| *replayed));
        assert!(seen.iter().any(|(_, _, replayed, _)| !*replayed));
    }

    // Run 1 stays immutable; Run 2 holds the full self-contained trace.
    assert_eq!(journal.records(report1.run_id).await.unwrap(), run1_records);
    let run2_records = journal.records(report2.run_id).await.unwrap();
    assert!(run2_records.len() > 5);
    let run2_info = journal.run_info(report2.run_id).await.unwrap();
    assert_eq!(run2_info.parent_run_id, Some(report1.run_id));
    assert!(run2_info.replayed_records > 0);

    drop(session1);
    drop(session2);
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn step_section_by_section_through_pipeline_with_zero_reexecution() {
    let path = journal_path("debug_step_loop");
    let journal = Journal::open(&path).await.unwrap();

    // Step 1: pause after first section (Step1).
    let s1 = journal.start(Launch {
        prompt: String::from("pipe.md"),
        args: String::from("{}"),
        model: None,
    });
    s1.set_stop_condition(StopCondition::NextSection { task_id: None });
    let (b1, c1) = CountingBroker::new();
    let setup1 = s1.setup(b1, Arc::new(FixedTimer)).unwrap();
    let w1 = s1.clone();
    let h1 = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |reg| w1.wrap_packs(reg))
        .build();
    let p1 = h1.parse("pipe.md").unwrap();
    let har1 = Harness::new(h1, p1, setup1);
    s1.bind_control(har1.control()).unwrap();
    let r1 = har1.run().await.unwrap();
    assert!(r1.result.is_err());
    assert_eq!(c1.load(Ordering::SeqCst), 1);
    assert_eq!(
        s1.breakpoint_hit().unwrap().section.as_deref(),
        Some("Step1")
    );

    // Step 2: fork at pause point, step one more section (Step2).
    let s2 = journal
        .fork(r1.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    s2.set_stop_condition(StopCondition::NextSection { task_id: None });
    let (b2, c2) = CountingBroker::new();
    let setup2 = s2.setup(b2, Arc::new(FixedTimer)).unwrap();
    let w2 = s2.clone();
    let h2 = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |reg| w2.wrap_packs(reg))
        .build();
    let p2 = h2.parse("pipe.md").unwrap();
    let har2 = Harness::new(h2, p2, setup2);
    s2.bind_control(har2.control()).unwrap();
    let r2 = har2.run().await.unwrap();
    assert!(r2.result.is_err());
    assert_eq!(c2.load(Ordering::SeqCst), 1);
    assert_eq!(
        s2.breakpoint_hit().unwrap().section.as_deref(),
        Some("Step2")
    );

    // Continue: fork at pause point, no breakpoint -> runs Step3 and finishes.
    let s3 = journal
        .fork(r2.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    let (b3, c3) = CountingBroker::new();
    let setup3 = s3.setup(b3, Arc::new(FixedTimer)).unwrap();
    let w3 = s3.clone();
    let h3 = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |reg| w3.wrap_packs(reg))
        .build();
    let p3 = h3.parse("pipe.md").unwrap();
    let har3 = Harness::new(h3, p3, setup3);
    s3.bind_control(har3.control()).unwrap();
    let r3 = har3.run().await.unwrap();
    assert_eq!(c3.load(Ordering::SeqCst), 1);
    assert_eq!(r3.result.unwrap(), "reply-1:s3:reply-1:s2:reply-1:s1");

    // Missing section fork point returns ForkPointNotFound.
    let missing = journal
        .fork(
            r3.run_id,
            ForkPoint::BeforeSection {
                section: String::from("NoSuchSection"),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .await;
    assert!(matches!(
        missing,
        Err(JournalError::ForkPointNotFound { .. })
    ));

    drop(s1);
    drop(s2);
    drop(s3);
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn materializes_stores_exports_to_disk_and_reports_run_info_and_timeline() {
    let path = journal_path("debug_materialize_and_inspect");
    let journal = Journal::open(&path).await.unwrap();

    // Parent prompt writes store files and executes a child prompt with its own isolated store.
    let parent_src = "\
---
name: parent
description: Parent with child store
runvil: 0
prompts: [child.md]
---

## Stage1

```lua
store.write('drafts/plan.md', 'v1')
store.append('drafts/plan.md', '\\nv2')
store.str_replace('drafts/plan.md', 'v2', 'v2-final')
local child_out = execute('child.md', {})
store.write('summary.md', child_out)
```

## Stage2

```lua
store.write('final.md', store.read('summary.md') .. ':done')
return store.read('final.md')
```
";
    let child_src = "\
---
name: child
description: Child prompt
runvil: 0
---

## Run

```lua
store.write('child_note.md', 'from-child')
return store.read('child_note.md')
```
";
    let mut prompts = runvil::harness::PromptSet::new();
    prompts.insert("parent.md", parent_src);
    prompts.insert("child.md", child_src);

    let session = journal.start(Launch {
        prompt: String::from("parent.md"),
        args: String::from("{}"),
        model: None,
    });
    let (broker, _) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer)).unwrap();
    let wrap = session.clone();
    let host = Host::builder(Arc::new(prompts))
        .with_rust_plugin(move |reg| wrap.wrap_packs(reg))
        .build();
    let parsed = host.parse("parent.md").unwrap();
    let harness = Harness::new(host, parsed, setup);
    session.bind_control(harness.control()).unwrap();

    let report = harness.run().await.unwrap();
    assert_eq!(report.result.unwrap(), "from-child:done");

    // Inspect runs list and run_info.
    let runs = journal.runs().await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, report.run_id);
    assert_eq!(runs[0].status, RunStatus::Completed);
    assert_eq!(runs[0].parent_run_id, None);
    assert_eq!(runs[0].replayed_records, 0);
    assert!(runs[0].ended_at.is_some());
    assert!(runs[0].record_count > 0);
    let info = journal.run_info(report.run_id).await.unwrap();
    assert_eq!(info, runs[0]);

    // Check section timeline and time-travel materialization at end of Stage1.
    let records = journal.records(report.run_id).await.unwrap();
    let timeline = section_timeline(&records);
    let stage1 = timeline
        .iter()
        .find(|span| span.task_id == "0" && span.section == "Stage1")
        .expect("Stage1 span");
    assert!(stage1.store_writes >= 4);
    let stage1_end = stage1.end_seq.expect("Stage1 finished") + 1;

    let at_stage1 = journal
        .materialize(report.run_id, Some(stage1_end))
        .await
        .unwrap();
    assert_eq!(at_stage1.stores["0"]["drafts/plan.md"], b"v1\nv2-final");
    assert_eq!(at_stage1.stores["0"]["summary.md"], b"from-child");
    assert!(!at_stage1.stores["0"].contains_key("final.md"));

    // Full materialization includes Stage2 and child store.
    let full = journal.materialize(report.run_id, None).await.unwrap();
    assert_eq!(full.stores["0"]["final.md"], b"from-child:done");
    let child_store = full
        .stores
        .iter()
        .find(|(chain, _)| chain.as_str() != "0")
        .expect("child store should exist");
    assert_eq!(child_store.1["child_note.md"], b"from-child");

    // Export to disk and verify exported files exist with exact content.
    let dump_dir = path.parent().unwrap().join("exported");
    let exported = full.export(&dump_dir).unwrap();
    assert!(exported.len() >= 4);
    assert_eq!(
        std::fs::read_to_string(dump_dir.join("store/0/drafts/plan.md")).unwrap(),
        "v1\nv2-final"
    );
    assert_eq!(
        std::fs::read_to_string(dump_dir.join("store/0/final.md")).unwrap(),
        "from-child:done"
    );

    drop(session);
    drop(journal);
    remove(&path);
}

struct PendingLiveBroker {
    entered: Arc<tokio::sync::Notify>,
}

impl InferenceBroker for PendingLiveBroker {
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
        _messages: Vec<Message>,
        _tools: Vec<Arc<ToolInfo>>,
        _options: CompletionOptions,
        _round: Round,
        _on_piece: Option<PieceSink>,
    ) -> BoxFuture<'static, Result<Box<Completion>, Error>> {
        let entered = Arc::clone(&self.entered);
        Box::pin(async move {
            entered.notify_waiters();
            std::future::pending().await
        })
    }
}

struct StopDuringReplayObserver {
    control: Mutex<Option<runvil::RunControl>>,
    fired: AtomicUsize,
}

impl RecordObserver for StopDuringReplayObserver {
    fn on_record(
        &self,
        _run: RunId,
        _seq: u64,
        record: &Record,
        _event: Option<&Event>,
        replayed: bool,
    ) {
        if replayed
            && record.payload.get("Chat").is_some()
            && self.fired.fetch_add(1, Ordering::SeqCst) == 0
            && let Some(control) = self.control.lock().unwrap().as_ref()
        {
            control.stop_round();
        }
    }
}

async fn run_pipeline(journal: &Journal) -> runvil::RunReport {
    let session = journal.start(Launch {
        prompt: String::from("pipe.md"),
        args: String::from("{}"),
        model: None,
    });
    let (broker, _) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer)).unwrap();
    let wrap = session.clone();
    let host = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |reg| wrap.wrap_packs(reg))
        .build();
    let parsed = host.parse("pipe.md").unwrap();
    let harness = Harness::new(host, parsed, setup);
    session.bind_control(harness.control()).unwrap();
    harness.run().await.unwrap()
}

#[tokio::test]
async fn fork_that_diverges_mid_replay_closes_as_failed_and_unblocks_next_start() {
    let path = journal_path("debug_fork_diverges_closes");
    let journal = Journal::open(&path).await.unwrap();

    let parent = run_pipeline(&journal).await;
    assert_eq!(parent.run_id.get(), 1);
    assert!(parent.result.is_ok());

    let diverged_step1 = THREE_STEP_PIPELINE.replace("models.infer('s1')", "models.infer('DIFF')");
    let fork_session = journal
        .fork(
            parent.run_id,
            ForkPoint::AfterSection {
                section: String::from("Step2"),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .await
        .unwrap();
    let observer = Arc::new(RecordingObserver::default());
    fork_session.set_observer(Arc::clone(&observer) as Arc<dyn RecordObserver>);

    let (broker, calls) = CountingBroker::new();
    let setup = fork_session.setup(broker, Arc::new(FixedTimer)).unwrap();
    let wrap = fork_session.clone();
    let host = Host::builder(FindTextPrompt::new("pipe.md", diverged_step1))
        .with_rust_plugin(move |reg| wrap.wrap_packs(reg))
        .build();
    let parsed = host.parse("pipe.md").unwrap();
    let harness = Harness::new(host, parsed, setup);
    fork_session.bind_control(harness.control()).unwrap();

    let err = harness.run().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::RecorderFailed);
    assert!(err.message.contains("replay diverged"), "{}", err.message);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(observer.started.load(Ordering::SeqCst), 1);
    assert_eq!(observer.ended.load(Ordering::SeqCst), 1);

    let fork_id = fork_session.run_id().expect("fork run id assigned");
    assert_eq!(fork_id.get(), 2);
    assert_eq!(journal.unfinished().await.unwrap(), None);

    let fork_info = journal.run_info(fork_id).await.unwrap();
    assert_eq!(fork_info.status, RunStatus::Failed);
    assert!(fork_info.ended_at.is_some());
    assert_eq!(fork_info.parent_run_id, Some(parent.run_id));
    assert!(
        fork_info
            .result
            .as_deref()
            .is_some_and(|msg| msg.contains("replay diverged")),
        "{:?}",
        fork_info.result
    );

    // Immediate subsequent journal.start succeeds without Unfinished(2).
    let next = run_pipeline(&journal).await;
    assert_eq!(next.run_id.get(), 3);
    assert!(next.result.is_ok());

    drop(fork_session);
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn fork_aborted_by_early_ending_stop_divergence_stops_differ_or_drop_closes_as_failed() {
    let path = journal_path("debug_fork_early_aborts");
    let journal = Journal::open(&path).await.unwrap();

    let parent = run_pipeline(&journal).await;
    assert_eq!(parent.run_id.get(), 1);

    // 1. Shared::ending failure (broker fails catalog fetch before prefix replays).
    let fork_ending = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    let setup_ending = fork_ending
        .setup(Arc::new(OfflineBroker), Arc::new(FixedTimer))
        .unwrap();
    let wrap_ending = fork_ending.clone();
    let host_ending = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |reg| wrap_ending.wrap_packs(reg))
        .build();
    let parsed_ending = host_ending.parse("pipe.md").unwrap();
    let harness_ending = Harness::new(host_ending, parsed_ending, setup_ending);
    fork_ending.bind_control(harness_ending.control()).unwrap();

    let err_ending = harness_ending.run().await.unwrap_err();
    assert_eq!(err_ending.code, ErrorCode::RecorderFailed);
    assert!(
        err_ending
            .message
            .contains("so the journal marks the forked run failed"),
        "{}",
        err_ending.message
    );
    assert!(!err_ending.message.contains("keeps the run open"));
    let ending_id = fork_ending.run_id().unwrap();
    assert_eq!(
        journal.run_info(ending_id).await.unwrap().status,
        RunStatus::Failed
    );
    assert_eq!(journal.unfinished().await.unwrap(), None);

    // 2. Shared::stopped divergence (unrecorded stop raised mid-replay).
    let fork_stop = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    let stop_observer = Arc::new(StopDuringReplayObserver {
        control: Mutex::new(None),
        fired: AtomicUsize::new(0),
    });
    fork_stop.set_observer(Arc::clone(&stop_observer) as Arc<dyn RecordObserver>);
    let (broker_stop, _) = CountingBroker::new();
    let setup_stop = fork_stop.setup(broker_stop, Arc::new(FixedTimer)).unwrap();
    let wrap_stop = fork_stop.clone();
    let host_stop = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |reg| wrap_stop.wrap_packs(reg))
        .build();
    let parsed_stop = host_stop.parse("pipe.md").unwrap();
    let harness_stop = Harness::new(host_stop, parsed_stop, setup_stop);
    let ctrl_stop = harness_stop.control();
    *stop_observer.control.lock().unwrap() = Some(ctrl_stop.clone());
    fork_stop.bind_control(ctrl_stop).unwrap();

    let err_stop = harness_stop.run().await.unwrap_err();
    assert_eq!(err_stop.code, ErrorCode::RecorderFailed);
    assert!(
        err_stop.message.contains("is not one the journal holds"),
        "{}",
        err_stop.message
    );
    let stop_id = fork_stop.run_id().unwrap();
    assert_eq!(
        journal.run_info(stop_id).await.unwrap().status,
        RunStatus::Failed
    );
    assert_eq!(journal.unfinished().await.unwrap(), None);

    // 3. Dropped future mid-flight (prefix replays, then live chat pends and task aborts).
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut notified = Box::pin(entered.notified());
    notified.as_mut().enable();
    let fork_drop = journal
        .fork(
            parent.run_id,
            ForkPoint::AfterSection {
                section: String::from("Step1"),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .await
        .unwrap();
    let setup_drop = fork_drop
        .setup(
            Arc::new(PendingLiveBroker {
                entered: Arc::clone(&entered),
            }),
            Arc::new(FixedTimer),
        )
        .unwrap();
    let wrap_drop = fork_drop.clone();
    let host_drop = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |reg| wrap_drop.wrap_packs(reg))
        .build();
    let parsed_drop = host_drop.parse("pipe.md").unwrap();
    let harness_drop = Harness::new(host_drop, parsed_drop, setup_drop);
    fork_drop.bind_control(harness_drop.control()).unwrap();

    let task = tokio::spawn(async move { harness_drop.run().await });
    notified.await;
    let drop_id = fork_drop.run_id().unwrap();
    assert_eq!(
        journal.unfinished().await.unwrap().map(|(id, _)| id),
        Some(drop_id)
    );
    task.abort();
    let _ = task.await;

    assert_eq!(journal.unfinished().await.unwrap(), None);
    assert_eq!(
        journal.run_info(drop_id).await.unwrap().status,
        RunStatus::Failed
    );

    // 4. DriveError::StopsDiffer before end_run (mismatched stop check in parent stops).
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "INSERT INTO stops (run_id, position, ordinal, place, dropped) VALUES (?1, 0, 1, 'after_step', 0)",
        [parent.run_id.get()],
    )
    .unwrap();
    drop(conn);

    let fork_differ = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    let (broker_differ, _) = CountingBroker::new();
    let setup_differ = fork_differ
        .setup(broker_differ, Arc::new(FixedTimer))
        .unwrap();
    let wrap_differ = fork_differ.clone();
    let host_differ = Host::builder(FindTextPrompt::new("pipe.md", THREE_STEP_PIPELINE))
        .with_rust_plugin(move |reg| wrap_differ.wrap_packs(reg))
        .build();
    let parsed_differ = host_differ.parse("pipe.md").unwrap();
    let harness_differ = Harness::new(host_differ, parsed_differ, setup_differ);
    fork_differ.bind_control(harness_differ.control()).unwrap();

    let err_differ = harness_differ.run().await.unwrap_err();
    assert_eq!(err_differ.code, ErrorCode::RecorderFailed);
    assert!(
        err_differ.message.contains("differs from the stop"),
        "{}",
        err_differ.message
    );
    let differ_id = fork_differ.run_id().unwrap();
    assert_eq!(
        journal.run_info(differ_id).await.unwrap().status,
        RunStatus::Failed
    );
    assert_eq!(journal.unfinished().await.unwrap(), None);

    // Next fresh start still succeeds cleanly.
    let next = run_pipeline(&journal).await;
    assert!(next.result.is_ok());

    drop(fork_ending);
    drop(fork_stop);
    drop(fork_drop);
    drop(fork_differ);
    drop(journal);
    remove(&path);
}

struct MetricsBroker {
    calls: Arc<AtomicUsize>,
}

impl MetricsBroker {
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

impl InferenceBroker for MetricsBroker {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        let window = NonZeroU32::new(131_072).unwrap();
        let catalog = ModelCatalog::new([ModelInfo::new(
            ModelId::gateway(MODEL).unwrap(),
            "stub",
            window,
            ThinkingMode::Switchable,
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
        let n_u32 = u32::try_from(n).unwrap_or(1);
        let prompt_hint = messages
            .last()
            .map(|msg| msg.content().to_owned())
            .unwrap_or_default();
        Box::pin(async move {
            let prompt_tokens = 1_000 * n_u32;
            let cached_tokens = 600 * n_u32;
            let completion_tokens = 200 * n_u32;
            let reasoning_tokens = 100 * n_u32;
            let usage = Usage::new(
                prompt_tokens,
                completion_tokens,
                prompt_tokens + completion_tokens,
            )
            .with_cached_tokens(Some(cached_tokens))
            .with_reasoning_tokens(Some(reasoning_tokens));
            let client = ClientTiming::new(500.0 * f64::from(n_u32)).with_ttft_ms(Some(100.0));
            let metrics = CallMetrics::new()
                .with_usage(Some(usage))
                .with_client(Some(client));
            let reply = format!("m-{n}:{prompt_hint}");
            Completion::from_result(CompletionResult::Text(reply), MODEL)
                .map(|c| Box::new(c.with_metrics(metrics)))
        })
    }
}

#[tokio::test]
async fn stored_records_and_usage_report_preserve_metrics_across_fanout_and_fork_replay() {
    let path = journal_path("debug_usage_report_fanout_fork");
    let journal = Journal::open(&path).await.unwrap();

    let prompt_v1 = "\
---
name: fan_synth
description: Fanout plus synthesis
runvil: 0
---

## Gather

```lua
local res = tasks.fanout('../Worker', { 'a', 'b', 'c' })
local parts = {}
for i, r in ipairs(res) do
  parts[i] = r.text
end
var.gathered = table.concat(parts, '|')
```

## Synthesis

```lua
return models.infer('synth-v1:' .. var.gathered)
```

## Worker

```lua
return models.infer('arm:' .. item)
```
";

    let s1 = journal.start(Launch {
        prompt: String::from("fan_synth.md"),
        args: String::from("{}"),
        model: None,
    });
    let (b1, calls1) = MetricsBroker::new();
    let setup1 = s1.setup(b1, Arc::new(FixedTimer)).unwrap();
    let w1 = s1.clone();
    let h1 = Host::builder(FindTextPrompt::new("fan_synth.md", prompt_v1))
        .with_rust_plugin(move |reg| w1.wrap_packs(reg))
        .build();
    let p1 = h1.parse("fan_synth.md").unwrap();
    let har1 = Harness::new(h1, p1, setup1);
    s1.bind_control(har1.control()).unwrap();
    let rep1 = har1.run().await.unwrap();
    assert!(rep1.result.is_ok());
    assert_eq!(calls1.load(Ordering::SeqCst), 4);

    let stored1 = journal.stored_records(rep1.run_id).await.unwrap();
    let chat_answers_with_metrics = stored1.iter().filter(|sr| sr.metrics().is_some()).count();
    assert_eq!(chat_answers_with_metrics, 4);

    let usage1 = journal.usage_report(rep1.run_id, None, None).await.unwrap();
    assert_eq!(usage1.totals.calls, 4);
    assert_eq!(usage1.replayed_calls, 0);
    assert_eq!(usage1.live_calls, 4);
    // Calls 1..=4: sum(n) = 10 -> prompt = 10_000, cached = 6_000, uncached = 4_000, out = 2_000, reasoning = 1_000
    assert_eq!(usage1.totals.prompt_tokens, 10_000);
    assert_eq!(usage1.totals.cached_tokens, 6_000);
    assert_eq!(usage1.totals.uncached_prompt_tokens, 4_000);
    assert_eq!(usage1.totals.completion_tokens, 2_000);
    assert_eq!(usage1.totals.reasoning_tokens, 1_000);
    assert_eq!(usage1.totals.total_tokens, 12_000);
    assert!((usage1.totals.model_ms - 5_000.0).abs() < 1e-6);
    assert!((usage1.totals.max_call_ms - 2_000.0).abs() < 1e-6);

    let worker_sec = usage1
        .sections
        .iter()
        .find(|sec| sec.section == "Worker")
        .expect("Worker section present");
    assert_eq!(worker_sec.tasks, 3);
    assert_eq!(worker_sec.spans, 3);
    assert_eq!(worker_sec.usage.calls, 3);

    // Fork Run 1 after Gather (which finished after all 3 Worker arms completed),
    // editing Synthesis so only Synthesis runs live (1 live broker call, 3 replayed).
    let prompt_v2 = prompt_v1.replace("synth-v1:", "synth-v2:");
    let s2 = journal
        .fork(
            rep1.run_id,
            ForkPoint::AfterSection {
                section: String::from("Gather"),
                task_id: Some(String::from("0")),
                occurrence: 1,
            },
            None,
        )
        .await
        .unwrap();
    let (b2, calls2) = MetricsBroker::new();
    let setup2 = s2.setup(b2, Arc::new(FixedTimer)).unwrap();
    let w2 = s2.clone();
    let h2 = Host::builder(FindTextPrompt::new("fan_synth.md", prompt_v2))
        .with_rust_plugin(move |reg| w2.wrap_packs(reg))
        .build();
    let p2 = h2.parse("fan_synth.md").unwrap();
    let har2 = Harness::new(h2, p2, setup2);
    s2.bind_control(har2.control()).unwrap();
    let rep2 = har2.run().await.unwrap();
    assert!(rep2.result.unwrap().contains("synth-v2:"));
    assert_eq!(calls2.load(Ordering::SeqCst), 1);

    let stored2 = journal.stored_records(rep2.run_id).await.unwrap();
    assert_eq!(
        stored2.iter().filter(|sr| sr.metrics().is_some()).count(),
        4
    );

    let usage2 = journal.usage_report(rep2.run_id, None, None).await.unwrap();
    assert_eq!(usage2.totals.calls, 4);
    assert_eq!(usage2.replayed_calls, 3);
    assert_eq!(usage2.live_calls, 1);
    // Replayed calls 1,2,3 (sum=6) + new live call 1 (n=1) -> sum(n) = 7
    assert_eq!(usage2.totals.prompt_tokens, 7_000);
    assert_eq!(usage2.totals.cached_tokens, 4_200);
    assert_eq!(usage2.totals.uncached_prompt_tokens, 2_800);
    assert_eq!(usage2.totals.completion_tokens, 1_400);
    assert_eq!(usage2.totals.reasoning_tokens, 700);

    drop(s1);
    drop(s2);
    drop(journal);
    remove(&path);
}
