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
use runvil_journal::{
    ForkPoint, Journal, JournalError, Launch, RecordObserver, RunStatus, StopCondition,
    section_timeline,
};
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
