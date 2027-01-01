use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, OfflineBroker};
use runvil_harness::event::Event;
use runvil_harness::harness::{
    FindTextPrompt, LiveServices, PromptSet, Record, RecordKind, RunId, RunMeta, Timer,
};
use runvil_harness::{Harness, Host, PluginSet, RunSetup};
use runvil_harness_journal::{
    ForkPoint, Journal, JournalError, Launch, RecordObserver, RunStatus, Session, StopCondition,
    section_timeline,
};
use runvil_journal::{ArchiveReader, Position, SqliteJournal};
use runvil_plugin_sdk as sdk;
use runvil_types::{
    BoxFuture, ClientTimings, Error, ErrorCode, InferenceMetrics, ModelCatalog, ModelDescriptor,
    ModelId, ModelRole, StreamEventSink, ThinkingSupport, Timestamp, TokenUsage, ToolId,
};
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify};
use tokio::time::timeout;

use crate::common::Capture;
use crate::fixture::edit_json;
use crate::support::{MODEL, OTHER_MODEL, journal_path, remove};

mod baseline;
mod files;
mod observation;
mod selection;

struct CountingBroker {
    calls: Arc<AtomicUsize>,
    catalogs: AtomicUsize,
}

impl CountingBroker {
    fn new() -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                calls: Arc::clone(&calls),
                catalogs: AtomicUsize::new(0),
            }),
            calls,
        )
    }
}

fn two_models() -> Result<ModelCatalog, Error> {
    let window = NonZeroU32::new(131_072).unwrap();
    ModelCatalog::new([MODEL, OTHER_MODEL].map(|name| {
        ModelDescriptor::new(
            ModelId::new("test", name).unwrap(),
            "stub",
            window,
            ThinkingSupport::Never,
        )
    }))
}

impl runvil_context::InferenceBroker for CountingBroker {
    fn model_selection(&self) -> runvil_types::ModelSelection {
        runvil_types::ModelSelection {
            selected_model: two_models()
                .unwrap()
                .models()
                .first()
                .map(|m| m.id().clone()),
            ..Default::default()
        }
    }

    fn catalog(&self) -> ModelCatalog {
        self.catalogs.fetch_add(1, Ordering::SeqCst);
        two_models().unwrap()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            let prompt_hint = request.messages().last().map_or("", |msg| msg.content());
            let reply = format!("reply-{n}:{prompt_hint}");
            InferenceResponse::text(request.model().name(), reply)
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

struct Echo {
    calls: Arc<AtomicUsize>,
    barrier: Arc<Barrier>,
}

thread_local! {
    static ECHO_LOAD: std::cell::Cell<Option<Echo>> = const { std::cell::Cell::new(None) };
    static ECHO_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Echo {
    fn host(self, name: &str, source: &str) -> Arc<Host> {
        ECHO_LOAD.set(Some(self));
        Host::builder(FindTextPrompt::new(name, source))
            .with_plugin(sdk::entry::<Echo>)
            .build()
    }
}

impl sdk::Plugin for Echo {
    const NAME: &'static str = "echo";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] =
        &[sdk::PackInfo::new("acme/echo").help("# Echo Pack notes")];

    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(ECHO_LOAD.take().unwrap())
    }

    fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        Ok(Box::new(EchoPack {
            calls: Arc::clone(&self.calls),
            sequence: AtomicUsize::new(0),
            barrier: Arc::clone(&self.barrier),
        }))
    }

    fn tools(&self, _: &str) -> Vec<sdk::ToolInfo> {
        vec![echo_tool()]
    }

    fn tool_help(&self, _: &str, tool: &str) -> &'static str {
        assert_eq!(tool, "say");
        "# Notes for say"
    }
}

fn echo_tool() -> sdk::ToolInfo {
    sdk::ToolInfo::new(
        "say",
        "Echo the input",
        json!({ "type": "object", "properties": { "v": { "type": "string" } } }),
    )
}

struct EchoPack {
    calls: Arc<AtomicUsize>,
    sequence: AtomicUsize,
    barrier: Arc<Barrier>,
}

impl sdk::Pack for EchoPack {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        vec![echo_tool()]
    }

    fn render(
        &self,
        _: &sdk::RenderContext<'_>,
        offered: Vec<sdk::ToolInfo>,
    ) -> Result<Vec<sdk::ToolInfo>, sdk::Refusal> {
        ECHO_RENDERS.set(ECHO_RENDERS.get() + 1);
        Ok(offered)
    }

    fn call<'a>(
        &'a self,
        call: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        let args: Value = serde_json::from_str(call.arguments()).unwrap();
        self.calls.fetch_add(1, Ordering::SeqCst);
        let n = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            if n == 1 {
                self.barrier.wait().await;
            }
            let val = args["v"].as_str().unwrap_or("");
            Ok(sdk::ToolOutput::trusted(format!("echo-{n}:{val}")))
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

fn program(name: &str, source: &str, setup: RunSetup) -> Harness {
    let host = Host::builder(FindTextPrompt::new(name, source)).build();
    let parsed = host.parse(name).unwrap();
    Harness::new(host, parsed, setup)
}

fn pipeline(setup: RunSetup) -> Harness {
    program("pipe.md", THREE_STEP_PIPELINE, setup)
}

#[tokio::test]
async fn cutting_before_the_timer_answer_fires_the_timer_once() {
    const SOURCE: &str = "---\nname: wait\ndescription: Timer cutoff\nrunvil: 0\n---\n\
## Main\n\n```lua\n\
local child = tasks.spawn('../Wait')\n\
assert(tasks.join_any({child}, {timeout=1}) == nil)\n\
tasks.cancel(child)\n\
return 'done'\n```\n\n\
## Wait\n\n```lua\nreturn tasks.receive()\n```\n";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let fired = Arc::new(AtomicUsize::new(0));
    let run = |session: Session| {
        let fired = fired.clone();
        let setup = session.setup(
            Arc::new(OfflineBroker),
            Arc::new(move |_: Duration| {
                fired.fetch_add(1, Ordering::SeqCst);
                std::future::ready(())
            }),
        );
        program("wait.md", SOURCE, setup)
    };
    let parent = run(journal.start(Launch {
        prompt: "wait.md".into(),
        args: "{}".into(),
        model: None,
    }))
    .run()
    .await
    .unwrap();
    assert_eq!(parent.result.unwrap(), "done");
    assert_eq!(fired.swap(0, Ordering::SeqCst), 1);
    let rows = journal.records(parent.run_id).unwrap();
    let cut = rows
        .iter()
        .position(|r| r.kind == RecordKind::Answer && r.payload == "Timer")
        .unwrap();
    let child = journal
        .fork(parent.run_id, ForkPoint::Record(cut), None)
        .unwrap();
    let result = run(child).run().await.unwrap();
    assert_eq!(result.result.unwrap(), "done");
    assert_eq!(fired.swap(0, Ordering::SeqCst), 1);
    let fork = journal
        .fork(result.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    assert_eq!(run(fork).run().await.unwrap().result.unwrap(), "done");
    assert_eq!(fired.load(Ordering::SeqCst), 0);
}

#[test]
fn a_launch_label_does_not_select_a_model_or_trigger_discovery() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let (broker, _) = CountingBroker::new();
    let setup = |model| {
        journal
            .start(Launch {
                prompt: "pipe.md".into(),
                args: "{}".into(),
                model,
            })
            .setup(broker.clone(), Arc::new(FixedTimer))
    };
    let direct = setup(Some("launch-label-only".into()));
    assert_eq!(
        direct.selected_model,
        broker.model_selection().selected_model
    );
    let id = ModelId::new("office", MODEL).unwrap();
    let direct = direct.selected_model(id.clone());
    assert_eq!(direct.selected_model, Some(id));
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 0);
}

async fn replay_complete(journal: &Journal, parent: RunId) -> RunId {
    let manifest = journal.manifest(parent).unwrap().unwrap();
    assert_eq!(manifest["ready"], true);
    let mut sources = PromptSet::new();
    for (name, text) in manifest["sources"].as_object().unwrap() {
        sources.insert(name, text.as_str().unwrap());
    }
    let host = Host::builder(Arc::new(sources)).build();
    let prompt = host.parse(manifest["entry"].as_str().unwrap()).unwrap();
    let replay = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    let observer = Arc::new(RecordingObserver::default());
    let (broker, calls) = CountingBroker::new();
    let setup = replay
        .setup(broker.clone(), Arc::new(FixedTimer))
        .observe(observer.clone());
    let report = Harness::new(host, prompt, setup).run().await.unwrap();
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let original = journal.run_info(parent).unwrap();
    assert_eq!(Some(report.result.unwrap()), original.result);
    let child = report.run_id;
    let info = journal.run_info(child).unwrap();
    assert_eq!(info.parent_run_id, Some(parent));
    assert_eq!(info.record_count, original.record_count);
    assert_eq!(
        info.replayed_records,
        u64::try_from(original.record_count).unwrap()
    );
    assert_eq!(
        journal.stored_records(child).unwrap(),
        journal.stored_records(parent).unwrap()
    );
    assert_eq!(
        journal.outputs(child).unwrap(),
        journal.outputs(parent).unwrap()
    );
    let seen = observer.seen.lock().unwrap();
    assert_eq!(seen.len(), original.record_count);
    assert!(seen.iter().all(|(_, _, replayed, _)| *replayed));
    child
}

type ObservedRow = (u64, String, bool, Option<String>);

#[derive(Default)]
struct RecordingObserver {
    seen: Mutex<Vec<ObservedRow>>,
    started: AtomicUsize,
    ended: AtomicUsize,
}

impl RecordingObserver {
    fn assert_replay_boundary(&self, cut: usize, total: usize) {
        let seen = self.seen.lock().unwrap();
        assert_eq!(seen.len(), total);
        for (i, (seq, _, replayed, _)) in seen.iter().enumerate() {
            assert_eq!((*seq, *replayed), (u64::try_from(i).unwrap(), i < cut));
        }
    }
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
    let journal = Journal::open(&path).unwrap();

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

    let (broker, llm_calls) = CountingBroker::new();
    let setup = first_session
        .setup(broker, Arc::new(FixedTimer))
        .observe(observer.clone());
    let report = pipeline(setup).run().await.unwrap();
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
    let second_setup = second_session.setup(second_broker, Arc::new(FixedTimer));
    let second_report = pipeline(second_setup).run().await.unwrap();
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
    let journal = Journal::open(&path).unwrap();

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
    let setup = session.setup(broker, Arc::new(FixedTimer));
    let report = program("fan.md", FANOUT_PROMPT, setup).run().await.unwrap();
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
    ECHO_LOAD.set(Some(Echo {
        calls: Arc::clone(&calls),
        barrier: Arc::new(Barrier::new(2)),
    }));
    let (plugins, _) = PluginSet::builder().with_plugin(sdk::entry::<Echo>).build();
    let host = Host::from_plugins(plugins)
        .with_prompts(FindTextPrompt::new("tool.md", ECHO))
        .build();
    let prompt = host.parse("tool.md").unwrap();
    let run = |session: &Session| {
        let setup = session.setup(CountingBroker::new().0, Arc::new(FixedTimer));
        Harness::new(Arc::clone(&host), Arc::clone(&prompt), setup).run()
    };
    let left = Journal::open(Path::new(":memory:")).unwrap();
    let right = Journal::open(Path::new(":memory:")).unwrap();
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
        assert_eq!(output, format!("echo-1:{text}"));
        let records = journal.records(report.run_id).unwrap();
        let answers = records
            .iter()
            .filter(|r| r.kind == RecordKind::Answer)
            .filter_map(|r| r.payload.pointer("/ToolCall/Ok/text"))
            .collect::<Vec<_>>();
        assert_eq!(answers, [&json!(output)]);
        let replay = journal
            .fork(report.run_id, ForkPoint::PauseOrEnd, None)
            .unwrap();
        let replayed = timeout(Duration::from_secs(10), run(&replay))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replayed.result.unwrap(), output);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

#[derive(Default)]
struct SecondAnswer(Notify);

impl RecordObserver for SecondAnswer {
    fn on_record(&self, _: RunId, _: u64, record: &Record, _: Option<&Event>, replayed: bool) {
        if !replayed && record.payload["ToolCall"]["Ok"]["text"] == "echo-2:same" {
            self.0.notify_one();
        }
    }
}

// The Host knows this Pack's private sequence cannot be restored by replaying answers.
#[derive(Default)]
struct RefuseFreshCounter(AtomicUsize);

impl LiveServices for RefuseFreshCounter {
    fn prepare_tool<'a>(&'a self, tool: &'a ToolId) -> BoxFuture<'a, Result<(), Error>> {
        assert_eq!(tool.to_string(), "echo/say");
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(Error::unavailable()) })
    }
}

#[tokio::test]
async fn parallel_identical_calls_pause_together_and_replay_before_a_stateful_call_is_refused() {
    let source = r"---
name: tool
description: Two identical calls to a private counter
runvil: 0
uses: [acme/echo]
---

## Main

```lua
local replies = tasks.fanout('../Worker', { 'same', 'same' })
local ok = pcall(tools.call, 'echo/say', { v = 'new' })
return replies[1].text .. '|' .. replies[2].text .. '|' .. tostring(ok)
```

## Worker

```lua
return tools.call('echo/say', { v = item })
```
";
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let session = journal.start(echo_launch("unused"));
    session.set_stop_condition(StopCondition::NextEffect { task_id: None });
    let second = Arc::new(SecondAnswer::default());
    session.set_observer(second.clone());
    let calls = Arc::new(AtomicUsize::new(0));
    let first = Arc::new(Barrier::new(2));
    let host = Echo {
        calls: Arc::clone(&calls),
        barrier: Arc::clone(&first),
    }
    .host("tool.md", source);
    let prompt = host.parse("tool.md").unwrap();
    let (broker, chats) = CountingBroker::new();
    let setup = session.setup(broker.clone(), Arc::new(FixedTimer));
    let harness = Harness::new(Arc::clone(&host), Arc::clone(&prompt), setup);
    let report = timeout(Duration::from_secs(10), async {
        let release = async {
            second.0.notified().await;
            assert!(session.breakpoint_hit().is_none());
            first.wait().await;
        };
        tokio::join!(harness.run(), release).0.unwrap()
    })
    .await
    .unwrap();
    assert!(report.result.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let hit = session.breakpoint_hit().unwrap();
    let records = journal.records(report.run_id).unwrap();
    let cut = usize::try_from(hit.pause_seq).unwrap();
    let tool_ids = |kind| {
        records[..cut]
            .iter()
            .filter(|r| r.kind == kind && r.payload.get("ToolCall").is_some())
            .map(|r| r.effect_id.unwrap())
            .collect::<Vec<_>>()
    };
    let issued = tool_ids(RecordKind::Effect);
    assert_eq!(issued.len(), 2);
    assert_eq!(tool_ids(RecordKind::Answer), [issued[1], issued[0]]);
    assert_eq!(records[cut - 1].effect_id, Some(issued[0]));
    assert_eq!(
        records[cut - 1].payload["ToolCall"]["Ok"]["text"],
        "echo-1:same"
    );
    let fork = journal
        .fork(report.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    assert_eq!(fork.replayed_prefix_len(), cut);
    let guard = Arc::new(RefuseFreshCounter::default());
    let setup = fork
        .setup(broker.clone(), Arc::new(FixedTimer))
        .live_services(guard.clone());
    let replay = timeout(
        Duration::from_secs(10),
        Harness::new(host, prompt, setup).run(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(replay.result.unwrap(), "echo-1:same|echo-2:same|false");
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 2);
    assert_eq!(chats.load(Ordering::SeqCst), 0);
    assert_eq!(guard.0.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let child = journal.records(replay.run_id).unwrap();
    assert_eq!(child[..cut], records[..cut]);
    assert!(
        child[cut..]
            .iter()
            .any(|r| r.payload.pointer("/ToolCall/Err").is_some())
    );
}

#[tokio::test]
async fn an_installed_pack_keeps_its_help_and_archives_its_catalog_and_calls() {
    let path = journal_path("debug_pack_catalog");
    let journal = Journal::open(&path).unwrap();
    let session = journal.start(echo_launch("hi"));
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let host = Echo {
        calls: Arc::clone(&tool_calls),
        barrier: Arc::new(Barrier::new(1)),
    }
    .host("tool.md", ECHO);
    assert!(
        host.help(&["echo".into()])
            .unwrap()
            .contains("Echo Pack notes")
    );
    let tool_help = host.help(&["echo/say".into()]).unwrap();
    assert!(tool_help.contains("Echo the input"));
    assert!(tool_help.contains("Notes for say"));

    let (broker, _) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer));
    let parsed = host.parse("tool.md").unwrap();
    let harness = Harness::new(host, parsed, setup);
    let report = harness.run().await.unwrap();
    assert_eq!(report.result.unwrap(), "echo-1:hi");
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);

    let manifest = journal.manifest(report.run_id).unwrap().unwrap();
    assert_eq!(manifest["sources"], json!({"tool.md": ECHO}));
    let pack = manifest["packs"]["roster"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pack| pack["fqn"] == "acme/echo")
        .unwrap();
    assert_eq!(pack["id"], "echo");
    assert_eq!(pack["kind"], "plugin");
    assert_eq!(pack["plugin_slot"], 0);
    assert_eq!(pack["available"], true);
    let tool = manifest["packs"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|info| info["pack"] == pack["id"] && info["name"] == "say")
        .unwrap();
    assert_eq!(tool["description"], "Echo the input");
    assert_eq!(tool["input_schema"]["properties"]["v"]["type"], "string");
    let records = journal.stored_records(report.run_id).unwrap();
    let request = records
        .iter()
        .find(|r| r.record.kind == RecordKind::Effect && r.record.payload.get("ToolCall").is_some())
        .unwrap();
    let call = &request.answer.as_ref().unwrap()["ToolCall"];
    assert_eq!(call["tool"], "echo/say");
    assert_eq!(call["args"], json!({"v":"hi"}));
    let answer = records
        .iter()
        .find(|r| {
            r.record.kind == RecordKind::Answer && r.record.effect_id == request.record.effect_id
        })
        .unwrap();
    assert!(answer.answer.is_some());
    assert_eq!(answer.record.payload["ToolCall"]["Ok"]["text"], "echo-1:hi");

    drop(session);
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn historical_rust_binding_is_inspectable_but_cannot_use_a_same_named_plugin() {
    let path = journal_path("historical_binding");
    let calls = Arc::new(AtomicUsize::new(0));
    let host = Echo {
        calls: calls.clone(),
        barrier: Arc::new(Barrier::new(1)),
    }
    .host("tool.md", ECHO);
    let prompt = host.parse("tool.md").unwrap();
    let (broker, chats) = CountingBroker::new();
    let run = |session: &Session| {
        Harness::new(
            host.clone(),
            prompt.clone(),
            session.setup(broker.clone(), Arc::new(FixedTimer)),
        )
        .run()
    };
    let capture = Capture::new();
    let journal = capture.journal();
    let report = run(&journal.start(echo_launch("hi"))).await.unwrap();
    let id = report.run_id;
    assert_eq!(report.result.unwrap(), "echo-1:hi");
    let records = journal.records(id).unwrap();
    drop(journal);

    // Keep the actual recorded tool schema and answers, changing just the
    // owner to the historical representation with no corresponding ABI load.
    let mut recording = capture.recording();
    let metadata = recording
        .batches
        .iter_mut()
        .rev()
        .find_map(|batch| batch.changes.state.as_mut())
        .unwrap();
    edit_json(metadata, |saved| {
        let packs = &mut saved["fields"]["packs"];
        packs["plugins"] = json!([]);
        let binding = packs["roster"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["fqn"] == "acme/echo")
            .unwrap();
        binding["kind"] = json!("rust");
        binding["plugin_slot"] = Value::Null;
    });
    recording.restore_into(&SqliteJournal::open_or_create(&path).unwrap());
    let reader = Journal::from_reader(Arc::new(SqliteJournal::open_read_only(&path).unwrap()));
    assert!(reader.fork(id, ForkPoint::PauseOrEnd, None).is_err());
    assert_eq!(
        reader.run_info(id).unwrap().result.as_deref(),
        Some("echo-1:hi")
    );
    assert_eq!(reader.records(id).unwrap(), records);
    assert!(
        reader.manifest(id).unwrap().unwrap()["packs"]["roster"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["kind"] == "rust" && row["fqn"] == "acme/echo")
    );
    drop(reader);

    let journal = Journal::open_existing(&path).unwrap().unwrap();
    let fork = journal.fork(id, ForkPoint::PauseOrEnd, None).unwrap();
    let error = run(&fork).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(
        error
            .message
            .contains("incompatible historical Rust Pack binding"),
        "{error}"
    );
    assert!(error.message.contains("acme/echo"));
    assert!(fork.run_id().is_none());
    assert_eq!(journal.runs().unwrap().len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(chats.load(Ordering::SeqCst), 0);
    drop(fork);
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn next_effect_identifies_a_prompt_store_write() {
    let path = journal_path("debug_store_effect");
    let journal = Journal::open(&path).unwrap();
    let session = journal.start(Launch {
        prompt: String::from("store.md"),
        args: String::from("{}"),
        model: None,
    });
    session.set_stop_condition(StopCondition::NextEffect { task_id: None });
    let (broker, _) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer));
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
    let report = program("store.md", source, setup).run().await.unwrap();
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
    let journal = Journal::open(&path).unwrap();
    let session = journal.start(Launch {
        prompt: String::from("pipe.md"),
        args: String::from("{}"),
        model: None,
    });
    session.set_stop_condition(StopCondition::NextEffect { task_id: None });

    let (broker, llm_calls) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer));
    let report = pipeline(setup).run().await.unwrap();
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
    let journal = Journal::open(&path).unwrap();

    // Run 1: run the full 3-step pipeline (3 live LLM calls).
    let session1 = journal.start(Launch {
        prompt: String::from("pipe.md"),
        args: String::from("{}"),
        model: None,
    });
    let (broker1, calls1) = CountingBroker::new();
    let shared: Arc<dyn InferenceBroker> = broker1.clone();
    let setup1 = session1.setup(shared.clone(), Arc::new(FixedTimer));
    assert!(matches!(setup1.broker(), Ok(broker) if Arc::ptr_eq(broker, &shared)));
    let report1 = pipeline(setup1).run().await.unwrap();
    let out1 = report1.result.unwrap();
    assert_eq!(broker1.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(calls1.load(Ordering::SeqCst), 3);
    assert!(out1.contains("s3:"), "{out1}");
    let run1_records = journal.records(report1.run_id).unwrap();
    let parent_manifest = journal.manifest(report1.run_id).unwrap().unwrap();
    assert_eq!(
        parent_manifest["sources"],
        json!({"pipe.md": THREE_STEP_PIPELINE})
    );
    let replay = replay_complete(&journal, report1.run_id).await;
    let usage = journal.usage_report(replay, None, None).unwrap();
    assert_eq!((usage.replayed_calls, usage.live_calls), (3, 0));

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
        .unwrap();
    let observer2 = Arc::new(RecordingObserver::default());

    let (broker2, calls2) = CountingBroker::new();
    let setup2 = session2
        .setup(broker2.clone(), Arc::new(FixedTimer))
        .observe(observer2.clone());
    let report2 = program("pipe.md", edited_pipeline, setup2)
        .run()
        .await
        .unwrap();
    let out2 = report2.result.unwrap();
    assert_ne!(report2.run_id, report1.run_id);
    assert_eq!(broker2.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(calls2.load(Ordering::SeqCst), 1);
    assert_eq!(out2, "reply-1:s1|reply-2:s2:reply-1:s1|reply-1:EDITED-s3");

    // Run 1 stays immutable; Run 2 exposes the shared prefix and its own suffix.
    assert_eq!(journal.records(report1.run_id).unwrap(), run1_records);
    assert_eq!(
        journal.manifest(report1.run_id).unwrap().unwrap(),
        parent_manifest
    );
    let child_manifest = journal.manifest(report2.run_id).unwrap().unwrap();
    assert_eq!(
        child_manifest["sources"],
        json!({"pipe.md": edited_pipeline})
    );
    assert_eq!(child_manifest["packs"], parent_manifest["packs"]);
    assert!(child_manifest["models"].is_i64());
    let run2_records = journal.records(report2.run_id).unwrap();
    let cut = session2.replayed_prefix_len();
    assert!(cut > 0 && cut < run2_records.len());
    observer2.assert_replay_boundary(cut, run2_records.len());
    assert_eq!(run2_records[..cut], run1_records[..cut]);
    assert_eq!(child_manifest["actual_cutoff"], cut);
    let run2_info = journal.run_info(report2.run_id).unwrap();
    assert_eq!(run2_info.parent_run_id, Some(report1.run_id));
    assert_eq!(run2_info.replayed_records, u64::try_from(cut).unwrap());
    let full = replay_complete(&journal, report2.run_id).await;
    assert_local_suffix(&path, full, run2_records.len(), run2_records.len());

    drop(session1);
    drop(session2);
    drop(journal);
    remove(&path);
}

fn assert_local_suffix(path: &Path, run: RunId, cut: usize, total: usize) {
    let db = SqliteJournal::open_read_only(path).unwrap();
    let archive = db.archive(run.get().try_into().unwrap()).unwrap();
    let start = Position(u64::try_from(cut).unwrap());
    let end = Position(u64::try_from(total).unwrap());
    assert_eq!(archive.info().parent.as_ref().unwrap().end, start);
    assert_eq!(archive.head().end, end);
    assert_eq!(archive.entries(start..end).unwrap().len(), total - cut);
    assert!(
        archive
            .notes(start..Position(end.0 + 1))
            .unwrap()
            .iter()
            .all(
                |n| serde_json::from_str::<serde_json::Value>(&n.body).unwrap()["kind"]
                    == "catalog_switch"
            )
    );
}

#[tokio::test]
async fn nested_forks_share_only_the_selected_prefix_and_store_absolute_suffixes() {
    let path = journal_path("nested_cuts");
    let journal = Journal::open(&path).unwrap();
    let root = run_pipeline(&journal).await;
    root.result.unwrap();

    // Each answer ends a single outstanding call, before the next store write.
    let usage = journal.usage_report(root.run_id, None, None).unwrap();
    let split = usage.calls[1].seq + 1;
    let fork = journal
        .fork(root.run_id, ForkPoint::Record(split), None)
        .unwrap();
    let setup = fork.setup(CountingBroker::new().0, Arc::new(FixedTimer));
    let parent = pipeline(setup).run().await.unwrap();
    let parent_result = parent.result.unwrap();
    assert_eq!(parent_result, "reply-1:s3:reply-2:s2:reply-1:s1");
    let id = parent.run_id;
    let records = journal.stored_records(id).unwrap();
    let usage = journal.usage_report(id, None, None).unwrap();
    let earlier = usage.calls[0].seq + 1;
    let later = usage.calls[2].seq + 1;
    assert!(0 < earlier && earlier < split && split < later && later < records.len());

    for (cut, inherited, expected) in [
        (0, 0, "m-3:s3:m-2:s2:m-1:s1"),
        (earlier, 1, "m-2:s3:m-1:s2:reply-1:s1"),
        (split, 2, "m-1:s3:reply-2:s2:reply-1:s1"),
        (later, 3, parent_result.as_str()),
    ] {
        let session = journal.fork(id, ForkPoint::Record(cut), None).unwrap();
        let observer = Arc::new(RecordingObserver::default());
        let (broker, calls) = MetricsBroker::new();
        let setup = session
            .setup(broker, Arc::new(FixedTimer))
            .observe(observer.clone());
        let report = pipeline(setup).run().await.unwrap();
        assert_eq!(report.result.unwrap(), expected);
        let child = report.run_id;
        let info = journal.run_info(child).unwrap();
        assert_eq!(info.parent_run_id, Some(id));
        assert_eq!(info.replayed_records, u64::try_from(cut).unwrap());
        assert!(journal.runs().unwrap().contains(&info));
        let rows = journal.stored_records(child).unwrap();
        assert_eq!(rows[..cut], records[..cut]);
        assert_eq!(info.record_count, rows.len());
        observer.assert_replay_boundary(cut, rows.len());
        assert_local_suffix(&path, child, cut, rows.len());

        let usage = journal.usage_report(child, None, None).unwrap();
        assert_eq!(usage.replayed_calls, inherited);
        assert_eq!(usage.live_calls, 3 - inherited);
        let live = u64::try_from(calls.load(Ordering::SeqCst)).unwrap();
        assert_eq!(live, usage.live_calls);
        let files = journal.materialize(child, None).unwrap();
        assert_eq!(files.stores["0"]["s3.md"], expected.as_bytes());
        if cut == later {
            assert_eq!(files.stores["0"]["s1.md"], b"reply-1:s1");
            assert_eq!(files.stores["0"]["s2.md"], b"reply-2:s2:reply-1:s1");
        }
        assert_eq!(journal.outputs(child).unwrap(), Some(files));
    }
    drop(fork);
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn a_standalone_copy_replays_linked_sources_and_a_pure_lua_edit_reaches_the_live_suffix() {
    let path = journal_path("linked_parent");
    let copy = journal_path("linked_copy");
    let entry = "\u{feff}---\r\nname: parent\r\ndescription: Linked draft\r\nrunvil: 0\r\nprompts: [draft.md, unused.md]\r\n---\r\n\
                 \n## Draft\n\n```lua\nvar.draft = execute('draft.md', {})\n```\n\
                 \n## Publish\n\n```lua\nreturn models.infer('publish:' .. var.draft)\n```\n";
    let draft = "---\nname: draft\ndescription: First draft\nrunvil: 0\nmodels: { strong: {} }\n---\n\n## Make\n\n\
                 ```lua\nlocal text = models.infer(models.get('strong'), 'draft')\nreturn 'A:' .. text\n```\n";
    let unused =
        "---\nname: unused\ndescription: Unused\nrunvil: 0\n---\n\n## Only\n\nUnused.  \r\n";
    let host = |text: &str| {
        let mut set = PromptSet::new();
        set.insert("parent.md", entry);
        set.insert("draft.md", text);
        set.insert("unused.md", unused);
        Host::builder(Arc::new(set)).build()
    };
    let journal = Journal::open(&path).unwrap();
    let session = journal.start(Launch {
        prompt: "parent.md".into(),
        args: "{}".into(),
        model: None,
    });
    let (broker, calls) = CountingBroker::new();
    let setup = session
        .setup(broker, Arc::new(FixedTimer))
        .role_models(BTreeMap::from([(
            ModelRole::new("strong").unwrap(),
            ModelId::new("test", OTHER_MODEL).unwrap(),
        )]));
    let original = host(draft);
    let prompt = original.parse("parent.md").unwrap();
    let report = Harness::new(original, prompt, setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "reply-2:publish:A:reply-1:draft");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let id = report.run_id;
    let manifest = journal.manifest(id).unwrap().unwrap();
    assert_eq!(
        manifest["sources"],
        json!({"parent.md": entry, "draft.md": draft, "unused.md": unused})
    );
    assert!(manifest["models"].is_i64());
    assert!(manifest["config"].get("role_models").is_none());
    let trace = journal.stored_records(id).unwrap();
    let bindings = trace
        .iter()
        .filter_map(|r| r.answer.as_ref()?.pointer("/Chat/binding"))
        .map(|binding| {
            (
                binding["alias"].as_str().unwrap(),
                binding["id"]["name"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(bindings, [("strong", OTHER_MODEL), ("default", MODEL)]);
    assert!(!session.checkpoint_pending());
    std::fs::copy(&path, &copy).unwrap();
    drop(session);
    drop(journal);
    remove(&path);

    let archive = Journal::open_read_only(&copy).unwrap().unwrap();
    assert_eq!(archive.manifest(id).unwrap().unwrap(), manifest);
    assert_eq!(archive.stored_records(id).unwrap(), trace);
    drop(archive);
    let copied = Journal::open(&copy).unwrap();
    replay_complete(&copied, id).await;

    // The child return is private Lua state. The first observable change is the publish request.
    let edit = draft.replace("'A:'", "'B:'");
    let edited = host(&edit);
    let prompt = edited.parse("parent.md").unwrap();
    let fork = copied
        .fork(
            id,
            ForkPoint::AfterSection {
                section: "Draft".into(),
                task_id: Some("0".into()),
                occurrence: 1,
            },
            None,
        )
        .unwrap();
    let (broker, calls) = CountingBroker::new();
    let setup = fork.setup(broker.clone(), Arc::new(FixedTimer));
    let report = Harness::new(edited, prompt, setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "reply-1:publish:B:reply-1:draft");
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(copied.manifest(id).unwrap().unwrap(), manifest);
    assert_eq!(
        copied.manifest(report.run_id).unwrap().unwrap()["sources"]["draft.md"],
        edit
    );
    replay_complete(&copied, report.run_id).await;
    drop(fork);
    drop(copied);
    remove(&copy);
}

#[tokio::test]
async fn step_section_by_section_through_pipeline_with_zero_reexecution() {
    let path = journal_path("debug_step_loop");
    let journal = Journal::open(&path).unwrap();

    // Step 1: pause after first section (Step1).
    let s1 = journal.start(Launch {
        prompt: String::from("pipe.md"),
        args: String::from("{}"),
        model: None,
    });
    s1.set_stop_condition(StopCondition::NextSection { task_id: None });
    let (b1, c1) = CountingBroker::new();
    let setup1 = s1.setup(b1, Arc::new(FixedTimer));
    let r1 = pipeline(setup1).run().await.unwrap();
    assert!(r1.result.is_err());
    assert_eq!(c1.load(Ordering::SeqCst), 1);
    assert_eq!(
        s1.breakpoint_hit().unwrap().section.as_deref(),
        Some("Step1")
    );

    // Step 2: fork at pause point, step one more section (Step2).
    let s2 = journal
        .fork(r1.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    s2.set_stop_condition(StopCondition::NextSection { task_id: None });
    let (b2, c2) = CountingBroker::new();
    let setup2 = s2.setup(b2, Arc::new(FixedTimer));
    let r2 = pipeline(setup2).run().await.unwrap();
    assert!(r2.result.is_err());
    assert_eq!(c2.load(Ordering::SeqCst), 1);
    assert_eq!(
        s2.breakpoint_hit().unwrap().section.as_deref(),
        Some("Step2")
    );

    // Continue: fork at pause point, no breakpoint -> runs Step3 and finishes.
    let s3 = journal
        .fork(r2.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let (b3, c3) = CountingBroker::new();
    let setup3 = s3.setup(b3, Arc::new(FixedTimer));
    let r3 = pipeline(setup3).run().await.unwrap();
    assert_eq!(c3.load(Ordering::SeqCst), 1);
    assert_eq!(r3.result.unwrap(), "reply-1:s3:reply-1:s2:reply-1:s1");

    // Missing section fork point returns ForkPointNotFound.
    let missing = journal.fork(
        r3.run_id,
        ForkPoint::BeforeSection {
            section: String::from("NoSuchSection"),
            task_id: None,
            occurrence: 1,
        },
        None,
    );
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
async fn store_names_need_to_be_portable_only_at_export() {
    let path = journal_path("store_names");
    let journal = Journal::open(&path).unwrap();
    let session = journal.start(Launch {
        prompt: String::from("store.md"),
        args: String::from("{}"),
        model: None,
    });
    let (broker, _) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer));
    let source = r#"---
name: store
description: Save a virtual file
runvil: 0
---

## Write

```lua
store.write("CONIN$.txt", "hello")
return store.read("CONIN$.txt")
```
"#;
    let report = program("store.md", source, setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "hello");
    let files = journal.materialize(report.run_id, None).unwrap();
    assert_eq!(files.stores["0"]["CONIN$.txt"], b"hello");
    assert_eq!(
        journal.outputs(report.run_id).unwrap().as_ref(),
        Some(&files)
    );
    assert!(matches!(
        files.export(&path.with_extension("export")),
        Err(runvil_harness_journal::JournalError::Corrupt(_))
    ));
    drop(session);
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn materializes_stores_exports_to_disk_and_reports_run_info_and_timeline() {
    let path = journal_path("debug_materialize_and_inspect");
    let journal = Journal::open(&path).unwrap();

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
    let mut prompts = PromptSet::new();
    prompts.insert("parent.md", parent_src);
    prompts.insert("child.md", child_src);

    let session = journal.start(Launch {
        prompt: String::from("parent.md"),
        args: String::from("{}"),
        model: None,
    });
    let (broker, _) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer));
    let host = Host::builder(Arc::new(prompts)).build();
    let parsed = host.parse("parent.md").unwrap();
    let harness = Harness::new(host, parsed, setup);
    let report = harness.run().await.unwrap();
    assert_eq!(report.result.unwrap(), "from-child:done");

    // Inspect runs list and run_info.
    let runs = journal.runs().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, report.run_id);
    assert_eq!(runs[0].status, RunStatus::Completed);
    assert_eq!(runs[0].parent_run_id, None);
    assert_eq!(runs[0].replayed_records, 0);
    assert!(runs[0].ended_at.is_some());
    assert!(runs[0].record_count > 0);
    let info = journal.run_info(report.run_id).unwrap();
    assert_eq!(info, runs[0]);

    // Check section timeline and time-travel materialization at end of Stage1.
    let records = journal.records(report.run_id).unwrap();
    let timeline = section_timeline(&records);
    let stage1 = timeline
        .iter()
        .find(|span| span.task_id == "0" && span.section == "Stage1")
        .expect("Stage1 span");
    assert!(stage1.store_writes >= 4);
    let stage1_end = stage1.end_seq.expect("Stage1 finished") + 1;

    let at_stage1 = journal
        .materialize(report.run_id, Some(stage1_end))
        .unwrap();
    assert_eq!(at_stage1.stores["0"]["drafts/plan.md"], b"v1\nv2-final");
    assert_eq!(at_stage1.stores["0"]["summary.md"], b"from-child");
    assert!(!at_stage1.stores["0"].contains_key("final.md"));

    // Full materialization includes Stage2 and child store.
    let full = journal.materialize(report.run_id, None).unwrap();
    assert_eq!(
        journal.outputs(report.run_id).unwrap().as_ref(),
        Some(&full)
    );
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
    replay_complete(&journal, report.run_id).await;

    drop(session);
    drop(journal);
    remove(&path);
}

struct PendingLiveBroker {
    entered: Arc<tokio::sync::Notify>,
}

impl InferenceBroker for PendingLiveBroker {
    fn model_selection(&self) -> runvil_types::ModelSelection {
        runvil_types::ModelSelection {
            selected_model: Some(ModelId::new("test", MODEL).unwrap()),
            ..Default::default()
        }
    }

    fn catalog(&self) -> ModelCatalog {
        let window = NonZeroU32::new(131_072).unwrap();
        let catalog = ModelCatalog::new([ModelDescriptor::new(
            ModelId::new("test", MODEL).unwrap(),
            "stub",
            window,
            ThinkingSupport::Never,
        )]);
        catalog.unwrap()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        _: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let entered = Arc::clone(&self.entered);
        Box::pin(async move {
            entered.notify_waiters();
            std::future::pending().await
        })
    }
}

struct StopDuringReplayObserver {
    control: Mutex<Option<runvil_harness::RunControl>>,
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

async fn run_pipeline(journal: &Journal) -> runvil_harness::RunReport {
    let session = journal.start(Launch {
        prompt: String::from("pipe.md"),
        args: String::from("{}"),
        model: None,
    });
    let (broker, _) = CountingBroker::new();
    let setup = session.setup(broker, Arc::new(FixedTimer));
    pipeline(setup).run().await.unwrap()
}

#[tokio::test]
async fn fork_that_diverges_mid_replay_closes_as_failed_and_unblocks_next_start() {
    let path = journal_path("debug_fork_diverges_closes");
    let journal = Journal::open(&path).unwrap();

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
        .unwrap();
    let observer = Arc::new(RecordingObserver::default());
    fork_session.set_observer(Arc::clone(&observer) as Arc<dyn RecordObserver>);

    let (broker, calls) = CountingBroker::new();
    let setup = fork_session.setup(broker, Arc::new(FixedTimer));
    let harness = program("pipe.md", &diverged_step1, setup);
    let err = harness.run().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::RecorderFailed);
    assert!(err.message.contains("replay diverged"), "{}", err.message);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(observer.started.load(Ordering::SeqCst), 1);
    assert_eq!(observer.ended.load(Ordering::SeqCst), 1);

    let fork_id = fork_session.run_id().expect("fork run id assigned");
    assert_eq!(fork_id.get(), 2);
    assert_eq!(journal.unfinished().unwrap(), None);

    let fork_info = journal.run_info(fork_id).unwrap();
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
async fn failed_catalog_commit_prevents_live_dispatch() {
    let mut capture = Capture::new();
    Arc::get_mut(&mut capture).unwrap().fail_switch = true;
    let journal = capture.journal();
    let parent = run_pipeline(&journal).await.run_id;
    let fork = journal
        .fork(
            parent,
            ForkPoint::AfterSection {
                section: "Step1".into(),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .unwrap();
    let (broker, calls) = CountingBroker::new();
    let setup = fork
        .setup(broker, Arc::new(FixedTimer))
        .selected_model(ModelId::new("test", OTHER_MODEL).unwrap());
    let error = pipeline(setup).run().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(error.message.contains("injected switch failure"), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        capture
            .recording()
            .batches
            .iter()
            .all(|batch| batch.notes.is_empty())
    );
}

#[tokio::test]
async fn prefix_publication_failure_leaves_the_child_empty_and_skips_live_dispatch() {
    let mut capture = Capture::new();
    Arc::get_mut(&mut capture).unwrap().fail_publish = true;
    let journal = capture.journal();
    let parent = run_pipeline(&journal).await.run_id;
    let original = journal.stored_records(parent).unwrap();
    let fork = journal
        .fork(
            parent,
            ForkPoint::AfterSection {
                section: "Step1".into(),
                task_id: None,
                occurrence: 1,
            },
            None,
        )
        .unwrap();
    assert!(fork.replayed_prefix_len() > 0);
    let (broker, calls) = CountingBroker::new();
    let setup = fork.setup(broker.clone(), Arc::new(FixedTimer));
    let error = pipeline(setup).run().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(
        error
            .message
            .contains("injected prefix publication failure"),
        "{error}"
    );
    let child = journal.run_info(fork.run_id().unwrap()).unwrap();
    assert_eq!((child.replayed_records, child.record_count), (0, 0));
    assert!(journal.records(child.id).unwrap().is_empty());
    assert_eq!(journal.stored_records(parent).unwrap(), original);
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancel_before_the_first_replay_record_fails_the_fork_and_releases_its_writer() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = run_pipeline(&journal).await;
    parent.result.unwrap();
    let fork = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let (broker, calls) = CountingBroker::new();
    let setup = fork.setup(broker.clone(), Arc::new(FixedTimer));
    let harness = pipeline(setup);
    harness.control().cancel();
    let error = harness.run().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(
        error.message.contains(&format!(
            "replaying 0 of the journal's {} records",
            fork.replayed_prefix_len()
        )),
        "{error}"
    );
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let info = journal.run_info(fork.run_id().unwrap()).unwrap();
    assert_eq!(info.status, RunStatus::Failed);
    assert_eq!(info.record_count, 0);
    assert_eq!(journal.unfinished().unwrap(), None);
    run_pipeline(&journal).await.result.unwrap();
}

#[tokio::test]
async fn fork_divergence_closes_as_failed_and_interrupted_live_work_remains_selectable() {
    let path = journal_path("debug_fork_early_aborts");
    let journal = Journal::open(&path).unwrap();

    let parent = run_pipeline(&journal).await;
    assert_eq!(parent.run_id.get(), 1);

    // 1. An incompatible Pack snapshot fails before the first Engine step.
    let fork_ending = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let (broker, calls) = CountingBroker::new();
    let setup_ending = fork_ending.setup(broker.clone(), Arc::new(FixedTimer));
    let host_ending = Echo {
        calls: Arc::new(AtomicUsize::new(0)),
        barrier: Arc::new(Barrier::new(1)),
    }
    .host("pipe.md", THREE_STEP_PIPELINE);
    let parsed_ending = host_ending.parse("pipe.md").unwrap();
    let harness_ending = Harness::new(host_ending, parsed_ending, setup_ending);
    let err_ending = harness_ending.run().await.unwrap_err();
    assert_eq!(err_ending.code, ErrorCode::RecorderFailed);
    assert!(
        err_ending
            .message
            .contains("prepared Plugins or Packs differ"),
        "{}",
        err_ending.message
    );
    assert_eq!(broker.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let ending_id = fork_ending.run_id().unwrap();
    assert_eq!(
        journal.run_info(ending_id).unwrap().status,
        RunStatus::Failed
    );
    assert_eq!(journal.unfinished().unwrap(), None);

    // 2. Shared::stopped divergence (unrecorded stop raised mid-replay).
    let fork_stop = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let stop_observer = Arc::new(StopDuringReplayObserver {
        control: Mutex::new(None),
        fired: AtomicUsize::new(0),
    });
    let (broker_stop, _) = CountingBroker::new();
    let setup_stop = fork_stop
        .setup(broker_stop, Arc::new(FixedTimer))
        .observe(stop_observer.clone());
    let harness_stop = pipeline(setup_stop);
    *stop_observer.control.lock().unwrap() = Some(harness_stop.control());

    let err_stop = harness_stop.run().await.unwrap_err();
    assert_eq!(err_stop.code, ErrorCode::RecorderFailed);
    assert!(
        err_stop.message.contains("is not one the journal holds"),
        "{}",
        err_stop.message
    );
    let stop_id = fork_stop.run_id().unwrap();
    assert_eq!(journal.run_info(stop_id).unwrap().status, RunStatus::Failed);
    assert_eq!(journal.unfinished().unwrap(), None);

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
        .unwrap();
    let setup_drop = fork_drop.setup(
        Arc::new(PendingLiveBroker {
            entered: Arc::clone(&entered),
        }),
        Arc::new(FixedTimer),
    );
    let harness_drop = pipeline(setup_drop);

    let task = tokio::spawn(async move { harness_drop.run().await });
    timeout(Duration::from_secs(10), notified).await.unwrap();
    let drop_id = fork_drop.run_id().unwrap();
    assert_eq!(
        journal.unfinished().unwrap().map(|(id, _)| id),
        Some(drop_id)
    );
    task.abort();
    let _ = task.await;

    let interrupted = journal.run_info(drop_id).unwrap();
    assert_eq!(interrupted.status, RunStatus::Running);
    assert_eq!(interrupted.parent_run_id, Some(parent.run_id));
    assert_eq!(
        interrupted.replayed_records,
        u64::try_from(fork_drop.replayed_prefix_len()).unwrap()
    );
    let retry = journal.fork(drop_id, ForkPoint::PauseOrEnd, None).unwrap();
    let report = pipeline(retry.setup(CountingBroker::new().0, Arc::new(FixedTimer)))
        .run()
        .await
        .unwrap();
    assert!(report.result.is_ok());
    assert_ne!(report.run_id, drop_id);
    assert_eq!(journal.run_info(drop_id).unwrap(), interrupted);
    journal
        .abandon_if_only(drop_id, "settled after retry")
        .unwrap();

    // 4. DriveError::StopsDiffer before end_run (mismatched stop check in parent stops).
    let capture = Capture::new();
    let original = run_pipeline(&capture.journal()).await;
    let mut recording = capture.recording();
    recording.insert_stop(0, json!(1), "after_step");
    let mismatched = recording.restore();
    let fork_differ = mismatched
        .fork(original.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let (broker_differ, _) = CountingBroker::new();
    let setup_differ = fork_differ.setup(broker_differ, Arc::new(FixedTimer));
    let err_differ = pipeline(setup_differ).run().await.unwrap_err();
    assert_eq!(err_differ.code, ErrorCode::RecorderFailed);
    assert!(
        err_differ.message.contains("differs from the stop"),
        "{}",
        err_differ.message
    );
    let differ_id = fork_differ.run_id().unwrap();
    assert_eq!(
        mismatched.run_info(differ_id).unwrap().status,
        RunStatus::Failed
    );
    assert_eq!(mismatched.unfinished().unwrap(), None);

    // Next fresh start still succeeds cleanly.
    let next = run_pipeline(&journal).await;
    assert!(next.result.is_ok());

    drop(fork_ending);
    drop(fork_stop);
    drop(fork_drop);
    drop(retry);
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
    fn model_selection(&self) -> runvil_types::ModelSelection {
        runvil_types::ModelSelection {
            selected_model: Some(ModelId::new("test", MODEL).unwrap()),
            ..Default::default()
        }
    }

    fn catalog(&self) -> ModelCatalog {
        let window = NonZeroU32::new(131_072).unwrap();
        let catalog = ModelCatalog::new([ModelDescriptor::new(
            ModelId::new("test", MODEL).unwrap(),
            "stub",
            window,
            ThinkingSupport::Switchable,
        )]);
        catalog.unwrap()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let n_u32 = u32::try_from(n).unwrap_or(1);
        Box::pin(async move {
            let prompt_hint = request.messages().last().map_or("", |msg| msg.content());
            let prompt_tokens = 1_000 * n_u32;
            let cached_tokens = 600 * n_u32;
            let completion_tokens = 200 * n_u32;
            let reasoning_tokens = 100 * n_u32;
            let usage = TokenUsage::new(
                prompt_tokens,
                completion_tokens,
                prompt_tokens + completion_tokens,
            )
            .with_cached_tokens(Some(cached_tokens))
            .with_reasoning_tokens(Some(reasoning_tokens));
            let client = ClientTimings::new(500.0 * f64::from(n_u32)).with_ttft_ms(Some(100.0));
            let metrics = InferenceMetrics::new()
                .with_usage(Some(usage))
                .with_client(Some(client));
            let reply = format!("m-{n}:{prompt_hint}");
            InferenceResponse::text(MODEL, reply).map(|response| response.with_metrics(metrics))
        })
    }
}

#[tokio::test]
async fn stored_records_and_usage_report_preserve_metrics_across_fanout_and_fork_replay() {
    let path = journal_path("debug_usage_report_fanout_fork");
    let journal = Journal::open(&path).unwrap();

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
    let setup1 = s1.setup(b1, Arc::new(FixedTimer));
    let rep1 = program("fan_synth.md", prompt_v1, setup1)
        .run()
        .await
        .unwrap();
    assert!(rep1.result.is_ok());
    assert_eq!(calls1.load(Ordering::SeqCst), 4);

    let stored1 = journal.stored_records(rep1.run_id).unwrap();
    let chat_answers_with_metrics = stored1.iter().filter(|sr| sr.metrics().is_some()).count();
    assert_eq!(chat_answers_with_metrics, 4);

    let usage1 = journal.usage_report(rep1.run_id, None, None).unwrap();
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
        .unwrap();
    let (b2, calls2) = MetricsBroker::new();
    let setup2 = s2.setup(b2, Arc::new(FixedTimer));
    let rep2 = program("fan_synth.md", &prompt_v2, setup2)
        .run()
        .await
        .unwrap();
    assert!(rep2.result.unwrap().contains("synth-v2:"));
    assert_eq!(calls2.load(Ordering::SeqCst), 1);

    let stored2 = journal.stored_records(rep2.run_id).unwrap();
    assert_eq!(
        stored2.iter().filter(|sr| sr.metrics().is_some()).count(),
        4
    );

    let usage2 = journal.usage_report(rep2.run_id, None, None).unwrap();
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
