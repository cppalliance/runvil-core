//! The loop's one end that no Harness run reaches: a run left with
//! nothing to await, the fault a lost effect would leave, ends recorded
//! with an `Internal` error and ends its send queue as it ends, so a
//! message the loop accepted and never delivered comes back unread and
//! every later send is refused.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use runvil_engine::cancel::CancelHandle;
use runvil_engine::effect::Round;
use runvil_engine::model::{Completion, CompletionOptions, Message, ModelBinding, ModelCatalog};
use runvil_engine::{
    BoxFuture, Error, ErrorCode, Prompt, Run, RunParams, RunSeed, Step, Timestamp,
};
use runvil_engine::{ToolCatalog, ToolId, ToolInfo};
use serde_json::json;

use super::{RunControl, STALLED, drive};
use crate::harness::RunSetup;
use crate::packs::RunPacks;
use crate::performers::{InferenceBroker, PieceSink, Timer};
use crate::recorder::{MemoryRecorder, Record, RunId, RunMeta, RunRecorder};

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
        &RunSetup::new(recorder.clone(), Unused, Unused),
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
    let report = drive(
        lost_run(),
        &RunSetup::new(recorder.clone(), Unused, Unused),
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
    assert!(
        !control.send("late".to_owned()),
        "the ended run refuses the message"
    );
}
