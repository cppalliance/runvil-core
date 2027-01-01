use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, SharedItem};
use runvil_harness::harness::{FindTextPrompt, LiveServices, PromptSet, RecordKind};
use runvil_harness::vfs::{Op, Origin, VfsRef};
use runvil_harness::{Harness, Host, PromptFinder, RunReport, RunSetup};
use runvil_harness_journal::{ForkPoint, Journal, Launch, RunStatus, Session, StopCondition};
use runvil_plugin_sdk as sdk;
use runvil_types::{
    BlockContent, BoxFuture, Error, ErrorCode, ErrorFact, InferenceStopReason, MessageBlock,
    MessageRole, ModelCatalog, ModelId, ModelRole, PackId, ProviderReplayData, RawProviderExchange,
    StreamEventSink, ToolCall, ToolId,
};
use serde_json::{Value, json};
use tokio::time::timeout;

use super::{FixedTimer, two_models};
use crate::support::{FileProbe, MODEL, OTHER_MODEL, journal_path, remove};

const PROGRAM: &str = r"---
name: archive
description: Read and append binary data
runvil: 0
uses: [acme/blobs]
---

## Capture

```lua
local prefix = tools.call('blobs/change', { phase = 'prefix' })
store.write('saved', prefix)
```

## Continue

```lua
local suffix = tools.call('blobs/change', { phase = 'suffix' })
return store.read('saved') .. '|' .. suffix
```
";

fn start(journal: &Journal) -> Session {
    journal.start(Launch {
        prompt: "archive.md".into(),
        args: "{}".into(),
        model: None,
    })
}

struct Blobs {
    services: Arc<Services>,
}

thread_local! {
    static BLOBS_LOAD: std::cell::Cell<Option<Arc<Services>>> = const { std::cell::Cell::new(None) };
}

impl sdk::Plugin for Blobs {
    const NAME: &'static str = "blobs";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/blobs")];

    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self {
            services: BLOBS_LOAD.take().unwrap(),
        })
    }

    fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        Ok(Box::new(Self {
            services: self.services.clone(),
        }))
    }
}

impl sdk::Pack for Blobs {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        vec![
            sdk::ToolInfo::new(
                "change",
                "Append binary bytes and report the file.",
                json!({"type":"object","properties":{"phase":{"type":"string"}}}),
            )
            .with_changes_files(true),
        ]
    }

    fn render(
        &self,
        cx: &sdk::RenderContext<'_>,
        mut offered: Vec<sdk::ToolInfo>,
    ) -> Result<Vec<sdk::ToolInfo>, sdk::Refusal> {
        self.services.renders.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            serde_json::from_str::<Value>(cx.model).unwrap()["name"],
            OTHER_MODEL
        );
        assert_eq!(offered.len(), 1);
        Ok(vec![offered.pop().unwrap().with_wire_name("strong_change")])
    }

    fn call<'a>(
        &'a self,
        files: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        self.services.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let args: Value = serde_json::from_str(files.arguments()).unwrap();
            let path = if args["phase"] == "prefix" {
                assert_eq!(
                    files
                        .read_range("/missing.bin", 0, 32)
                        .await
                        .unwrap_err()
                        .kind(),
                    sdk::FileErrorKind::NotFound
                );
                files.write("/prefix.bin", [0, 0xfe]).await.unwrap();
                "/prefix.bin"
            } else {
                assert_eq!(args["phase"], "suffix");
                "/current.bin"
            };
            files.append(path, [0xff, 0]).await.unwrap();
            let bytes = files.read_range(path, 0, 32).await.unwrap();
            Ok(sdk::ToolOutput::trusted(format!("{bytes:?}")))
        })
    }
}

#[derive(Default)]
struct Services {
    preparations: AtomicUsize,
    calls: AtomicUsize,
    renders: AtomicUsize,
    guards: AtomicUsize,
    refuse_render: bool,
    broker: Arc<Broker>,
    files: FileProbe,
}

#[derive(Default)]
struct Broker {
    catalogs: AtomicUsize,
    models: Mutex<Vec<String>>,
}

impl Services {
    fn setup(self: &Arc<Self>, session: &Session) -> RunSetup {
        session
            .setup(self.broker.clone(), Arc::new(FixedTimer))
            .live_services(self.clone())
    }
}

impl LiveServices for Services {
    fn prepare_render(&self, packs: &[PackId]) -> Result<(), Error> {
        self.guards.fetch_add(1, Ordering::SeqCst);
        assert_eq!(packs, &[PackId::parse("blobs").unwrap()]);
        if self.refuse_render {
            let mut error =
                Error::from_text(ErrorCode::ToolBackend, "missing private render state");
            error
                .facts
                .insert(ErrorFact::Reason, json!("replay_plugin_state"));
            return Err(error);
        }
        Ok(())
    }

    fn prepare_tool<'a>(&'a self, tool: &'a ToolId) -> BoxFuture<'a, Result<(), Error>> {
        self.preparations.fetch_add(1, Ordering::SeqCst);
        assert_eq!(tool.to_string(), "blobs/change");
        Box::pin(async { Ok(()) })
    }
}

fn with_blobs(finder: Arc<dyn PromptFinder>, services: &Arc<Services>) -> Arc<Host> {
    BLOBS_LOAD.set(Some(services.clone()));
    Host::builder(finder)
        .with_plugin(sdk::entry::<Blobs>)
        .build()
}

async fn drive(session: &Session, files: VfsRef, calls: usize, operations: &[Op]) -> RunReport {
    let services = Arc::new(Services::default());
    let host = with_blobs(FindTextPrompt::new("archive.md", PROGRAM), &services);
    let prompt = host.parse("archive.md").unwrap();

    let setup = services.setup(session).vfs(services.files.mount(files));
    let report = timeout(
        Duration::from_secs(10),
        Harness::new(host, prompt, setup).run(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(services.broker.catalogs.load(Ordering::SeqCst), 1);
    assert!(services.broker.models.lock().unwrap().is_empty());
    assert_eq!(services.renders.load(Ordering::SeqCst), 0);
    assert_eq!(services.preparations.load(Ordering::SeqCst), calls);
    assert_eq!(services.calls.load(Ordering::SeqCst), calls);
    services.files.assert_operations(operations);
    report
}

#[tokio::test]
async fn a_file_step_waits_for_the_parent_then_runs_only_the_new_append() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = start(&journal);
    parent.set_stop_condition(StopCondition::NextEffect { task_id: None });
    let original = VfsRef::default();
    let report = drive(
        &parent,
        original.clone(),
        1,
        &[Op::Read, Op::Write, Op::Append, Op::Read],
    )
    .await;
    assert!(report.result.is_err());
    let hit = parent.breakpoint_hit().unwrap();
    assert!(
        hit.reason.starts_with("stepped vfs effect "),
        "{}",
        hit.reason
    );
    let info = journal.run_info(report.run_id).unwrap();
    assert_eq!(info.status, RunStatus::Paused);
    assert_eq!(info.paused_at_seq, Some(hit.pause_seq));
    let cut = usize::try_from(hit.pause_seq).unwrap();
    let rows = journal.stored_records(report.run_id).unwrap();
    let prefix = &rows[..cut];
    let last = &prefix.last().unwrap().record;
    assert_eq!(last.kind, RecordKind::Answer);
    assert_eq!(last.payload["ToolCall"]["Ok"]["text"], "[0, 254, 255, 0]");
    let requests = prefix
        .iter()
        .filter(|r| r.record.payload.pointer("/Vfs/call").is_some())
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 4);
    for request in &requests {
        assert_eq!(
            request.record.payload["Vfs"]["call"],
            last.effect_id.unwrap()
        );
    }
    assert_eq!(
        requests[2].record.payload["Vfs"]["op"]["Append"]["contents_hex"],
        "ff00"
    );
    let receipts = prefix
        .iter()
        .filter(|r| r.record.payload.get("VfsReceipt").is_some())
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 4);
    assert_eq!(
        receipts[0].answer.as_ref().unwrap()["Err"]["path"],
        "/missing.bin"
    );
    assert_eq!(
        receipts[3].record.payload["VfsReceipt"]["Ok"],
        json!({"Bytes":4})
    );
    assert_eq!(
        receipts[3].answer,
        Some(json!({"Ok":{"Bytes":{"contents_hex":"00feff00"}}}))
    );
    let snapshot = journal.outputs(report.run_id).unwrap().unwrap();
    assert_eq!(snapshot.vfs["prefix.bin"], [0, 0xfe, 0xff, 0]);
    assert!(snapshot.stores.values().all(BTreeMap::is_empty));

    let next = journal
        .fork(report.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    assert_eq!(next.replayed_prefix_len(), cut);
    let current = VfsRef::default();
    current
        .acquire(Origin::new("new external contents"))
        .unwrap()
        .write("/current.bin", &[42])
        .unwrap();
    let child = drive(&next, current.clone(), 1, &[Op::Append, Op::Read]).await;
    let result = child.result.unwrap();
    assert_eq!(result, "[0, 254, 255, 0]|[42, 255, 0]");
    let access = current
        .acquire(Origin::new("check the new mutation"))
        .unwrap();
    assert!(!access.exists("/prefix.bin").unwrap());
    assert_eq!(access.read("/current.bin").unwrap(), [42, 0xff, 0]);
    let trace = journal.stored_records(child.run_id).unwrap();
    assert_eq!(trace[..cut], *prefix);
    assert_eq!(journal.stored_records(report.run_id).unwrap(), rows);

    let replay = journal
        .fork(child.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let final_run = drive(&replay, VfsRef::default(), 0, &[]).await;
    assert_eq!(final_run.result.unwrap(), result);
    assert_eq!(journal.stored_records(final_run.run_id).unwrap(), trace);
    assert_eq!(
        journal.outputs(final_run.run_id).unwrap(),
        journal.outputs(child.run_id).unwrap()
    );
}

const SIGNED: &str = r"---
name: archive
description: Check the signed tool response before publishing
runvil: 0
uses: [acme/blobs]
prompts: [draft.md]
models:
  strong: { fallback: default }
---

## Capture

```lua
tools.offer('blobs/change')
context:user('Append and read')
local answer = models.loop(models.get('strong'))
store.write('saved', answer)
```

## Draft

```lua
var.draft = execute('draft.md', {})
```

## Publish

```lua
local text = models.infer('publish:' .. var.draft .. ':' .. store.read('saved'))
store.write('final', text)
return text
```
";

const DRAFT: &str = "---\nname: draft\ndescription: Draft\nrunvil: 0\n---\n\n## Only\n\n```lua\nreturn 'draft'\n```\n";
const SIGNATURE: &str = "c2lnbmVk";

impl InferenceBroker for Broker {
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
        assert_eq!(request.model().server(), "test");
        let model = request.model().name().to_owned();
        self.models.lock().unwrap().push(model.clone());
        Box::pin(async move {
            let messages = request.messages();
            let tools = request.tools();
            let last = messages.last().unwrap().content();
            if model == OTHER_MODEL {
                assert_eq!(tools.len(), 1);
                let wire = tools[0].name.as_str();
                assert_eq!(wire, "strong_change");
                let signature = ProviderReplayData {
                    provider: "gemini".into(),
                    format: "thought_signature.v1".into(),
                    payload: json!(SIGNATURE),
                };
                if let Some(message) = messages.iter().find(|m| m.role == MessageRole::Assistant) {
                    let [before, call, after] = message.blocks.as_slice() else {
                        panic!("expected text, a signed call and text");
                    };
                    assert_eq!(**before, MessageBlock::text("Checking the file."));
                    assert!(matches!(call.kind, BlockContent::ToolCall(_)));
                    assert_eq!(call.replay.as_ref(), Some(&signature));
                    assert_eq!(**after, MessageBlock::text("One moment."));
                    assert_eq!(last, "[0, 254, 255, 0]");
                    InferenceResponse::text(model, "verified")
                } else {
                    assert_eq!(last, "Append and read");
                    let call = ToolCall::from_parts("signed-1", wire, json!({"phase":"prefix"}))?;
                    let output = SharedItem::new(
                        MessageRole::Assistant,
                        vec![
                            MessageBlock::text("Checking the file."),
                            MessageBlock::tool_call(call).with_replay(signature),
                            MessageBlock::text("One moment."),
                        ],
                    );
                    InferenceResponse::new(model, vec![output], InferenceStopReason::ToolCalls).map(
                        |reply| {
                            reply.with_raw(RawProviderExchange::new(
                                json!({"request":"debug input"}),
                                json!({"response":"debug output"}),
                            ))
                        },
                    )
                }
            } else {
                assert_eq!(model, MODEL);
                assert!(tools.is_empty());
                InferenceResponse::text(model, last)
            }
        })
    }
}

async fn run_signed(session: &Session, sources: &Value, expected_models: &[&str]) -> RunReport {
    let mut finder = PromptSet::new();
    for (name, source) in sources.as_object().unwrap() {
        finder.insert(name, source.as_str().unwrap());
    }
    let services = Arc::new(Services::default());
    let host = with_blobs(Arc::new(finder), &services);
    let prompt = host.parse("archive.md").unwrap();
    let recording = !session.replay_ready().unwrap();
    let setup = services
        .setup(session)
        .vfs(services.files.mount(VfsRef::default()))
        .role_models(BTreeMap::from([(
            ModelRole::new("strong").unwrap(),
            ModelId::new("test", OTHER_MODEL).unwrap(),
        )]));
    let report = timeout(
        Duration::from_secs(10),
        Harness::new(host, prompt, setup).run(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(report.result.is_ok(), "{:?}", report.result);
    assert_eq!(*services.broker.models.lock().unwrap(), expected_models);
    let fresh = usize::from(recording);
    assert_eq!(services.broker.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(services.renders.load(Ordering::SeqCst), fresh);
    assert_eq!(services.preparations.load(Ordering::SeqCst), fresh);
    assert_eq!(services.calls.load(Ordering::SeqCst), fresh);
    services.files.assert_operations(if recording {
        &[Op::Read, Op::Write, Op::Append, Op::Read]
    } else {
        &[]
    });
    report
}

#[tokio::test]
async fn three_steps_replay_a_signed_tool_round_and_edit_only_the_default_model_suffix() {
    let path = journal_path("signed_steps");
    let copy = journal_path("signed_copy");
    let journal = Journal::open(&path).unwrap();
    let sources = json!({"archive.md": SIGNED, "draft.md": DRAFT});
    let session = start(&journal);
    let parent = run_signed(&session, &sources, &[OTHER_MODEL, OTHER_MODEL, MODEL]).await;
    assert_eq!(parent.result.unwrap(), "publish:draft:verified");
    let id = parent.run_id;
    let manifest = journal.manifest(id).unwrap().unwrap();
    assert_eq!(manifest["sources"], sources);
    let trace = journal.stored_records(id).unwrap();
    let outputs = journal.outputs(id).unwrap().unwrap();
    assert_eq!(outputs.stores["0"]["final"], b"publish:draft:verified");
    assert_eq!(outputs.vfs["prefix.bin"], [0, 0xfe, 0xff, 0]);
    assert!(!session.checkpoint_pending());
    std::fs::copy(&path, &copy).unwrap();
    drop(session);
    drop(journal);
    remove(&path);

    let archive = Journal::open_read_only(&copy).unwrap().unwrap();
    let saved = archive.manifest(id).unwrap().unwrap();
    assert_eq!(saved, manifest);
    assert!(saved["models"].is_i64());
    let rows = archive.stored_records(id).unwrap();
    assert_eq!(rows, trace);
    let chats = rows
        .iter()
        .filter_map(|r| r.answer.as_ref()?.get("Chat"))
        .collect::<Vec<_>>();
    assert_eq!(chats.len(), 3);
    assert_eq!(chats[0]["binding"]["alias"], "strong");
    assert_eq!(chats[1]["binding"]["alias"], "strong");
    assert_eq!(chats[0]["binding"]["id"]["name"], OTHER_MODEL);
    assert_eq!(chats[1]["binding"]["id"]["name"], OTHER_MODEL);
    assert_eq!(chats[0]["tools"][0]["wire_name"], "strong_change");
    assert_eq!(chats[1]["tools"], chats[0]["tools"]);
    assert_eq!(chats[2]["binding"]["alias"], "default");
    assert_eq!(chats[2]["binding"]["id"]["name"], MODEL);
    let signed = rows
        .iter()
        .filter_map(|row| row.answer.as_ref()?.get("Ok"))
        .find(|v| v.pointer("/output/0/blocks/1/replay/payload") == Some(&json!(SIGNATURE)))
        .unwrap();
    assert!(signed.get("raw").is_none());
    let blocks = &signed["output"][0]["blocks"];
    assert_eq!(blocks[0]["text"], "Checking the file.");
    assert_eq!(blocks[2]["text"], "One moment.");
    assert_eq!(archive.outputs(id).unwrap().unwrap(), outputs);
    drop(archive);

    let journal = Journal::open(&copy).unwrap();
    let replay = journal.fork(id, ForkPoint::PauseOrEnd, None).unwrap();
    let identical = run_signed(&replay, &saved["sources"], &[]).await;
    assert_eq!(identical.result.unwrap(), "publish:draft:verified");
    assert_eq!(journal.stored_records(identical.run_id).unwrap(), trace);
    let fork = journal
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
    let mut edited = saved["sources"].clone();
    edited["archive.md"] = Value::from(SIGNED.replace("publish:", "edited:"));
    let child = run_signed(&fork, &edited, &[MODEL]).await;
    assert_eq!(child.result.unwrap(), "edited:draft:verified");
    let child_source = journal.manifest(child.run_id).unwrap().unwrap();
    assert_eq!(child_source["sources"], edited);
    let child_rows = journal.stored_records(child.run_id).unwrap();
    let cut = fork.replayed_prefix_len();
    assert_eq!(child_rows[..cut], trace[..cut]);
    let grandchild = journal
        .fork(child.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let again = run_signed(&grandchild, &child_source["sources"], &[]).await;
    assert_eq!(again.result.unwrap(), "edited:draft:verified");
    assert_eq!(journal.stored_records(again.run_id).unwrap(), child_rows);
    assert_eq!(journal.manifest(id).unwrap().unwrap(), manifest);
    assert_eq!(journal.stored_records(id).unwrap(), trace);
    drop((grandchild, fork, replay, journal));
    remove(&copy);
}

#[tokio::test]
async fn replay_skips_the_render_guard_but_a_new_render_requires_private_state() {
    let journal = Journal::open(std::path::Path::new(":memory:")).unwrap();
    let sources = json!({"archive.md": SIGNED, "draft.md": DRAFT});
    let parent = run_signed(
        &start(&journal),
        &sources,
        &[OTHER_MODEL, OTHER_MODEL, MODEL],
    )
    .await;
    let fork = journal
        .fork(
            parent.run_id,
            ForkPoint::AfterSection {
                section: "Draft".into(),
                task_id: Some("0".into()),
                occurrence: 1,
            },
            None,
        )
        .unwrap();
    let mut finder = PromptSet::new();
    let edited = SIGNED.replace(
        "local text = models.infer",
        "tools.offer('blobs/change')\ncontext:user('Again')\npcall(models.loop, models.get('strong'))\nlocal text = models.infer",
    );
    finder.insert("archive.md", &edited);
    finder.insert("draft.md", DRAFT);
    let services = Arc::new(Services {
        refuse_render: true,
        ..Services::default()
    });
    let host = with_blobs(Arc::new(finder), &services);
    let prompt = host.parse("archive.md").unwrap();
    let setup = services.setup(&fork);
    let report = Harness::new(host.clone(), prompt.clone(), setup)
        .run()
        .await
        .unwrap();
    let error = report.result.unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolBackend);
    assert_eq!(error.facts[&ErrorFact::Reason], "replay_plugin_state");
    assert_eq!(
        journal.run_info(report.run_id).unwrap().status,
        RunStatus::Failed
    );
    assert!(
        error.message.contains("missing private render state"),
        "{error}"
    );
    assert_eq!(
        journal.run_info(report.run_id).unwrap().replayed_records,
        u64::try_from(fork.replayed_prefix_len()).unwrap()
    );
    assert_eq!(services.guards.load(Ordering::SeqCst), 1);
    let replay = journal
        .fork(report.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let again = Harness::new(host, prompt, services.setup(&replay))
        .run()
        .await
        .unwrap();
    assert_eq!(again.result.unwrap_err(), error);
    assert_eq!(
        journal.stored_records(again.run_id).unwrap(),
        journal.stored_records(report.run_id).unwrap()
    );
    assert_eq!(services.guards.load(Ordering::SeqCst), 1);
    assert_eq!(services.renders.load(Ordering::SeqCst), 0);
    assert_eq!(services.broker.catalogs.load(Ordering::SeqCst), 2);
    assert!(services.broker.models.lock().unwrap().is_empty());
    assert_eq!(services.preparations.load(Ordering::SeqCst), 0);
    assert_eq!(services.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_stop_after_a_denied_file_write_replays_from_the_journal() {
    struct ReadOnlyAsk(Arc<std::sync::atomic::AtomicBool>);

    thread_local! {
        static ASK_FLAG: std::cell::Cell<Option<Arc<std::sync::atomic::AtomicBool>>> =
            const { std::cell::Cell::new(None) };
    }

    impl sdk::Plugin for ReadOnlyAsk {
        const NAME: &'static str = "ro_ask";
        const VERSION: &'static str = "1";
        const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/ro_ask")];

        fn load(_: &str) -> Result<Self, sdk::Refusal> {
            Ok(Self(ASK_FLAG.take().unwrap()))
        }

        fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
            Ok(Box::new(Self(self.0.clone())))
        }
    }

    impl sdk::Pack for ReadOnlyAsk {
        fn tools(&self) -> Vec<sdk::ToolInfo> {
            vec![sdk::ToolInfo::new(
                "try_write",
                "Attempt a denied write and wait.",
                json!({"type":"object","properties":{}}),
            )]
        }

        fn call<'a>(
            &'a self,
            files: sdk::ToolCall<'a>,
        ) -> BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
            let asked = self.0.clone();
            Box::pin(async move {
                assert_eq!(
                    files.write("/denied.bin", [1]).await.unwrap_err().kind(),
                    sdk::FileErrorKind::Denied
                );
                asked.store(true, Ordering::SeqCst);
                std::future::pending().await
            })
        }
    }

    let source = "---\nname: denied\ndescription: d\nrunvil: 0\nuses: [acme/ro_ask]\n---\n\n\
        ## First\n\n```lua\n\
        local ok, err = pcall(tools.call, 'ro_ask/try_write')\n\
        var.stopped = tostring(ok) .. ':' .. err.kind\n```\n\n\
        ## Second\n\n```lua\nreturn var.stopped\n```\n";

    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent_session = journal.start(Launch {
        prompt: "denied.md".into(),
        args: "{}".into(),
        model: None,
    });
    let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    ASK_FLAG.set(Some(asked.clone()));
    let host = Host::builder(FindTextPrompt::new("denied.md", source))
        .with_plugin(sdk::entry::<ReadOnlyAsk>)
        .build();
    let prompt = host.parse("denied.md").unwrap();
    let broker = Arc::new(Broker::default());
    let harness = Harness::new(
        host.clone(),
        prompt.clone(),
        parent_session.setup(broker.clone(), Arc::new(FixedTimer)),
    );
    let control = harness.control();
    let stopper = tokio::spawn(async move {
        while !asked.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        control.stop_round();
    });
    let (parent, stopped_task) = timeout(Duration::from_secs(10), async {
        tokio::join!(harness.run(), stopper)
    })
    .await
    .unwrap();
    stopped_task.unwrap();
    let parent = parent.unwrap();
    assert_eq!(parent.result, Ok("false:canceled".to_owned()));

    let child_session = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let child = timeout(
        Duration::from_secs(10),
        Harness::new(
            host,
            prompt,
            child_session.setup(broker, Arc::new(FixedTimer)),
        )
        .run(),
    )
    .await
    .unwrap()
    .expect("replaying the stop after a denied write succeeds");
    assert_eq!(child.result, parent.result);
    assert_eq!(
        journal.stored_records(child.run_id).unwrap(),
        journal.stored_records(parent.run_id).unwrap()
    );
}
