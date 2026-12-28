//! The effect loop against fake performers and an in-memory recorder: the
//! record stream is events, then effects, then answers per step; a cancel
//! drops every outstanding effect with one `Dropped` answer each; a
//! performer that panics fails its effect with an internal error rather
//! than stranding the run;
//! a run whose main chain waits for input with nothing in flight waits
//! for a cancel instead of stalling; and a refused recorder write ends
//! the drive with the recorder's error and tears down the performers
//! still out. The Vfs effect the loop answers inline has its own module,
//! `vfs`, the `Chat` effect the inference broker answers has `broker`,
//! and the tool-call cap has `cap`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use harness_runner::recorder::{MemoryRecorder, Record, RecordKind, RunId, RunMeta, RunRecorder};
use runvil_types::{BoxFuture, Error, ErrorCode};
use serde_json::json;

use crate::support::{
    ClosingTool, PendingTimer, PendingTool, TIMED_MAIN, TextTool, Unused, WAITS, assert_canceled,
    assert_one_answer_per_effect, cancel_when, drive_prompt, loop_setup, prompt_of,
    prompt_with_child, timed_loop_setup,
};

#[path = "effect_loop-broker.rs"]
mod broker;
#[path = "effect_loop-cap.rs"]
mod cap;
#[path = "effect_loop-recorder.rs"]
mod recorder_failures;
#[path = "effect_loop-vfs.rs"]
mod vfs;

/// The id the first run on a fresh `MemoryRecorder` receives.
const FIRST_RUN: RunId = RunId::from_raw(1);

/// The kinds of `records`, in order.
fn kinds(records: &[Record]) -> Vec<RecordKind> {
    records.iter().map(|record| record.kind).collect()
}

#[tokio::test]
async fn records_are_events_then_effects_then_answers_per_step() {
    let recorder = Arc::new(MemoryRecorder::new());
    let run_id = FIRST_RUN;

    let result = drive_prompt(
        prompt_of(&format!("store.write('notes.md', 'kept')\n{WAITS}")),
        loop_setup(recorder.clone()),
        TextTool("hi"),
    )
    .await;
    assert_eq!(result, Ok("hi".to_owned()));

    let records = recorder.records(run_id);
    let kinds = kinds(&records);
    // The run opens with its own events before the first effect; each
    // effect is followed by its answer before the next step's events.
    assert_eq!(kinds[0], RecordKind::Event, "a step's events come first");
    let effect_positions: Vec<usize> = kinds
        .iter()
        .enumerate()
        .filter(|(_, kind)| **kind == RecordKind::Effect)
        .map(|(position, _)| position)
        .collect();
    assert_eq!(effect_positions.len(), 2, "one store effect, one tool call");
    for position in &effect_positions {
        assert_eq!(
            kinds[position + 1],
            RecordKind::Answer,
            "a serial run's answer follows its effect"
        );
    }
    assert_eq!(
        *kinds.last().unwrap(),
        RecordKind::Event,
        "the run's end is an event"
    );
    assert_one_answer_per_effect(&records);

    let payload = |position: usize| records[position].payload.clone();
    assert_eq!(
        payload(effect_positions[0]),
        json!({ "Vfs": {
            "store": "0",
            "op": { "Write": { "path": "notes.md", "contents": "kept" } },
        } }),
        "the record names the store the run starts with by the root chain's id"
    );
    assert_eq!(
        payload(effect_positions[0] + 1),
        json!({ "Vfs": { "Ok": "Unit" } }),
        "the inline answer is the outcome of the write the loop performed"
    );
    assert_eq!(
        payload(effect_positions[1]),
        json!({ "ToolCall": {
            "tool": "runner/wait",
            "alias": "runner/wait",
            "args": {},
            "origin": { "section": "Only", "caller": "script", "entry": "0.0" }
        } })
    );
    assert_eq!(
        payload(effect_positions[1] + 1),
        json!({ "ToolCall": { "Ok": { "text": "hi", "trust": "trusted" } } })
    );

    // The run ended once, with the loop's result.
    assert_eq!(recorder.result(run_id), Some(result));
}

/// The answer records of `records`, in loop order.
fn answers(records: &[Record]) -> Vec<&Record> {
    records
        .iter()
        .filter(|record| record.kind == RecordKind::Answer)
        .collect()
}

/// Waits until `flag` is raised, or fails after a bounded wait. Under
/// paused time each sleep is a yield that advances the clock, so the wait
/// costs no wall time.
async fn await_raised(flag: &AtomicBool, what: &str) {
    for _ in 0..200 {
        if flag.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{what} within a second");
}

#[tokio::test]
async fn a_cancel_writes_one_dropped_answer_per_outstanding_effect() {
    let recorder = Arc::new(MemoryRecorder::new());
    let run_id = FIRST_RUN;
    let timer_dropped = Arc::new(AtomicBool::new(false));
    let timer = Arc::new(PendingTimer {
        dropped: Arc::clone(&timer_dropped),
    });

    // Two effects are out when the cancel lands: the main section's
    // timeout timer and its child's tool call.
    let result = cancel_when(
        prompt_with_child(TIMED_MAIN, WAITS),
        timed_loop_setup(recorder.clone(), timer),
        PendingTool,
        || {
            recorder
                .records(run_id)
                .iter()
                .filter(|r| r.kind == RecordKind::Effect)
                .count()
                >= 2
        },
    )
    .await;
    assert_canceled(&result);

    let records = recorder.records(run_id);
    assert_one_answer_per_effect(&records);
    let effects: Vec<serde_json::Value> = records
        .iter()
        .filter(|record| record.kind == RecordKind::Effect)
        .map(|record| record.payload.clone())
        .collect();
    assert_eq!(
        effects,
        vec![
            json!({ "Timer": { "seconds": 30.0 } }),
            json!({ "ToolCall": {
                "tool": "runner/wait",
                "alias": "runner/wait",
                "args": {},
                "origin": { "section": "Child", "caller": "script", "entry": "0.0.0" }
            } }),
        ],
        "the timer and the child's tool call are the two effects out"
    );
    let answers = answers(&records);
    assert_eq!(answers.len(), 2, "one drop per outstanding effect");
    for answer in &answers {
        assert_eq!(answer.payload, json!("Dropped"));
    }
    assert_ne!(
        answers[0].effect_id, answers[1].effect_id,
        "each drop answers its own effect"
    );
    assert!(
        timer_dropped.load(Ordering::SeqCst),
        "the parked timer's performer was aborted and joined before the run ended"
    );
    assert_eq!(recorder.result(run_id), Some(result));
}

#[tokio::test]
async fn a_panicking_performer_fails_its_effect_instead_of_stranding_the_run() {
    // A panic in an SDK tool is contained inside the ABI. Panic in the
    // live tool future instead to exercise the Harness's own boundary.
    struct PanickingTool;
    impl harness_runner::LiveServices for PanickingTool {
        fn prepare_tool<'a>(
            &'a self,
            _: &'a runvil_types::ToolId,
        ) -> runvil_types::BoxFuture<'a, Result<(), runvil_types::Error>> {
            Box::pin(async { panic!("private tool failure") })
        }
    }

    let recorder = Arc::new(MemoryRecorder::new());
    let run_id = FIRST_RUN;

    // No cancel fires: only the lost performer's own internal failure can
    // end the wait, so a loop that never hears from it hangs here.
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        drive_prompt(
            prompt_of(WAITS),
            loop_setup(recorder.clone()).live_services(Arc::new(PanickingTool)),
            Unused,
        ),
    )
    .await
    .expect("a lost performer does not strand the loop");
    let error = result
        .as_ref()
        .expect_err("a panicked tool call fails the run");
    assert_eq!(error.code, ErrorCode::Internal, "not canceled: {error:?}");
    assert_eq!(error.message, "the tool call panicked");
    assert_eq!(error.prose, "the tool call panicked");

    let records = recorder.records(run_id);
    assert_one_answer_per_effect(&records);
    let answers = answers(&records);
    assert_eq!(answers.len(), 1, "the one panicked tool call");
    assert_eq!(
        answers[0].payload,
        json!({
            "ToolCall": {
                "Err": {
                    "kind": "internal",
                    "message": "the tool call panicked",
                }
            }
        })
    );
    assert_eq!(recorder.result(run_id), Some(result));
}

#[tokio::test(start_paused = true)]
async fn a_refused_recorder_write_returns_the_recorder_error_and_aborts_the_parked_performers() {
    let recorder = Arc::new(MemoryRecorder::new());
    let run_id = FIRST_RUN;
    let timer_dropped = Arc::new(AtomicBool::new(false));
    let tool = ClosingTool {
        recorder: Arc::clone(&recorder),
        run_id,
    };
    let timer = Arc::new(PendingTimer {
        dropped: Arc::clone(&timer_dropped),
    });

    // The child's tool performer ends the run at the recorder before it
    // answers, so recording its answer is the loop's first refused write;
    // the main section's timer is still parked at that moment.
    let error = drive_prompt(
        prompt_with_child(TIMED_MAIN, WAITS),
        timed_loop_setup(recorder.clone(), timer),
        tool,
    )
    .await
    .expect_err("a refused write ends the drive");
    assert_eq!(
        error.code,
        ErrorCode::RecorderFailed,
        "a refusal: {error:?}"
    );
    assert!(
        error
            .to_string()
            .contains(&format!("run {run_id} has ended")),
        "the chain names the recorder's reason: {error}"
    );

    let records = recorder.records(run_id);
    assert_eq!(
        records
            .iter()
            .filter(|record| record.kind == RecordKind::Effect)
            .count(),
        2,
        "both effects were recorded before the run ended"
    );
    assert!(
        answers(&records).is_empty(),
        "the refused answer was not recorded, and nothing after it"
    );
    await_raised(
        &timer_dropped,
        "the parked timer's performer is aborted when the driver is dropped",
    )
    .await;
}

/// A recorder that closes the run immediately inside `begin_run` so the
/// effect loop's first write is refused.
struct EndedOnBegin(Arc<MemoryRecorder>);

impl RunRecorder for EndedOnBegin {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        Box::pin(async move {
            let run_id = self.0.begin_run(meta).await?;
            self.0.end_run(run_id, Err(Error::canceled())).await?;
            Ok(run_id)
        })
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        self.0.append(run, record)
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.0.end_run(run, result)
    }
}

#[tokio::test]
async fn an_ended_run_refuses_the_first_write_before_any_performer_starts() {
    let inner = Arc::new(MemoryRecorder::new());
    let recorder = Arc::new(EndedOnBegin(Arc::clone(&inner)));
    let run_id = FIRST_RUN;

    // The run's opening events are the first write; nothing is issued
    // after a refused write, so the unused performers are never reached.
    let error = drive_prompt(prompt_of(WAITS), loop_setup(recorder), PendingTool)
        .await
        .expect_err("an ended run refuses its first write");
    assert_eq!(
        error.code,
        ErrorCode::RecorderFailed,
        "a refusal: {error:?}"
    );
    assert!(
        error
            .to_string()
            .contains(&format!("run {run_id} has ended")),
        "the chain names the recorder's reason: {error}"
    );
    assert!(inner.records(run_id).is_empty());
}

#[tokio::test]
async fn a_run_waiting_for_input_with_nothing_in_flight_waits_for_a_cancel_instead_of_stalling() {
    let recorder = Arc::new(MemoryRecorder::new());
    let run_id = FIRST_RUN;

    let result = cancel_when(
        prompt_of("return tasks.receive()"),
        loop_setup(recorder.clone()),
        Unused,
        || {
            recorder
                .records(run_id)
                .iter()
                .any(|r| r.payload["kind"] == "inbox_waiting")
        },
    )
    .await;
    assert_canceled(&result);
    assert_eq!(recorder.result(run_id), Some(result));
    let records = recorder.records(run_id);
    assert!(
        records
            .iter()
            .any(|record| record.task_id == "0" && record.payload["kind"] == "inbox_waiting"),
        "the main chain waited on its inbox: {records:?}"
    );
    assert!(
        !kinds(&records).contains(&RecordKind::Effect),
        "the wait issued nothing: {records:?}"
    );
}
