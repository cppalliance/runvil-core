//! Replay at the dispatch boundary and the end no Harness run reaches:
//! a run left with nothing to await by a lost effect ends recorded
//! with an `Internal` error and ends its send queue as it ends, so a
//! message the loop accepted and never delivered comes back unread and
//! every later send is refused.

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::recorder::{FileObservation, RecordDetail, Recording, StopAt, StopCheck};
use futures_util::FutureExt as _;
use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse};
use runvil_engine::ToolCatalog;
use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::{EffectAnswer, EffectId, VfsReceipt};
use runvil_engine::ids::Provenance;
use runvil_engine::vfs::{MemoryBackend, VfsError, VfsOp, VfsOutcome, VfsRef};
use runvil_engine::{Prompt, Run, RunParams, RunSeed, Step};
use runvil_plugin_sdk as sdk;
use runvil_types::{
    BoxFuture, Error, ErrorCode, InferenceRoundId, ModelBinding, ModelCatalog, ModelControlSupport,
    ModelDescriptor, ModelId, ModelRole, ModelSelection, PackId, StreamEventSink, Timestamp,
    ToolId, ToolOutput,
};
use serde_json::{Value, json};

use super::{CommitLog, Dispatch, DriveError, RunControl, STALLED, drive};
use crate::harness::{RunReport, RunSetup};
use crate::models::LiveRouting;
use crate::packs::{PackSet, RunPacks};
use crate::performers::Timer;
use crate::recorder::{Control, ControlPoint};
use crate::recorder::{MemoryRecorder, Record, RecordKind, RunId, RunMeta, RunRecorder};
use crate::{FindTextPrompt, Harness, Host, HostResources, LiveServices, Replay, RunHistory};

/// The fixed seed the run and its recorded meta take.
const SEED: RunSeed = RunSeed::from_bytes([7; 32]);

/// A run of one section that calls the tool `tests/runner/wait`, stepped
/// once with its tool call kept from the loop: the run waits on an effect
/// the loop never sees.
fn lost_run() -> Run {
    parked_run().0
}

fn parked_run() -> (Run, EffectId, Provenance) {
    let source = "---\nname: lost\ndescription: d\nrunvil: 0\n---\n\n## Only\n\n\
        ```lua\nreturn tools.call('tests/runner/wait')\n```\n";
    let prompt = Prompt::parse(&|_: &str| Ok(source.to_owned()), "prompt");
    let wait = ToolId::parse("tests/runner/wait")
        .expect("the wait tool id is valid")
        .into_tool_info(
            "Wait until the test answers.",
            json!({ "type": "object", "properties": {} }),
        );
    let params = RunParams::new(SEED, Timestamp::UNIX_EPOCH)
        .with_tools(ToolCatalog::new([wait]).expect("the one-tool catalog is valid"));
    let mut run = Run::new(Arc::new(prompt.expect("the prompt parses")), "{}", params);
    let Step::Pending { effects, .. } = run.step() else {
        panic!("the run parks on its tool call");
    };
    assert_eq!(effects.len(), 1, "the one tool call the loop never sees");
    (run, effects[0].id(), effects[0].provenance().clone())
}

#[test]
fn standalone_tools_only_holds_submitted_round_until_withdrawal() {
    use super::{Flights, Reach};
    use std::task::{Context, Waker};

    for drain in [false, true] {
        let (_run, id, provenance) = parked_run();
        let mut flights = Flights::new(std::num::NonZeroUsize::MIN, true);
        let polls = Arc::new(AtomicUsize::new(0));
        let count = polls.clone();
        flights.start(
            id,
            provenance,
            true,
            Box::pin(async move {
                count.fetch_add(1, Ordering::SeqCst);
                EffectAnswer::Dropped
            }),
        );
        flights.hold_non_tools();
        if drain {
            assert!(flights.landed_now().is_none());
        } else {
            assert!(
                flights
                    .poll_landed(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }
        assert_eq!(flights.abort(Reach::Withdrawn(&[id]))[0].0, id);
        assert!(flights.landed_now().is_none());
        assert!(flights.is_empty());
        assert_eq!(polls.load(Ordering::SeqCst), 0);
    }
}

/// Records into `inner`, and sends `text` through `control` as it takes
/// its first record: a Host's message arriving while the loop records.
struct SendsOnFirstAppend {
    inner: MemoryRecorder,
    control: RunControl,
    text: &'static str,
    sent: AtomicBool,
}

impl RunRecorder for SendsOnFirstAppend {
    fn begin_run(&self, meta: RunMeta) -> Result<RunId, Error> {
        self.inner.begin_run(meta)
    }

    fn append(&self, run: RunId, record: &Record) -> Result<(), Error> {
        if !self.sent.swap(true, Ordering::SeqCst) {
            assert!(
                self.control.send(self.text.to_owned()),
                "the live run accepts {}",
                self.text
            );
        }
        self.inner.append(run, record)
    }

    fn end_run(&self, run: RunId, result: Result<String, Error>) -> Result<(), Error> {
        self.inner.end_run(run, result)
    }
}

/// A performer for every kind the loop never sees the lost run issue;
/// reaching one is the test's failure.
struct Unused;

impl InferenceBroker for Unused {
    fn catalog(&self) -> ModelCatalog {
        ModelCatalog::empty()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        _: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        unreachable!("the lost run issues no Chat effect")
    }
}

impl Timer for Unused {
    fn sleep(&self, _duration: Duration) -> BoxFuture<'static, ()> {
        unreachable!("the lost run issues no Timer effect")
    }
}

#[tokio::test]
async fn a_run_left_with_nothing_to_await_ends_recorded_with_an_internal_error() {
    let recorder = Arc::new(MemoryRecorder::new());
    let meta = RunMeta {
        seed: SEED,
        started_at: Timestamp::UNIX_EPOCH,
    };
    let setup = RunSetup::new(recorder.clone(), Arc::new(Unused), Arc::new(Unused));
    let log = CommitLog::begin(&setup, &meta).unwrap();
    let run_id = log.run_id;
    let control = RunControl::new(CancelHandle::new());

    let report = drive(
        lost_run(),
        log,
        RunPacks::default(),
        &LiveRouting::Unavailable(Error::unavailable()),
        (&ModelCatalog::empty(), &ModelSelection::default()),
        Some(Error::unavailable()),
        &control,
    )
    .await
    .expect("the recorder accepts the stalled run's end");
    let error = report.result.as_ref().expect_err("a stall ends the run");
    assert_eq!(error.code, ErrorCode::Internal);
    assert_eq!(error.located_message(), STALLED);
    assert_eq!(
        recorder.result(run_id),
        Some(report.result.clone()),
        "the recorder ends the stalled run with its result"
    );
    assert!(
        recorder.records(run_id).is_empty(),
        "the stalled step reported nothing and issued nothing"
    );
}

#[tokio::test]
async fn a_run_left_with_nothing_to_await_reports_the_message_it_never_delivered_and_refuses_later_ones()
 {
    let control = RunControl::new(CancelHandle::new());
    let recorder = Arc::new(SendsOnFirstAppend {
        inner: MemoryRecorder::new(),
        control: control.clone(),
        text: "second",
        sent: AtomicBool::new(false),
    });
    let meta = RunMeta {
        seed: SEED,
        started_at: Timestamp::UNIX_EPOCH,
    };
    let history = Arc::new(History::default());
    let setup = RunSetup::restored(
        Recording::paired(recorder.clone(), history.clone()),
        Ok(Arc::new(Unused)),
        Arc::new(Unused),
    );
    let log = CommitLog::begin(&setup, &meta).unwrap();
    let run_id = log.run_id;
    assert!(control.send("first".to_owned()));

    // The loop delivers `first` before its first step, and `second`
    // arrives as the loop records that delivery. The step then finds
    // nothing to await, so the loop never delivers `second`.
    let report = drive(
        lost_run(),
        log,
        RunPacks::default(),
        &LiveRouting::Unavailable(Error::unavailable()),
        (&ModelCatalog::empty(), &ModelSelection::default()),
        Some(Error::unavailable()),
        &control,
    )
    .await
    .expect("the recorder accepts the stalled run's end");

    let error = report.result.as_ref().expect_err("a stall ends the run");
    assert_eq!(error.code, ErrorCode::Internal);
    assert_eq!(error.located_message(), STALLED);
    assert_eq!(recorder.inner.result(run_id), Some(report.result.clone()));
    assert_eq!(
        report.unread,
        ["second"],
        "the message the loop accepted and never delivered"
    );
    assert_eq!(*history.unread.lock().unwrap(), Some(report.unread));
    assert!(
        !control.send("late".to_owned()),
        "the ended run refuses the message"
    );
}

/// Scripted answers with their absolute record positions.
#[derive(Default)]
struct History {
    ends: AtomicUsize,
    fail_end: AtomicBool,
    interactions: Mutex<Vec<String>>,
    recorder: MemoryRecorder,
    ready: bool,
    controls: Mutex<Vec<(ControlPoint, Control)>>,
    refuse_control: AtomicBool,
    dispatched: Mutex<Vec<(InferenceRoundId, ModelBinding)>>,
    diverged: bool,
    cancel: CancelHandle,
    cancel_at_receipt: bool,
    script: Mutex<VecDeque<Dispatch>>,
    details: Mutex<Vec<Value>>,
    outcomes: Mutex<Vec<Result<VfsOutcome, VfsError>>>,
    prefix: u64,
    receipts: Mutex<Vec<usize>>,
    control: OnceLock<RunControl>,
    cancel_on: Mutex<Option<(&'static str, usize)>>,
    prepared: Mutex<Vec<String>>,
    unread: Mutex<Option<Vec<String>>>,
}

impl RunRecorder for History {
    fn begin_run(&self, meta: RunMeta) -> Result<RunId, Error> {
        self.recorder.begin_run(meta)
    }

    fn append(&self, run: RunId, record: &Record) -> Result<(), Error> {
        if record.payload.get("VfsReceipt").is_some() {
            self.receipts
                .lock()
                .unwrap()
                .push(self.recorder.records(run).len());
            if self.cancel_at_receipt {
                self.cancel.cancel();
            }
        }
        if record.kind == RecordKind::Effect
            && let Some((kind, remaining)) = &mut *self.cancel_on.lock().unwrap()
            && record.payload.get(*kind).is_some()
        {
            *remaining -= 1;
            if *remaining == 0 {
                self.control.get().unwrap().cancel();
            }
        }
        self.recorder.append(run, record)
    }

    fn record_control(
        &self,
        run: RunId,
        point: ControlPoint,
        control: &Control,
    ) -> Result<(), Error> {
        if self.refuse_control.load(Ordering::SeqCst) {
            return Err(Error::from_text(ErrorCode::Io, "control refused"));
        }
        self.controls.lock().unwrap().push((point, control.clone()));
        self.recorder.record_control(run, point, control)
    }

    fn end_run(&self, run: RunId, result: Result<String, Error>) -> Result<(), Error> {
        self.ends.fetch_add(1, Ordering::SeqCst);
        if self.fail_end.load(Ordering::SeqCst) {
            return Err(Error::from_text(ErrorCode::Io, "terminal write failed"));
        }
        self.recorder.end_run(run, result)
    }
    fn append_detailed(
        &self,
        run: RunId,
        record: &Record,
        detail: RecordDetail<'_>,
    ) -> Result<(), Error> {
        let payload = match detail {
            RecordDetail::Effect { id, effect } => {
                assert_eq!(record.effect_id, Some(id.get()));
                effect.record()
            }
            RecordDetail::Answer { id, answer, file } => {
                assert_eq!(record.effect_id, Some(id.get()));
                if let Some(FileObservation::Live(file)) = file {
                    self.outcomes.lock().unwrap().push(file.clone());
                }
                answer.record()
            }
            RecordDetail::Inbox { event, .. } => return self.append_event(run, record, event),
        };
        assert_eq!(payload, record.payload);
        self.details.lock().unwrap().push(payload);
        self.append(run, record)
    }
}

impl LiveServices for History {
    fn prepare_tool<'a>(&'a self, tool: &'a ToolId) -> BoxFuture<'a, Result<(), Error>> {
        self.prepared.lock().unwrap().push(tool.to_string());
        Box::pin(async { Ok(()) })
    }
}

impl RunHistory for History {
    fn start(
        &self,
        control: RunControl,
        _: &Prompt,
        _: &mut RunSetup,
    ) -> Result<Option<Timestamp>, Error> {
        self.control.set(control).unwrap();
        Ok(None)
    }

    fn recorded_inputs(&self) -> Result<Option<(Value, ModelCatalog, ModelSelection)>, Error> {
        Ok(self.ready.then(|| {
            (
                json!({"tools":[probe_tool().with_pack("probe")]}),
                ModelCatalog::new([descriptor("first"), descriptor("local")]).unwrap(),
                ModelSelection {
                    selected_model: Some(model("local")),
                    ..Default::default()
                },
            )
        }))
    }

    fn prepared(
        &self,
        _: RunId,
        _: Value,
        _: &ModelCatalog,
        _: &ModelSelection,
    ) -> Result<(), Error> {
        Ok(())
    }

    fn dispatched(
        &self,
        _id: EffectId,
        round: InferenceRoundId,
        binding: &ModelBinding,
        _options: &runvil_types::InferenceOptions,
    ) {
        self.dispatched
            .lock()
            .unwrap()
            .push((round, binding.clone()));
    }

    fn replay(&self, _: &Provenance) -> Result<(Replay, Vec<(usize, VfsOp)>), Error> {
        if self.diverged {
            return Err(Error::from_text(
                ErrorCode::RecorderFailed,
                "request differs",
            ));
        }
        Ok(match self.script.lock().unwrap().pop_front() {
            Some(dispatch) => (dispatch.replay, dispatch.files),
            None => (Replay::Live, Vec::new()),
        })
    }

    fn replayed_prefix_len(&self) -> u64 {
        self.prefix
    }

    fn unread(&self, texts: &[String]) {
        *self.unread.lock().unwrap() = Some(texts.to_vec());
    }
}

fn file_ops() -> [VfsOp; 2] {
    [
        VfsOp::Append {
            path: "/data".to_owned(),
            contents: vec![0, 255],
        },
        VfsOp::ReadRange {
            path: "/data".to_owned(),
            offset: 0,
            len: 2,
        },
    ]
}

#[derive(Default, Clone, Copy)]
enum ProbeAction {
    #[default]
    Files,
    Return,
    Block,
}

#[derive(Default)]
struct Probe {
    action: ProbeAction,
    instances: AtomicUsize,
    calls: Arc<AtomicUsize>,
    renders: Mutex<Vec<ModelId>>,
}

// The synchronous load takes this test's counters; subsequent calls may move threads.
thread_local! {static NEXT_PROBE: std::cell::Cell<Option<Arc<Probe>>> = const {std::cell::Cell::new(None)};}
struct LinkedProbe(Arc<Probe>);
impl sdk::Plugin for LinkedProbe {
    const NAME: &'static str = "probe";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("tests/probe")];
    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        NEXT_PROBE
            .take()
            .map(Self)
            .ok_or_else(|| sdk::Refusal::new("missing probe"))
    }
    fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        self.0.instances.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Self(self.0.clone())))
    }
}
fn probe_tool() -> sdk::ToolInfo {
    sdk::ToolInfo::new(
        "read",
        "Append and read two bytes.",
        json!({"type":"object","properties":{}}),
    )
    .with_changes_files(true)
}

impl sdk::Pack for LinkedProbe {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        vec![probe_tool()]
    }
    fn call<'a>(
        &'a self,
        cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            match self.0.action {
                ProbeAction::Files => {}
                ProbeAction::Return => return Ok(sdk::ToolOutput::trusted("done")),
                ProbeAction::Block => return std::future::pending().await,
            }
            cx.request_permission(|| sdk::PermissionRequest::new("files.append", "/data"))
                .await?;
            cx.emit("writing");
            let failed =
                |_| sdk::ToolError::new(sdk::ToolErrorKind::Other, "probe file operation failed");
            cx.append("/data", vec![0, 255]).await.map_err(failed)?;
            cx.read_range("/data", 0, 2).await.map_err(failed)?;
            Ok(sdk::ToolOutput::trusted("done"))
        })
    }
    fn render(
        &self,
        cx: &sdk::RenderContext<'_>,
        offered: Vec<sdk::ToolInfo>,
    ) -> Result<Vec<sdk::ToolInfo>, sdk::Refusal> {
        let model: Value = serde_json::from_str(cx.model).unwrap();
        self.0.renders.lock().unwrap().push(
            ModelId::new(
                model["server"].as_str().unwrap(),
                model["name"].as_str().unwrap(),
            )
            .unwrap(),
        );
        Ok(offered)
    }
}

async fn run_probe(
    history: Arc<History>,
    calls: Arc<AtomicUsize>,
) -> Result<(RunReport, Vec<Record>), DriveError> {
    run_probe_lua(
        history,
        calls,
        "store.write('a.md', 'saved')\n\
         local answer = tools.call('probe/read')\nreturn answer .. store.read('a.md')",
    )
    .await
}

async fn run_probe_lua(
    history: Arc<History>,
    calls: Arc<AtomicUsize>,
    lua: &str,
) -> Result<(RunReport, Vec<Record>), DriveError> {
    let source = format!(
        "---\nname: probe\ndescription: d\nrunvil: 0\nuses: [tests/probe]\n---\n\n\
         ## Only\n\n```lua\n{lua}\n```\n"
    );
    let prompt = Prompt::parse(&|_: &str| Ok(source.clone()), "prompt").unwrap();
    let probe = Arc::new(Probe {
        calls: Arc::clone(&calls),
        ..Probe::default()
    });
    NEXT_PROBE.set(Some(probe));
    let control = RunControl::new(history.cancel.clone());
    let (plugin_set, _) = crate::PluginSet::builder()
        .with_plugin(sdk::entry::<LinkedProbe>)
        .build();
    let attached = plugin_set.attach();
    let packs = PackSet::from_set(&plugin_set)
        .snapshot(
            &prompt,
            false,
            &control.cancel,
            &attached,
            &HostResources::new(),
            None,
        )
        .await
        .unwrap();
    let vfs = VfsRef::builder()
        .mount("/", MemoryBackend::new())
        .on_op(move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
        })
        .build();
    let params = RunParams::new(SEED, Timestamp::UNIX_EPOCH)
        .with_cancel(control.cancel.clone())
        .with_packs(packs.roster.clone())
        .with_tools(packs.catalog.clone())
        .with_vfs(vfs);
    let run = Run::new(Arc::new(prompt), "{}", params);
    let meta = RunMeta {
        seed: SEED,
        started_at: Timestamp::UNIX_EPOCH,
    };
    let reviews = history.clone();
    let updates = history.clone();
    let setup = RunSetup::restored(
        Recording::paired(history.clone(), history.clone()),
        Ok(Arc::new(Unused)),
        Arc::new(Unused),
    )
    .tool_approval(move |_, _, _, question| {
        reviews.interactions.lock().unwrap().push(question.action);
        async { runvil_plugin::Approval::AllowOnce }
    })
    .tool_output(move |_, text| updates.interactions.lock().unwrap().push(text.to_owned()))
    .live_services(history.clone());
    let log = CommitLog::begin(&setup, &meta).unwrap();
    let id = log.run_id;
    let report = tokio::time::timeout(
        Duration::from_secs(5),
        drive(
            run,
            log,
            packs,
            &LiveRouting::Unavailable(Error::unavailable()),
            (&ModelCatalog::empty(), &ModelSelection::default()),
            None,
            &control,
        ),
    )
    .await
    .expect("the tool and every file request settle")?;
    let records = history.recorder.records(id);
    let details: Vec<_> = records
        .iter()
        .filter(|r| r.kind != RecordKind::Event)
        .map(|r| r.payload.clone())
        .collect();
    assert_eq!(*history.details.lock().unwrap(), details);
    assert_eq!(*history.unread.lock().unwrap(), Some(report.unread.clone()));
    Ok((report, records))
}

#[tokio::test]
async fn replay_skips_a_dropped_lua_store_write() {
    let lua = "store.write('a.md', 'before')\n\
               pcall(store.write, 'a.md', 'after')\n\
               return store.read('a.md')";
    let calls = Arc::new(AtomicUsize::new(0));
    let (live, records) = run_probe_lua(Arc::new(History::default()), calls.clone(), lua)
        .await
        .unwrap();
    assert_eq!(live.result, Ok("after".to_owned()));
    let (at, _) = records
        .iter()
        .enumerate()
        .filter(|(_, record)| record.kind == RecordKind::Answer)
        .nth(1)
        .unwrap();
    let history = Arc::new(History {
        prefix: u64::try_from(at + 1).unwrap(),
        script: Mutex::new(VecDeque::from([
            Dispatch {
                replay: Replay::Live,
                files: Vec::new(),
            },
            Dispatch {
                replay: Replay::Recorded {
                    at,
                    answer: EffectAnswer::Dropped,
                },
                files: Vec::new(),
            },
        ])),
        ..History::default()
    });
    let (report, replayed) = run_probe_lua(history, calls, lua).await.unwrap();
    assert_eq!(replayed[at].payload, EffectAnswer::Dropped.record());
    assert_eq!(report.result, Ok("before".to_owned()));
}

#[tokio::test]
async fn replay_rebuilds_stores_and_issues_file_children_without_calling_the_pack_or_filesystem() {
    let live = Arc::new(History::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let (report, records) = run_probe(live.clone(), calls.clone()).await.unwrap();
    assert_eq!(report.result, Ok("donesaved".to_owned()));
    assert_eq!(
        *live.interactions.lock().unwrap(),
        ["files.append", "writing"]
    );
    assert!(calls.load(Ordering::SeqCst) >= 3);
    assert_eq!(
        *live.outcomes.lock().unwrap(),
        [Ok(VfsOutcome::Unit), Ok(VfsOutcome::Bytes(vec![0, 255]))]
    );
    assert_eq!(*live.prepared.lock().unwrap(), ["probe/read"]);
    let positions: Vec<_> = records
        .iter()
        .enumerate()
        .filter_map(|(i, r)| (r.kind == RecordKind::Answer).then_some(i))
        .collect();
    let [_, append, read, parent, _] = <[usize; 5]>::try_from(positions).unwrap();
    let script = || {
        let [write_op, read_op] = file_ops();
        let recorded = |at, answer| Dispatch {
            replay: Replay::Recorded { at, answer },
            files: Vec::new(),
        };
        VecDeque::from([
            // The journal recomputes Lua store answers even during replay.
            Dispatch {
                replay: Replay::Live,
                files: Vec::new(),
            },
            Dispatch {
                replay: Replay::Recorded {
                    at: parent,
                    answer: EffectAnswer::ToolCall(Ok(ToolOutput::trusted("done"))),
                },
                files: vec![(append - 1, write_op), (read - 1, read_op)],
            },
            recorded(append, EffectAnswer::VfsReceipt(Ok(VfsReceipt::Done))),
            recorded(read, EffectAnswer::VfsReceipt(Ok(VfsReceipt::Bytes(2)))),
        ])
    };
    calls.store(0, Ordering::SeqCst);
    let prefix = u64::try_from(parent + 1).unwrap();
    let replay = Arc::new(History {
        prefix,
        script: Mutex::new(script()),
        ..History::default()
    });
    let (again, replayed) = run_probe(replay.clone(), calls.clone()).await.unwrap();
    assert_eq!(again.result, report.result);
    assert_eq!(replayed, records);
    assert!(replay.interactions.lock().unwrap().is_empty());
    assert!(replay.outcomes.lock().unwrap().is_empty());
    assert!(replay.prepared.lock().unwrap().is_empty());
    assert_eq!(*replay.receipts.lock().unwrap(), [append, read]);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let continued = Arc::new(History {
        prefix,
        script: Mutex::new(script()),
        ..History::default()
    });
    let (again, _) = run_probe_lua(continued.clone(), calls.clone(),
        "store.write('a.md', 'saved')\nlocal old = tools.call('probe/read')\nreturn old .. tools.call('probe/read')").await.unwrap();
    assert_eq!(again.result, Ok("donedone".to_owned()));
    assert_eq!(
        *continued.interactions.lock().unwrap(),
        ["files.append", "writing"]
    );
    calls.store(0, Ordering::SeqCst);

    let canceled = Arc::new(History {
        prefix,
        script: Mutex::new(script()),
        cancel_at_receipt: true,
        ..History::default()
    });
    let (report, stopped) = run_probe(canceled.clone(), calls.clone()).await.unwrap();
    assert!(report.result.is_err_and(|error| error.is_canceled()));
    assert_eq!(stopped[append], records[append]);
    assert_eq!(*canceled.receipts.lock().unwrap(), [append]);
    assert!(canceled.outcomes.lock().unwrap().is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    for answer in [
        EffectAnswer::VfsReceipt(Err(VfsError::NotFound {
            path: "/data".to_owned(),
        })),
        EffectAnswer::Dropped,
    ] {
        let payload = answer.record();
        let mut answers = script();
        answers[3].replay = Replay::Recorded { at: read, answer };
        let replay = Arc::new(History {
            prefix,
            script: Mutex::new(answers),
            ..History::default()
        });
        let (again, replayed) = run_probe(replay.clone(), calls.clone()).await.unwrap();
        assert_eq!(again.result, Ok("donesaved".to_owned()));
        assert_eq!(replayed[read].payload, payload);
        assert!(replay.outcomes.lock().unwrap().is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    for invalid in [0, read - 1, parent, usize::MAX] {
        let mut answers = script();
        answers[1].files[0].0 = invalid;
        let history = Arc::new(History {
            prefix,
            script: Mutex::new(answers),
            ..History::default()
        });
        assert!(
            matches!(run_probe(history,calls.clone()).await,Err(DriveError::Recorder(error)) if error.code==ErrorCode::RecorderFailed)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
    for broken in [
        Replay::Live,
        Replay::Recorded {
            at: append + 1,
            answer: EffectAnswer::VfsReceipt(Ok(VfsReceipt::Done)),
        },
    ] {
        let mut answers = script();
        answers[2].replay = broken;
        let history = Arc::new(History {
            prefix,
            script: Mutex::new(answers),
            ..History::default()
        });
        let result = run_probe(history, calls.clone()).await;
        assert!(
            matches!(result, Err(DriveError::Recorder(error)) if error.code == ErrorCode::RecorderFailed)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

fn model(server: &str) -> ModelId {
    ModelId::new(server, "same-name").unwrap()
}

fn descriptor(server: &str) -> ModelDescriptor {
    let window = if server == "live" { 1024 } else { 16_384 };
    ModelDescriptor::new(model(server), server, NonZeroU32::new(window), None).with_provider(server)
}

#[derive(Default)]
struct RoundBroker {
    selections: AtomicUsize,
    listings: AtomicUsize,
    cancel_listing: OnceLock<RunControl>,

    hold_inference: AtomicBool,
    first_polls: Arc<AtomicUsize>,
    calls: Mutex<Vec<ModelId>>,
    usage: Option<runvil_types::TokenUsage>,
}

impl InferenceBroker for RoundBroker {
    fn model_selection(&self) -> ModelSelection {
        self.selections.fetch_add(1, Ordering::SeqCst);
        ModelSelection {
            selected_model: Some(model("live")),
            roles: [(
                ModelRole::new("fast").unwrap(),
                runvil_types::RoleAssignment::Scalar(runvil_types::ModelRoleMember {
                    id: model("first"),
                    options: runvil_types::ModelBindingOptions::new(),
                }),
            )]
            .into(),
        }
    }

    fn catalog(&self) -> ModelCatalog {
        self.listings.fetch_add(1, Ordering::SeqCst);
        if let Some(c) = self.cancel_listing.get() {
            c.cancel();
        }
        let mut first = descriptor("first");
        first.controls.tools = ModelControlSupport::Unsupported;
        ModelCatalog::new([
            first,
            descriptor("live").with_max_output(NonZeroU32::new(128)),
        ])
        .unwrap()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        self.calls.lock().unwrap().push(request.model().clone());
        assert!(on_event.is_none());
        let polls = self.first_polls.clone();
        let hold = self.hold_inference.load(Ordering::SeqCst);
        let usage = self.usage.clone();
        Box::pin(async move {
            polls.fetch_add(1, Ordering::SeqCst);
            if hold {
                return std::future::pending().await;
            }
            let reply = InferenceResponse::text(request.model().name(), "live reply")?;
            Ok(match usage {
                Some(usage) => reply
                    .with_metrics(runvil_types::InferenceMetrics::new().with_usage(Some(usage))),
                None => reply,
            })
        })
    }
}

enum Lookup {
    Return,
    Refuse,
}

struct Resolver {
    history: Arc<History>,
    broker: Arc<RoundBroker>,

    lookup: Lookup,
}

impl LiveServices for Resolver {}
impl Resolver {
    fn new(replay: Replay, lookup: Lookup) -> Arc<Self> {
        let prefix = match &replay {
            Replay::Live => 0,
            Replay::Recorded { at, .. } => u64::try_from(*at + 1).unwrap(),
            // Initial run, section and Lua events, then the request and drop.
            Replay::Stopped => 5,
        };
        Arc::new(Self {
            history: Arc::new(History {
                ready: true,
                prefix,
                script: Mutex::new(VecDeque::from([Dispatch {
                    replay,
                    files: Vec::new(),
                }])),
                ..History::default()
            }),
            broker: Arc::default(),

            lookup,
        })
    }

    fn setup(self: &Arc<Self>) -> RunSetup {
        RunSetup::restored(
            Recording::paired(self.history.clone(), self.history.clone()),
            match self.lookup {
                Lookup::Return => Ok(self.broker.clone()),
                Lookup::Refuse => Err(Error::from_text(ErrorCode::Unavailable, "lookup refused")),
            },
            Arc::new(Unused),
        )
    }

    // Cut within the first step. All its unanswered requests precede handoff.
    fn cut_in_first_step() -> Arc<Self> {
        let mut resolver = Self::new(Replay::Live, Lookup::Return);
        Arc::get_mut(&mut Arc::get_mut(&mut resolver).unwrap().history)
            .unwrap()
            .prefix = 1;
        resolver
    }

    fn harness(self: &Arc<Self>) -> Harness {
        inference(
            self.setup()
                .streaming(|_, _| unreachable!("models.infer does not stream")),
        )
    }

    fn assert_idle(&self) {
        assert!(self.broker.calls.lock().unwrap().is_empty());
        assert!(self.history.dispatched.lock().unwrap().is_empty());
    }
}

fn inference(setup: RunSetup) -> Harness {
    with_lua(setup, "", "return models.infer('hello')")
}

fn with_lua(setup: RunSetup, front: &str, lua: &str) -> Harness {
    let source = format!(
        "---\nname: test\ndescription: d\nrunvil: 0\n{front}---\n\n\
                  ## Only\n\n```lua\n{lua}\n```\n"
    );
    let host = Host::builder(FindTextPrompt::new("test", source)).build();
    let prompt = host.parse("test").unwrap();
    Harness::new(host, prompt, setup)
}

#[test]
fn recorded_and_stopped_rounds_skip_lookup_and_inference() {
    let recorded = Resolver::new(
        Replay::Recorded {
            at: 4,
            answer: EffectAnswer::Chat(
                InferenceResponse::text("same-name", "saved reply")
                    .map(|r| (Box::new(r), Box::new(descriptor("same-name")))),
            ),
        },
        Lookup::Return,
    );
    let report = recorded.harness().run().now_or_never().unwrap().unwrap();
    assert_eq!(report.result.unwrap(), "saved reply");
    assert_eq!(
        recorded.history.recorder.records(report.run_id)[4].kind,
        RecordKind::Answer
    );
    recorded.assert_idle();

    let stopped = Resolver::new(Replay::Stopped, Lookup::Return);
    let stop = StopAt {
        after: 4,
        check: 1,
        at: StopCheck::Waiting,
        reached: 1,
    };
    let report = inference(stopped.setup().controls(vec![(
        ControlPoint {
            after: stop.after,
            check: stop.check,
            at: stop.at,
        },
        Control::Stop(stop.reached),
    )]))
    .run()
    .now_or_never()
    .unwrap()
    .unwrap();
    assert!(stopped.history.script.lock().unwrap().is_empty());
    assert!(report.result.unwrap_err().is_canceled());
    assert_eq!(stopped.history.recorder.stops(report.run_id), [stop]);
    stopped.assert_idle();
}

#[test]
fn an_impossible_prefix_fails_in_one_poll_without_starting_the_pending_request() {
    let mut resolver = Resolver::new(Replay::Live, Lookup::Return);
    let history = Arc::get_mut(&mut Arc::get_mut(&mut resolver).unwrap().history).unwrap();
    // The request at 3 has no answer, but the prefix still claims another record.
    history.prefix = 5;
    let error = resolver
        .harness()
        .run()
        .now_or_never()
        .unwrap()
        .unwrap_err();
    assert!(
        error.message.contains("record 4: expected an answer"),
        "{error}"
    );
    assert_eq!(resolver.history.ends.load(Ordering::SeqCst), 1);
    assert_eq!(
        resolver
            .history
            .recorder
            .result(RunId::from_raw(1))
            .unwrap()
            .unwrap_err()
            .code,
        ErrorCode::RecorderFailed
    );
    resolver.assert_idle();
}

#[test]
fn a_refused_stop_mismatch_end_is_attempted_once() {
    let resolver = Resolver::new(Replay::Live, Lookup::Return);
    resolver.history.fail_end.store(true, Ordering::SeqCst);
    let stop = StopAt {
        after: 0,
        check: 1,
        at: StopCheck::AfterStep,
        reached: 0,
    };
    let error = inference(resolver.setup().controls(vec![(
        ControlPoint {
            after: stop.after,
            check: stop.check,
            at: stop.at,
        },
        Control::Stop(stop.reached),
    )]))
    .run()
    .now_or_never()
    .unwrap()
    .unwrap_err();
    assert!(error.message.contains("terminal write failed"), "{error}");
    assert!(error.message.contains("differs from the stop"), "{error}");
    assert_eq!(resolver.history.ends.load(Ordering::SeqCst), 1);
    resolver.assert_idle();
}

#[tokio::test]
async fn a_divergent_request_stops_before_resolution() {
    let mut resolver = Resolver::new(Replay::Live, Lookup::Return);
    let history = Arc::get_mut(&mut Arc::get_mut(&mut resolver).unwrap().history).unwrap();
    // Include the request at record 3 in the prefix to test comparison.
    history.prefix = 4;
    history.diverged = true;
    let error = resolver.harness().run().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(error.message.contains("request differs"));
    resolver.assert_idle();
}

#[tokio::test]
async fn live_dispatch_resolves_after_commit_and_attributes_the_current_model() {
    let resolver = Resolver::new(Replay::Live, Lookup::Return);
    let report = resolver.harness().run().await.unwrap();
    assert_eq!(report.result.unwrap(), "live reply");

    assert_eq!(*resolver.broker.calls.lock().unwrap(), [model("live")]);
    let dispatched = resolver.history.dispatched.lock().unwrap();
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].0, InferenceRoundId::new(0));
    assert_eq!(dispatched[0].1.id(), &model("live"));
    assert_eq!(dispatched[0].1.provider(), Some("live"));
}

#[tokio::test]
async fn the_poll_completing_setup_also_polls_the_provider_for_a_pending_or_new_chat() {
    for prefix in [0, 4] {
        let mut resolver = Resolver::new(Replay::Live, Lookup::Return);
        Arc::get_mut(&mut Arc::get_mut(&mut resolver).unwrap().history)
            .unwrap()
            .prefix = prefix;
        resolver.broker.hold_inference.store(true, Ordering::SeqCst);
        let harness = resolver.harness();
        let control = harness.control();
        let mut run = std::pin::pin!(harness.run());
        assert!(run.as_mut().now_or_never().is_none());
        assert_eq!(resolver.broker.listings.load(Ordering::SeqCst), 1);

        assert_eq!(resolver.history.dispatched.lock().unwrap().len(), 1);
        assert_eq!(resolver.broker.first_polls.load(Ordering::SeqCst), 1);
        // The script is only consulted for the inherited request. New
        // requests proceed directly from durable recording to live work.
        assert_eq!(
            resolver.history.script.lock().unwrap().len(),
            usize::from(prefix == 0)
        );
        control.cancel();
        let report = run.await.unwrap();
        assert!(report.result.unwrap_err().is_canceled());
        assert_eq!(
            resolver.history.details.lock().unwrap().last(),
            Some(&EffectAnswer::Dropped.record())
        );
    }
}

#[tokio::test]
async fn offline_refusal_escapes_pcall_with_and_without_an_archived_catalog() {
    let reason = Error::from_text(ErrorCode::Unavailable, "lookup refused");
    let resolver = Resolver::new(Replay::Live, Lookup::Refuse);
    for setup in [
        resolver.setup(),
        RunSetup::offline(
            Arc::new(MemoryRecorder::new()),
            reason.clone(),
            Arc::new(Unused),
        ),
    ] {
        let report = with_lua(
            setup,
            "",
            "pcall(function() models.infer('hello') end); return 'caught'",
        )
        .run()
        .await
        .unwrap();
        assert_eq!(report.result, Err(reason.clone()));
    }
    resolver.assert_idle();
}
#[tokio::test]
async fn a_ready_broker_uses_setup_overrides_even_with_live_hooks() {
    let hooks = Resolver::new(Replay::Live, Lookup::Refuse);
    let broker = Arc::new(RoundBroker::default());
    let setup = RunSetup::restored(
        Recording::paired(hooks.history.clone(), hooks.history.clone()),
        Ok(broker.clone()),
        Arc::new(Unused),
    )
    .selected_model(model("first"))
    .live_services(hooks.clone());
    let report = inference(setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "live reply");
    assert_eq!(*broker.calls.lock().unwrap(), [model("first")]);

    assert_eq!(broker.listings.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn fresh_rounds_reuse_startup_selection_and_discovery() {
    let broker = Arc::new(RoundBroker::default());
    let history = Arc::new(History::default());
    let setup = RunSetup::restored(
        Recording::paired(history.clone(), history.clone()),
        Ok(broker.clone()),
        Arc::new(Unused),
    );
    let result = with_lua(setup, "", "models.infer('one')\nreturn models.infer('two')")
        .run()
        .await
        .unwrap();
    assert_eq!(result.result.unwrap(), "live reply");

    assert_eq!(broker.listings.load(Ordering::SeqCst), 1);
    assert_eq!(
        *broker.calls.lock().unwrap(),
        [model("live"), model("live")]
    );
    assert_eq!(history.dispatched.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn only_the_unanswered_arm_of_a_parallel_call_is_dispatched() {
    let resolver = Resolver::new(
        Replay::Recorded {
            at: 11,
            answer: EffectAnswer::Chat(
                InferenceResponse::text("old", "saved")
                    .map(|r| (Box::new(r), Box::new(descriptor("old")))),
            ),
        },
        Lookup::Return,
    );
    let report = with_lua(
        resolver.setup(),
        "",
        "local replies = tasks.fanout('Worker', {'one', 'two'})\n\
         return replies[1].text .. '/' .. replies[2].text\n```\n\n\
         ### Worker\n\n```lua\nreturn models.infer(item)",
    )
    .run()
    .await
    .unwrap();
    let out = report.result.unwrap();
    assert!(
        out == "saved/live reply" || out == "live reply/saved",
        "unexpected fanout result: {out}"
    );

    assert_eq!(*resolver.broker.calls.lock().unwrap(), [model("live")]);
    let dispatched = resolver.history.dispatched.lock().unwrap();
    assert_eq!(dispatched.len(), 1);
}

#[tokio::test]
async fn parallel_roles_share_one_lookup_and_catalog_handles_keep_their_identity() {
    let resolver = Resolver::new(Replay::Live, Lookup::Return);
    let report = with_lua(
        resolver.setup(),
        "models: { strong: { fallback: default, requires: [no-tools] }, fast: { fallback: default, requires: [no-tools] } }\n",
        "local replies = tasks.fanout('Worker', {'strong', 'fast'})\n\
         assert(replies[1].text == 'live reply' and replies[2].text == 'live reply')\n\
         return models.infer(models.available()[1], 'direct')\n```\n\n\
         ### Worker\n\n```lua\n\
         return models.infer(models.get(item, {max_tokens=64}), 'hello')",
    )
    .run()
    .await
    .unwrap();
    assert_eq!(report.result.unwrap(), "live reply");

    assert_eq!(resolver.broker.listings.load(Ordering::SeqCst), 1);
    let calls = resolver.broker.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls[..2].contains(&model("live")));
    assert!(calls[..2].contains(&model("first")));
    assert_eq!(calls[2], model("first"));
    let dispatches = resolver.history.dispatched.lock().unwrap();
    for (_, binding) in &dispatches[..2] {
        assert_eq!(binding.invocation().max_tokens, NonZeroU32::new(64));
    }
}

#[tokio::test]
async fn an_unavailable_handle_or_incompatible_live_binding_fails_before_dispatch() {
    for (front, lua) in [
        ("", "return models.infer(models.available()[2], 'gone')"),
        (
            "",
            "models.use('default', {max_tokens=256})\nreturn models.infer('cap')",
        ),
        (
            "models: { strong: { min_context: 8192, fallback: default } }\n",
            "return models.infer(models.get('strong'), 'minimum')",
        ),
        ("", "context:user(string.rep('x', 5000))\nmodels.loop()"),
    ] {
        let mut resolver = Resolver::new(Replay::Live, Lookup::Return);
        Arc::get_mut(&mut Arc::get_mut(&mut resolver).unwrap().history)
            .unwrap()
            .prefix = 4;
        let report = with_lua(resolver.setup(), front, lua).run().await.unwrap();
        assert!(report.result.is_err(), "{lua}");
        assert_eq!(resolver.broker.listings.load(Ordering::SeqCst), 1, "{lua}");
        assert!(resolver.broker.calls.lock().unwrap().is_empty(), "{lua}");
        assert!(
            resolver.history.dispatched.lock().unwrap().is_empty(),
            "{lua}"
        );
    }
}

struct RenderGuard {
    calls: AtomicUsize,
    check: fn() -> Result<(), Error>,
}

impl LiveServices for RenderGuard {
    fn prepare_render(&self, packs: &[PackId]) -> Result<(), Error> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(packs, &[PackId::parse("probe").unwrap()]);
        (self.check)()
    }
}

fn guarded_render(resolver: &Arc<Resolver>, guard: Arc<RenderGuard>) -> (Harness, Arc<Probe>) {
    let source = "---\nname: test\ndescription: d\nrunvil: 0\nuses: [tests/probe]\n---\n\n\
        ## Only\n\n```lua\ntasks.fanout('Worker', {'one', 'two'})\nreturn 'continued'\n```\n\n\
        ### Worker\n\n```lua\ntools.offer('probe/read')\ncontext:user(item)\n\
        pcall(models.loop)\nreturn tools.call('probe/read')\n```\n";
    let probe = Arc::new(Probe::default());
    NEXT_PROBE.set(Some(Arc::clone(&probe)));
    let host = Host::builder(FindTextPrompt::new("test", source))
        .with_plugin(sdk::entry::<LinkedProbe>)
        .build();
    let prompt = host.parse("test").unwrap();
    (
        Harness::new(host, prompt, resolver.setup().live_services(guard)),
        probe,
    )
}

#[tokio::test]
async fn cancellation_at_the_second_render_request_skips_both_guards() {
    let resolver = Resolver::new(Replay::Live, Lookup::Return);
    let guard = Arc::new(RenderGuard {
        calls: AtomicUsize::new(0),
        check: || Ok(()),
    });
    let (harness, probe) = guarded_render(&resolver, guard.clone());
    *resolver.history.cancel_on.lock().unwrap() = Some(("Render", 2));
    assert!(
        harness
            .run()
            .await
            .unwrap()
            .result
            .unwrap_err()
            .is_canceled()
    );
    assert_eq!(
        *resolver.history.cancel_on.lock().unwrap(),
        Some(("Render", 0))
    );
    assert_eq!(guard.calls.load(Ordering::SeqCst), 0);
    assert!(probe.renders.lock().unwrap().is_empty());
    resolver.assert_idle();
}

#[tokio::test]
async fn render_failure_ends_once_outside_pcall_and_withdraws_the_other_render() {
    for case in ["refusal", "panic", "lookup", "write"] {
        let lookup = if case == "lookup" {
            Lookup::Refuse
        } else {
            Lookup::Return
        };
        let resolver = Resolver::new(Replay::Live, lookup);
        let history = &resolver.history;
        history.fail_end.store(case == "write", Ordering::SeqCst);
        let guard = Arc::new(RenderGuard {
            calls: AtomicUsize::new(0),
            check: match case {
                "lookup" => || Ok(()),
                "panic" => || panic!("private guard payload"),
                _ => || {
                    Err(Error::from_text(
                        ErrorCode::ToolBackend,
                        "private state missing",
                    ))
                },
            },
        });
        let (harness, probe) = guarded_render(&resolver, guard.clone());
        let result = harness.run().await;
        assert_eq!(
            guard.calls.load(Ordering::SeqCst),
            usize::from(case != "lookup"),
            "{case}"
        );
        assert_eq!(history.ends.load(Ordering::SeqCst), 1);
        assert!(probe.renders.lock().unwrap().is_empty());
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        if case == "lookup" {
            assert!(resolver.broker.calls.lock().unwrap().is_empty());
        } else {
            resolver.assert_idle();
        }
        if case == "write" {
            let error = result.unwrap_err();
            assert_eq!(error.code, ErrorCode::RecorderFailed);
            assert!(error.facts.contains_key(&runvil_types::ErrorFact::Run));
            continue;
        }
        let report = result.unwrap();
        let error = report.result.unwrap_err();
        let expected = match case {
            "lookup" => Error::from_text(ErrorCode::Unavailable, "lookup refused"),
            "panic" => Error::from_text(ErrorCode::Internal, "render preparation panicked"),
            _ => Error::from_text(ErrorCode::ToolBackend, "private state missing"),
        };
        assert_eq!(error, expected);
        assert_eq!(history.recorder.result(report.run_id), Some(Err(expected)));
        let rows = history.recorder.records(report.run_id);
        let effects: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == RecordKind::Effect && r.payload.get("Render").is_some())
            .collect();
        let answers: Vec<_> = rows
            .iter()
            .filter(|r| {
                r.kind == RecordKind::Answer && effects.iter().any(|e| e.effect_id == r.effect_id)
            })
            .collect();
        assert_eq!(effects.len(), 2);
        assert_eq!(answers.len(), 2);
        for effect in effects {
            assert!(effect.payload.get("Render").is_some());
            assert_eq!(
                answers
                    .iter()
                    .filter(|a| a.effect_id == effect.effect_id)
                    .count(),
                1
            );
        }
        if case == "lookup" {
            assert_eq!(answers[0].payload, "Dropped");
        } else {
            assert_eq!(
                answers[0].payload,
                EffectAnswer::RenderFailed(error).record()
            );
        }
        assert_eq!(answers[1].payload, "Dropped");
    }
}

#[tokio::test]
async fn render_and_chat_share_the_live_model_and_check_its_tool_support() {
    for (role, server, supports_tools) in [("default", "live", true), ("fast", "first", false)] {
        let resolver = Resolver::new(Replay::Live, Lookup::Return);
        let source = format!(
            "---\nname: test\ndescription: d\nrunvil: 0\nuses: [tests/probe]\nmodels: {{ fast: {{ fallback: default }} }}\n---\n\n\
            ## Only\n\n```lua\ntools.offer('probe/read')\ncontext:user('hello')\n\
            models.loop(models.get('{role}'))\nreturn 'done'\n```\n"
        );
        let probe = Arc::new(Probe::default());
        NEXT_PROBE.set(Some(Arc::clone(&probe)));
        let host = Host::builder(FindTextPrompt::new("test", source))
            .with_plugin(sdk::entry::<LinkedProbe>)
            .build();
        let prompt = host.parse("test").unwrap();
        let report = Harness::new(host, prompt, resolver.setup())
            .run()
            .await
            .unwrap();
        assert_eq!(report.result.is_ok(), supports_tools);
        let expected = supports_tools
            .then(|| model(server))
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(*probe.renders.lock().unwrap(), expected);

        assert_eq!(resolver.broker.listings.load(Ordering::SeqCst), 1);
        assert_eq!(
            resolver.broker.calls.lock().unwrap().len(),
            usize::from(supports_tools)
        );
        assert_eq!(
            resolver.history.dispatched.lock().unwrap().len(),
            usize::from(supports_tools)
        );
    }
}

#[tokio::test]
async fn cancellation_in_the_poll_returning_the_catalog_prevents_dispatch() {
    let resolver = Resolver::new(Replay::Live, Lookup::Return);
    let harness = resolver.harness();
    resolver
        .broker
        .cancel_listing
        .set(harness.control())
        .unwrap();
    let report = harness.run().await.unwrap();
    assert!(report.result.unwrap_err().is_canceled());
    assert_eq!(resolver.broker.listings.load(Ordering::SeqCst), 1);
    assert!(resolver.history.dispatched.lock().unwrap().is_empty());
    assert!(resolver.broker.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn oversized_infer_still_reaches_the_broker_after_a_window_shrink() {
    let resolver = Resolver::cut_in_first_step();
    let report = with_lua(
        resolver.setup(),
        "",
        "return models.infer(string.rep('x', 5000))",
    )
    .run()
    .await
    .unwrap();
    assert_eq!(report.result.unwrap(), "live reply");
    assert_eq!(*resolver.broker.calls.lock().unwrap(), [model("live")]);
    assert_eq!(resolver.history.dispatched.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_future_switch_keeps_measured_usage_for_earlier_fresh_loops() {
    let source = "context:user(string.rep('a', 2800))\n\
                  models.loop()\n\
                  context:user(string.rep('b', 1200))\n\
                  models.loop()\n\
                  return models.infer('last')";
    let broker = Arc::new(RoundBroker {
        usage: Some(runvil_types::TokenUsage::new(100, 5, 105)),
        ..RoundBroker::default()
    });
    let recorder = Arc::new(MemoryRecorder::new());
    let setup = || RunSetup::new(recorder.clone(), broker.clone(), Arc::new(Unused));
    // The estimate exceeds the 896-token allowance on round two. Measured
    // usage lets it fit. Schedule the switch only for the third request.
    let initial = with_lua(setup(), "", source).run().await.unwrap();
    assert_eq!(initial.result.unwrap(), "live reply");
    let after = recorder
        .records(initial.run_id)
        .iter()
        .rposition(|row| row.payload.pointer("/Chat/Ok").is_some())
        .unwrap();
    let point = ControlPoint {
        after: u64::try_from(after).unwrap(),
        check: 1,
        at: StopCheck::Waiting,
    };
    let selection = ModelSelection {
        selected_model: Some(model("first")),
        ..Default::default()
    };
    let switch = Control::Catalog(broker.catalog(), selection);
    broker.calls.lock().unwrap().clear();
    let report = with_lua(setup().controls(vec![(point, switch)]), "", source)
        .run()
        .await
        .unwrap();
    assert_eq!(report.result.unwrap(), "live reply");
    assert_eq!(
        *broker.calls.lock().unwrap(),
        [model("live"), model("live"), model("first")]
    );
}

#[tokio::test]
async fn standalone_waiting_switch_precedes_the_first_live_dispatch() {
    let broker = Arc::new(RoundBroker::default());
    let recorder = Arc::new(MemoryRecorder::new());
    let point = ControlPoint {
        after: 4,
        check: 1,
        at: StopCheck::Waiting,
    };
    let switch = Control::Catalog(broker.catalog(), broker.model_selection());
    let setup = RunSetup::new(recorder.clone(), broker.clone(), Arc::new(Unused))
        .selected_model(model("first"))
        .controls(vec![(point, switch)]);
    let report = inference(setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "live reply");
    assert_eq!(*broker.calls.lock().unwrap(), [model("live")]);
    let records = recorder.records(report.run_id);
    assert_eq!(records[3].kind, RecordKind::Effect);
    assert_eq!(records[3].effect_id, records[4].effect_id);
    assert_eq!(records[4].kind, RecordKind::Answer);
}

// The run, section and Lua events precede the single outstanding request.
const FIRST_WAIT: ControlPoint = ControlPoint {
    after: 4,
    check: 1,
    at: StopCheck::Waiting,
};
const PROBE_CALL: &str = "return tools.call('probe/read')";

fn switch_to(server: &str) -> Control {
    Control::Catalog(
        ModelCatalog::new([descriptor(server)]).unwrap(),
        ModelSelection {
            selected_model: Some(model(server)),
            ..Default::default()
        },
    )
}

fn with_probe(setup: RunSetup, probe: &Arc<Probe>, lua: &str) -> Harness {
    let source = format!(
        "---\nname: test\ndescription: d\nrunvil: 0\nuses: [tests/probe]\n---\n\n\
         ## Only\n\n```lua\n{lua}\n```\n"
    );
    NEXT_PROBE.set(Some(probe.clone()));
    let host = Host::builder(FindTextPrompt::new("test", source))
        .with_plugin(sdk::entry::<LinkedProbe>)
        .build();
    let prompt = host.parse("test").unwrap();
    let setup = setup.tool_approval(|_, _, _, _| async { runvil_plugin::Approval::AllowOnce });
    Harness::new(host, prompt, setup)
}

#[path = "effect_loop-standalone-tests.rs"]
mod standalone;

async fn reject_overdue_after_step(
    effect: &str,
    pack_lua: Option<&str>,
    check: u32,
    action: Control,
) {
    let recorder = Arc::new(History::default());
    let broker = Arc::new(RoundBroker::default());
    let probe = Arc::new(Probe::default());
    let overdue = ControlPoint {
        check,
        at: StopCheck::AfterStep,
        ..FIRST_WAIT
    };
    // Use only the recorder. Attaching replay history would check remaining
    // controls at handoff and hide the standalone dispatch path.
    let setup = RunSetup::new(recorder.clone(), broker.clone(), Arc::new(Unused))
        .live_services(recorder.clone())
        .controls(vec![(FIRST_WAIT, switch_to("switched")), (overdue, action)]);
    let harness = match pack_lua {
        Some(lua) => with_probe(setup, &probe, lua),
        None => inference(setup),
    };
    let error = tokio::time::timeout(Duration::from_secs(5), harness.run())
        .await
        .expect("overdue control must fail before dispatch")
        .unwrap_err();
    assert_eq!(
        (
            broker.calls.lock().unwrap().len(),
            broker.first_polls.load(Ordering::SeqCst),
            probe.renders.lock().unwrap().len(),
            probe.calls.load(Ordering::SeqCst)
        ),
        (0, 0, 0, 0),
        "{effect} at {overdue:?}: inference attempts, polls, renders, tool calls"
    );
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert_eq!(broker.listings.load(Ordering::SeqCst), 1);
    assert_eq!(
        probe.instances.load(Ordering::SeqCst),
        usize::from(pack_lua.is_some())
    );
    assert!(matches!(
        recorder.controls.lock().unwrap().as_slice(),
        [(FIRST_WAIT, Control::Catalog(..))]
    ));
    let details = recorder.details.lock().unwrap();
    assert!(
        matches!(&details[..], [request] if request.get(effect).is_some()),
        "{details:?}"
    );
    assert!(recorder.prepared.lock().unwrap().is_empty());
}

macro_rules! standalone_routing {
    ($name:ident, $action:expr) => {
        mod $name {
            use super::*;

            #[tokio::test]
            async fn blocks_inference() {
                for check in [1, 2] {
                    reject_overdue_after_step("Chat", None, check, $action).await;
                }
            }

            #[tokio::test]
            async fn blocks_render() {
                let lua = "tools.offer('probe/read')\ncontext:user('hello')\nmodels.loop()";
                for check in [1, 2] {
                    reject_overdue_after_step("Render", Some(lua), check, $action).await;
                }
            }

            #[tokio::test]
            async fn blocks_tool_call() {
                for check in [1, 2] {
                    reject_overdue_after_step("ToolCall", Some(PROBE_CALL), check, $action).await;
                }
            }
        }
    };
}

standalone_routing!(standalone_overdue_catalog, switch_to("late"));
standalone_routing!(
    standalone_overdue_refusal,
    Control::Refusal(Some(Error::unavailable()))
);
standalone_routing!(
    standalone_overdue_failure,
    Control::Fail(Error::unavailable())
);

#[tokio::test]
async fn standalone_after_step_cancel_is_too_late_for_inference_alone() {
    reject_overdue_after_step("Chat", None, 1, Control::Cancel).await;
}

#[tokio::test]
async fn standalone_after_step_cancel_can_follow_a_tool_file_request_at_the_same_check() {
    let recorder = Arc::new(History::default());
    let probe = Arc::new(Probe::default());
    let cancel = ControlPoint {
        at: StopCheck::AfterStep,
        ..FIRST_WAIT
    };
    // The nested file step skips both stop checks, so cancellation can
    // still arrive at this count even though a catalog switch cannot.
    let broker = Arc::new(RoundBroker::default());
    let setup = RunSetup::new(recorder.clone(), broker, Arc::new(Unused)).controls(vec![
        (FIRST_WAIT, switch_to("switched")),
        (cancel, Control::Cancel),
    ]);
    let report = with_probe(setup, &probe, PROBE_CALL).run().await.unwrap();
    assert!(report.result.unwrap_err().is_canceled());
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        recorder.controls.lock().unwrap().as_slice(),
        [(FIRST_WAIT, Control::Catalog(..)), (at, Control::Cancel)] if *at == cancel
    ));
    let rows = recorder.recorder.records(report.run_id);
    let issued: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == RecordKind::Effect)
        .collect();
    let [call, file] = issued.as_slice() else {
        panic!("expected the tool and its file request: {issued:?}");
    };
    assert!(call.payload.get("ToolCall").is_some());
    assert_eq!(file.payload["Vfs"]["call"].as_u64(), call.effect_id);
    assert_ne!(call.effect_id, file.effect_id);
    let answers: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == RecordKind::Answer)
        .collect();
    assert_eq!(answers.len(), 2);
    assert!(answers.iter().all(|answer| answer.payload == "Dropped"));
    for request in issued {
        assert!(answers.iter().any(|a| a.effect_id == request.effect_id));
    }
}

#[tokio::test]
async fn standalone_waiting_switches_follow_an_inline_file_answer_before_inference() {
    let lua = "local replies = tasks.fanout('Worker', {'chat', 'file'})\n\
               return replies[1].text\n```\n\n\
               ### Worker\n\n```lua\n\
               if item == 'file' then store.write('a.md', 'saved'); return 'saved' end\n\
               return models.infer('hello')";
    let recorder = Arc::new(History::default());
    let broker = Arc::new(RoundBroker::default());
    let setup = || RunSetup::new(recorder.clone(), broker.clone(), Arc::new(Unused));

    // Capture the first wait after the inline answer and the extra step.
    broker.hold_inference.store(true, Ordering::SeqCst);
    let harness = with_lua(setup(), "", lua);
    let control = harness.control();
    let mut run = std::pin::pin!(harness.run());
    assert!(run.as_mut().now_or_never().is_none());
    assert_eq!(*broker.calls.lock().unwrap(), [model("live")]);
    let written = EffectAnswer::Vfs(Ok(VfsOutcome::Unit)).record();
    assert!(recorder.details.lock().unwrap().contains(&written));
    control.cancel();
    assert!(run.await.unwrap().result.unwrap_err().is_canceled());
    let waiting = match recorder.controls.lock().unwrap().as_slice() {
        [(point, Control::Cancel)] => *point,
        other => panic!("expected cancellation at the first wait: {other:?}"),
    };
    assert_eq!(waiting.at, StopCheck::Waiting);

    broker.hold_inference.store(false, Ordering::SeqCst);
    let controls = vec![(waiting, switch_to("middle")), (waiting, switch_to("last"))];
    let report = with_lua(setup().controls(controls), "", lua)
        .run()
        .await
        .unwrap();
    assert_eq!(report.result.unwrap(), "live reply");
    assert_eq!(
        *broker.calls.lock().unwrap(),
        [model("live"), model("last")]
    );
}

#[tokio::test]
async fn parallel_writers_rebind_whether_or_not_they_read_the_old_window() {
    let resolver = Resolver::cut_in_first_step();
    let report = with_lua(
        resolver.setup(),
        "models: { writer: { fallback: default } }\n",
        "local r = tasks.fanout('Worker', {'read', 'skip'})\n\
         return r[1].text .. '/' .. r[2].text\n```\n\n\
         ### Worker\n\n```lua\n\
         local writer = models.get('writer')\n\
         if item == 'read' then assert(writer.context == 16384) end\n\
         local reply = models.infer(writer, 'same')\n\
         assert(writer.context == 16384 and models.get(writer).context == 1024)\n\
         return reply",
    )
    .run()
    .await
    .unwrap();
    assert_eq!(report.result.unwrap(), "live reply/live reply");
    assert_eq!(
        *resolver.broker.calls.lock().unwrap(),
        [model("live"), model("live")]
    );
    let dispatches = resolver.history.dispatched.lock().unwrap();
    assert_eq!(dispatches.len(), 2);
    for (_, binding) in &*dispatches {
        assert_eq!(binding.alias(), "writer");
        assert_eq!(binding.id(), &model("live"));
    }
}

#[tokio::test]
async fn reading_the_saved_window_keeps_the_pending_render_and_chat_eligible() {
    let resolver = Resolver::cut_in_first_step();
    let guard = Arc::new(RenderGuard {
        calls: AtomicUsize::new(0),
        check: || Ok(()),
    });
    let lua = "local writer = models.current()\nassert(writer.context == 16384)\n\
               tools.offer('probe/read')\ncontext:user('hello')\n\
               models.loop(writer)\n\
               assert(writer.context == 16384 and models.get(writer).context == 1024)\n\
               return 'done'";
    let probe = Arc::new(Probe::default());
    let setup = resolver.setup().live_services(guard.clone());
    let report = with_probe(setup, &probe, lua).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "done");
    assert_eq!(guard.calls.load(Ordering::SeqCst), 1);
    assert_eq!(*probe.renders.lock().unwrap(), [model("live")]);
    assert_eq!(*resolver.broker.calls.lock().unwrap(), [model("live")]);
    let dispatches = resolver.history.dispatched.lock().unwrap();
    assert_eq!(dispatches.len(), 1);
    assert_eq!(dispatches[0].1.id(), &model("live"));
}

#[tokio::test]
async fn pending_chat_predates_the_recorded_switch_even_when_live_inputs_match_it() {
    let mut resolver = Resolver::new(Replay::Live, Lookup::Return);
    Arc::get_mut(&mut Arc::get_mut(&mut resolver).unwrap().history)
        .unwrap()
        .prefix = 4;
    let point = ControlPoint {
        after: 4,
        check: 1,
        at: StopCheck::Waiting,
    };
    // The Engine issued the request on `local`. A recorded switch installed
    // the same choices that a separate broker supplies at handoff.
    let recorded = RoundBroker::default();
    let switch = Control::Catalog(recorded.catalog(), recorded.model_selection());
    let report = inference(resolver.setup().controls(vec![(point, switch)]))
        .run()
        .await
        .unwrap();
    assert_eq!(report.result.unwrap(), "live reply");
    assert_eq!(resolver.history.controls.lock().unwrap().len(), 1);
    assert_eq!(*resolver.broker.calls.lock().unwrap(), [model("live")]);
    let dispatched = resolver.history.dispatched.lock().unwrap();
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].1.id(), &model("live"));
}

#[tokio::test]
async fn equal_position_switches_are_consumed_once_before_a_recorded_answer() {
    let resolver = Resolver::new(
        Replay::Recorded {
            at: 4,
            answer: EffectAnswer::Chat(
                InferenceResponse::text("same-name", "recorded")
                    .map(|response| (Box::new(response), Box::new(descriptor("local")))),
            ),
        },
        Lookup::Refuse,
    );
    let point = ControlPoint {
        after: 4,
        check: 1,
        at: StopCheck::Waiting,
    };
    let controls = ["first", "live"].map(|server| {
        let info = descriptor(server);
        let selection = ModelSelection {
            selected_model: Some(info.id().clone()),
            ..Default::default()
        };
        (
            point,
            Control::Catalog(ModelCatalog::new([info]).unwrap(), selection),
        )
    });
    let report = inference(resolver.setup().controls(controls.into()))
        .run()
        .await
        .unwrap();
    assert_eq!(report.result.unwrap(), "recorded");
    resolver.assert_idle();
    let controls = resolver.history.controls.lock().unwrap();
    assert_eq!(controls.len(), 2);
    for ((at, control), server) in controls.iter().zip(["first", "live"]) {
        assert_eq!(*at, point);
        let Control::Catalog(catalog, _) = control else {
            panic!()
        };
        assert_eq!(catalog.models()[0].id(), &model(server));
    }
}

#[tokio::test]
async fn failed_switch_or_wrong_phase_never_releases_the_request() {
    for refuse in [true, false] {
        let mut resolver = Resolver::new(Replay::Live, Lookup::Return);
        Arc::get_mut(&mut Arc::get_mut(&mut resolver).unwrap().history)
            .unwrap()
            .prefix = 4;
        resolver
            .history
            .refuse_control
            .store(refuse, Ordering::SeqCst);
        let mut setup = resolver.setup();
        if !refuse {
            setup.controls.push((
                ControlPoint {
                    after: 4,
                    check: 1,
                    at: StopCheck::AfterStep,
                },
                Control::Catalog(ModelCatalog::empty(), ModelSelection::default()),
            ));
        }
        assert_eq!(
            inference(setup).run().await.unwrap_err().code,
            ErrorCode::RecorderFailed
        );
        resolver.assert_idle();
    }
}

#[tokio::test]
async fn cancellation_at_zero_checks_precedes_the_first_step() {
    let resolver = Resolver::new(Replay::Live, Lookup::Return);
    let point = ControlPoint {
        after: 0,
        check: 0,
        at: StopCheck::BeforeStep,
    };
    let report = inference(resolver.setup().controls(vec![(point, Control::Cancel)]))
        .run()
        .await
        .unwrap();
    assert!(report.result.unwrap_err().is_canceled());
    assert!(resolver.history.recorder.records(report.run_id).is_empty());
    assert!(
        matches!(resolver.history.controls.lock().unwrap().as_slice(),[(p,Control::Cancel)] if *p==point)
    );
    resolver.assert_idle();
}

struct ToolGuard {
    preparations: AtomicUsize,
    control: OnceLock<RunControl>,
    cancel_in_prepare: bool,
    outcome: fn() -> Result<(), Error>,
}

impl LiveServices for ToolGuard {
    fn prepare_tool<'a>(&'a self, tool: &'a ToolId) -> BoxFuture<'a, Result<(), Error>> {
        self.preparations.fetch_add(1, Ordering::SeqCst);
        assert_eq!(tool.to_string(), "probe/read");
        if self.cancel_in_prepare {
            self.control.get().unwrap().cancel();
        }
        let outcome = (self.outcome)();
        Box::pin(async move { outcome })
    }
}

#[tokio::test]
async fn cancellation_during_tool_preparation_drops_live_and_waiting_calls() {
    for prefix in [0, 4] {
        for outcome in [(|| Ok(())) as fn() -> Result<(), Error>, || {
            Err(Error::from_text(ErrorCode::Unavailable, "setup aborted"))
        }] {
            let mut resolver = Resolver::new(Replay::Live, Lookup::Refuse);
            Arc::get_mut(&mut Arc::get_mut(&mut resolver).unwrap().history)
                .unwrap()
                .prefix = prefix;
            let guard = Arc::new(ToolGuard {
                preparations: AtomicUsize::new(0),
                control: OnceLock::new(),
                cancel_in_prepare: true,
                outcome,
            });
            let source = "---\nname: test\ndescription: d\nrunvil: 0\nuses: [tests/probe]\n---\n\n\
                ## Only\n\n```lua\nreturn tools.call('probe/read')\n```\n";
            let probe = Arc::new(Probe::default());
            NEXT_PROBE.set(Some(Arc::clone(&probe)));
            let host = Host::builder(FindTextPrompt::new("test", source))
                .with_plugin(sdk::entry::<LinkedProbe>)
                .build();
            let prompt = host.parse("test").unwrap();
            let harness = Harness::new(host, prompt, resolver.setup().live_services(guard.clone()));
            guard.control.set(harness.control()).unwrap();
            let report = harness.run().await.unwrap();
            assert!(report.result.unwrap_err().is_canceled(), "prefix {prefix}");
            assert_eq!(
                guard.preparations.load(Ordering::SeqCst),
                1,
                "prefix {prefix}"
            );
            assert_eq!(probe.calls.load(Ordering::SeqCst), 0, "prefix {prefix}");
            let rows = resolver.history.recorder.records(report.run_id);
            let answers: Vec<_> = rows
                .iter()
                .filter(|r| r.kind == RecordKind::Answer)
                .collect();
            assert_eq!(answers.len(), 1, "prefix {prefix}");
            assert_eq!(answers[0].payload, "Dropped", "prefix {prefix}");
        }
    }

    // With cap 1, completing the first canceled preparation refills the second
    // waiting tool call; the second call skips both preparation and Pack::call.
    let resolver = Resolver::new(Replay::Live, Lookup::Refuse);
    let guard = Arc::new(ToolGuard {
        preparations: AtomicUsize::new(0),
        control: OnceLock::new(),
        cancel_in_prepare: true,
        outcome: || Ok(()),
    });
    let source = "---\nname: test\ndescription: d\nrunvil: 0\nuses: [tests/probe]\n---\n\n\
        ## Only\n\n```lua\ntasks.fanout('Worker', {'one', 'two'})\nreturn 'done'\n```\n\n\
        ### Worker\n\n```lua\nreturn tools.call('probe/read')\n```\n";
    let probe = Arc::new(Probe::default());
    NEXT_PROBE.set(Some(Arc::clone(&probe)));
    let host = Host::builder(FindTextPrompt::new("test", source))
        .with_plugin(sdk::entry::<LinkedProbe>)
        .build();
    let prompt = host.parse("test").unwrap();
    let mut setup = resolver.setup().live_services(guard.clone());
    setup.max_tool_calls_in_flight = std::num::NonZeroUsize::MIN;
    let harness = Harness::new(host, prompt, setup);
    guard.control.set(harness.control()).unwrap();
    let report = harness.run().await.unwrap();
    assert!(report.result.unwrap_err().is_canceled());
    assert_eq!(guard.preparations.load(Ordering::SeqCst), 1);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
    let rows = resolver.history.recorder.records(report.run_id);
    let answers: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == RecordKind::Answer)
        .collect();
    assert_eq!(answers.len(), 2);
    assert!(answers.iter().all(|a| a.payload == "Dropped"));

    // When the run stays active, a preparation error answers ToolCall(Err).
    let resolver = Resolver::new(Replay::Live, Lookup::Refuse);
    let expected = Error::from_text(ErrorCode::ToolBackend, "setup refused");
    let guard = Arc::new(ToolGuard {
        preparations: AtomicUsize::new(0),
        control: OnceLock::new(),
        cancel_in_prepare: false,
        outcome: || Err(Error::from_text(ErrorCode::ToolBackend, "setup refused")),
    });
    let source = "---\nname: test\ndescription: d\nrunvil: 0\nuses: [tests/probe]\n---\n\n\
        ## Only\n\n```lua\nreturn tools.call('probe/read')\n```\n";
    let probe = Arc::new(Probe::default());
    NEXT_PROBE.set(Some(Arc::clone(&probe)));
    let host = Host::builder(FindTextPrompt::new("test", source))
        .with_plugin(sdk::entry::<LinkedProbe>)
        .build();
    let prompt = host.parse("test").unwrap();
    let report = Harness::new(host, prompt, resolver.setup().live_services(guard.clone()))
        .run()
        .await
        .unwrap();
    let error = report.result.unwrap_err();
    assert_eq!(error.code, expected.code);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
    let rows = resolver.history.recorder.records(report.run_id);
    let answers: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == RecordKind::Answer)
        .collect();
    assert_eq!(answers.len(), 1);
    assert_eq!(
        answers[0].payload,
        EffectAnswer::ToolCall(Err(expected)).record()
    );
}
