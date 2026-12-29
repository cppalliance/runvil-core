//! How `run` ends a run that never reaches the Engine, and what it
//! returns when the recorder refuses.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

use harness_runner::recorder::{MemoryRecorder, RunId};
use harness_runner::{Harness, RunReport, RunSetup};
use runvil_context::{InferenceResponse, OfflineBroker};
use runvil_types::{Error, ErrorCode, ErrorFact, StreamDelta, phrase};

use super::{
    PendingTimer, answers_to, bare_host, hooked_end_recorder, launch, lua_prompt, plain_harness,
    run_beside, setup, until,
};
use crate::scripted::{Listing, ScriptedBroker};
use crate::support::FailingRecorder;

fn run_of(error: &Error) -> Option<RunId> {
    error
        .facts
        .get(&ErrorFact::Run)
        .and_then(serde_json::Value::as_i64)
        .map(RunId::from_raw)
}

fn harness_with(source: &str, setup: RunSetup) -> Harness {
    launch(bare_host(), source, setup)
}

fn harness_over(recorder: &Arc<FailingRecorder>, broker: ScriptedBroker, source: &str) -> Harness {
    harness_with(source, setup(recorder.clone(), broker))
}

#[track_caller]
fn assert_ended_before_it_started(recorder: &FailingRecorder, report: &RunReport) {
    assert_eq!(recorder.begun(), [report.run_id], "the run began");
    assert_eq!(
        recorder.inner().result(report.run_id),
        Some(report.result.clone()),
        "the recorder ends the run with the reported result"
    );
    assert!(
        recorder.inner().records(report.run_id).is_empty(),
        "the run ended before it started"
    );
    assert_eq!(recorder.calls(), 2, "the run's begin and its end");
}

#[tokio::test]
async fn pre_start_failures_and_cancels_record_only_begin_and_end() {
    let plain = lua_prompt("return 'plain'");

    // 1. Model catalog transport failure
    let recorder = Arc::new(FailingRecorder::never_failing());
    let code = ErrorCode::Transport;
    let broker = ScriptedBroker::replying().listing(Listing::Fails(code));
    let report = harness_over(&recorder, broker, &plain)
        .run()
        .await
        .expect("a failed listing is the run's result");
    let error = report.result.as_ref().expect_err("the lookup failed");
    assert_eq!(error.code, code);
    assert_eq!(
        error.located_message(),
        format!("the model catalog could not be fetched: {}", phrase(code))
    );
    assert_ended_before_it_started(&recorder, &report);

    // 2. Selected model absent from catalog
    let recorder = Arc::new(FailingRecorder::never_failing());
    let absent = runvil_types::ModelId::new("test", "absent").expect("valid model id");
    let absent_setup = setup(recorder.clone(), ScriptedBroker::replying()).selected_model(absent);
    let report = harness_with(&plain, absent_setup)
        .run()
        .await
        .expect("a selection the list lacks is the run's result");
    let error = report.result.as_ref().expect_err("the lookup failed");
    assert_eq!(error.code, ErrorCode::RequirementsUnmet);
    assert_eq!(
        error.located_message(),
        "the selected model `test/absent` is absent from the fetched catalog"
    );
    assert_ended_before_it_started(&recorder, &report);

    // 3. Cancel while broker holds model list
    let recorder = Arc::new(FailingRecorder::never_failing());
    let broker = ScriptedBroker::replying().listing(Listing::Holds);
    let listings = broker.listings();
    let report = run_beside(
        harness_over(&recorder, broker, &plain),
        |control| async move {
            until("the run asks for the model list", || {
                listings.load(Ordering::SeqCst) == 1
            })
            .await;
            control.cancel();
        },
    )
    .await
    .expect("a cancel during the model lookup is the run's result");
    assert_eq!(report.result, Err(Error::canceled()));
    assert_ended_before_it_started(&recorder, &report);

    // 4. Cancel before `run()` starts
    let recorder = Arc::new(FailingRecorder::never_failing());
    let harness = harness_over(&recorder, ScriptedBroker::replying(), &plain);
    harness.control().cancel();
    let report = harness
        .run()
        .await
        .expect("a cancel before the run begins is the run's result");
    assert_eq!(report.result, Err(Error::canceled()));
    assert_ended_before_it_started(&recorder, &report);
}

#[tokio::test]
async fn a_recorder_failure_returns_the_recorder_error_holding_the_issued_run_id() {
    let stores = lua_prompt("store.write('a.md', '1')\nreturn store.read('a.md')");
    let refuses_begin = Arc::new(FailingRecorder::failing_on(1));
    let error = harness_over(&refuses_begin, ScriptedBroker::replying(), &stores)
        .run()
        .await
        .expect_err("a refused begin is the run's error");
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert_eq!(run_of(&error), None);
    assert!(
        error
            .message
            .starts_with("the run could not be recorded: the run recorder failed: "),
        "{error:?}"
    );

    let refuses_end = Arc::new(FailingRecorder::failing_on(2));
    let harness = harness_over(&refuses_end, ScriptedBroker::replying(), &stores);
    harness.control().cancel();
    let error = harness
        .run()
        .await
        .expect_err("a refused end is the run's error");
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert_eq!(run_of(&error), Some(refuses_end.begun()[0]));
    assert_eq!(refuses_end.inner().result(refuses_end.begun()[0]), None);

    let baseline = Arc::new(FailingRecorder::never_failing());
    let report = harness_over(&baseline, ScriptedBroker::replying(), &stores)
        .run()
        .await
        .expect("the baseline run is reported");
    assert_eq!(report.result, Ok("1".to_owned()));
    let total = baseline.calls();
    assert!(total >= 6);
    for call in 2..=total {
        let recorder = Arc::new(FailingRecorder::failing_on(call));
        let error = harness_over(&recorder, ScriptedBroker::replying(), &stores)
            .run()
            .await
            .expect_err("a refused write is the run's error");
        assert_eq!(error.code, ErrorCode::RecorderFailed, "call {call}");
        let issued = recorder.begun();
        assert_eq!(issued.len(), 1, "call {call}");
        assert_eq!(run_of(&error), Some(issued[0]), "call {call}");
        assert!(error.to_string().contains(&format!("refuses call {call}")));
        assert_eq!(recorder.calls(), call);
    }
}

#[tokio::test]
async fn panicking_broker_panicking_streaming_callback_and_offline_broker_behave_as_specified() {
    let catches_round = lua_prompt(
        "local ok, err = pcall(models.infer, 'asked')\n\
         return tostring(ok) .. ':' .. err.kind",
    );
    let in_the_call = ScriptedBroker::new(|_round, _messages| {
        panic!("the broker panics in its call");
    });
    let in_the_round = ScriptedBroker::new(|_round, _messages| {
        Box::pin(std::future::poll_fn(
            |_cx| -> Poll<Result<InferenceResponse, Error>> {
                panic!("the broker panics in its round")
            },
        ))
    });
    let panicked_round = serde_json::json!({
        "Chat": {
            "Err": {
                "kind": "internal",
                "message": "the model round panicked",
            }
        }
    });
    for (what, broker) in [("call", in_the_call), ("round", in_the_round)] {
        let recorder = Arc::new(MemoryRecorder::new());
        let report = plain_harness(&recorder, broker, &catches_round)
            .run()
            .await
            .expect("a panicking broker does not end the run with an error");
        assert_eq!(report.result, Ok("false:internal".to_owned()), "{what}");
        let records = recorder.records(report.run_id);
        assert_eq!(
            answers_to(&records, "Chat"),
            std::slice::from_ref(&panicked_round)
        );
    }

    // Panicking streaming callback
    let catches_loop = lua_prompt(
        "context:user('asked')\n\
         local ok, err = pcall(models.loop)\n\
         return tostring(ok) .. ':' .. err.kind",
    );
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = ScriptedBroker::replying().emitting([StreamDelta::Text("one".to_owned())]);
    let stream_setup = setup(recorder.clone(), broker).streaming(|_round, _piece| {
        panic!("the Host's callback panics");
    });
    let report = harness_with(&catches_loop, stream_setup)
        .run()
        .await
        .expect("a panicking callback does not end the run with an error");
    assert_eq!(report.result, Ok("false:internal".to_owned()));
    assert_eq!(
        answers_to(&recorder.records(report.run_id), "Chat"),
        [panicked_round]
    );

    // OfflineBroker reports `model_required` when a round starts.
    let recorder = Arc::new(MemoryRecorder::new());
    let offline_setup = RunSetup::new(
        recorder.clone(),
        Arc::new(OfflineBroker),
        Arc::new(PendingTimer::default()),
    );
    let report = harness_with(&catches_round, offline_setup)
        .run()
        .await
        .expect("a run that binds no model is still reported");
    assert_eq!(report.result, Ok("false:model_required".to_owned()));
    assert!(answers_to(&recorder.records(report.run_id), "Chat").is_empty());

    // Panicking `broker.models()` closes the begun run and returns unread messages
    let plain = lua_prompt("return 'plain'");
    for listing in [Listing::PanicsSync, Listing::PanicsAsync] {
        let recorder = Arc::new(MemoryRecorder::new());
        let setup = RunSetup::new(
            recorder.clone(),
            Arc::new(ScriptedBroker::replying().listing(listing)),
            Arc::new(PendingTimer::default()),
        );
        let harness = harness_with(&plain, setup);
        let control = harness.control();
        assert!(control.send("early".to_owned()));

        let report = harness
            .run()
            .await
            .expect("a panicking broker::models is reported, not unwound");
        assert_eq!(
            report.result.as_ref().map_err(|error| error.code),
            Err(ErrorCode::Internal)
        );
        assert_eq!(recorder.result(report.run_id), Some(report.result));
        assert_eq!(report.unread, ["early"]);
    }
}

#[tokio::test]
async fn early_end_run_closes_the_send_queue_before_recording_the_end() {
    let plain = lua_prompt("return 'plain'");
    let inner = Arc::new(MemoryRecorder::new());
    let late_accepted = Arc::new(AtomicBool::new(true));
    let late_flag = Arc::clone(&late_accepted);
    let (recorder, slot) = hooked_end_recorder(&inner, move |control| {
        late_flag.store(control.send("late".to_owned()), Ordering::SeqCst);
    });
    let setup = RunSetup::new(
        recorder,
        Arc::new(ScriptedBroker::replying()),
        Arc::new(PendingTimer::default()),
    );
    let harness = harness_with(&plain, setup);
    let control = harness.control();
    let _ = slot.set(control.clone());
    control.cancel();

    let report = harness.run().await.expect("canceled run is reported");
    assert!(report.result.as_ref().is_err_and(Error::is_canceled));
    assert!(!late_accepted.load(Ordering::SeqCst));
    assert!(report.unread.is_empty());
}

struct FactRecorder {
    fail_begin: bool,
}

impl harness_runner::recorder::RunRecorder for FactRecorder {
    fn begin_run(
        &self,
        _meta: harness_runner::recorder::RunMeta,
    ) -> runvil_types::BoxFuture<'_, Result<RunId, Error>> {
        let fail_begin = self.fail_begin;
        Box::pin(async move {
            if fail_begin {
                let mut error = Error::new(
                    ErrorCode::RecorderFailed,
                    "begin refused",
                    ErrorCode::RecorderFailed.prose(),
                );
                error.facts.insert(ErrorFact::Run, 99.into());
                return Err(error);
            }
            Ok(RunId::from_raw(7))
        })
    }

    fn append(
        &self,
        _run: RunId,
        _record: harness_runner::recorder::Record,
    ) -> runvil_types::BoxFuture<'_, Result<(), Error>> {
        Box::pin(async {
            let mut error = Error::new(ErrorCode::Io, "disk full", ErrorCode::Io.prose());
            error.facts.insert(ErrorFact::Path, "/var/runs.db".into());
            Err(error)
        })
    }

    fn end_run(
        &self,
        _run: RunId,
        _result: Result<String, Error>,
    ) -> runvil_types::BoxFuture<'_, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn recorder_refusals_keep_non_recorder_facts_and_strip_stray_run_on_begin() {
    let stores = lua_prompt("store.write('a.md', '1')\nreturn store.read('a.md')");
    let append_err = harness_with(
        &stores,
        RunSetup::new(
            Arc::new(FactRecorder { fail_begin: false }),
            Arc::new(ScriptedBroker::replying()),
            Arc::new(PendingTimer::default()),
        ),
    )
    .run()
    .await
    .expect_err("append refusal is returned");
    assert_eq!(append_err.code, ErrorCode::RecorderFailed);
    assert_eq!(run_of(&append_err), Some(RunId::from_raw(7)));
    assert_eq!(
        append_err.facts.get(&ErrorFact::Path),
        Some(&serde_json::json!("/var/runs.db"))
    );

    let begin_err = harness_with(
        &stores,
        RunSetup::new(
            Arc::new(FactRecorder { fail_begin: true }),
            Arc::new(ScriptedBroker::replying()),
            Arc::new(PendingTimer::default()),
        ),
    )
    .run()
    .await
    .expect_err("begin_run refusal is returned");
    assert_eq!(begin_err.code, ErrorCode::RecorderFailed);
    assert_eq!(run_of(&begin_err), None);
}

#[tokio::test]
async fn recorder_refusal_with_stops_differ_reason_keeps_recorder_failed_prose() {
    let stores = lua_prompt("store.write('a.md', '1')\nreturn store.read('a.md')");
    let err = harness_with(
        &stores,
        RunSetup::new(
            Arc::new(StopsDifferReasonRecorder),
            Arc::new(ScriptedBroker::replying()),
            Arc::new(PendingTimer::default()),
        ),
    )
    .run()
    .await
    .expect_err("append refusal is returned");

    assert_eq!(err.code, ErrorCode::RecorderFailed);
    assert_eq!(err.prose, ErrorCode::RecorderFailed.prose());
    assert_eq!(
        err.facts.get(&ErrorFact::Reason),
        Some(&serde_json::json!("stops_differ"))
    );
}

struct StopsDifferReasonRecorder;

impl harness_runner::recorder::RunRecorder for StopsDifferReasonRecorder {
    fn begin_run(
        &self,
        _meta: harness_runner::recorder::RunMeta,
    ) -> runvil_types::BoxFuture<'_, Result<RunId, Error>> {
        Box::pin(async { Ok(RunId::from_raw(1)) })
    }

    fn append(
        &self,
        _run: RunId,
        _record: harness_runner::recorder::Record,
    ) -> runvil_types::BoxFuture<'_, Result<(), Error>> {
        Box::pin(async {
            let mut error = Error::new(
                ErrorCode::RecorderFailed,
                "custom refusal",
                "custom recorder prose",
            );
            error
                .facts
                .insert(ErrorFact::Reason, serde_json::Value::from("stops_differ"));
            Err(error)
        })
    }

    fn end_run(
        &self,
        _run: RunId,
        _result: Result<String, Error>,
    ) -> runvil_types::BoxFuture<'_, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }
}
