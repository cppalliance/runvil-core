//! A stop under the real performer's default cap of 10: the stop drops
//! the calls waiting for a slot without starting them, and a waiting call
//! that survives stops starts once the stop frees a slot. A task's early
//! end spares no call that survives stops: canceling a task drops its
//! held call that survives stops while the run goes on. A cancel raised
//! while the loop notes a stop never starts a waiting call that survives
//! stops, and the calls the stop reached are answered before the rest.

use std::fmt::Write as _;
use std::io;
use std::num::NonZeroUsize;
use std::sync::{Arc, OnceLock};

use harness_runner::RunControl;
use harness_runner::recorder::{
    MemoryRecorder, Record, RecordKind, RunId, RunMeta, RunRecorder, StopAt, StopCheck,
    make_recorder_error,
};
use runvil_engine::model::{Completion, CompletionResult, ToolCall};
use runvil_engine::{BoxFuture, Error};
use serde_json::json;

use super::{
    FIRST_RUN, answers_to, answers_where, calls, launch, run_beside, settle, setup, until,
};
use crate::scripted::{
    Held, MODEL, ScriptedBroker, hold_host, keeping_hold_host, reply, surviving_hold_host,
};
use crate::support::assert_canceled;

/// The held tool's id.
const HOLD_TOOL: &str = "harness/hold";

/// The id of the held tool that survives stops, under the keep Pack's id.
const KEEP_TOOL: &str = "keep/hold";

/// A model loop under a `pcall` that offers each of `tools` and names
/// each one's Pack, reporting how the loop call ended.
fn loops_offering(tools: &[&str]) -> String {
    let mut packs = String::new();
    let mut offers = String::new();
    for tool in tools {
        let pack = tool.split('/').next().unwrap_or_default();
        writeln!(packs, "  - tests/{pack}").unwrap();
        writeln!(offers, "tools.offer('{tool}')").unwrap();
    }
    format!(
        "---\nname: loops\ndescription: d\nrunvil: 0\nuses:\n{packs}\
         ---\n\n\
         ## Only\n\n```lua\n{offers}messages:user('hold')\n\
         local ok, err = pcall(models.loop)\n\
         return tostring(ok) .. ':' .. err.kind\n```\n"
    )
}

/// A broker whose first round calls each of `wire_names` in order, as
/// `c1` onward, and whose every later round replies with text.
fn calls_once(wire_names: Vec<&'static str>) -> ScriptedBroker {
    ScriptedBroker::new(move |round, _messages| {
        let wire_names = wire_names.clone();
        Box::pin(async move {
            if round.id.get() > 0 {
                return reply("done");
            }
            let calls = wire_names
                .into_iter()
                .enumerate()
                .map(|(index, name)| {
                    ToolCall::from_parts(format!("c{}", index + 1), name, json!({}))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Completion::from_result(CompletionResult::ToolCalls(calls), MODEL).map(Box::new)
        })
    })
}

/// Main spawns Child, which makes a held call that survives stops; Main
/// then waits on a `wait` round, cancels Child, and waits on an `after`
/// round.
const CANCELS_A_HOLDER: &str = "---\nname: cancels\ndescription: d\nrunvil: 0\n\
    uses:\n  - tests/harness\n---\n\n\
    ## Main\n\n```lua\n\
    local t = tasks.spawn('../Child')\n\
    models.infer('wait')\n\
    tasks.cancel(t)\n\
    models.infer('after')\n\
    return 'canceled'\n```\n\n\
    ## Child\n\n```lua\nreturn tools.call('harness/hold')\n```\n";

/// A broker that answers the `wait` round once the held call has started,
/// and every other round once it has been torn down. It waits without
/// bound, so a call left in flight fails the test through `run_beside`'s
/// patience.
fn holds_back(held: &Arc<Held>) -> ScriptedBroker {
    let held = Arc::clone(held);
    ScriptedBroker::new(move |_round, messages| {
        let text = messages
            .last()
            .map(|message| message.content().to_owned())
            .unwrap_or_default();
        let held = Arc::clone(&held);
        Box::pin(async move {
            let reached = |held: &Held| {
                if text == "wait" {
                    held.started() > 0
                } else {
                    held.dropped() > 0
                }
            };
            while !reached(&held) {
                tokio::task::yield_now().await;
            }
            reply(format!("re: {text}"))
        })
    })
}

#[tokio::test]
async fn a_stop_drops_waiting_calls_without_starting_them() {
    let held = Arc::new(Held::default());
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = launch(
        hold_host(&held),
        &loops_offering(&[HOLD_TOOL]),
        setup(recorder.clone(), calls_once(vec!["harness_hold"; 11])),
    );
    let watched = Arc::clone(&held);

    let report = run_beside(harness, |control| async move {
        until("ten calls are in flight", || watched.started() >= 10).await;
        settle().await;
        assert_eq!(watched.started(), 10, "the eleventh call waits for a slot");
        control.stop_round();
    })
    .await
    .expect("the run is reported");

    assert_eq!(
        report.result,
        Ok("false:canceled".to_owned()),
        "the loop's pcall caught the dropped batch"
    );
    assert_eq!(held.started(), 10, "the waiting call never started");
    assert_eq!(held.dropped(), 10, "the stop tore down the ten in flight");
    let records = recorder.records(report.run_id);
    assert_eq!(
        answers_to(&records, "ToolCall"),
        vec![json!("Dropped"); 11],
        "the stop answered every call Dropped, the waiting one included"
    );
}

#[tokio::test]
async fn a_stop_over_a_call_waiting_for_a_slot_counts_it_and_a_run_given_the_note_drops_the_same_calls()
 {
    let held = Arc::new(Held::default());
    let first = Arc::new(MemoryRecorder::new());
    let harness = launch(
        hold_host(&held),
        &loops_offering(&[HOLD_TOOL]),
        setup(first.clone(), calls_once(vec!["harness_hold"; 2]))
            .max_tool_calls_in_flight(NonZeroUsize::new(1).unwrap()),
    );
    let watched = Arc::clone(&held);
    let ran = run_beside(harness, |control| async move {
        until("one call is in flight", || watched.started() >= 1).await;
        settle().await;
        control.stop_round();
    })
    .await
    .expect("the run is reported");
    let stops = first.stops(ran.run_id);

    let replayed = Arc::new(Held::default());
    let again = Arc::new(MemoryRecorder::new());
    let seed = first.meta(FIRST_RUN).expect("the run began").seed;
    let harness = launch(
        hold_host(&replayed),
        &loops_offering(&[HOLD_TOOL]),
        setup(again.clone(), calls_once(vec!["harness_hold"; 2]))
            .max_tool_calls_in_flight(NonZeroUsize::new(1).unwrap())
            .seed(seed)
            .stops(stops.clone()),
    );
    let rerun = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            stops
                .iter()
                .map(|stop| (stop.at, stop.reached))
                .collect::<Vec<_>>(),
            rerun.result,
            again.records(rerun.run_id),
            again.stops(rerun.run_id),
            replayed.started(),
        ),
        (
            Vec::from([(StopCheck::Waiting, 2)]),
            ran.result,
            first.records(ran.run_id),
            stops,
            0
        )
    );
}

#[tokio::test]
async fn a_stop_starts_a_waiting_call_that_survives_stops() {
    let held = Arc::new(Held::default());
    let kept = Arc::new(Held::default());
    let recorder = Arc::new(MemoryRecorder::new());
    let mut wire_names = vec!["harness_hold"; 10];
    wire_names.push("keep_hold");
    let harness = launch(
        keeping_hold_host(&held, &kept),
        &loops_offering(&[HOLD_TOOL, KEEP_TOOL]),
        setup(recorder.clone(), calls_once(wire_names)),
    );
    let (watched, survivor) = (Arc::clone(&held), Arc::clone(&kept));

    let report = run_beside(harness, |control| async move {
        until("ten holds are in flight", || watched.started() >= 10).await;
        settle().await;
        assert_eq!(
            survivor.started(),
            0,
            "the surviving call waits behind the ten holds"
        );
        control.stop_round();
        until("the stop frees a slot for the surviving call", || {
            survivor.started() == 1
        })
        .await;
        settle().await;
        assert_eq!(survivor.dropped(), 0, "the stop spared the surviving call");
        control.cancel();
    })
    .await
    .expect("the run is reported");

    assert_canceled(&report.result);
    assert_eq!(held.started(), 10);
    assert_eq!(held.dropped(), 10, "the stop tore down the ten holds");
    assert_eq!(kept.dropped(), 1, "the cancel tore down the surviving call");
    let records = recorder.records(report.run_id);
    assert_eq!(
        answers_where(&records, "ToolCall", calls(HOLD_TOOL)),
        vec![json!("Dropped"); 10]
    );
    assert_eq!(
        answers_where(&records, "ToolCall", calls(KEEP_TOOL)),
        vec![json!("Dropped")],
        "the one surviving call, started after the stop, was dropped by the cancel"
    );
}

#[tokio::test]
async fn canceling_a_task_drops_its_call_that_survives_stops() {
    let held = Arc::new(Held::default());
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = launch(
        surviving_hold_host(&held),
        CANCELS_A_HOLDER,
        setup(recorder.clone(), holds_back(&held)),
    );

    let report = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        report.result,
        Ok("canceled".to_owned()),
        "the run went on past the canceled task"
    );
    assert_eq!(held.dropped(), 1, "canceling the task tore its call down");
    let records = recorder.records(report.run_id);
    assert_eq!(
        answers_where(&records, "ToolCall", calls(HOLD_TOOL)),
        vec![json!("Dropped")],
        "the call that survives stops was answered Dropped"
    );
}

#[tokio::test]
async fn a_cancel_beside_a_stop_at_cap_never_starts_a_waiting_surviving_call() {
    let held = Arc::new(Held::default());
    let kept = Arc::new(Held::default());
    let records = Arc::new(MemoryRecorder::new());
    let (recorder, slot) = super::hooked_recorder(&records, |record, control| {
        if super::is_event(record, "inbox_message") {
            control.stop_round();
            control.cancel();
        }
    });
    let harness = launch(
        keeping_hold_host(&held, &kept),
        &loops_offering(&[HOLD_TOOL, KEEP_TOOL]),
        setup(recorder, calls_once(vec!["harness_hold", "keep_hold"]))
            .max_tool_calls_in_flight(NonZeroUsize::new(1).unwrap()),
    );
    slot.set(harness.control()).unwrap();
    let watched = Arc::clone(&held);

    let report = run_beside(harness, |control| async move {
        until("one hold is in flight", || watched.started() >= 1).await;
        settle().await;
        assert!(control.send("poke".to_owned()));
    })
    .await
    .expect("the run is reported");

    assert_canceled(&report.result);
    assert_eq!(
        kept.started(),
        0,
        "a cancel beside a stop must never start a waiting stop-surviving call"
    );
    let recs = records.records(report.run_id);
    assert_eq!(
        answers_where(&recs, "ToolCall", calls(KEEP_TOOL)),
        vec![json!("Dropped")]
    );
}

#[tokio::test]
async fn a_cancel_while_a_stop_is_noted_never_starts_a_waiting_surviving_call() {
    let held = Arc::new(Held::default());
    let kept = Arc::new(Held::default());
    let records = Arc::new(MemoryRecorder::new());
    let control = Arc::new(OnceLock::new());
    let recorder = Arc::new(CancelsAsItNotesAStop {
        records: Arc::clone(&records),
        control: Arc::clone(&control),
    });
    let harness = launch(
        keeping_hold_host(&held, &kept),
        &loops_offering(&[HOLD_TOOL, KEEP_TOOL]),
        setup(recorder, calls_once(vec!["harness_hold", "keep_hold"]))
            .max_tool_calls_in_flight(NonZeroUsize::new(1).unwrap()),
    );
    control.set(harness.control()).unwrap();
    let watched = Arc::clone(&held);

    let report = run_beside(harness, |control| async move {
        until("one hold is in flight", || watched.started() >= 1).await;
        settle().await;
        control.stop_round();
    })
    .await
    .expect("the run is reported");

    assert_canceled(&report.result);
    assert_eq!(kept.started(), 0);
}

#[tokio::test]
async fn a_cancel_while_a_stop_is_noted_answers_the_stops_drops_before_the_rest() {
    let held = Arc::new(Held::default());
    let kept = Arc::new(Held::default());
    let records = Arc::new(MemoryRecorder::new());
    let control = Arc::new(OnceLock::new());
    let recorder = Arc::new(CancelsAsItNotesAStop {
        records: Arc::clone(&records),
        control: Arc::clone(&control),
    });
    let harness = launch(
        keeping_hold_host(&held, &kept),
        &loops_offering(&[HOLD_TOOL, KEEP_TOOL]),
        setup(recorder, calls_once(vec!["keep_hold", "harness_hold"]))
            .max_tool_calls_in_flight(NonZeroUsize::new(1).unwrap()),
    );
    control.set(harness.control()).unwrap();
    let watched = Arc::clone(&kept);

    let report = run_beside(harness, |control| async move {
        until("the surviving call is in flight", || watched.started() >= 1).await;
        settle().await;
        control.stop_round();
    })
    .await
    .expect("the run is reported");
    let appended = records.records(report.run_id);
    let calls = appended
        .iter()
        .filter(|record| {
            record.kind == RecordKind::Effect && record.payload.get("ToolCall").is_some()
        })
        .map(|record| record.effect_id)
        .collect::<Vec<_>>();
    let [stop] = records.stops(report.run_id)[..] else {
        panic!("one stop is noted");
    };
    let after = usize::try_from(stop.after).unwrap();

    assert_eq!(
        (
            stop.reached,
            appended[after].effect_id,
            appended[after + 1].effect_id
        ),
        (1, calls[1], calls[0])
    );
}

#[tokio::test]
async fn a_stop_during_commit_events_on_withdrawn_survivor_never_starts_it() {
    let prompt = "---\nname: withdraw-survivor\ndescription: d\nrunvil: 0\n\
        uses:\n  - tests/harness\n  - tests/keep\n---\n\n\
        ## Main\n\n```lua\n\
        local a = tasks.spawn('../HoldA')\n\
        models.infer('wait_a')\n\
        local b = tasks.spawn('../KeepB')\n\
        models.infer('wait_b')\n\
        log('withdraw')\n\
        tasks.cancel(b)\n\
        models.infer('after')\n\
        tasks.cancel(a)\n\
        return 'done'\n```\n\n\
        ## HoldA\n\n```lua\nlocal _ok = pcall(tools.call, 'harness/hold')\nreturn 'a'\n```\n\n\
        ## KeepB\n\n```lua\nreturn tools.call('keep/hold')\n```\n";

    let held = Arc::new(Held::default());
    let kept = Arc::new(Held::default());
    let records = Arc::new(MemoryRecorder::new());
    let (recorder, slot) = super::hooked_recorder(&records, |record, control| {
        if super::is_event(record, "lua") {
            control.stop_round();
        }
    });
    let watched = Arc::clone(&held);
    let broker = ScriptedBroker::new(move |round, _messages| {
        let watched = Arc::clone(&watched);
        Box::pin(async move {
            if round.id.get() == 0 {
                until("HoldA is in flight", || watched.started() >= 1).await;
            } else if round.id.get() == 1 {
                settle().await;
            }
            reply("go")
        })
    });
    let harness = launch(
        keeping_hold_host(&held, &kept),
        prompt,
        setup(recorder, broker).max_tool_calls_in_flight(NonZeroUsize::new(1).unwrap()),
    );
    slot.set(harness.control()).unwrap();

    let report = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        kept.started(),
        0,
        "a stop on the step withdrawing a waiting surviving call must not launch it"
    );
    assert_eq!(report.result, Ok("done".to_owned()));
}

#[tokio::test]
async fn a_recorder_that_refuses_a_stop_note_ends_the_run_before_the_stop_drops_anything() {
    let held = Arc::new(Held::default());
    let records = Arc::new(MemoryRecorder::new());
    let recorder = Arc::new(RefusesStops {
        records: Arc::clone(&records),
    });
    let harness = launch(
        hold_host(&held),
        &loops_offering(&[HOLD_TOOL]),
        setup(recorder, calls_once(vec!["harness_hold"])),
    );
    let watched = Arc::clone(&held);

    let refused = run_beside(harness, |control| async move {
        until("the hold is in flight", || watched.started() >= 1).await;
        control.stop_round();
    })
    .await
    .map(drop)
    .map_err(|error| error.message);

    let dropped = records
        .records(FIRST_RUN)
        .iter()
        .filter(|record| record.kind == RecordKind::Answer && record.payload == json!("Dropped"))
        .count();
    assert_eq!(
        (refused, dropped, records.result(FIRST_RUN)),
        (
            Err(
                "the run could not be recorded: the run recorder failed: the note is refused"
                    .to_owned()
            ),
            0,
            None
        )
    );
}

struct CancelsAsItNotesAStop {
    records: Arc<MemoryRecorder>,
    control: Arc<OnceLock<RunControl>>,
}

impl RunRecorder for CancelsAsItNotesAStop {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        self.records.begin_run(meta)
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        self.records.append(run, record)
    }

    fn record_stop(&self, run: RunId, stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        if let Some(control) = self.control.get() {
            control.cancel();
        }
        self.records.record_stop(run, stop)
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.records.end_run(run, result)
    }
}

struct RefusesStops {
    records: Arc<MemoryRecorder>,
}

impl RunRecorder for RefusesStops {
    fn begin_run(&self, meta: RunMeta) -> BoxFuture<'_, Result<RunId, Error>> {
        self.records.begin_run(meta)
    }

    fn append(&self, run: RunId, record: Record) -> BoxFuture<'_, Result<(), Error>> {
        self.records.append(run, record)
    }

    fn record_stop(&self, _run: RunId, _stop: StopAt) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async { Err(make_recorder_error(io::Error::other("the note is refused"))) })
    }

    fn end_run(
        &self,
        run: RunId,
        result: Result<String, Error>,
    ) -> BoxFuture<'_, Result<(), Error>> {
        self.records.end_run(run, result)
    }
}
