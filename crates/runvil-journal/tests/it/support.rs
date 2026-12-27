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

use runvil_harness::harness::{Record, RunId, RunMeta, RunRecorder, StopAt, Timer};
use runvil_harness::plugin::{Pack, PackInfo, PackRegistry, RenderContext, ToolContext};
use runvil_harness::vfs::{Op, Origin, Policy, Verdict, VfsOp, VfsPath, VfsRef};
use runvil_harness::{Harness, Host, PromptFinder, RunControl, RunReport, RunSetup};
use runvil_journal::{Journal, Launch, Session};
use runvil_types::{
    BlockContent, BoxFuture, ClientTimings, Error, ErrorCode, InferenceBroker, InferenceMetrics,
    InferenceRequest, InferenceResponse, InferenceStopReason, Message, MessageBlock, MessageRole,
    ModelCatalog, ModelDescriptor, ModelId, PackId, ProviderReplayData, StreamEventSink,
    ThinkingSupport, Timestamp, ToolCall, ToolDescriptor, ToolId, ToolOutput,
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
    "  messages:user(tasks.receive())\n",
    "  pcall(models.loop, models.get('default'))\n",
    "end\n",
    "```\n",
);

pub(crate) const BARE: &str = concat!(
    "---\nname: desk\ndescription: Talks with the operator over the desk's notes\nrunvil: 0\n",
    "uses:\n  - user\n  - acme/desk\n",
    "---\n\n## Conversation\n\n```lua\n",
    "while true do\n",
    "  messages:user(tasks.receive())\n",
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
    "  messages:user(tasks.receive())\n",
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
    "  messages:user(tasks.receive())\n",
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
    "  messages:user(tasks.receive())\n",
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
    "  messages:user(tasks.receive())\n",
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
    session: Option<Session>,
    task: JoinHandle<Result<RunReport, Error>>,
    tee: Arc<Tee>,
    script: Arc<Script>,
    reads: Arc<AtomicUsize>,
}

impl Phase {
    pub(crate) async fn journaled(path: &Path, source: &'static str, replies: &[Reply]) -> Phase {
        Phase::over(
            path,
            source,
            Script::new(replies, &[MODEL]),
            VfsRef::default(),
        )
        .await
    }

    pub(crate) async fn over_files(path: &Path, source: &'static str, files: VfsRef) -> Phase {
        Phase::over(path, source, Script::new(&[], &[MODEL]), files).await
    }

    pub(crate) async fn listing(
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
        .await
    }

    pub(crate) async fn unlisted(path: &Path, source: &'static str) -> Phase {
        Phase::over(path, source, Script::new(&[], &[]), VfsRef::default()).await
    }

    pub(crate) async fn slow(path: &Path, source: &'static str, listing: Duration) -> Phase {
        let script = Script {
            listing,
            ..Script::new(&[], &[MODEL])
        };
        Phase::over(path, source, script, VfsRef::default()).await
    }

    pub(crate) fn uninterrupted(source: &'static str, replies: &[Reply]) -> Phase {
        let script = Arc::new(Script::new(replies, &[MODEL]));
        let reads = Arc::new(AtomicUsize::new(0));
        let tee = Arc::new(Tee::new(Arc::new(Null), &script.noted));
        let packs = desk(&reads, &script);
        let host = Host::builder(finder(source))
            .with_rust_plugin(move |registry| {
                *registry = packs;
                Ok(())
            })
            .build();
        let prompt = host.parse(PROMPT).unwrap();
        let setup = RunSetup {
            has_user: true,
            ..RunSetup::new(
                tee.clone(),
                script.clone(),
                Arc::new(script.clock(FIRST_START)),
            )
        };
        let harness = Harness::new(host, prompt, setup);
        Phase {
            control: harness.control(),
            session: None,
            task: tokio::spawn(harness.run()),
            tee,
            script,
            reads,
        }
    }

    pub(crate) async fn caught_up(&self) -> bool {
        self.session.as_ref().unwrap().replayed().await
    }

    pub(crate) async fn replayed(&self) {
        if let Some(session) = &self.session {
            assert!(within(session.replayed()).await);
        }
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
        outcome(&self.tee, &self.script, &self.reads)
    }

    pub(crate) async fn ended(self) -> (Result<RunReport, Error>, Outcome) {
        let report = within(self.task).await.unwrap();
        (report, outcome(&self.tee, &self.script, &self.reads))
    }

    async fn over(path: &Path, source: &'static str, script: Script, files: VfsRef) -> Phase {
        let journal = Journal::open(path).await.unwrap();
        let (session, now) = if let Some((run, _)) = journal.unfinished().await.unwrap() {
            (journal.resume(run).await.unwrap(), LATER_START)
        } else {
            let launch = Launch {
                prompt: PROMPT.to_owned(),
                args: "{}".to_owned(),
                model: None,
            };
            (journal.start(launch), FIRST_START)
        };
        let script = Arc::new(script);
        let reads = Arc::new(AtomicUsize::new(0));
        let setup = session.setup(script.clone(), Arc::new(script.clock(now)));
        let tee = Arc::new(Tee::new(Arc::clone(&setup.recorder), &script.noted));
        let setup = RunSetup {
            recorder: tee.clone(),
            has_user: true,
            ..setup
        }
        .vfs(files);
        let harness = session
            .harness(desk(&reads, &script), finder(source), setup)
            .unwrap();
        Phase {
            control: harness.control(),
            session: Some(session),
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
    let journal = Journal::open(path).await.unwrap();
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
    let (packs, setup) = parts_of(session);
    session.harness(packs, finder(source), setup)
}

pub(crate) fn direct_harness(session: &Session, source: &'static str) -> Harness {
    let (packs, setup) = parts_of(session);
    let host = Host::builder(finder(source))
        .with_rust_plugin(move |registry| {
            *registry = packs;
            Ok(())
        })
        .build();
    let prompt = host.parse(PROMPT).unwrap();
    Harness::new(host, prompt, setup)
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

pub(crate) async fn journal(path: &Path) -> Vec<Shown> {
    let journal = Journal::open(path).await.unwrap();
    let (run, _) = journal.unfinished().await.unwrap().unwrap();
    journal
        .records(run)
        .await
        .unwrap()
        .iter()
        .map(shown)
        .collect::<Vec<_>>()
}

pub(crate) async fn unfinished(path: &Path) -> Option<i64> {
    let journal = Journal::open(path).await.unwrap();
    journal
        .unfinished()
        .await
        .unwrap()
        .map(|(run, _)| run.get())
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

const DESK_PACK: PackInfo = PackInfo::new("acme/desk").description("Reads the notes on the desk");

const KEEP_PACK: PackInfo = PackInfo::new("acme/keep").description("Keeps a call through a stop");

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
                    let output = Message::new(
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

struct Desk {
    read: ToolDescriptor,
    write: ToolDescriptor,
    reads: Arc<AtomicUsize>,
    script: Arc<Script>,
}

impl Pack for Desk {
    fn tools(&self) -> Vec<ToolDescriptor> {
        Vec::from([self.read.clone(), self.write.clone()])
    }

    fn render<'a>(
        &'a self,
        _cx: RenderContext<'a>,
        offered: Vec<ToolDescriptor>,
    ) -> BoxFuture<'a, Result<Vec<ToolDescriptor>, Error>> {
        self.script.renders.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(offered) })
    }

    fn call<'a>(
        &'a self,
        cx: ToolContext<'a>,
        args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if args["fail"] == true {
            return Box::pin(async { Err(Error::unavailable()) });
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
                let op = if args["write"] == true {
                    VfsOp::Write {
                        path: "/note.md".to_owned(),
                        contents: b"Saved.".to_vec(),
                    }
                } else {
                    VfsOp::Exists {
                        path: "/note.md".to_owned(),
                    }
                };
                let _ = cx.files().request(op).await;
            }
            Ok(ToolOutput::untrusted(format!(
                "Ship on Friday, read {read}."
            )))
        })
    }
}

struct Keep {
    hold: ToolDescriptor,
    wait: ToolDescriptor,
    burst: ToolDescriptor,
    script: Arc<Script>,
}

impl Pack for Keep {
    fn tools(&self) -> Vec<ToolDescriptor> {
        Vec::from([self.hold.clone(), self.wait.clone(), self.burst.clone()])
    }

    fn call<'a>(
        &'a self,
        cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        let burst = cx.tool().name() == self.burst.name;
        let mut gate = if cx.tool().name() == self.wait.name {
            self.script.released.subscribe()
        } else {
            self.script.noted.subscribe()
        };
        Box::pin(async move {
            let _ = gate.wait_for(|open| *open).await;
            assert!(!burst, "the burst call panics once a stop is noted");
            Ok(ToolOutput::untrusted("Kept."))
        })
    }
}

type StopOn = (fn(&Record) -> bool, RunControl);

struct Tee {
    inner: Arc<dyn RunRecorder>,
    records: Mutex<Vec<Record>>,
    seen: watch::Sender<usize>,
    stop_on: Mutex<Option<StopOn>>,
    noted: Arc<watch::Sender<bool>>,
}

impl Tee {
    fn new(inner: Arc<dyn RunRecorder>, noted: &Arc<watch::Sender<bool>>) -> Tee {
        Tee {
            inner,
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

impl RunRecorder for Tee {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        self.inner.begin_run(meta)
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            let stop = {
                let mut stop_on = self.stop_on.lock().unwrap();
                if stop_on
                    .as_ref()
                    .is_some_and(|(trigger, _)| trigger(&record))
                {
                    stop_on.take()
                } else {
                    None
                }
            };
            if let Some((_, control)) = stop {
                control.stop_round();
            }
            self.inner.append(run, record.clone()).await?;
            self.records.lock().unwrap().push(record);
            self.seen.send_modify(|seen| *seen += 1);
            Ok(())
        })
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        self.noted.send_replace(true);
        self.inner.record_stop(run, stop)
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.end_run(run, result)
    }
}

struct Null;

impl RunRecorder for Null {
    fn begin_run(&self, _meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        Box::pin(async { Ok(RunId::from_raw(1)) })
    }

    fn append(&self, _run: RunId, _record: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }

    fn end_run(
        &self,
        _run: RunId,
        _result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async { Ok(()) })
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

fn desk(reads: &Arc<AtomicUsize>, script: &Arc<Script>) -> PackRegistry {
    let reads = Arc::clone(reads);
    let desk_script = Arc::clone(script);
    let keep_script = Arc::clone(script);
    let mut registry = PackRegistry::new();
    registry
        .insert(DESK_PACK, move |id: &PackId| {
            let read = ToolId::parse(&format!("{id}/read"))?.into_tool_info(
                "Reads the notes on the desk.",
                json!({ "type": "object", "properties": {} }),
            );
            let write = ToolId::parse(&format!("{id}/write"))?
                .into_tool_info(
                    "Writes the notes on the desk.",
                    json!({ "type": "object", "properties": {} }),
                )
                .with_changes_files(true);
            let desk = Desk {
                read,
                write,
                reads: Arc::clone(&reads),
                script: Arc::clone(&desk_script),
            };
            Ok(Arc::new(desk) as Arc<dyn Pack>)
        })
        .unwrap();
    registry
        .insert(KEEP_PACK, move |id: &PackId| {
            let hold = ToolId::parse(&format!("{id}/hold"))?
                .into_tool_info(
                    "Holds until a stop is noted, and survives it.",
                    json!({ "type": "object", "properties": {} }),
                )
                .with_survives_stop(true);
            let wait = ToolId::parse(&format!("{id}/wait"))?
                .into_tool_info(
                    "Holds until it is released, and survives a stop.",
                    json!({ "type": "object", "properties": {} }),
                )
                .with_survives_stop(true);
            let burst = ToolId::parse(&format!("{id}/burst"))?
                .into_tool_info(
                    "Panics once a stop is noted, and survives it.",
                    json!({ "type": "object", "properties": {} }),
                )
                .with_survives_stop(true);
            let keep = Keep {
                hold,
                wait,
                burst,
                script: Arc::clone(&keep_script),
            };
            Ok(Arc::new(keep) as Arc<dyn Pack>)
        })
        .unwrap();
    registry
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
        vec![Message::new(MessageRole::Assistant, blocks)],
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

fn parts_of(session: &Session) -> (PackRegistry, RunSetup) {
    let script = Arc::new(Script::new(&[], &[MODEL]));
    let reads = Arc::new(AtomicUsize::new(0));
    let setup = session.setup(script.clone(), Arc::new(script.clock(LATER_START)));
    let setup = RunSetup {
        has_user: true,
        ..setup
    };
    (desk(&reads, &script), setup)
}
