//! A Host's timer and the inline Vfs answer under the effect loop: a
//! timer effect is answered once its sleep ends and its sleep is torn down
//! by a cancel, and a store operation runs through the Engine's store
//! facade.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harness_runner::performers::Timer;
use harness_runner::recorder::{MemoryRecorder, Record, RecordKind, RunId, RunMeta, RunRecorder};
use runvil_plugin_sdk::{self as sdk, Pack, ToolInfo, ToolOutput};
use runvil_types::{BoxFuture, Error};
use serde_json::json;

use crate::support::{
    PendingTool, RaiseOnDrop, TIMED_MAIN, Unused, WAITS, assert_canceled, drive_prompt,
    harness_with, loop_setup, prompt_of, prompt_with_child, timed_loop_setup, wait_tool,
};

/// The id the first run on a fresh `MemoryRecorder` receives.
const FIRST_RUN: RunId = RunId::from_raw(1);

/// A Host's timer: sleeps on the test runtime's clock for the effect's
/// duration, notifies `started` when entered, and raises `dropped` when a
/// sleep is torn down unfinished.
#[derive(Default)]
struct SleepTimer {
    started: Arc<tokio::sync::Notify>,
    dropped: Arc<AtomicBool>,
}

impl Timer for SleepTimer {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        let started = Arc::clone(&self.started);
        let raise = RaiseOnDrop(Arc::clone(&self.dropped));
        Box::pin(async move {
            started.notify_one();
            tokio::time::sleep(duration).await;
            std::mem::forget(raise);
        })
    }
}

/// A memory recorder that notes when each append arrived, so a test can
/// measure the time between two records. It holds one run: the arrival
/// at index `n` is the `n`th record's.
struct StampedRecorder {
    inner: MemoryRecorder,
    arrivals: Mutex<Vec<Instant>>,
}

impl StampedRecorder {
    fn new() -> Self {
        Self {
            inner: MemoryRecorder::new(),
            arrivals: Mutex::new(Vec::new()),
        }
    }

    fn arrival(&self, position: usize) -> Instant {
        self.arrivals.lock().unwrap()[position]
    }
}

impl RunRecorder for StampedRecorder {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        self.inner.begin_run(meta)
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            self.inner.append(run, record).await?;
            self.arrivals.lock().unwrap().push(Instant::now());
            Ok(())
        })
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.end_run(run, result)
    }
}

/// Answers every tool call with `text` once `delay` has passed: the tool
/// that answers, but not before the timer.
struct DelayedTool {
    delay: Duration,
    text: &'static str,
}

impl Pack for DelayedTool {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![wait_tool()]
    }

    fn call<'a>(
        &'a self,
        _cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<ToolOutput, sdk::ToolError>> {
        let delay = self.delay;
        let text = self.text;
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            Ok(ToolOutput::trusted(text))
        })
    }
}

/// The final text of a completed run.
fn completed(result: Result<String, Error>) -> String {
    result.expect("the run completes")
}

#[tokio::test]
async fn a_timer_effect_is_answered_after_its_duration() {
    let recorder = Arc::new(StampedRecorder::new());
    let run_id = FIRST_RUN;
    let tool = DelayedTool {
        delay: Duration::from_millis(400),
        text: "late",
    };

    // The first wait times out at 50ms while the child is still parked on
    // its 400ms tool call; the second wait, without a timer, delivers it.
    let main = "local t = tasks.spawn('../Child')\n\
        local first = tasks.join_any({ t }, { timeout = 0.05 })\n\
        local _task, ok, result = tasks.join_any({ t })\n\
        return tostring(first == nil) .. '|' .. tostring(ok) .. '|' .. result";
    let result = drive_prompt(
        prompt_with_child(main, WAITS),
        timed_loop_setup(recorder.clone(), Arc::new(SleepTimer::default())),
        tool,
    )
    .await;
    assert_eq!(
        completed(result),
        "true|true|late",
        "the timed wait returns nil when the timer fires first, and the plain wait \
         then delivers the child"
    );

    // The timer is measured alone: the recorder notes when the effect
    // record arrived and when the answer record did, so the gap between
    // the two is the sleep and nothing else. The whole run's wall time
    // would not do; the child's 400ms tool call holds it open regardless
    // of what the timer did.
    let records = recorder.inner.records(run_id);
    let timer = records
        .iter()
        .position(|record| {
            record.kind == RecordKind::Effect
                && record.payload == json!({ "Timer": { "seconds": 0.05 } })
        })
        .expect("the timed wait issues one timer effect");
    let answer = records
        .iter()
        .position(|record| {
            record.kind == RecordKind::Answer && record.effect_id == records[timer].effect_id
        })
        .expect("the timer effect is answered");
    assert_eq!(
        records[answer].payload,
        json!("Timer"),
        "a fired timer is answered as a timer, not dropped"
    );
    let slept = recorder.arrival(answer) - recorder.arrival(timer);
    assert!(
        slept >= Duration::from_millis(50),
        "the timer was answered no earlier than its duration after it was issued: {slept:?}"
    );
}

#[tokio::test]
async fn a_pending_timer_is_torn_down_by_a_cancel() {
    let recorder = Arc::new(MemoryRecorder::new());
    let run_id = FIRST_RUN;
    let timer = SleepTimer::default();
    let timer_started = Arc::clone(&timer.started);
    let dropped = Arc::clone(&timer.dropped);

    // Wait until the 30-second timer has actually started before canceling,
    // so a slow CI host cannot race ahead of timer registration.
    let started = Instant::now();
    let harness = harness_with(
        prompt_with_child(TIMED_MAIN, WAITS),
        timed_loop_setup(recorder.clone(), Arc::new(timer)),
        PendingTool,
    );
    let control = harness.control();
    let cancel_task = tokio::spawn(async move {
        timer_started.notified().await;
        control.cancel();
    });
    let result = harness.run().await.and_then(|report| report.result);
    cancel_task.await.unwrap();
    assert_canceled(&result);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the cancel tore the sleep down instead of waiting it out"
    );
    assert!(
        dropped.load(Ordering::SeqCst),
        "the 30-second sleep was torn down unfinished"
    );

    let dropped = recorder
        .records(run_id)
        .iter()
        .filter(|record| record.kind == RecordKind::Answer && record.payload == json!("Dropped"))
        .count();
    assert_eq!(
        dropped, 2,
        "the timer and the child's tool call are both dropped"
    );
}

#[tokio::test]
async fn an_inline_vfs_answer_performs_the_operation_the_effect_names() {
    let recorder = Arc::new(MemoryRecorder::new());

    let result = drive_prompt(
        prompt_of(
            "store.write('notes.md', 'kept')\n\
             store.append('notes.md', ' and more')\n\
             local ok, err = pcall(store.read, 'missing.md')\n\
             return store.read('notes.md') .. '|' .. tostring(ok) .. '|' .. tostring(store.exists('notes.md'))",
        ),
        loop_setup(recorder),
        Unused,
    )
    .await;
    assert_eq!(
        completed(result),
        "kept and more|false|true",
        "writes land, reads see them, and a missing path is the store's own failure"
    );
}
