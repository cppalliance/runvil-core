use std::collections::VecDeque;
use std::env;
use std::fs;
use std::future::{Future, pending};
use std::hint::spin_loop;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, SharedItem};
use runvil_harness::harness::{DiscardRecorder, Record, RecordObserver, RunId, StopAt, Timer};
use runvil_harness::vfs::{Op, Origin, Policy, Verdict, VfsPath, VfsRef};
use runvil_harness::{Harness, Host, PromptFinder, RunControl, RunReport, RunSetup};
use runvil_harness_journal::{ForkPoint, Journal, Launch, RunInfo, RunStatus, Session};
use runvil_plugin_sdk as sdk;
use runvil_types::{
    BlockContent, BoxFuture, ClientTimings, Error, ErrorCode, InferenceMetrics,
    InferenceStopReason, MessageBlock, MessageRole, ModelCatalog, ModelDescriptor, ModelId,
    ProviderReplayData, StreamEventSink, ThinkingSupport, Timestamp, ToolCall,
};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::sleep;

pub(crate) const DESK: &str = concat!(
    "---\nname: desk\ndescription: Talks with the operator over the desk's notes\nrunvil: 0\n",
    "uses:\n  - user\n  - acme/desk\n",
    "---\n\n## Conversation\n\n```lua\n",
    "tools.offer('desk')\n",
    "while true do\n",
    "  context:user(tasks.receive())\n",
    "  pcall(models.loop, models.get('default'))\n",
    "end\n",
    "```\n",
);

pub(crate) const BARE: &str = concat!(
    "---\nname: desk\ndescription: Talks with the operator over the desk's notes\nrunvil: 0\n",
    "uses:\n  - user\n  - acme/desk\n",
    "---\n\n## Conversation\n\n```lua\n",
    "while true do\n",
    "  context:user(tasks.receive())\n",
    "  pcall(models.loop, models.get('default'))\n",
    "end\n",
    "```\n",
);

pub(crate) const ONCE: &str = concat!(
    "---\nname: desk\ndescription: Repeats the operator's one message\nrunvil: 0\n",
    "uses:\n  - user\n",
    "---\n\n## Only\n\n```lua\n",
    "return 'You said: ' .. tasks.receive()\n",
    "```\n",
);

pub(crate) const TASKS: &str = concat!(
    "---\nname: desk\ndescription: Works the desk with two tasks, then talks\nrunvil: 0\n",
    "uses:\n  - user\n  - acme/desk\n",
    "---\n\n## Main\n\n```lua\n",
    "tools.offer('desk')\n",
    "store.write('seen.md', tostring(sys.when))\n",
    "local quick = tasks.spawn('../Quick')\n",
    "tasks.join_any({ quick }, { timeout = 30 })\n",
    "local slow = tasks.spawn('../Slow')\n",
    "local none = tasks.join_any({ slow }, { timeout = 0.05 })\n",
    "store.write('seen.md', tostring(none))\n",
    "while true do\n",
    "  context:user(tasks.receive())\n",
    "  pcall(models.loop, models.get('default'))\n",
    "end\n",
    "```\n\n## Quick\n\n```lua\n",
    "return tools.call('desk/read')\n",
    "```\n\n## Slow\n\n```lua\n",
    "return models.infer('Take your time.')\n",
    "```\n",
);

pub(crate) const KEEPS: &str = concat!(
    "---\nname: desk\ndescription: Keeps a call through a stop, then talks\nrunvil: 0\n",
    "uses:\n  - user\n  - acme/keep\n",
    "---\n\n## Main\n\n```lua\n",
    "local keep = tasks.spawn('../Keep')\n",
    "tasks.join_any({ keep }, { timeout = 0.05 })\n",
    "tasks.join({ keep })\n",
    "while true do\n",
    "  context:user(tasks.receive())\n",
    "end\n",
    "```\n\n## Keep\n\n```lua\n",
    "return tools.call('keep/hold')\n",
    "```\n",
);

pub(crate) const BURSTS: &str = concat!(
    "---\nname: desk\ndescription: Keeps a call that panics after a stop, then talks\nrunvil: 0\n",
    "uses:\n  - user\n  - acme/keep\n",
    "---\n\n## Main\n\n```lua\n",
    "local keep = tasks.spawn('../Keep')\n",
    "tasks.join_any({ keep }, { timeout = 0.05 })\n",
    "tasks.join({ keep })\n",
    "while true do\n",
    "  context:user(tasks.receive())\n",
    "end\n",
    "```\n\n## Keep\n\n```lua\n",
    "local kept = pcall(tools.call, 'keep/burst')\n",
    "return tostring(kept)\n",
    "```\n",
);

pub(crate) const WAITS: &str = concat!(
    "---\nname: desk\ndescription: Waits on a call through a stop, then talks\nrunvil: 0\n",
    "uses:\n  - user\n  - acme/keep\n",
    "---\n\n## Main\n\n```lua\n",
    "local keep = tasks.spawn('../Keep')\n",
    "tasks.join({ keep })\n",
    "while true do\n",
    "  context:user(tasks.receive())\n",
    "end\n",
    "```\n\n## Keep\n\n```lua\n",
    "return tools.call('keep/wait')\n",
    "```\n",
);

pub(crate) const DONE: &str = concat!(
    "---\nname: desk\ndescription: Ends at once\nrunvil: 0\n",
    "---\n\n## Only\n\n```lua\n",
    "return 'Done.'\n",
    "```\n",
);

pub(crate) const MODEL: &str = "stub-model";

pub(crate) const OTHER_MODEL: &str = "other-model";

pub(crate) type Shown = (String, u32, &'static str, Value);

#[derive(Clone, Copy)]
pub(crate) enum Reply {
    Text(&'static str),
    Held(&'static str),
    Read,
    ReadTwice,
    MixedReads,
    QuietTwice,
    Write,
    Fail,
    Stuck,
    Panic,
    Scan,
    ScanAt(usize),
    ScanTwiceAt(usize),
}

#[derive(Clone, Copy)]
pub(crate) enum Step {
    Wait(usize),
    Event(&'static str, usize),
    Send(&'static str),
    Started(usize),
    Release,
    Pause(Duration),
    Noted,
    Stop,
    StopOnScan,
    StopOn(fn(&Record) -> bool),
    StopAfter(Duration),
}

pub(crate) struct Outcome {
    pub(crate) records: Vec<Shown>,
    pub(crate) requests: Vec<Vec<String>>,
    pub(crate) nonces: Vec<String>,
    pub(crate) reads: usize,
    pub(crate) catalogs: usize,
    pub(crate) renders: usize,
    pub(crate) sleeps: usize,
    pub(crate) bound: Vec<String>,
}

pub(crate) struct Phase {
    control: RunControl,
    fork: Option<(Journal, Session, RunInfo)>,
    task: JoinHandle<Result<RunReport, Error>>,
    tee: Arc<Tee>,
    script: Arc<Script>,
    reads: Arc<AtomicUsize>,
}

impl Phase {
    pub(crate) fn journaled(path: &Path, source: &'static str, replies: &[Reply]) -> Phase {
        Phase::over(
            path,
            source,
            Script::new(replies, &[MODEL]),
            VfsRef::default(),
        )
    }

    pub(crate) fn over_files(journal: Journal, source: &'static str, files: VfsRef) -> Phase {
        Phase::start(journal, source, Script::new(&[], &[MODEL]), files)
    }

    pub(crate) fn listing(
        path: &Path,
        source: &'static str,
        replies: &[Reply],
        models: &[&'static str],
    ) -> Phase {
        Phase::over(
            path,
            source,
            Script::new(replies, models),
            VfsRef::default(),
        )
    }

    pub(crate) fn unlisted(journal: Journal, source: &'static str) -> Phase {
        Phase::start(journal, source, Script::new(&[], &[]), VfsRef::default())
    }

    pub(crate) fn slow(path: &Path, source: &'static str, listing: Duration) -> Phase {
        let script = Script {
            listing,
            ..Script::new(&[], &[MODEL])
        };
        Phase::over(path, source, script, VfsRef::default())
    }

    pub(crate) fn uninterrupted(source: &'static str, replies: &[Reply]) -> Phase {
        let script = Arc::new(Script::new(replies, &[MODEL]));
        let reads = Arc::new(AtomicUsize::new(0));
        let tee = Arc::new(Tee::new(&script.noted));
        let host = desk(source, &reads, &script);
        let prompt = host.parse(PROMPT).unwrap();
        let setup = RunSetup::new(
            Arc::new(DiscardRecorder::default()),
            script.clone(),
            Arc::new(script.clock(FIRST_START)),
        )
        .has_user(true)
        .observe(tee.clone());
        let harness = Harness::new(host, prompt, setup);
        Phase {
            control: harness.control(),
            fork: None,
            task: tokio::spawn(harness.run()),
            tee,
            script,
            reads,
        }
    }

    pub(crate) async fn caught_up(&self) -> bool {
        let Some((journal, session, parent)) = &self.fork else {
            panic!("expected a fork");
        };
        within(async {
            loop {
                if self.task.is_finished() {
                    return false;
                }
                if !session.replaying()
                    && let Some(id) = session.run_id()
                {
                    let child = journal.run_info(id).unwrap();
                    if child.status != RunStatus::Running {
                        return false;
                    }
                    assert_ne!(id, parent.id);
                    assert_eq!(child.parent_run_id, Some(parent.id));
                    assert_eq!(
                        child.replayed_records,
                        u64::try_from(parent.record_count).unwrap()
                    );
                    return true;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
    }

    pub(crate) async fn wait_for_fork(&self) {
        assert!(self.caught_up().await);
    }

    pub(crate) fn requests(&self) -> usize {
        self.script.requests.lock().unwrap().len()
    }

    pub(crate) fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    pub(crate) async fn play(&self, steps: &[Step]) {
        let mut seen = self.tee.seen.subscribe();
        let mut started = self.script.started.subscribe();
        for step in steps {
            match *step {
                Step::Wait(count) => {
                    within(seen.wait_for(|_| self.tee.count("inbox_waiting") >= count))
                        .await
                        .unwrap();
                }
                Step::Event(kind, count) => {
                    within(seen.wait_for(|_| self.tee.count(kind) >= count))
                        .await
                        .unwrap();
                }
                Step::Send(text) => assert!(self.control.send(text.to_owned())),
                Step::Started(count) => {
                    within(started.wait_for(|started| *started >= count))
                        .await
                        .unwrap();
                }
                Step::Release => {
                    self.script.released.send_replace(true);
                }
                Step::Pause(delay) => sleep(delay).await,
                Step::Noted => {
                    let mut noted = self.script.noted.subscribe();
                    within(noted.wait_for(|noted| *noted)).await.unwrap();
                }
                Step::Stop => self.control.stop_round(),
                Step::StopOnScan => {
                    let mut scanning = self.script.scanning.subscribe();
                    let control = self.control.clone();
                    tokio::spawn(async move {
                        let _ = scanning.wait_for(|scanning| *scanning).await;
                        control.stop_round();
                    });
                }
                Step::StopOn(trigger) => {
                    *self.tee.stop_on.lock().unwrap() = Some((trigger, self.control.clone()));
                }
                Step::StopAfter(delay) => {
                    let control = self.control.clone();
                    tokio::spawn(async move {
                        let start = Instant::now();
                        while start.elapsed() < delay {
                            spin_loop();
                        }
                        control.stop_round();
                    });
                }
            }
        }
    }

    pub(crate) async fn cut(self) -> Outcome {
        self.task.abort();
        let _ = self.task.await;
        if let Some((journal, _, parent)) = self.fork {
            assert_eq!(journal.run_info(parent.id).unwrap(), parent);
        }
        outcome(&self.tee, &self.script, &self.reads)
    }

    pub(crate) async fn ended(self) -> (Result<RunReport, Error>, Outcome) {
        let report = within(self.task).await.unwrap();
        if let Some((journal, _, parent)) = self.fork {
            assert_eq!(journal.run_info(parent.id).unwrap(), parent);
        }
        (report, outcome(&self.tee, &self.script, &self.reads))
    }

    fn over(path: &Path, source: &'static str, script: Script, files: VfsRef) -> Phase {
        Phase::start(Journal::open(path).unwrap(), source, script, files)
    }

    pub(crate) fn in_journal(journal: Journal, source: &'static str, replies: &[Reply]) -> Phase {
        Phase::start(
            journal,
            source,
            Script::new(replies, &[MODEL]),
            VfsRef::default(),
        )
    }

    fn start(journal: Journal, source: &'static str, script: Script, files: VfsRef) -> Phase {
        // A crash leaves both the original and each interrupted child selectable.
        // Continue the latest branch of this test's conversation.
        let (session, now, fork) = if let Some(run) = latest_interruption(&journal) {
            let parent = journal.run_info(run).unwrap();
            let session = journal.fork(run, ForkPoint::PauseOrEnd, None).unwrap();
            let fork = Some((journal, session.clone(), parent));
            (session, LATER_START, fork)
        } else {
            let launch = Launch {
                prompt: PROMPT.to_owned(),
                args: "{}".to_owned(),
                model: None,
            };
            (journal.start(launch), FIRST_START, None)
        };
        let script = Arc::new(script);
        let reads = Arc::new(AtomicUsize::new(0));
        let setup = session.setup(script.clone(), Arc::new(script.clock(now)));
        let tee = Arc::new(Tee::new(&script.noted));
        let setup = setup.has_user(true).observe(tee.clone()).vfs(files);
        let host = desk(source, &reads, &script);
        let prompt = host.parse(PROMPT).unwrap();
        let harness = Harness::new(host, prompt, setup);
        Phase {
            control: harness.control(),
            fork,
            task: tokio::spawn(harness.run()),
            tee,
            script,
            reads,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct FileProbe {
    checks: Arc<Mutex<Vec<Op>>>,
    operations: Arc<AtomicUsize>,
}

impl Policy for FileProbe {
    fn check(&self, op: Op, _path: &VfsPath) -> Verdict {
        self.checks.lock().unwrap().push(op);
        Verdict::Allow
    }
}

impl FileProbe {
    pub(crate) fn mount(&self, files: VfsRef) -> VfsRef {
        let operations = Arc::clone(&self.operations);
        VfsRef::builder()
            .mount("/", files)
            .policy(self.clone())
            .on_op(move |_| {
                operations.fetch_add(1, Ordering::SeqCst);
            })
            .build()
    }

    pub(crate) fn assert_operations(&self, expected: &[Op]) {
        assert_eq!(*self.checks.lock().unwrap(), expected);
        assert_eq!(self.operations.load(Ordering::SeqCst), expected.len());
    }
}

pub(crate) fn note() -> VfsRef {
    let files = VfsRef::default();
    files
        .acquire(Origin::new("the note"))
        .unwrap()
        .write("/note.md", b"Ship on Friday.")
        .unwrap();
    files
}

pub(crate) fn blocked_note() -> VfsRef {
    let files = VfsRef::default();
    files
        .acquire(Origin::new("the blocked note"))
        .unwrap()
        .mkdir("/note.md", false)
        .unwrap();
    files
}

pub(crate) async fn started(path: &Path, source: &'static str) -> Result<RunReport, Error> {
    let journal = Journal::open(path).unwrap();
    let launch = Launch {
        prompt: PROMPT.to_owned(),
        args: "{}".to_owned(),
        model: None,
    };
    run_to_end(journal.start(launch), source).await
}

pub(crate) async fn run_to_end(session: Session, source: &'static str) -> Result<RunReport, Error> {
    within(harness_of(&session, source).unwrap().run()).await
}

pub(crate) fn harness_of(session: &Session, source: &'static str) -> Result<Harness, Error> {
    let script = Arc::new(Script::new(&[], &[MODEL]));
    let host = desk(source, &Arc::new(AtomicUsize::new(0)), &script);
    let prompt = host.parse(PROMPT)?;
    let setup = session.setup(script.clone(), Arc::new(script.clock(LATER_START)));
    Ok(Harness::new(host, prompt, setup.has_user(true)))
}

pub(crate) async fn uninterrupted(
    source: &'static str,
    replies: &[Reply],
    steps: &[Step],
) -> Outcome {
    let phase = Phase::uninterrupted(source, replies);
    phase.play(steps).await;
    phase.cut().await
}

fn latest_interruption(journal: &Journal) -> Option<RunId> {
    journal.unfinished_runs().unwrap().pop().map(|(id, _)| id)
}

pub(crate) fn journal(path: &Path) -> Vec<Shown> {
    let journal = Journal::open(path).unwrap();
    interrupted_records(&journal)
}

pub(crate) fn interrupted_records(journal: &Journal) -> Vec<Shown> {
    let Some(run) = latest_interruption(journal) else {
        panic!("expected an interrupted run");
    };
    journal
        .records(run)
        .unwrap()
        .iter()
        .map(shown)
        .collect::<Vec<_>>()
}

pub(crate) fn unfinished(path: &Path) -> Option<i64> {
    let journal = Journal::open(path).unwrap();
    journal.unfinished().unwrap().map(|(run, _)| run.get())
}

pub(crate) fn journal_path(test: &str) -> PathBuf {
    let folder = env::temp_dir().join(format!(
        "run-journal-{test}-{}-{}",
        process::id(),
        FOLDERS.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&folder).unwrap();
    folder.join("journal.db")
}

pub(crate) fn remove(path: &Path) {
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

const PROMPT: &str = "desk.md";

const SCAN: usize = 32;

const AWKWARD: f64 = 3.907_800_000_000_000_4;

const GUARD: &str = "untrusted_input_";

const FIRST_START: Timestamp = Timestamp::from_unix_millis(1_700_000_000_000);

const LATER_START: Timestamp = Timestamp::from_unix_millis(1_700_086_400_000);

static FOLDERS: AtomicUsize = AtomicUsize::new(0);

struct Script {
    catalog: Option<ModelCatalog>,
    listing: Duration,
    catalogs: AtomicUsize,
    renders: AtomicUsize,
    sleeps: Arc<AtomicUsize>,
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<Vec<String>>>,
    nonces: Mutex<Vec<String>>,
    bound: Mutex<Vec<String>>,
    started: watch::Sender<usize>,
    released: watch::Sender<bool>,
    scanning: watch::Sender<bool>,
    noted: Arc<watch::Sender<bool>>,
}

impl Script {
    fn new(replies: &[Reply], models: &[&'static str]) -> Script {
        let window = NonZeroU32::new(131_072).unwrap();
        let catalog = (!models.is_empty()).then(|| {
            let models = models.iter().map(|model| {
                ModelDescriptor::new(
                    ModelId::new("test", *model).unwrap(),
                    "stub",
                    window,
                    ThinkingSupport::Never,
                )
            });
            ModelCatalog::new(models).unwrap()
        });
        Script {
            catalog,
            listing: Duration::ZERO,
            catalogs: AtomicUsize::new(0),
            renders: AtomicUsize::new(0),
            sleeps: Arc::new(AtomicUsize::new(0)),
            replies: Mutex::new(replies.iter().copied().collect::<VecDeque<_>>()),
            requests: Mutex::new(Vec::new()),
            nonces: Mutex::new(Vec::new()),
            bound: Mutex::new(Vec::new()),
            started: watch::Sender::new(0),
            released: watch::Sender::new(false),
            scanning: watch::Sender::new(false),
            noted: Arc::new(watch::Sender::new(false)),
        }
    }

    fn clock(&self, now: Timestamp) -> Clock {
        Clock {
            now,
            sleeps: Arc::clone(&self.sleeps),
        }
    }
}

impl InferenceBroker for Script {
    fn local_catalog(&self) -> ModelCatalog {
        self.catalog.clone().unwrap_or_default()
    }

    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        self.catalogs.fetch_add(1, Ordering::SeqCst);
        let catalog = self.catalog.clone();
        let listing = self.listing;
        Box::pin(async move {
            sleep(listing).await;
            catalog.ok_or_else(Error::unavailable)
        })
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        self.bound
            .lock()
            .unwrap()
            .push(request.model().name().to_owned());
        let shown = request
            .messages()
            .iter()
            .map(|message| format!("{message:?}"))
            .collect::<Vec<_>>();
        let mut seen = self.nonces.lock().unwrap();
        for nonce in shown.iter().flat_map(|message| nonces(message)) {
            if !seen.contains(&nonce) {
                seen.push(nonce);
            }
        }
        drop(seen);
        let scrubbed = shown
            .iter()
            .map(|message| scrub(message))
            .collect::<Vec<_>>();
        self.requests.lock().unwrap().push(scrubbed);
        let reply = self.replies.lock().unwrap().pop_front();
        self.started.send_modify(|started| *started += 1);
        let tool = request
            .tools()
            .iter()
            .find(|tool| tool.name.ends_with("_read"))
            .or_else(|| request.tools().first())
            .map(|tool| tool.name.clone())
            .unwrap_or_default();
        let write_tool = request
            .tools()
            .iter()
            .find(|tool| tool.name.ends_with("_write"))
            .map_or_else(|| tool.clone(), |tool| tool.name.clone());
        let mut released = self.released.subscribe();
        Box::pin(async move {
            if let Some(Reply::Held(_)) = reply {
                let _ = released.wait_for(|released| *released).await;
            }
            match reply {
                Some(Reply::Text(text) | Reply::Held(text)) => {
                    let metrics =
                        InferenceMetrics::new().with_client(Some(ClientTimings::new(AWKWARD)));
                    let output = SharedItem::new(
                        MessageRole::Assistant,
                        vec![
                            MessageBlock::new(BlockContent::Reasoning {
                                text: Some("Thinking it over.".into()),
                            }),
                            MessageBlock::text(text),
                        ],
                    );
                    InferenceResponse::new(
                        request.model().name(),
                        vec![output],
                        InferenceStopReason::Stop,
                    )
                    .map(|response| response.with_metrics(metrics))
                }
                Some(Reply::Read) => calls(&tool, &["call-1"]),
                Some(Reply::ReadTwice) => calls(&tool, &["call-1", "call-2"]),
                Some(Reply::MixedReads) => InferenceResponse::tool_calls(
                    MODEL,
                    vec![
                        ToolCall::from_parts("read-ok", &tool, json!({}))?,
                        ToolCall::from_parts("read-failed", &tool, json!({"fail": true}))?,
                    ],
                ),
                Some(Reply::QuietTwice) => quiet(&tool, &["call-1", "call-2"]),
                Some(Reply::Write) => writes(&write_tool, &["call-1"]),
                Some(Reply::Stuck) => pending().await,
                Some(Reply::Panic) => panic!("the script's round panicked"),
                Some(Reply::Scan) => scan(&tool, &["call-1"], SCAN),
                Some(Reply::ScanAt(at)) => scan(&tool, &["call-1"], at),
                Some(Reply::ScanTwiceAt(at)) => scan(&tool, &["call-1", "call-2"], at),
                Some(Reply::Fail) | None => Err(Error::unavailable()),
            }
        })
    }
}

#[derive(Clone)]
struct Desk {
    reads: Arc<AtomicUsize>,
    script: Arc<Script>,
}

thread_local! {
    // The SDK loads synchronously. Each load takes its own probes before any async work.
    static DESK_LOAD: std::cell::Cell<Option<Desk>> = const { std::cell::Cell::new(None) };
}

impl sdk::Plugin for Desk {
    const NAME: &'static str = "desk";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[
        sdk::PackInfo::new("acme/desk").description("Reads the notes on the desk"),
        sdk::PackInfo::new("acme/keep").description("Keeps a call through a stop"),
    ];

    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(DESK_LOAD.take().unwrap())
    }

    fn new_pack(&self, pack: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        match pack {
            "acme/desk" => Ok(Box::new(self.clone())),
            "acme/keep" => Ok(Box::new(Keep {
                script: self.script.clone(),
            })),
            _ => Err(sdk::Refusal::new("unknown Pack")),
        }
    }
}

impl sdk::Pack for Desk {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        let schema = json!({"type":"object","properties":{}});
        vec![
            sdk::ToolInfo::new("read", "Reads the notes on the desk.", schema.clone()),
            sdk::ToolInfo::new("write", "Writes the notes on the desk.", schema)
                .with_changes_files(true),
        ]
    }

    fn render(
        &self,
        _: &sdk::RenderContext<'_>,
        offered: Vec<sdk::ToolInfo>,
    ) -> Result<Vec<sdk::ToolInfo>, sdk::Refusal> {
        self.script.renders.fetch_add(1, Ordering::SeqCst);
        Ok(offered)
    }

    fn call<'a>(
        &'a self,
        cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        let args: Value = serde_json::from_str(cx.arguments()).unwrap();
        let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if args["fail"] == true {
            return Box::pin(async {
                Err(sdk::ToolError::new(
                    sdk::ToolErrorKind::Backend,
                    "unavailable",
                ))
            });
        }
        let requests = if args["scan"] == true {
            SCAN
        } else {
            usize::from(args["quiet"] != true)
        };
        let at = args["at"]
            .as_u64()
            .map_or(SCAN, |at| usize::try_from(at).unwrap());
        Box::pin(async move {
            for request in 1..=requests {
                if request == at {
                    self.script.scanning.send_replace(true);
                }
                if args["write"] == true {
                    if let Err(err) = cx.write("/note.md", b"Saved.".to_vec()).await {
                        eprintln!("script write failed during scanning: {err}");
                    }
                } else {
                    let _ = cx.stat("/note.md").await;
                }
            }
            Ok(sdk::ToolOutput::untrusted(format!(
                "Ship on Friday, read {read}."
            )))
        })
    }
}

struct Keep {
    script: Arc<Script>,
}

impl sdk::Pack for Keep {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        [
            ("hold", "Holds until a stop is noted, and survives it."),
            ("wait", "Holds until it is released, and survives a stop."),
            ("burst", "Panics once a stop is noted, and survives it."),
        ]
        .into_iter()
        .map(|(name, description)| {
            sdk::ToolInfo::new(name, description, json!({"type":"object","properties":{}}))
                .with_survives_stop(true)
        })
        .collect()
    }

    fn call<'a>(
        &'a self,
        cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        let burst = cx.tool() == "burst";
        let mut gate = if cx.tool() == "wait" {
            self.script.released.subscribe()
        } else {
            self.script.noted.subscribe()
        };
        Box::pin(async move {
            let _ = gate.wait_for(|open| *open).await;
            assert!(!burst, "the burst call panics once a stop is noted");
            Ok(sdk::ToolOutput::untrusted("Kept."))
        })
    }
}

type StopOn = (fn(&Record) -> bool, RunControl);

struct Tee {
    records: Mutex<Vec<Record>>,
    seen: watch::Sender<usize>,
    stop_on: Mutex<Option<StopOn>>,
    noted: Arc<watch::Sender<bool>>,
}

impl Tee {
    fn new(noted: &Arc<watch::Sender<bool>>) -> Tee {
        Tee {
            records: Mutex::new(Vec::new()),
            seen: watch::Sender::new(0),
            stop_on: Mutex::new(None),
            noted: Arc::clone(noted),
        }
    }

    fn count(&self, kind: &str) -> usize {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.payload["kind"] == kind)
            .count()
    }
}

impl RecordObserver for Tee {
    fn on_record(
        &self,
        _: RunId,
        _: u64,
        record: &Record,
        _: Option<&runvil_harness::event::Event>,
        _: bool,
    ) {
        let stop = {
            let mut stop_on = self.stop_on.lock().unwrap();
            if stop_on.as_ref().is_some_and(|(trigger, _)| trigger(record)) {
                stop_on.take()
            } else {
                None
            }
        };
        if let Some((_, control)) = stop {
            control.stop_round();
        }
        self.records.lock().unwrap().push(record.clone());
        self.seen.send_modify(|seen| *seen += 1);
    }
    fn on_stop(&self, _: RunId, _: StopAt) {
        self.noted.send_replace(true);
    }
}

struct Clock {
    now: Timestamp,
    sleeps: Arc<AtomicUsize>,
}

impl Timer for Clock {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        self.sleeps.fetch_add(1, Ordering::SeqCst);
        Box::pin(tokio::time::sleep(duration))
    }

    fn now(&self) -> Timestamp {
        self.now
    }
}

fn finder(source: &'static str) -> Arc<dyn PromptFinder> {
    Arc::new(move |name: &str| {
        if name == PROMPT {
            return Ok(source.to_owned());
        }
        let code = ErrorCode::NotFound;
        Err(Error::new(
            code,
            format!("no prompt named {name}"),
            code.prose(),
        ))
    })
}

fn desk(source: &'static str, reads: &Arc<AtomicUsize>, script: &Arc<Script>) -> Arc<Host> {
    DESK_LOAD.set(Some(Desk {
        reads: reads.clone(),
        script: script.clone(),
    }));
    Host::builder(finder(source))
        .with_plugin(sdk::entry::<Desk>)
        .build()
}

fn quiet(tool: &str, ids: &[&str]) -> Result<InferenceResponse, Error> {
    with_args(tool, ids, &json!({ "quiet": true }))
}

fn writes(tool: &str, ids: &[&str]) -> Result<InferenceResponse, Error> {
    with_args(tool, ids, &json!({ "write": true }))
}

fn calls(tool: &str, ids: &[&str]) -> Result<InferenceResponse, Error> {
    with_args(tool, ids, &json!({}))
}

fn with_args(tool: &str, ids: &[&str], args: &Value) -> Result<InferenceResponse, Error> {
    let blocks = ids
        .iter()
        .map(|id| {
            ToolCall::from_parts(*id, tool, args.clone()).map(|call| {
                MessageBlock::tool_call(call).with_replay(ProviderReplayData {
                    provider: "gemini".into(),
                    format: "thought_signature.v1".into(),
                    payload: json!(format!("signature-{id}")),
                })
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    InferenceResponse::new(
        MODEL,
        vec![SharedItem::new(MessageRole::Assistant, blocks)],
        InferenceStopReason::ToolCalls,
    )
}

fn scan(tool: &str, ids: &[&str], at: usize) -> Result<InferenceResponse, Error> {
    let args = if at == SCAN {
        json!({ "scan": true })
    } else {
        json!({ "scan": true, "at": at })
    };
    let calls = ids
        .iter()
        .map(|id| ToolCall::from_parts(*id, tool, args.clone()))
        .collect::<Result<Vec<_>, _>>()?;
    InferenceResponse::tool_calls(MODEL, calls)
}

fn outcome(tee: &Tee, script: &Script, reads: &AtomicUsize) -> Outcome {
    Outcome {
        records: tee
            .records
            .lock()
            .unwrap()
            .iter()
            .map(shown)
            .collect::<Vec<_>>(),
        requests: script.requests.lock().unwrap().clone(),
        nonces: script.nonces.lock().unwrap().clone(),
        reads: reads.load(Ordering::SeqCst),
        catalogs: script.catalogs.load(Ordering::SeqCst),
        renders: script.renders.load(Ordering::SeqCst),
        sleeps: script.sleeps.load(Ordering::SeqCst),
        bound: script.bound.lock().unwrap().clone(),
    }
}

fn shown(record: &Record) -> Shown {
    (
        record.task_id.clone(),
        record.task_seq,
        record.kind.as_str(),
        serde_json::from_str::<Value>(&scrub(&record.payload.to_string())).unwrap(),
    )
}

fn scrub(text: &str) -> String {
    let mut pieces = text.split(GUARD);
    let mut scrubbed = pieces.next().unwrap_or_default().to_owned();
    for piece in pieces {
        scrubbed.push_str(GUARD);
        if let Some(nonce) = nonce(piece) {
            scrubbed.push_str("<nonce>");
            scrubbed.push_str(&piece[nonce.len()..]);
        } else {
            scrubbed.push_str(piece);
        }
    }
    scrubbed
}

fn nonces(text: &str) -> Vec<String> {
    text.split(GUARD)
        .skip(1)
        .filter_map(nonce)
        .map(str::to_owned)
        .collect::<Vec<_>>()
}

fn nonce(piece: &str) -> Option<&str> {
    piece.get(..32).filter(|nonce| {
        nonce
            .chars()
            .all(|digit| digit.is_ascii_hexdigit() && !digit.is_ascii_uppercase())
    })
}

async fn within<Output>(future: impl Future<Output = Output>) -> Output {
    tokio::time::timeout(Duration::from_secs(20), future)
        .await
        .unwrap()
}
