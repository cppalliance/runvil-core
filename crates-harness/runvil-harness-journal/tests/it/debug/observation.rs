//! An observed write and a deliberately changing, unobserved read.
use super::*;
use sdk::{ReplayOutcome, ToolErrorKind, ToolOutput};

const SOURCE: &str = r"---
name: tool
description: Rebuild a fresh Pack from completed history
runvil: 0
uses: [acme/notes]
---

## Collect

```lua
tools.call('notes/add', {v='A'})
var.first = tools.call('notes/read', {})
local ok = pcall(tools.call, 'notes/add', {v='bad'})
assert(not ok)
tools.call('notes/add', {v='B'})
```

## Check

```lua
return var.first .. '|' .. tools.call('notes/read', {})
```
";

#[derive(Default)]
struct Counts {
    writes: AtomicUsize,
    reads: AtomicUsize,
    restored: Mutex<Vec<String>>,
    fail: AtomicUsize,
    started: Notify,
    issued: AtomicUsize,
    both_issued: Notify,
}

impl RecordObserver for Counts {
    fn on_record(&self, _: RunId, _: u64, record: &Record, _: Option<&Event>, replayed: bool) {
        if !replayed
            && record.kind == RecordKind::Effect
            && record.payload.get("ToolCall").is_some()
            && self.issued.fetch_add(1, Ordering::SeqCst) == 1
        {
            self.both_issued.notify_one();
        }
    }
}

struct Notes {
    counts: Arc<Counts>,
    text: Mutex<String>,
}

thread_local! {
    static NOTES_LOAD: std::cell::Cell<Option<Arc<Counts>>> = const { std::cell::Cell::new(None) };
}

struct NotesPlugin(Arc<Counts>);

impl sdk::Plugin for NotesPlugin {
    const NAME: &'static str = "notes";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/notes")];

    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self(NOTES_LOAD.take().unwrap()))
    }

    fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        Ok(Box::new(Notes {
            counts: self.0.clone(),
            text: Mutex::default(),
        }))
    }
}

impl sdk::Pack for Notes {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        ["add", "read"]
            .map(|name| {
                sdk::ToolInfo::new(
                    name,
                    "Test private state",
                    json!({"type":"object","properties":{"v":{"type":"string"}}}),
                )
                .with_observe_replay(name == "add")
            })
            .to_vec()
    }

    fn call<'a>(
        &'a self,
        cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<ToolOutput, sdk::ToolError>> {
        Box::pin(async move {
            if cx.tool() == "read" {
                let n = self.counts.reads.fetch_add(1, Ordering::SeqCst);
                return Ok(ToolOutput::trusted(format!(
                    "{}-{n}",
                    self.text.lock().unwrap()
                )));
            }
            self.counts.writes.fetch_add(1, Ordering::SeqCst);
            let args: Value = serde_json::from_str(cx.arguments()).unwrap();
            let v = args["v"].as_str().unwrap();
            if matches!(v, "one" | "two") {
                self.counts.started.notify_one();
                return std::future::pending().await;
            }
            if v == "bad" {
                return Err(sdk::ToolError::new(
                    ToolErrorKind::Backend,
                    "rejected write",
                ));
            }
            self.text.lock().unwrap().push_str(v);
            Ok(ToolOutput::untrusted("saved"))
        })
    }

    fn observe_replay(&self, call: sdk::ReplayCall<'_>) -> Result<(), sdk::Refusal> {
        assert_eq!(call.tool, "add");
        let args: Value = serde_json::from_str(call.arguments).unwrap();
        let v = args["v"].as_str().unwrap();
        self.counts.restored.lock().unwrap().push(v.into());
        if matches!(v, "one" | "two") {
            assert_eq!(call.section, "Worker");
            assert_eq!(call.outcome, ReplayOutcome::Dropped);
            return Ok(());
        }
        assert_eq!(call.section, "Collect");
        if v == "bad" {
            assert!(matches!(
                call.outcome,
                ReplayOutcome::Error {
                    kind: ToolErrorKind::Backend,
                    ..
                }
            ));
            return Ok(());
        }
        assert_eq!(
            call.outcome,
            ReplayOutcome::Success {
                text: "saved",
                trusted: false
            }
        );
        if v == "B" {
            match self.counts.fail.load(Ordering::SeqCst) {
                1 => return Err(sdk::Refusal::new("restore refused")),
                2 => assert_ne!(v, "B", "restore panic"),
                _ => {}
            }
        }
        self.text.lock().unwrap().push_str(v);
        Ok(())
    }
}

fn notes_host(source: &'static str, counts: &Arc<Counts>) -> Arc<Host> {
    NOTES_LOAD.set(Some(counts.clone()));
    Host::builder(FindTextPrompt::new("tool.md", source))
        .with_plugin(sdk::entry::<NotesPlugin>)
        .build()
}

#[tokio::test]
async fn observed_answers_rebuild_once_per_fork_and_never_replace_a_read() {
    let counts = Arc::new(Counts::default());
    let host = notes_host(SOURCE, &counts);
    let prompt = host.parse("tool.md").unwrap();
    let run = |session: &Session| {
        let setup = session.setup(CountingBroker::new().0, Arc::new(FixedTimer));
        Harness::new(Arc::clone(&host), Arc::clone(&prompt), setup).run()
    };
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let first = run(&journal.start(echo_launch(""))).await.unwrap();
    assert_eq!(first.result.unwrap(), "A-0|AB-1");
    assert!(counts.restored.lock().unwrap().is_empty());
    let mut parent = first.run_id;
    for (fail, expected) in [(0, "A-0|AB-2"), (0, "A-0|AB-3"), (1, ""), (2, "")] {
        counts.fail.store(fail, Ordering::SeqCst);
        let session = journal
            .fork(
                parent,
                ForkPoint::AfterSection {
                    section: "Collect".into(),
                    task_id: None,
                    occurrence: 1,
                },
                None,
            )
            .await
            .unwrap();
        let result = run(&session).await;
        if fail == 0 {
            let child = result.unwrap();
            assert_eq!(child.result.unwrap(), expected);
            parent = child.run_id;
        } else {
            assert!(result.is_err());
        }
        assert_eq!(*counts.restored.lock().unwrap(), ["A", "bad", "B"]);
        counts.restored.lock().unwrap().clear();
        assert_eq!(counts.writes.load(Ordering::SeqCst), 3);
    }
    assert_eq!(counts.reads.load(Ordering::SeqCst), 4);

    // The journal refuses a cut between B's request and its answer.
    // Cut just before B so only the two earlier writes are observed.
    counts.fail.store(0, Ordering::SeqCst);
    let records = journal.records(first.run_id).await.unwrap();
    let cut = records
        .iter()
        .enumerate()
        .filter(|(_, r)| r.kind == RecordKind::Effect && r.payload.get("ToolCall").is_some())
        .nth(3)
        .unwrap()
        .0;
    assert!(matches!(
        journal
            .fork(first.run_id, ForkPoint::Record(cut + 1), None)
            .await,
        Err(JournalError::ForkPointNotFound { .. })
    ));
    let session = journal
        .fork(first.run_id, ForkPoint::Record(cut), None)
        .await
        .unwrap();
    assert_eq!(session.replayed_prefix_len(), cut);
    let child = run(&session).await.unwrap();
    assert_eq!(child.result.unwrap(), "A-0|AB-4");
    assert_eq!(*counts.restored.lock().unwrap(), ["A", "bad"]);
    assert_eq!(counts.writes.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn a_recorded_stop_observes_both_the_running_and_the_queued_drop_once() {
    const PARALLEL: &str = r"---
name: tool
description: Stop two writers with a single live slot
runvil: 0
uses: [acme/notes]
---

## Collect

```lua
tasks.fanout('../Worker', {'one', 'two'})
return tools.call('notes/read', {})
```

## Worker

```lua
local ok = pcall(tools.call, 'notes/add', {v=item})
return tostring(ok)
```
";
    let counts = Arc::new(Counts::default());
    let host = notes_host(PARALLEL, &counts);
    let prompt = host.parse("tool.md").unwrap();
    let harness = |session: &Session| {
        let setup = session
            .setup(CountingBroker::new().0, Arc::new(FixedTimer))
            .max_tool_calls_in_flight(std::num::NonZeroUsize::MIN);
        Harness::new(Arc::clone(&host), Arc::clone(&prompt), setup)
    };
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let session = journal.start(echo_launch(""));
    session.set_observer(counts.clone());
    let first = harness(&session);
    let control = first.control();
    let report = timeout(Duration::from_secs(10), async {
        let stop = async {
            counts.both_issued.notified().await;
            counts.started.notified().await;
            assert_eq!(counts.writes.load(Ordering::SeqCst), 1);
            control.stop_round();
        };
        tokio::join!(first.run(), stop).0.unwrap()
    })
    .await
    .unwrap();
    assert_eq!(report.result.unwrap(), "-0");
    let records = journal.records(report.run_id).await.unwrap();
    let drops: Vec<_> = records
        .iter()
        .enumerate()
        .filter(|(_, r)| r.kind == RecordKind::Answer && r.payload == "Dropped")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(drops.len(), 2);
    assert!(counts.restored.lock().unwrap().is_empty());

    // Cut immediately after the drop group. The new read runs live and can
    // only see state restored by those answers. Neither write may run again.
    let cut = drops[1] + 1;
    let fork = journal
        .fork(report.run_id, ForkPoint::Record(cut), None)
        .await
        .unwrap();
    let child = timeout(Duration::from_secs(10), harness(&fork).run())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child.result.unwrap(), "-1");
    let mut observed = counts.restored.lock().unwrap().clone();
    observed.sort();
    assert_eq!(observed, ["one", "two"]);
    assert_eq!(counts.writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        journal.records(child.run_id).await.unwrap()[..cut],
        records[..cut]
    );
}
