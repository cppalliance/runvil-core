//! Replay at the dispatch boundary and the end no Harness run reaches:
//! a run left with nothing to await by a lost effect ends recorded
//! with an `Internal` error and ends its send queue as it ends, so a
//! message the loop accepted and never delivered comes back unread and
//! every later send is refused.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt as _;
use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::{Effect, EffectAnswer, Round, VfsReceipt};
use runvil_engine::ids::Provenance;
use runvil_engine::model::{
    Completion, CompletionOptions, Message, ModelBinding, ModelCatalog, ModelId,
};
use runvil_engine::vfs::{MemoryBackend, VfsError, VfsOp, VfsOutcome, VfsRef};
use runvil_engine::{
    BoxFuture, Error, ErrorCode, Prompt, Run, RunParams, RunSeed, Step, Timestamp,
};
use runvil_engine::{ToolCatalog, ToolId, ToolInfo, ToolOutput};
use runvil_plugin::{Pack, PackId, PackInfo, PackRegistry, ToolContext};
use serde_json::{Value, json};

use super::{Dispatch, DriveError, RunControl, STALLED, Target, drive};
use crate::harness::{RunReport, RunSetup};
use crate::packs::{HostAttachments, PackSet, RunPacks};
use crate::performers::{InferenceBroker, PieceSink, Timer};
use crate::recorder::{MemoryRecorder, Record, RecordKind, RunId, RunMeta, RunRecorder};
use crate::{HostResources, LiveServices, LiveTarget, Replay, RunHistory, RunModels};

/// The fixed seed the run and its recorded meta take.
const SEED: RunSeed = RunSeed::from_bytes([7; 32]);

/// A run of one section that calls the tool `tests/runner/wait`, stepped
/// once with its tool call kept from the loop: the run waits on an effect
/// the loop never sees.
fn lost_run() -> Run {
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
    run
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
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        self.inner.begin_run(meta)
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        if !self.sent.swap(true, Ordering::SeqCst) {
            assert!(
                self.control.send(self.text.to_owned()),
                "the live run accepts {}",
                self.text
            );
        }
        self.inner.append(run, record)
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.end_run(run, result)
    }
}

/// A performer for every kind the loop never sees the lost run issue;
/// reaching one is the test's failure.
struct Unused;

impl InferenceBroker for Unused {
    fn models(&self) -> BoxFuture<'static, Result<ModelCatalog, Error>> {
        unreachable!("the effect loop never lists models")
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
    let run_id = recorder.begin_run(meta).await.unwrap();
    let control = RunControl::new(CancelHandle::new());

    let report = drive(
        lost_run(),
        &RunSetup::new(recorder.clone(), Arc::new(Unused), Arc::new(Unused)),
        RunPacks::default(),
        run_id,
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
    let run_id = recorder.begin_run(meta).await.unwrap();
    assert!(control.send("first".to_owned()));

    // The loop delivers `first` before its first step, and `second`
    // arrives as the loop records that delivery. The step then finds
    // nothing to await, so the loop never delivers `second`.
    let history = Arc::new(History::default());
    let report = drive(
        lost_run(),
        &RunSetup::new(recorder.clone(), Arc::new(Unused), Arc::new(Unused))
            .history(history.clone()),
        RunPacks::default(),
        run_id,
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

/// Scripted answers with a log of the typed values and the times the
/// driver waited. Unscripted effects are live.
#[derive(Default)]
struct History {
    recorder: MemoryRecorder,
    cancel: CancelHandle,
    cancel_at_receipt: bool,
    script: Mutex<VecDeque<Dispatch>>,
    details: Mutex<Vec<Value>>,
    outcomes: Mutex<Vec<Result<VfsOutcome, VfsError>>>,
    waits: Mutex<Vec<Option<usize>>>,
    bound: Mutex<Vec<ModelId>>,
    prepared: Mutex<Vec<String>>,
    unread: Mutex<Option<Vec<String>>>,
}

impl RunRecorder for History {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        self.recorder.begin_run(meta)
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            if record.payload.get("VfsReceipt").is_some() {
                // Hold back the receipt for one executor turn. The parent
                // cannot ask for its next child until this append settles.
                let before = self.waits.lock().unwrap().clone();
                tokio::task::yield_now().await;
                assert_eq!(*self.waits.lock().unwrap(), before);
                if self.cancel_at_receipt {
                    self.cancel.cancel();
                }
            }
            self.recorder.append(run, record).await
        })
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.recorder.end_run(run, result)
    }
}

impl LiveServices for History {
    fn prepare<'a>(&'a self, target: LiveTarget<'a>) -> BoxFuture<'a, Result<(), Error>> {
        let target = match target {
            LiveTarget::Model(model) => model.name().to_owned(),
            LiveTarget::Tool(tool) => tool.to_string(),
        };
        self.prepared.lock().unwrap().push(target);
        Box::pin(async { Ok(()) })
    }
}

impl RunHistory for History {
    fn start(
        &self,
        _: RunControl,
        _: &Prompt,
        _: &mut RunSetup,
    ) -> Result<Option<Timestamp>, Error> {
        Ok(None)
    }

    fn models(&self) -> Result<Option<RunModels>, Error> {
        Ok(None)
    }

    fn prepared<'a>(
        &'a self,
        _: RunId,
        _: &'a RunModels,
        _: Value,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }

    fn effect(&self, effect: &Effect) -> Result<(), Error> {
        self.details.lock().unwrap().push(effect.record());
        Ok(())
    }

    fn answer(
        &self,
        answer: &EffectAnswer,
        file: Option<&Result<VfsOutcome, VfsError>>,
    ) -> Result<(), Error> {
        self.details.lock().unwrap().push(answer.record());
        if let Some(file) = file {
            self.outcomes.lock().unwrap().push(file.clone());
        }
        Ok(())
    }

    fn replay(&self, _: &Provenance) -> Result<(Replay, Vec<(usize, VfsOp)>), Error> {
        Ok(match self.script.lock().unwrap().pop_front() {
            Some(dispatch) => (dispatch.replay, dispatch.files),
            None => (Replay::Live, Vec::new()),
        })
    }

    fn wait(&self, at: Option<usize>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.waits.lock().unwrap().push(at);
            tokio::task::yield_now().await;
        })
    }

    fn bind<'a>(&'a self, model: &'a ModelId) -> BoxFuture<'a, ()> {
        Box::pin(async move { self.bound.lock().unwrap().push(model.clone()) })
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

struct Probe(Arc<AtomicUsize>);

impl Pack for Probe {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![ToolId::parse("probe/read").unwrap().into_tool_info(
            "Append and read two bytes.",
            json!({ "type": "object", "properties": {} }),
        )]
    }

    fn call<'a>(
        &'a self,
        cx: ToolContext<'a>,
        _: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            for op in file_ops() {
                cx.files().request(op).await.map_err(|error| {
                    Error::from_text(ErrorCode::ToolOther, "probe file operation failed")
                        .with_cause(&error)
                })?;
            }
            Ok(ToolOutput::trusted("done"))
        })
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
    let mut registry = PackRegistry::new();
    let probe = Arc::clone(&calls);
    registry
        .insert(
            PackInfo::new("tests/probe"),
            move |_: &PackId| -> Result<Arc<dyn Pack>, Error> {
                Ok(Arc::new(Probe(Arc::clone(&probe))))
            },
        )
        .unwrap();
    let control = RunControl::new(history.cancel.clone());
    let packs = PackSet::new(registry, &[])
        .snapshot(
            &prompt,
            false,
            &control.cancel,
            &HostAttachments::default(),
            &HostResources::new(),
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
    let id = history
        .begin_run(RunMeta {
            seed: SEED,
            started_at: Timestamp::UNIX_EPOCH,
        })
        .await
        .unwrap();
    let setup = RunSetup::new(history.clone(), Arc::new(Unused), Arc::new(Unused))
        .history(history.clone())
        .live_services(history.clone());
    let report = tokio::time::timeout(
        Duration::from_secs(5),
        drive(run, &setup, packs, id, &control),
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
    assert!(calls.load(Ordering::SeqCst) >= 3);
    assert_eq!(
        *live.outcomes.lock().unwrap(),
        [Ok(VfsOutcome::Unit), Ok(VfsOutcome::Bytes(vec![0, 255]))]
    );
    assert_eq!(*live.waits.lock().unwrap(), [None]);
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
    let replay = Arc::new(History {
        script: Mutex::new(script()),
        ..History::default()
    });
    let (again, replayed) = run_probe(replay.clone(), calls.clone()).await.unwrap();
    assert_eq!(again.result, report.result);
    assert_eq!(replayed, records);
    assert!(replay.outcomes.lock().unwrap().is_empty());
    assert!(replay.prepared.lock().unwrap().is_empty());
    assert_eq!(
        *replay.waits.lock().unwrap(),
        [Some(append - 1), Some(read - 1), Some(parent)]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let canceled = Arc::new(History {
        script: Mutex::new(script()),
        cancel_at_receipt: true,
        ..History::default()
    });
    let (report, stopped) = run_probe(canceled.clone(), calls.clone()).await.unwrap();
    assert!(report.result.is_err_and(|error| error.is_canceled()));
    assert_eq!(stopped[append], records[append]);
    assert_eq!(*canceled.waits.lock().unwrap(), [Some(append - 1)]);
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
            script: Mutex::new(answers),
            ..History::default()
        });
        let (again, replayed) = run_probe(replay.clone(), calls.clone()).await.unwrap();
        assert_eq!(again.result, Ok("donesaved".to_owned()));
        assert_eq!(replayed[read].payload, payload);
        assert!(replay.outcomes.lock().unwrap().is_empty());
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

#[tokio::test]
async fn recorded_and_stopped_futures_skip_live_work_and_new_work_waits_before_binding() {
    let history = Arc::new(History::default());
    let mut setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(Unused),
        Arc::new(Unused),
    )
    .history(history.clone())
    .live_services(history.clone());
    let model = ModelId::gateway("test").unwrap();
    let polled = Arc::new(AtomicBool::new(false));
    let dispatch = |setup: &RunSetup, replay| {
        let polled = Arc::clone(&polled);
        let live = Box::pin(async move {
            polled.store(true, Ordering::SeqCst);
            EffectAnswer::Chat(Err(Error::from_text(ErrorCode::Internal, "live broker")))
        });
        Dispatch {
            replay,
            files: Vec::new(),
        }
        .future(setup, Target::Chat(model.clone()), live)
    };
    assert!(dispatch(&setup, Replay::Stopped).now_or_never().is_none());
    let answer = dispatch(
        &setup,
        Replay::Recorded {
            at: 7,
            answer: EffectAnswer::Dropped,
        },
    )
    .await;
    assert!(matches!(answer, EffectAnswer::Dropped));
    // Drop the pending wait before service preparation and client polling.
    {
        let mut canceled = dispatch(&setup, Replay::Live);
        assert!((&mut canceled).now_or_never().is_none());
    }
    assert!(history.prepared.lock().unwrap().is_empty());
    assert!(!polled.load(Ordering::SeqCst));
    let mut new_work = dispatch(&setup, Replay::Live);
    assert!((&mut new_work).now_or_never().is_none());
    assert!(history.bound.lock().unwrap().is_empty());
    assert!(history.prepared.lock().unwrap().is_empty());
    assert!(!polled.load(Ordering::SeqCst));
    assert!(matches!(new_work.await, EffectAnswer::Chat(Err(_))));
    assert!(polled.load(Ordering::SeqCst));
    assert_eq!(*history.prepared.lock().unwrap(), ["test"]);
    setup.history = None;
    assert!(matches!(
        dispatch(&setup, Replay::Live).await,
        EffectAnswer::Chat(Err(_))
    ));
    assert_eq!(*history.prepared.lock().unwrap(), ["test", "test"]);
    assert_eq!(*history.waits.lock().unwrap(), [Some(7), None, None]);
    assert_eq!(*history.bound.lock().unwrap(), [model]);
}
