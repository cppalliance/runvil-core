//! A recorder that refuses a write ends the drive: whichever call it
//! refuses, the loop returns the refusal and sends the recorder nothing
//! more; a recorder error under another code is still a `RecorderFailed`
//! refusal; and a refusal mid-run aborts the performers still out. The
//! loop hands each event to the recorder's `append_event`, with its
//! record, and a refusal there ends the drive in the same way.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use harness_runner::recorder::{
    MemoryRecorder, Record, RecordKind, RecordObserver, RunId, RunMeta, RunRecorder,
};
use runvil_engine::Prompt;
use runvil_engine::event::Event;
use runvil_types::{BoxFuture, Error, ErrorCode, ErrorFact};
use serde_json::json;

use super::{FIRST_RUN, answers, await_raised};
use crate::support::{
    FailingRecorder, PendingTimer, TIMED_MAIN, TextTool, Unused, WAITS, cancel_when, drive_prompt,
    loop_setup, prompt_of, prompt_with_child, timed_loop_setup,
};

/// A prompt of one store write and one read: its every effect is a Vfs
/// effect, so no performer is ever out.
fn store_round_trip() -> Arc<Prompt> {
    prompt_of("store.write('a.md', '1')\nreturn store.read('a.md')")
}

#[derive(Default)]
struct Accepted {
    records: Mutex<Vec<(RunId, u64, Record, bool)>>,
    ended: Mutex<Vec<RunId>>,
}

impl RecordObserver for Accepted {
    fn on_record(
        &self,
        run: RunId,
        seq: u64,
        record: &Record,
        event: Option<&Event>,
        replayed: bool,
    ) {
        self.records
            .lock()
            .unwrap()
            .push((run, seq, record.clone(), event.is_some() && !replayed));
    }

    fn on_run_end(&self, run: RunId, _: &Result<String, Error>) {
        self.ended.lock().unwrap().push(run);
    }
}

#[tokio::test]
async fn observer_loss_cannot_refuse_committed_records() {
    struct Lost;
    impl RecordObserver for Lost {
        fn on_record(&self, _: RunId, _: u64, _: &Record, _: Option<&Event>, _: bool) {
            panic!("observer disconnected");
        }
    }
    let recorder = Arc::new(MemoryRecorder::new());
    drive_prompt(
        store_round_trip(),
        loop_setup(recorder.clone()).observe(Arc::new(Lost)),
        Unused,
    )
    .await
    .unwrap();
    assert_eq!(recorder.result(FIRST_RUN), Some(Ok("1".into())));
}

#[tokio::test]
async fn a_recorder_that_refuses_its_nth_call_ends_the_drive_with_a_recorder_error() {
    // The run's whole call count, from a recorder that refuses nothing.
    let baseline = Arc::new(FailingRecorder::never_failing());
    drive_prompt(store_round_trip(), loop_setup(baseline.clone()), Unused)
        .await
        .unwrap();
    let total = baseline.calls();
    assert!(
        total >= 6,
        "begin, events, two effects, two answers, and the end"
    );

    for call in 2..=total {
        let recorder = Arc::new(FailingRecorder::failing_on(call));
        let observer = Arc::new(Accepted::default());
        let error = drive_prompt(
            store_round_trip(),
            loop_setup(recorder.clone()).observe(observer.clone()),
            Unused,
        )
        .await
        .expect_err("a refused call ends the drive");

        let expected: Vec<_> = recorder
            .inner()
            .records(FIRST_RUN)
            .into_iter()
            .enumerate()
            .map(|(seq, record)| {
                let event = record.kind == RecordKind::Event;
                (FIRST_RUN, u64::try_from(seq).unwrap(), record, event)
            })
            .collect();
        assert_eq!(*observer.records.lock().unwrap(), expected);
        assert!(observer.ended.lock().unwrap().is_empty());
        assert_eq!(
            error.code,
            ErrorCode::RecorderFailed,
            "call {call} of {total}: a refusal, not the run's result"
        );
        assert!(
            error.to_string().contains(&format!("refuses call {call}")),
            "call {call} of {total}: {error}"
        );
        assert_eq!(
            recorder.calls(),
            call,
            "the loop sends nothing after the refused call"
        );
        assert_eq!(
            recorder.inner().records(FIRST_RUN).len(),
            call - 2,
            "the refused call recorded nothing, and every call after begin was a record"
        );
        assert_eq!(
            recorder.inner().result(FIRST_RUN),
            None,
            "an abandoned run is not ended at the recorder"
        );
    }
}

#[tokio::test]
async fn a_recorder_error_under_another_code_ends_the_drive_as_a_recorder_failure() {
    let recorder = Arc::new(FailingRecorder::refusing_appends());
    let error = drive_prompt(store_round_trip(), loop_setup(recorder.clone()), Unused)
        .await
        .expect_err("the refused append ends the drive");

    assert_eq!(
        error.code,
        ErrorCode::RecorderFailed,
        "the recorder's `Io` error becomes a refusal, never the run's result"
    );
    assert_eq!(
        error.message,
        "the run could not be recorded: the run recorder failed: the disk is full"
    );
    assert_eq!(
        error.facts.get(&ErrorFact::Run),
        Some(&json!(FIRST_RUN.get()))
    );
    assert_eq!(
        recorder.inner().result(FIRST_RUN),
        None,
        "an abandoned run is not ended at the recorder"
    );
}

#[tokio::test]
async fn a_recorder_that_refuses_an_answer_aborts_the_performers_still_out() {
    // Two effects are out in the first step, a timer that never fires and
    // a tool call that answers at once. A run canceled after the answer
    // lands shows which call records it: the first answer in the stream.
    let dry = Arc::new(FailingRecorder::never_failing());
    let dry_result = cancel_when(
        prompt_with_child(TIMED_MAIN, WAITS),
        timed_loop_setup(dry.clone(), Arc::new(PendingTimer::default())),
        TextTool("hi"),
        || !answers(&dry.inner().records(FIRST_RUN)).is_empty(),
    )
    .await;
    assert_ne!(
        dry_result.map_err(|error| error.code),
        Err(ErrorCode::RecorderFailed),
        "the dry run is not refused"
    );
    let first_answer = dry
        .inner()
        .records(FIRST_RUN)
        .iter()
        .position(|record| record.kind == RecordKind::Answer)
        .expect("the tool call is answered");

    // The same run, with the recorder refusing that answer call (call 1 is
    // begin_run, so records[first_answer] is call `first_answer + 2`).
    let timer_dropped = Arc::new(AtomicBool::new(false));
    let timer = Arc::new(PendingTimer {
        dropped: Arc::clone(&timer_dropped),
    });
    let recorder = Arc::new(FailingRecorder::failing_on(first_answer + 2));
    let error = drive_prompt(
        prompt_with_child(TIMED_MAIN, WAITS),
        timed_loop_setup(recorder.clone(), timer),
        TextTool("hi"),
    )
    .await
    .expect_err("the refused answer ends the drive");

    assert_eq!(
        error.code,
        ErrorCode::RecorderFailed,
        "a refusal: {error:?}"
    );
    assert!(
        error
            .to_string()
            .contains(&format!("refuses call {}", first_answer + 2)),
        "the chain names the recorder's reason: {error}"
    );
    assert!(
        answers(&recorder.inner().records(FIRST_RUN)).is_empty(),
        "the refused answer was not recorded"
    );
    await_raised(
        &timer_dropped,
        "the timer's performer is aborted when the drive fails",
    )
    .await;
}

/// One call that the loop made to a [`CallLog`] once the run had begun.
#[derive(Debug, Clone)]
enum Call {
    /// `append`, with the kind of its record.
    Append(RecordKind),
    /// `append_event`, with its record and its event. The event is
    /// boxed because it is far larger than the other variants.
    AppendEvent(Record, Box<Event>),
    /// `record_interrupted`.
    Interrupted,
    /// `end_run`.
    End,
}

/// A recorder over a memory recorder that logs each call the loop makes
/// to it, and so which of `append` and `append_event` handed it each
/// record. With `refusing_events` set, it refuses every event with an
/// error under a code of its own.
struct CallLog {
    inner: MemoryRecorder,
    refusing_events: bool,
    calls: Mutex<Vec<Call>>,
}

impl CallLog {
    fn new(refusing_events: bool) -> Arc<CallLog> {
        Arc::new(CallLog {
            inner: MemoryRecorder::new(),
            refusing_events,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn log(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    /// The calls so far, in the order the loop made them.
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

impl RunRecorder for CallLog {
    fn begin_run(&self, meta: RunMeta) -> Result<RunId, Error> {
        self.inner.begin_run(meta)
    }

    fn append(&self, run: RunId, record: &Record) -> Result<(), Error> {
        self.log(Call::Append(record.kind));
        self.inner.append(run, record)
    }

    fn append_detailed(
        &self,
        run: RunId,
        record: &Record,
        detail: harness_runner::recorder::RecordDetail<'_>,
    ) -> Result<(), Error> {
        use harness_runner::recorder::RecordDetail;
        let (id, payload) = match detail {
            RecordDetail::Effect { id, effect } => (id, effect.record()),
            RecordDetail::Answer { id, answer, .. } => (id, answer.record()),
            RecordDetail::Inbox { event, .. } => return self.append_event(run, record, event),
        };
        assert_eq!(record.effect_id, Some(id.get()));
        assert_eq!(record.payload, payload);
        self.append(run, record)
    }

    fn append_event(&self, run: RunId, record: &Record, event: &Event) -> Result<(), Error> {
        self.log(Call::AppendEvent(record.clone(), Box::new(event.clone())));
        if self.refusing_events {
            let code = ErrorCode::Io;
            return Err(Error::new(code, "the event store is full", code.prose()));
        }
        self.inner.append_event(run, record, event)
    }

    fn record_interrupted(&self, run: RunId, after: u64) -> Result<(), Error> {
        self.log(Call::Interrupted);
        self.inner.record_interrupted(run, after)
    }

    fn end_run(&self, run: RunId, result: Result<String, Error>) -> Result<(), Error> {
        self.log(Call::End);
        self.inner.end_run(run, result)
    }
}

#[tokio::test]
async fn overlapping_runs_keep_details_with_their_own_records() {
    // Leave both runs open between their file operations.
    struct YieldAtTool;
    impl harness_runner::LiveServices for YieldAtTool {
        fn prepare_tool<'a>(
            &'a self,
            _: &'a runvil_types::ToolId,
        ) -> BoxFuture<'a, Result<(), Error>> {
            Box::pin(async {
                tokio::task::yield_now().await;
                Ok(())
            })
        }
    }
    let recorder = CallLog::new(false);
    let observer = Arc::new(Accepted::default());
    let run = |text: &str| {
        let prompt = prompt_of(&format!(
            "store.write('a', '{text}')\ntools.call('runner/wait')\nreturn store.read('a')"
        ));
        drive_prompt(
            prompt,
            loop_setup(recorder.clone())
                .observe(observer.clone())
                .live_services(Arc::new(YieldAtTool)),
            TextTool("ok"),
        )
    };
    let (left, right) = tokio::join!(run("left"), run("right"));
    assert_eq!(left.unwrap(), "left");
    assert_eq!(right.unwrap(), "right");
    let ended = observer.ended.lock().unwrap();
    assert_eq!(ended.len(), 2);
    assert_ne!(ended[0], ended[1]);
    let seen = observer.records.lock().unwrap();
    for &id in ended.iter() {
        let records = recorder.inner.records(id);
        let actual: Vec<_> = seen
            .iter()
            .filter(|row| row.0 == id)
            .enumerate()
            .map(|(seq, row)| {
                assert_eq!(row.1, u64::try_from(seq).unwrap());
                row.2.clone()
            })
            .collect();
        assert_eq!(actual, records);
        assert!(records.iter().any(|row| row.kind == RecordKind::Answer));
    }
}

#[tokio::test]
async fn the_loop_hands_each_event_to_append_event_with_its_record() {
    let recorder = CallLog::new(false);
    drive_prompt(store_round_trip(), loop_setup(recorder.clone()), Unused)
        .await
        .unwrap();

    let calls = recorder.calls();
    let mut events = 0;
    let mut appended = Vec::new();
    for call in &calls {
        match call {
            Call::Append(kind) => appended.push(*kind),
            Call::AppendEvent(record, event) => {
                events += 1;
                assert_eq!(
                    record.kind,
                    RecordKind::Event,
                    "`append_event` takes the record of an event: {record:?}"
                );
                assert_eq!(
                    record.payload,
                    serde_json::to_value(event).unwrap(),
                    "the event is the value that the payload of its record was made from"
                );
            }
            Call::Interrupted | Call::End => {}
        }
    }
    assert!(events > 0, "the run reports events: {calls:?}");
    assert_eq!(
        appended,
        [
            RecordKind::Effect,
            RecordKind::Answer,
            RecordKind::Effect,
            RecordKind::Answer
        ],
        "`append` takes the record of each effect and each answer, and of no event"
    );
    assert!(
        matches!(calls.last(), Some(Call::End)),
        "the run ends at the recorder: {calls:?}"
    );
    assert_eq!(
        recorder.inner.records(FIRST_RUN).len(),
        events + appended.len(),
        "the store under the override holds the record of each event beside the others"
    );
}

#[tokio::test]
async fn a_refused_append_event_ends_the_drive_as_a_recorder_failure() {
    let recorder = CallLog::new(true);
    let error = drive_prompt(store_round_trip(), loop_setup(recorder.clone()), Unused)
        .await
        .expect_err("the refused event ends the drive");

    assert_eq!(
        error.code,
        ErrorCode::RecorderFailed,
        "the recorder's `Io` error becomes a refusal, as one from `append` does"
    );
    assert_eq!(
        error.message,
        "the run could not be recorded: the run recorder failed: the event store is full"
    );
    assert_eq!(
        error.facts.get(&ErrorFact::Run),
        Some(&json!(FIRST_RUN.get()))
    );

    let calls = recorder.calls();
    let refused = calls
        .iter()
        .position(|call| matches!(call, Call::AppendEvent(..)))
        .expect("the run reports an event");
    assert_eq!(
        refused + 1,
        calls.len(),
        "the loop sends the recorder nothing after the refused event: {calls:?}"
    );
    assert_eq!(
        recorder.inner.result(FIRST_RUN),
        None,
        "an abandoned run is not ended at the recorder"
    );
}

#[tokio::test]
async fn a_refused_record_interrupted_stops_before_step_events_or_end() {
    // Call 1 is begin_run; call 2 is record_interrupted on the canceled loop step.
    let recorder = Arc::new(FailingRecorder::failing_on(2));
    let accepted = Arc::new(Accepted::default());
    let host = harness_runner::Host::builder(harness_runner::FindTextPrompt::new(
        "spin.md",
        "---\nname: spin\ndescription: spin\nrunvil: 0\n---\n\n## Spin\n\n```lua\nwhile true do end\n```\n",
    ))
    .build();
    let prompt = host.parse("spin.md").unwrap();
    let harness = harness_runner::Harness::new(
        host,
        prompt,
        loop_setup(recorder.clone()).observe(accepted.clone()),
    );
    let control = harness.control();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        control.cancel();
    });
    let error = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(harness.run())
    })
    .join()
    .unwrap()
    .expect_err("refused record_interrupted must fail the run");
    stopper.join().unwrap();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(accepted.records.lock().unwrap().is_empty());
    assert!(accepted.ended.lock().unwrap().is_empty());
    assert_eq!(recorder.calls(), 2);
}
