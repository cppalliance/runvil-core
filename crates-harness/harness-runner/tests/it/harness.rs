//! The per-run Harness: `run` begins the run's record, resolves the run's
//! model through the setup's broker, prepares the parsed prompt, and
//! drives the run as one future.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use harness_runner::performers::InferenceBroker;
use harness_runner::recorder::{MemoryRecorder, RecordKind, RunId, RunRecorder};
use harness_runner::{Harness, Host, RunControl, RunReport, RunSetup};
use runvil_engine::{Error, ErrorCode};
use serde_json::{Value, json};

use crate::scripted::{Listing, MODEL, ScriptedBroker};
pub(crate) use crate::support::{
    HookedRecorder, PendingTimer, answers_to, answers_where, bare_host, hooked_end_recorder,
    hooked_recorder, inbox_waits, is_event, is_store_write, lua_prompt, main_waits, parsed,
    prompt_using, settle, until,
};

#[path = "harness-errors.rs"]
mod errors;
#[path = "harness-execute.rs"]
mod execute;
#[path = "harness-files.rs"]
mod files;
#[path = "harness-files-order.rs"]
mod files_order;
#[path = "harness-files-shared.rs"]
mod files_shared;
#[path = "harness-files-turns.rs"]
mod files_turns;
#[path = "harness-inbox.rs"]
mod inbox;
#[path = "harness-stop.rs"]
mod stop;
#[path = "harness-stop-cap.rs"]
mod stop_cap;
#[path = "harness-stop-replay.rs"]
mod stop_replay;
#[path = "harness-stop-timing.rs"]
mod stop_timing;

const PATIENCE: Duration = Duration::from_secs(10);

pub(crate) fn setup(
    recorder: Arc<dyn RunRecorder>,
    broker: impl InferenceBroker + 'static,
) -> RunSetup {
    RunSetup::new(
        recorder,
        Arc::new(broker),
        Arc::new(PendingTimer::default()),
    )
    .selected_model(runvil_engine::model::ModelId::new("test", MODEL).expect("valid model id"))
}

pub(crate) fn launch(host: Arc<Host>, source: &str, setup: RunSetup) -> Harness {
    Harness::new(host, parsed(source), setup)
}

fn plain_harness(recorder: &Arc<MemoryRecorder>, broker: ScriptedBroker, source: &str) -> Harness {
    launch(bare_host(), source, setup(recorder.clone(), broker))
}

pub(crate) async fn run_beside<F>(
    harness: Harness,
    steer: impl FnOnce(RunControl) -> F,
) -> Result<RunReport, Error>
where
    F: Future<Output = ()>,
{
    let control = harness.control();
    let (result, ()) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(harness.run(), steer(control))
    })
    .await
    .expect("the run ends in time");
    result
}

fn calls(tool: &'static str) -> impl Fn(&Value) -> bool {
    move |body| body["tool"] == tool
}

const FIRST_RUN: RunId = RunId::from_raw(1);

#[tokio::test]
async fn store_round_trip_and_record_ordering_invariants_hold() {
    let recorder = Arc::new(MemoryRecorder::new());
    let files_prompt = lua_prompt(
        "store.write('paper.md', '# Paper')\n\
         store.write('report.md', 'seen: ' .. store.read('paper.md'))\n\
         return store.read('report.md')",
    );
    let report = plain_harness(&recorder, ScriptedBroker::replying(), &files_prompt)
        .run()
        .await
        .expect("the run is reported");

    assert_eq!(report.result, Ok("seen: # Paper".to_owned()));
    let run_id = report.run_id;
    assert_eq!(recorder.result(run_id), Some(report.result.clone()));

    let records = recorder.records(run_id);
    let first = records.first().expect("the run recorded its events");
    assert_eq!(
        (first.kind, first.payload["kind"].as_str()),
        (RecordKind::Event, Some("run_started"))
    );
    assert_eq!((first.task_id.as_str(), first.task_seq), ("0", 0));

    let kinds: Vec<RecordKind> = records.iter().map(|record| record.kind).collect();
    assert_eq!(kinds.last(), Some(&RecordKind::Event));
    let mut effects = 0;
    for (position, effect) in records.iter().enumerate() {
        if effect.kind == RecordKind::Effect {
            effects += 1;
            assert!(effect.payload.get("Vfs").is_some(), "{effect:?}");
            let answer = &records[position + 1];
            assert_eq!(answer.kind, RecordKind::Answer);
            assert_eq!(answer.effect_id, effect.effect_id);
        }
    }
    assert_eq!(effects, 4);
}

fn broker_listing_two() -> ScriptedBroker {
    ScriptedBroker::replying().listing(Listing::ListsAfter("first"))
}

#[tokio::test]
async fn model_selection_and_role_lookup_rules_hold() {
    let reads_selection = lua_prompt("return models.get('default').model_id");
    let recorder = Arc::new(MemoryRecorder::new());
    let report = plain_harness(&recorder, broker_listing_two(), &reads_selection)
        .run()
        .await
        .expect("the run is reported");
    assert_eq!(report.result, Ok(MODEL.to_owned()));

    let unselected_setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(broker_listing_two()),
        Arc::new(PendingTimer::default()),
    );
    let unselected = launch(bare_host(), &reads_selection, unselected_setup)
        .run()
        .await
        .expect("the run is reported");
    assert_eq!(unselected.result, Ok("first".to_owned()));

    let raw_id_prompt = lua_prompt(
        "local ok, err = pcall(models.get, 'vendor/raw-model')\n\
         return tostring(ok) .. ':' .. tostring(err)",
    );
    let raw_report = plain_harness(&recorder, ScriptedBroker::replying(), &raw_id_prompt)
        .run()
        .await
        .expect("the run is reported");
    let text = raw_report.result.expect("the run completes");
    assert!(
        text.starts_with("false:")
            && text.contains("models.get label \"vendor/raw-model\" is not a model role"),
        "{text}"
    );
}

#[tokio::test]
async fn a_run_that_fails_after_it_starts_is_a_recorded_failed_run_not_an_error() {
    let recorder = Arc::new(MemoryRecorder::new());
    let raises = lua_prompt("store.write('a.md', '1')\nerror('the section gives up')");
    let report = plain_harness(&recorder, ScriptedBroker::replying(), &raises)
        .run()
        .await
        .expect("a run's own failure is its result, not an error");

    let error = report.result.as_ref().expect_err("the section raised");
    assert_eq!(error.code, ErrorCode::LuaRuntime);
    assert!(error.located_message().contains("the section gives up"));
    let run_id = report.run_id;
    assert_eq!(recorder.result(run_id), Some(report.result.clone()));
    assert_eq!(
        answers_to(&recorder.records(run_id), "Vfs"),
        [json!({ "Vfs": { "Ok": "Unit" } })]
    );
}

#[tokio::test]
async fn two_runs_in_flight_at_once_share_the_prompt_one_parse_returned() {
    let finds = Arc::new(AtomicUsize::new(0));
    let found = Arc::clone(&finds);
    let returns_msg = lua_prompt("return 'got ' .. tasks.receive()");
    let finder = move |_: &str| -> Result<String, Error> {
        found.fetch_add(1, Ordering::SeqCst);
        Ok(returns_msg.clone())
    };
    let host = Host::builder(Arc::new(finder)).build();
    let prompt = host.parse("message.md").expect("the prompt parses");

    let over = |recorder: &Arc<MemoryRecorder>| {
        Harness::new(
            Arc::clone(&host),
            Arc::clone(&prompt),
            setup(recorder.clone(), ScriptedBroker::replying()),
        )
    };
    let (seen_first, seen_second) = (
        Arc::new(MemoryRecorder::new()),
        Arc::new(MemoryRecorder::new()),
    );
    let (first, second) = (over(&seen_first), over(&seen_second));
    let (to_first, to_second) = (first.control(), second.control());

    let steer = async {
        until("both runs wait on their inboxes", || {
            main_waits(&seen_first.records(FIRST_RUN)) == 1
                && main_waits(&seen_second.records(FIRST_RUN)) == 1
        })
        .await;
        assert!(to_first.send("one".to_owned()));
        assert!(to_second.send("two".to_owned()));
    };
    let (first, second, ()) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(first.run(), second.run(), steer)
    })
    .await
    .expect("both runs end in time");

    assert_eq!(first.expect("reported").result, Ok("got one".to_owned()));
    assert_eq!(second.expect("reported").result, Ok("got two".to_owned()));
    assert_eq!(finds.load(Ordering::SeqCst), 1);
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future + Unpin>(mut future: F) -> F::Output {
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = Pin::new(&mut future).poll(&mut cx) {
            return output;
        }
        thread::park();
    }
}

fn assert_send<T: Send>(_: &T) {}

#[test]
fn one_run_completes_on_the_tests_own_thread_under_a_thread_parking_block_on() {
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = ScriptedBroker::replying();
    let rounds = broker.rounds();
    let prompt = lua_prompt(
        "store.write('note.md', 'kept')\nreturn models.infer('asked') .. '|' .. store.read('note.md')",
    );
    let run = plain_harness(&recorder, broker, &prompt).run();
    assert_send(&run);

    let report = block_on(Box::pin(run)).expect("the run is reported with no runtime");
    assert_eq!(report.result, Ok("re: asked|kept".to_owned()));
    assert_eq!(rounds.lock().unwrap().len(), 1);
}
