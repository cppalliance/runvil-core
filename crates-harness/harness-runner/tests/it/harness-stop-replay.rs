use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::FutureExt as _;
use harness_runner::recorder::{
    MemoryRecorder, Record, RecordKind, RunId, RunMeta, RunRecorder, StopAt, StopCheck,
};
use harness_runner::{Host, RunControl};
use runvil_context::InferenceResponse;
use runvil_plugin_sdk::{self as sdk, Pack, ToolInfo, ToolOutput};
use runvil_types::{BoxFuture, Error, ErrorCode, ErrorFact, ToolCall};
use serde_json::json;
use tokio::sync::Notify;

use super::{
    FIRST_RUN, HookedRecorder, bare_host, hooked_recorder, is_store_write, launch, run_beside,
    setup, until,
};
use crate::scripted::{
    Held, HeldTimer, Listing, MODEL, ScriptedBroker, held_broker, hold_host, reply,
};
use crate::support::assert_canceled;

#[tokio::test]
async fn a_stop_seen_between_steps_is_noted_there_and_a_run_given_it_drops_the_same_round() {
    let memory = Arc::new(MemoryRecorder::new());
    let (hooked, slot) = hooked_recorder(&memory, |record, control| {
        if is_store_write(record) {
            control.stop_round();
        }
    });
    let harness = launch(
        bare_host(),
        WRITES_BESIDE_A_ROUND,
        setup(hooked, held_broker(&Arc::default())),
    );
    slot.set(harness.control()).unwrap();
    let first = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);
    assert_eq!(
        stops,
        [StopAt {
            after: first_dropped(&recorded).expect("the stop dropped the round"),
            check: 1,
            at: StopCheck::BeforeStep,
            reached: 1,
        }]
    );

    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let harness = launch(
        bare_host(),
        WRITES_BESIDE_A_ROUND,
        setup(again.clone(), held_broker(&Arc::default()))
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");
    let after = stops[0].after;
    let miscounted = StopAt {
        reached: 7,
        ..stops[0]
    };
    let harness = launch(
        bare_host(),
        WRITES_BESIDE_A_ROUND,
        setup(
            Arc::new(MemoryRecorder::new()),
            held_broker(&Arc::default()),
        )
        .seed(seed)
        .controls(crate::support::stop_controls(Vec::from([miscounted]))),
    );
    let refused = run_beside(harness, |_control| async {})
        .await
        .map(drop)
        .map_err(|error| error.message);

    assert_eq!(
        (
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id),
            refused
        ),
        (
            first.result,
            recorded,
            stops,
            Err(format!(
                "the run could not be recorded: the run differs from the stop it was given at check 1 before_step after record {after}, which reached 7 effects: the stop reached 1 effect"
            ))
        )
    );
}

#[tokio::test]
async fn a_stop_the_host_raises_right_before_a_notes_check_is_one_stop_with_the_note() {
    let memory = Arc::new(MemoryRecorder::new());
    let (hooked, slot) = hooked_recorder(&memory, |record, control| {
        if is_store_write(record) {
            control.stop_round();
        }
    });
    let harness = launch(
        bare_host(),
        WRITES_BESIDE_A_ROUND,
        setup(hooked, held_broker(&Arc::default())),
    );
    slot.set(harness.control()).unwrap();
    let first = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);

    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let after = stops[0].after;
    let appended = AtomicU64::new(0);
    let (hooked, slot) = hooked_recorder(&again, move |_record, control| {
        if appended.fetch_add(1, Ordering::SeqCst) + 1 == after {
            control.stop_round();
        }
    });
    let harness = launch(
        bare_host(),
        WRITES_BESIDE_A_ROUND,
        setup(hooked, held_broker(&Arc::default()))
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    slot.set(harness.control()).unwrap();
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (first.result, recorded, stops)
    );
}

#[tokio::test]
async fn a_stop_raised_before_the_run_starts_is_noted_at_its_first_check_and_replays() {
    let memory = Arc::new(MemoryRecorder::new());
    let harness = launch(
        bare_host(),
        WRITES_BESIDE_A_ROUND,
        setup(memory.clone(), ScriptedBroker::replying()),
    );
    harness.control().stop_round();
    let first = harness.run().await.expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);

    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let harness = launch(
        bare_host(),
        WRITES_BESIDE_A_ROUND,
        setup(again.clone(), ScriptedBroker::replying())
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    let second = harness.run().await.expect("the run is reported");
    assert_eq!(
        (
            stops.clone(),
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (
            Vec::from([StopAt {
                after: 0,
                check: 1,
                at: StopCheck::BeforeStep,
                reached: 0,
            }]),
            first.result,
            recorded,
            stops
        )
    );
}

#[tokio::test]
async fn a_stop_raised_while_the_loop_waits_is_noted_as_one_and_a_run_given_it_repeats_the_drops() {
    let held = || {
        let chat = Arc::new(Held::default());
        let tool = Arc::new(Held::default());
        let timer = Arc::new(Held::default());
        (chat, tool, timer)
    };
    let (chat, tool, timer) = held();
    let memory = Arc::new(MemoryRecorder::new());
    let harness = launch(hold_host(&tool), WAITS_ON_THREE, {
        let mut setup = setup(memory.clone(), held_broker(&chat));
        setup.timer = Arc::new(HeldTimer(Arc::clone(&timer)));
        setup
    });
    let in_flight = [chat, tool, timer];
    let first = run_beside(harness, |control| async move {
        until("a round, a tool call, and a timer are in flight", || {
            in_flight.iter().all(|held| held.started() == 1)
        })
        .await;
        control.stop_round();
    })
    .await
    .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);
    assert_eq!(
        stops
            .iter()
            .map(|stop| (stop.after, stop.at, stop.reached))
            .collect::<Vec<_>>(),
        [(
            first_dropped(&recorded).expect("the stop dropped the three"),
            StopCheck::Waiting,
            3
        )]
    );

    let (chat, tool, timer) = held();
    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let harness = launch(hold_host(&tool), WAITS_ON_THREE, {
        let mut setup = setup(again.clone(), held_broker(&chat))
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone()));
        setup.timer = Arc::new(HeldTimer(Arc::clone(&timer)));
        setup
    });
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (first.result, recorded, stops)
    );
}

#[tokio::test]
async fn a_wait_that_takes_no_file_request_keeps_the_check_its_stop_is_noted_at() {
    let asked = Arc::new(AtomicBool::new(false));
    let memory = Arc::new(MemoryRecorder::new());
    let harness = launch(
        asks_host(Asking::Once, &asked),
        ASKS_ONCE,
        setup(memory.clone(), calls_ask_once()),
    );
    let first = run_beside(harness, |control| async move {
        until("the call asked and dropped its request", || {
            asked.load(Ordering::SeqCst)
        })
        .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        control.stop_round();
    })
    .await
    .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);

    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let harness = launch(
        asks_host(Asking::Never, &Arc::default()),
        ASKS_ONCE,
        setup(again.clone(), calls_ask_once())
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (first.result, recorded, stops)
    );
}

struct CapturesControls {
    inner: MemoryRecorder,
    controls: std::sync::Mutex<Vec<(ControlPoint, Control)>>,
}

impl RunRecorder for CapturesControls {
    fn begin_run(&self, meta: RunMeta) -> Result<RunId, Error> {
        self.inner.begin_run(meta)
    }

    fn append(&self, run: RunId, record: &Record) -> Result<(), Error> {
        self.inner.append(run, record)
    }

    fn record_control(
        &self,
        run: RunId,
        point: ControlPoint,
        control: &Control,
    ) -> Result<(), Error> {
        self.controls.lock().unwrap().push((point, control.clone()));
        self.inner.record_control(run, point, control)
    }

    fn end_run(&self, run: RunId, result: Result<String, Error>) -> Result<(), Error> {
        self.inner.end_run(run, result)
    }
}

#[tokio::test]
async fn a_canceled_send_at_the_exact_replay_end_precedes_live_input() {
    use harness_runner::recorder::{CancelWake, Recording};
    use harness_runner::{Replay, RunHistory, RunSetup};
    use runvil_engine::{Prompt, ids::Provenance, vfs::VfsOp};
    use runvil_types::{ModelCatalog, ModelSelection, Timestamp};

    struct InboxHistory {
        end: u64,
        unread: OnceLock<Vec<String>>,
    }

    impl RunHistory for InboxHistory {
        fn start(
            &self,
            _: RunControl,
            _: &Prompt,
            _: &mut RunSetup,
        ) -> Result<Option<Timestamp>, Error> {
            Ok(None)
        }

        fn recorded_inputs(
            &self,
        ) -> Result<Option<(serde_json::Value, ModelCatalog, ModelSelection)>, Error> {
            Ok(Some((
                json!({}),
                ModelCatalog::empty(),
                ModelSelection::default(),
            )))
        }

        fn prepared(
            &self,
            _: RunId,
            _: serde_json::Value,
            _: &ModelCatalog,
            _: &ModelSelection,
        ) -> Result<(), Error> {
            Ok(())
        }

        fn replayed_prefix_len(&self) -> u64 {
            self.end
        }

        fn replay(&self, _: &Provenance) -> Result<(Replay, Vec<(usize, VfsOp)>), Error> {
            panic!("the run waits only for input")
        }

        fn unread(&self, texts: &[String]) {
            self.unread.set(texts.to_vec()).unwrap();
        }
    }

    let capture = || {
        Arc::new(CapturesControls {
            inner: MemoryRecorder::new(),
            controls: std::sync::Mutex::default(),
        })
    };
    let first = capture();
    let harness = launch(
        bare_host(),
        RECEIVES,
        setup(first.clone(), ScriptedBroker::replying()),
    );
    let watched = &first.inner;
    let original = run_beside(harness, |control| async move {
        until("the main chain waits for input", || {
            super::main_waits(&watched.records(FIRST_RUN)) == 1
        })
        .await;
        control.cancel();
    })
    .await
    .expect("the input wait is recorded");
    assert_canceled(&original.result);
    let records = first.inner.records(original.run_id);
    let [(point, Control::Cancel)] = first.controls.lock().unwrap()[..] else {
        panic!("expected one cancellation at the input wait");
    };
    assert_eq!(point.at, StopCheck::Waiting);
    assert_eq!(
        records[usize::try_from(point.after).unwrap() - 1].payload["kind"],
        "inbox_waiting"
    );

    let history = Arc::new(InboxHistory {
        end: point.after,
        unread: OnceLock::new(),
    });
    let wake = CancelWake::Send {
        released_after: history.end,
        check: point.check,
        texts: ["one", "two", "one"].map(String::from).into(),
    };
    let again = capture();
    let restored = RunSetup::restored(
        Recording::paired(again.clone(), history.clone()),
        Ok(Arc::new(ScriptedBroker::replying())),
        Arc::new(super::PendingTimer::default()),
    )
    .selected_model(runvil_types::ModelId::new("test", MODEL).unwrap())
    .seed(first.inner.meta(original.run_id).unwrap().seed)
    .controls(vec![(point, Control::CancelWithWake(wake.clone()))]);
    let harness = launch(bare_host(), RECEIVES, restored);
    assert!(harness.control().send("fresh".to_owned()));
    let replayed = run_beside(harness, |_| async {})
        .await
        .expect("the terminal wake replays");
    assert_canceled(&replayed.result);
    assert_eq!(again.inner.records(replayed.run_id), records);
    let controls = again.controls.lock().unwrap();
    assert!(
        matches!(controls.as_slice(), [(at, Control::CancelWithWake(saved))] if *at == point && *saved == wake)
    );
    assert_eq!(replayed.unread, ["one", "two", "one", "fresh"]);
    assert_eq!(history.unread.get(), Some(&replayed.unread));
}

#[tokio::test]
async fn a_denied_file_write_keeps_the_check_its_stop_and_cancel_are_noted_at() {
    let asked = Arc::new(AtomicBool::new(false));
    let memory = Arc::new(MemoryRecorder::new());
    let harness = launch(
        asks_host(Asking::DeniedWrites(40), &asked),
        ASKS_ONCE,
        setup(memory.clone(), calls_ask_once()),
    );
    let first = run_beside(harness, |control| async move {
        until("the call observed its denied writes", || {
            asked.load(Ordering::SeqCst)
        })
        .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        control.stop_round();
    })
    .await
    .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);
    assert_eq!(
        stops,
        [StopAt {
            after: first_dropped(&recorded).expect("the stop dropped the call"),
            check: 1,
            at: StopCheck::Waiting,
            reached: 1,
        }]
    );

    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let harness = launch(
        asks_host(Asking::Never, &Arc::default()),
        ASKS_ONCE,
        setup(again.clone(), calls_ask_once())
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run replays the stop");
    assert_eq!(
        (
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (first.result, recorded, stops)
    );

    let asked = Arc::new(AtomicBool::new(false));
    let canceled = Arc::new(CapturesControls {
        inner: MemoryRecorder::new(),
        controls: std::sync::Mutex::new(Vec::new()),
    });
    let harness = launch(
        asks_host(Asking::DeniedWrites(3), &asked),
        ASKS_ONCE,
        setup(canceled.clone(), calls_ask_once()),
    );
    let first_canceled = run_beside(harness, |control| async move {
        until("the call observed its denied writes", || {
            asked.load(Ordering::SeqCst)
        })
        .await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        control.cancel();
    })
    .await
    .expect("the canceled run is reported");
    assert_canceled(&first_canceled.result);
    let saved_controls = canceled.controls.lock().unwrap().clone();
    assert!(
        matches!(
            saved_controls.as_slice(),
            [(
                ControlPoint {
                    check: 1,
                    at: StopCheck::Waiting,
                    ..
                },
                Control::Cancel
            )]
        ),
        "unexpected controls: {saved_controls:?}"
    );
    let replay_canceled = Arc::new(MemoryRecorder::new());
    let seed = canceled.inner.meta(FIRST_RUN).expect("the run began").seed;
    let harness = launch(
        asks_host(Asking::Never, &Arc::default()),
        ASKS_ONCE,
        setup(replay_canceled.clone(), calls_ask_once())
            .seed(seed)
            .controls(saved_controls),
    );
    let replayed = harness.run().await.expect("the canceled run replays");
    assert_canceled(&replayed.result);
    assert_eq!(
        replay_canceled.records(replayed.run_id),
        canceled.inner.records(first_canceled.run_id)
    );
}

#[tokio::test]
async fn a_stop_raised_as_a_call_asks_for_a_file_is_noted_at_the_wait_and_the_request_never_goes_out()
 {
    let control = Arc::new(OnceLock::new());
    let memory = Arc::new(MemoryRecorder::new());
    let harness = launch(
        asks_host(Asking::AfterAStop(Arc::clone(&control)), &Arc::default()),
        ASKS_ONCE,
        setup(memory.clone(), calls_ask_once()),
    );
    control.set(harness.control()).unwrap();
    let first = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);

    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let harness = launch(
        asks_host(
            Asking::AfterAStop(Arc::new(OnceLock::new())),
            &Arc::default(),
        ),
        ASKS_ONCE,
        setup(again.clone(), calls_ask_once())
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            stops.clone(),
            recorded
                .iter()
                .filter(|record| record.kind == RecordKind::Effect
                    && record.payload.get("Vfs").is_some())
                .count()
        ),
        (
            Vec::from([StopAt {
                after: first_dropped(&recorded).expect("the stop dropped the call"),
                check: 1,
                at: StopCheck::Waiting,
                reached: 1,
            }]),
            0
        )
    );
    assert_eq!(
        (
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (first.result, recorded, stops),
        "a run given the note drops the same call at the same wait before the request goes out"
    );
}

#[tokio::test]
async fn a_stop_beside_a_call_that_survives_it_is_noted_and_a_run_given_it_spares_the_same_call() {
    let asked = Arc::new(AtomicBool::new(false));
    let chat = Arc::new(Held::default());
    let memory = Arc::new(MemoryRecorder::new());
    let (host, hooked, slot) = survivor_beside_a_round(&memory, &asked);
    let harness = launch(
        host,
        KEEPS_BESIDE_A_ROUND,
        setup(hooked, held_broker(&chat)),
    );
    slot.set(harness.control()).unwrap();
    let first = run_beside(harness, |control| async move {
        until("the round and the surviving call are in flight", || {
            chat.started() == 1 && asked.load(Ordering::SeqCst)
        })
        .await;
        control.stop_round();
    })
    .await
    .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);
    assert_eq!(
        stops
            .iter()
            .map(|stop| (stop.at, stop.reached))
            .collect::<Vec<_>>(),
        [(StopCheck::Waiting, 1)]
    );

    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let (host, hooked, slot) = survivor_beside_a_round(&again, &Arc::default());
    let harness = launch(
        host,
        KEEPS_BESIDE_A_ROUND,
        setup(hooked, held_broker(&Arc::default()))
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    slot.set(harness.control()).unwrap();
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (first.result, recorded, stops)
    );
}

#[tokio::test]
async fn a_stop_a_surviving_call_raises_as_it_asks_for_a_file_keeps_its_request_for_a_later_wait() {
    let control = Arc::new(OnceLock::new());
    let memory = Arc::new(MemoryRecorder::new());
    let harness = launch(
        asks_host(Asking::SurvivesAStop(Arc::clone(&control)), &Arc::default()),
        KEEPS_BESIDE_A_ROUND,
        setup(memory.clone(), held_broker(&Arc::default())),
    );
    control.set(harness.control()).unwrap();
    let first = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);
    let stop_after = usize::try_from(stops[0].after).unwrap();
    let vfs_effects = recorded
        .iter()
        .enumerate()
        .filter(|(_, record)| {
            record.kind == RecordKind::Effect && record.payload.get("Vfs").is_some()
        })
        .map(|(at, record)| {
            (
                at > stop_after,
                record.effect_id,
                record.payload["Vfs"]["op"].clone(),
            )
        })
        .collect::<Vec<_>>();
    let vfs_id = vfs_effects.first().and_then(|(_, id, _)| *id);
    let vfs_answers = recorded
        .iter()
        .filter(|record| {
            record.kind == RecordKind::Answer && record.payload.get("VfsReceipt").is_some()
        })
        .map(|record| (record.effect_id, record.payload.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        (
            first.result.clone(),
            stops
                .iter()
                .map(|stop| (stop.at, stop.reached))
                .collect::<Vec<_>>(),
            vfs_id.is_some(),
            vfs_effects,
            vfs_answers
        ),
        (
            Ok("chat:false:canceled|tool:true".to_owned()),
            Vec::from([(StopCheck::Waiting, 1)]),
            true,
            Vec::from([(true, vfs_id, json!({ "Stat": { "path": "/note.md" } }))]),
            Vec::from([(
                vfs_id,
                json!({ "VfsReceipt": { "Err": { "kind": "not_found", "message": "not found: /note.md" } } })
            )])
        )
    );

    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let harness = launch(
        asks_host(Asking::SurvivesAStop(Arc::default()), &Arc::default()),
        KEEPS_BESIDE_A_ROUND,
        setup(again.clone(), held_broker(&Arc::default()))
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (first.result, recorded, stops)
    );
}

#[tokio::test]
async fn a_run_that_misses_or_never_reaches_a_stop_it_was_given_is_refused_where_it_was() {
    let missed = Arc::new(MemoryRecorder::new());
    let note = StopAt {
        after: 0,
        check: 1,
        at: StopCheck::Waiting,
        reached: 0,
    };
    let harness = launch(
        bare_host(),
        WRITES_BESIDE_A_ROUND,
        setup(missed.clone(), held_broker(&Arc::default()))
            .controls(crate::support::stop_controls(Vec::from([note]))),
    );
    let missing = tokio::time::timeout(Duration::from_secs(10), harness.run())
        .await
        .map(|report| report.map(drop).map_err(|error| error.message));
    let unreached = Arc::new(MemoryRecorder::new());
    let far = StopAt {
        after: 10_000,
        check: 1,
        at: StopCheck::BeforeStep,
        reached: 0,
    };
    let harness = launch(
        bare_host(),
        ENDS,
        setup(unreached.clone(), held_broker(&Arc::default()))
            .controls(crate::support::stop_controls(Vec::from([far]))),
    );
    let ending = tokio::time::timeout(Duration::from_secs(10), harness.run())
        .await
        .map(|report| report.map(drop).map_err(|error| error.message));
    let passed = Arc::new(MemoryRecorder::new());
    let later = StopAt {
        after: 0,
        check: 5,
        at: StopCheck::BeforeStep,
        reached: 0,
    };
    let harness = launch(
        bare_host(),
        WRITES_BESIDE_A_ROUND,
        setup(passed.clone(), held_broker(&Arc::default()))
            .controls(crate::support::stop_controls(Vec::from([later]))),
    );
    let passing = tokio::time::timeout(Duration::from_secs(10), harness.run())
        .await
        .map(|report| report.map(drop).map_err(|error| error.message));
    let checked = passed.records(FIRST_RUN).len();

    for recorder in [&missed, &unreached, &passed] {
        let failure = recorder.result(FIRST_RUN).unwrap().unwrap_err();
        assert_eq!(failure.code, ErrorCode::RecorderFailed);
        assert_eq!(failure.facts[&ErrorFact::Reason], "stops_differ");
    }
    assert_eq!(
        (
            missing,
            missed.records(FIRST_RUN),
            ending,
            passing
        ),
        (
            Ok(Err("the run could not be recorded: the run differs from the stop it was given at check 1 waiting after record 0, which reached 0 effects: the loop was at check 1 before_step after record 0".to_owned())),
            Vec::new(),
            Ok(Err("the run could not be recorded: the run differs from the stop it was given at check 1 before_step after record 10000, which reached 0 effects: the run ended".to_owned())),
            Ok(Err(format!("the run could not be recorded: the run differs from the stop it was given at check 5 before_step after record 0, which reached 0 effects: the loop was at check 1 after_step after record {checked}")))
        )
    );
}

#[tokio::test]
async fn a_resumed_run_that_waits_at_a_notes_record_or_fails_its_model_lookup_is_refused() {
    let first = Arc::new(MemoryRecorder::new());
    let harness = launch(
        bare_host(),
        RECEIVES,
        setup(first.clone(), held_broker(&Arc::default())),
    );
    let watched = first.clone();
    let report = run_beside(harness, |control| async move {
        until("the run waits for input", || {
            watched
                .records(FIRST_RUN)
                .iter()
                .any(|record| record.payload["kind"] == "inbox_waiting")
        })
        .await;
        control.cancel();
    })
    .await
    .expect("first run records its cancel cleanly");
    assert!(report.result.is_err());
    let waits_after = first
        .records(FIRST_RUN)
        .iter()
        .position(|record| record.payload["kind"] == "inbox_waiting")
        .map(|at| u64::try_from(at + 1).unwrap())
        .expect("the run waited for input");
    let later = StopAt {
        after: waits_after,
        check: 5,
        at: StopCheck::Waiting,
        reached: 0,
    };
    let harness = launch(
        bare_host(),
        RECEIVES,
        setup(
            Arc::new(MemoryRecorder::new()),
            held_broker(&Arc::default()),
        )
        .controls(crate::support::stop_controls(Vec::from([later]))),
    );
    let waiting = tokio::time::timeout(Duration::from_secs(10), harness.run())
        .await
        .map(|report| {
            report
                .map(drop)
                .map_err(|error| (error.message, error.facts.get(&ErrorFact::Reason).cloned()))
        });
    let failed = Arc::new(MemoryRecorder::new());
    let harness = launch(
        bare_host(),
        RECEIVES,
        setup(
            failed.clone(),
            ScriptedBroker::replying().listing(Listing::PanicsSync),
        )
        .controls(crate::support::stop_controls(Vec::from([later]))),
    );
    let lookup = tokio::time::timeout(Duration::from_secs(10), harness.run())
        .await
        .map(|report| report.map(drop).map_err(|error| error.message));
    assert_eq!(
        (
            waiting,
            lookup,
            failed.result(FIRST_RUN).unwrap().unwrap_err().code
        ),
        (
            Ok(Err((
                format!(
                    "the run could not be recorded: the run differs from the stop it was given at check 5 waiting after record {waits_after}, which reached 0 effects: the loop was at check 2 waiting after record {waits_after}"
                ),
                Some(json!("stops_differ"))
            ))),
            Ok(Err(format!(
                "the run could not be recorded: the run differs from the stop it was given at check 5 waiting after record {waits_after}, which reached 0 effects: the run ended: the inference broker panicked while providing its catalog"
            ))),
            ErrorCode::RecorderFailed
        )
    );
}

#[tokio::test]
async fn a_resumed_run_that_a_stop_ends_canceled_with_a_note_left_is_refused() {
    let first = Arc::new(MemoryRecorder::new());
    let held = Arc::new(Held::default());
    let harness = launch(
        bare_host(),
        INFERS,
        setup(first.clone(), held_broker(&held)),
    );
    let watched = Arc::clone(&held);
    let ran = run_beside(harness, |control| async move {
        until("the round is held", || watched.started() >= 1).await;
        control.stop_round();
    })
    .await
    .expect("the run is reported");
    let mut stops = first.stops(ran.run_id);
    stops.push(StopAt {
        after: 10_000,
        check: 1,
        at: StopCheck::BeforeStep,
        reached: 0,
    });
    let seed = first.meta(FIRST_RUN).expect("the run began").seed;
    let harness = launch(
        bare_host(),
        INFERS,
        setup(
            Arc::new(MemoryRecorder::new()),
            held_broker(&Arc::default()),
        )
        .seed(seed)
        .controls(crate::support::stop_controls(stops)),
    );
    let refused = run_beside(harness, |_control| async {})
        .await
        .map(drop)
        .map_err(|error| {
            (
                error.code,
                error.facts.get(&ErrorFact::Reason).cloned(),
                error.prose,
            )
        });

    assert_canceled(&ran.result);
    assert_eq!(
        refused,
        Err((
            ErrorCode::RecorderFailed,
            Some(json!("stops_differ")),
            "The resumed run took another path than its first run, so it stopped. Resume it with the setup it first ran with, or abandon it.".to_owned()
        ))
    );
}

#[tokio::test]
async fn a_wait_acts_on_its_note_before_a_message_already_queued_at_that_record() {
    let memory = Arc::new(MemoryRecorder::new());
    let harness = launch(
        bare_host(),
        RECEIVES,
        setup(memory.clone(), held_broker(&Arc::default())),
    );
    let watched = memory.clone();
    let first = run_beside(harness, |control| async move {
        until("the run waits for input", || {
            watched
                .records(FIRST_RUN)
                .iter()
                .any(|record| record.payload["kind"] == "inbox_waiting")
        })
        .await;
        control.stop_round();
        until("the stop is noted", || !watched.stops(FIRST_RUN).is_empty()).await;
        assert!(control.send("m".to_owned()));
    })
    .await
    .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);

    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let after = stops[0].after;
    let appended = AtomicU64::new(0);
    let (hooked, slot) = hooked_recorder(&again, move |_record, control| {
        if appended.fetch_add(1, Ordering::SeqCst) + 1 == after {
            assert!(control.send("m".to_owned()));
        }
    });
    let harness = launch(
        bare_host(),
        RECEIVES,
        setup(hooked, held_broker(&Arc::default()))
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    slot.set(harness.control()).unwrap();
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (first.result, recorded, stops)
    );
}

#[tokio::test]
async fn messages_one_wait_took_replay_when_sent_together_at_the_first_ones_record() {
    let chat = Arc::new(Held::default());
    let memory = Arc::new(MemoryRecorder::new());
    let harness = launch(
        bare_host(),
        RECEIVES_TWICE,
        setup(memory.clone(), held_broker(&chat)),
    );
    let watched = memory.clone();
    let first = run_beside(harness, |control| async move {
        until("the run waits for input", || {
            watched
                .records(FIRST_RUN)
                .iter()
                .any(|record| record.payload["kind"] == "inbox_waiting")
        })
        .await;
        assert!(control.send("a".to_owned()));
        assert!(control.send("b".to_owned()));
        until("the round is in flight", || chat.started() == 1).await;
        control.stop_round();
    })
    .await
    .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);
    let messages = recorded
        .iter()
        .enumerate()
        .filter(|(_, record)| record.payload["kind"] == "inbox_message")
        .map(|(at, _)| u64::try_from(at).unwrap())
        .collect::<Vec<_>>();
    let first_message = messages[0];
    assert_eq!(
        (
            messages,
            stops
                .iter()
                .map(|stop| (stop.at, stop.reached))
                .collect::<Vec<_>>()
        ),
        (
            Vec::from([first_message, first_message + 1]),
            Vec::from([(StopCheck::Waiting, 1)])
        )
    );

    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let appended = AtomicU64::new(0);
    let (hooked, slot) = hooked_recorder(&again, move |_record, control| {
        if appended.fetch_add(1, Ordering::SeqCst) + 1 == first_message {
            assert!(control.send("a".to_owned()));
            assert!(control.send("b".to_owned()));
        }
    });
    let harness = launch(
        bare_host(),
        RECEIVES_TWICE,
        setup(hooked, held_broker(&Arc::default()))
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    slot.set(harness.control()).unwrap();
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (first.result, recorded, stops)
    );
}

#[tokio::test]
async fn a_resume_canceled_as_it_records_the_step_before_a_notes_wait_ends_canceled() {
    let probe = Arc::new(MemoryRecorder::new());
    let (hooked, slot) = hooked_recorder(&probe, |record, control| {
        if record.kind == RecordKind::Effect && record.payload.get("Chat").is_some() {
            control.cancel();
        }
    });
    let harness = launch(
        bare_host(),
        INFERS,
        setup(hooked, held_broker(&Arc::default())),
    );
    slot.set(harness.control()).unwrap();
    let probed = harness.run().await.expect("the canceled run is reported");
    let chat_after = probe
        .records(probed.run_id)
        .iter()
        .position(|record| {
            record.kind == RecordKind::Effect && record.payload.get("Chat").is_some()
        })
        .map(|at| u64::try_from(at + 1).unwrap())
        .expect("the run recorded its chat effect");

    let mut ended = Vec::new();
    for check in [5, 1] {
        let memory = Arc::new(MemoryRecorder::new());
        let (hooked, slot) = hooked_recorder(&memory, |record, control| {
            if record.kind == RecordKind::Effect && record.payload.get("Chat").is_some() {
                control.cancel();
            }
        });
        let note = StopAt {
            after: chat_after,
            check,
            at: StopCheck::Waiting,
            reached: 0,
        };
        let harness = launch(
            bare_host(),
            INFERS,
            setup(hooked, held_broker(&Arc::default()))
                .controls(crate::support::stop_controls(Vec::from([note]))),
        );
        slot.set(harness.control()).unwrap();
        let report = harness.run().await.expect("the canceled run is reported");
        ended.push((
            report.result.as_ref().is_err_and(Error::is_canceled),
            memory.stops(report.run_id),
        ));
    }

    assert_eq!(ended, [(true, Vec::new()), (true, Vec::new())]);
}

#[tokio::test]
async fn a_resumed_run_canceled_before_it_reaches_its_notes_ends_canceled() {
    let records = Arc::new(MemoryRecorder::new());
    let far = StopAt {
        after: 10_000,
        check: 1,
        at: StopCheck::BeforeStep,
        reached: 0,
    };
    let harness = launch(
        bare_host(),
        RECEIVES,
        setup(records.clone(), held_broker(&Arc::default()))
            .controls(crate::support::stop_controls(Vec::from([far]))),
    );
    let watched = records.clone();
    let report = run_beside(harness, |control| async move {
        until("the run waits for input", || {
            watched
                .records(FIRST_RUN)
                .iter()
                .any(|record| record.payload["kind"] == "inbox_waiting")
        })
        .await;
        control.cancel();
    })
    .await
    .expect("the canceled run is recorded to its end");

    assert_canceled(&report.result);
    assert_canceled(
        &records
            .result(FIRST_RUN)
            .expect("the recorder holds the run's end"),
    );
}

#[tokio::test]
async fn a_stop_raised_while_the_loop_notes_another_is_acted_on_at_the_next_check() {
    let records = Arc::new(MemoryRecorder::new());
    let control = Arc::new(OnceLock::new());
    let recorder = Arc::new(StopsAgainAsItNotes {
        records: Arc::clone(&records),
        control: Arc::clone(&control),
        stopped: AtomicBool::new(false),
        again: AtomicBool::new(false),
    });
    let harness = launch(
        bare_host(),
        WRITES_BESIDE_A_ROUND,
        setup(recorder, held_broker(&Arc::default())),
    );
    control.set(harness.control()).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(10), harness.run())
        .await
        .map(|report| {
            report
                .map(|report| report.result)
                .map_err(|error| error.message)
        });
    let trail = records.records(FIRST_RUN);
    let stops = records.stops(FIRST_RUN);

    let again = Arc::new(MemoryRecorder::new());
    let seed = records.meta(FIRST_RUN).expect("the run began").seed;
    let harness = launch(
        bare_host(),
        WRITES_BESIDE_A_ROUND,
        setup(again.clone(), held_broker(&Arc::default()))
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            ended,
            stops
                .iter()
                .map(|stop| (stop.check, stop.at, stop.reached))
                .collect::<Vec<_>>(),
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (
            Ok(Ok(Ok("chat:false:canceled".to_owned()))),
            Vec::from([(1, StopCheck::AfterStep, 0), (1, StopCheck::BeforeStep, 1)]),
            Ok("chat:false:canceled".to_owned()),
            trail,
            stops
        )
    );
}

#[tokio::test]
async fn a_stop_after_a_step_that_withdrew_a_round_replays_and_drops_the_reissue_unstarted() {
    let chat = Arc::new(Held::default());
    let memory = Arc::new(MemoryRecorder::new());
    let (hooked, slot) = hooked_recorder(&memory, |record, control| {
        if record.kind == RecordKind::Event
            && record.payload["kind"] == "inbox_message"
            && record.task_id == "0.0"
        {
            control.stop_round();
        }
    });
    let harness = launch(bare_host(), STEERS_CHILD, setup(hooked, held_broker(&chat)));
    slot.set(harness.control()).unwrap();
    let watched = Arc::clone(&chat);
    let first = run_beside(harness, |control| async move {
        until("the child's round is in flight", || watched.started() == 1).await;
        assert!(control.send("steer".to_owned()));
    })
    .await
    .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);
    let main_message = recorded
        .iter()
        .position(|record| {
            record.kind == RecordKind::Event
                && record.payload["kind"] == "inbox_message"
                && record.task_id == "0"
        })
        .map(|at| u64::try_from(at).unwrap())
        .expect("the main chain received the steer message");

    let replayed = Arc::new(Held::default());
    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let appended = AtomicU64::new(0);
    let (hooked, slot) = hooked_recorder(&again, move |_record, control| {
        if appended.fetch_add(1, Ordering::SeqCst) + 1 == main_message {
            assert!(control.send("steer".to_owned()));
        }
    });
    let harness = launch(
        bare_host(),
        STEERS_CHILD,
        setup(hooked, held_broker(&replayed))
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    slot.set(harness.control()).unwrap();
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            stops
                .iter()
                .map(|stop| (stop.at, stop.reached))
                .collect::<Vec<_>>(),
            first.result.clone(),
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id),
            (replayed.started(), replayed.dropped())
        ),
        (
            Vec::from([(StopCheck::AfterStep, 1)]),
            Ok("false:canceled".to_owned()),
            first.result,
            recorded,
            stops,
            (1, 1)
        )
    );
}

#[tokio::test]
async fn two_stops_at_the_same_record_with_increasing_checks_replay() {
    let memory = Arc::new(MemoryRecorder::new());
    let harness = launch(
        bare_host(),
        RECEIVES,
        setup(memory.clone(), held_broker(&Arc::default())),
    );
    let watched = memory.clone();
    let first = run_beside(harness, |control| async move {
        until("the run waits for input", || {
            watched
                .records(FIRST_RUN)
                .iter()
                .any(|record| record.payload["kind"] == "inbox_waiting")
        })
        .await;
        control.stop_round();
        until("the first stop is noted", || {
            watched.stops(FIRST_RUN).len() == 1
        })
        .await;
        control.stop_round();
        until("the second stop is noted", || {
            watched.stops(FIRST_RUN).len() == 2
        })
        .await;
        assert!(control.send("m".to_owned()));
    })
    .await
    .expect("the run is reported");
    let recorded = memory.records(first.run_id);
    let stops = memory.stops(first.run_id);
    let after = stops[0].after;
    assert_eq!(
        stops,
        [
            StopAt {
                after,
                check: 2,
                at: StopCheck::Waiting,
                reached: 0,
            },
            StopAt {
                after,
                check: 5,
                at: StopCheck::Waiting,
                reached: 0,
            },
        ]
    );

    let again = Arc::new(MemoryRecorder::new());
    let seed = memory.meta(FIRST_RUN).expect("the run began").seed;
    let appended = AtomicU64::new(0);
    let (hooked, slot) = hooked_recorder(&again, move |_record, control| {
        if appended.fetch_add(1, Ordering::SeqCst) + 1 == after {
            assert!(control.send("m".to_owned()));
        }
    });
    let harness = launch(
        bare_host(),
        RECEIVES,
        setup(hooked, held_broker(&Arc::default()))
            .seed(seed)
            .controls(crate::support::stop_controls(stops.clone())),
    );
    slot.set(harness.control()).unwrap();
    let second = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        (
            second.result,
            again.records(second.run_id),
            again.stops(second.run_id)
        ),
        (first.result, recorded, stops)
    );
}

const KEEPS_BESIDE_A_ROUND: &str = "---\nname: keeps\ndescription: d\nrunvil: 0\n\
    uses:\n  - tests/asks\n---\n\n\
    ## Main\n\n```lua\n\
    local chat = tasks.spawn('../Chat')\n\
    local tool = tasks.spawn('../Tool')\n\
    local results = tasks.join({ chat, tool })\n\
    return results[1].result .. '|' .. results[2].result\n```\n\n\
    ## Chat\n\n```lua\n\
    local ok, err = pcall(models.infer, 'held')\n\
    return 'chat:' .. tostring(ok) .. ':' .. err.kind\n```\n\n\
    ## Tool\n\n```lua\n\
    return 'tool:' .. tostring((pcall(tools.call, 'asks/ask')))\n```\n";

const ASKS_ONCE: &str = "---\nname: asks\ndescription: d\nrunvil: 0\n\
    uses:\n  - tests/asks\n---\n\n\
    ## Only\n\n```lua\n\
    tools.offer('asks/ask')\n\
    context:user('ask')\n\
    local ok, err = pcall(models.loop)\n\
    return tostring(ok) .. ':' .. err.kind\n```\n";

enum Asking {
    Never,
    Once,
    DeniedWrites(usize),
    AfterAStop(Arc<OnceLock<RunControl>>),
    Survives(Arc<Notify>),
    SurvivesAStop(Arc<OnceLock<RunControl>>),
}

#[derive(Clone)]
struct Asks {
    tools: Vec<ToolInfo>,
    asking: Arc<Asking>,
    asked: Arc<AtomicBool>,
}

impl Pack for Asks {
    fn tools(&self) -> Vec<ToolInfo> {
        self.tools.clone()
    }

    fn call<'a>(
        &'a self,
        cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<ToolOutput, sdk::ToolError>> {
        Box::pin(async move {
            match &*self.asking {
                Asking::Never => {}
                Asking::Once => {
                    let _ = cx.stat("/note.md").now_or_never();
                }
                Asking::DeniedWrites(count) => {
                    for _ in 0..*count {
                        assert_eq!(
                            cx.write("/note.md", b"denied").await.unwrap_err().kind(),
                            sdk::FileErrorKind::Denied
                        );
                    }
                }
                Asking::AfterAStop(control) => {
                    if let Some(control) = control.get() {
                        control.stop_round();
                    }
                    let _ = cx.stat("/note.md").await;
                }
                Asking::Survives(gate) => {
                    self.asked.store(true, Ordering::SeqCst);
                    gate.notified().await;
                    return Ok(ToolOutput::trusted("kept"));
                }
                Asking::SurvivesAStop(control) => {
                    if let Some(control) = control.get() {
                        control.stop_round();
                    }
                    let _ = cx.stat("/note.md").await;
                    return Ok(ToolOutput::trusted("kept"));
                }
            }
            self.asked.store(true, Ordering::SeqCst);
            std::future::pending().await
        })
    }
}

fn asks_host(asking: Asking, asked: &Arc<AtomicBool>) -> Arc<Host> {
    let survives = matches!(asking, Asking::Survives(_) | Asking::SurvivesAStop(_));
    let asking = Arc::new(asking);
    let asked = Arc::clone(asked);
    crate::support::linked!(
        Asks,
        Asks {
            tools: vec![
                ToolInfo::new(
                    "ask",
                    "Ask for one file and wait.",
                    json!({"type":"object","properties":{}})
                )
                .with_survives_stop(survives)
            ],
            asking,
            asked,
        },
        "tests/asks"
    )
}

fn calls_ask_once() -> ScriptedBroker {
    ScriptedBroker::new(|index, _messages| {
        Box::pin(async move {
            if index > 0 {
                return reply("done");
            }
            let call = ToolCall::from_parts("c1", "asks_ask", json!({}))?;
            InferenceResponse::tool_calls(MODEL, vec![call])
        })
    })
}

fn first_dropped(records: &[Record]) -> Option<u64> {
    records
        .iter()
        .position(|record| record.kind == RecordKind::Answer && record.payload == json!("Dropped"))
        .and_then(|at| u64::try_from(at).ok())
}

fn survivor_beside_a_round(
    memory: &Arc<MemoryRecorder>,
    asked: &Arc<AtomicBool>,
) -> (Arc<Host>, Arc<HookedRecorder>, Arc<OnceLock<RunControl>>) {
    let gate = Arc::new(Notify::new());
    let opens = Arc::clone(&gate);
    let (hooked, slot) = hooked_recorder(memory, move |record, _control| {
        if record.task_id == "0.0" && record.payload["kind"] == "task_succeeded" {
            opens.notify_one();
        }
    });
    (asks_host(Asking::Survives(gate), asked), hooked, slot)
}

const WRITES_BESIDE_A_ROUND: &str = "---\nname: before-step\ndescription: d\nrunvil: 0\n\
    ---\n\n\
    ## Main\n\n```lua\n\
    local child = tasks.spawn('../Child')\n\
    store.write('note.md', 'kept')\n\
    local _t, _ok, report = tasks.join_any({ child })\n\
    return report\n```\n\n\
    ## Child\n\n```lua\n\
    local ok, err = pcall(models.infer, 'held')\n\
    return 'chat:' .. tostring(ok) .. ':' .. err.kind\n```\n";

const WAITS_ON_THREE: &str = "---\nname: stops\ndescription: d\nrunvil: 0\n\
    uses:\n  - tests/harness\n---\n\n\
    ## Main\n\n```lua\n\
    local chat = tasks.spawn('../Chat')\n\
    local tool = tasks.spawn('../Tool')\n\
    local ok, err = pcall(tasks.join_any, { chat, tool }, { timeout = 30 })\n\
    local results = tasks.join({ chat, tool })\n\
    return tostring(ok) .. ':' .. err.kind .. '|' .. results[1].result .. '|' .. results[2].result\n```\n\n\
    ## Chat\n\n```lua\n\
    local ok, err = pcall(models.infer, 'held')\n\
    return 'chat:' .. tostring(ok) .. ':' .. err.kind\n```\n\n\
    ## Tool\n\n```lua\n\
    local ok, err = pcall(tools.call, 'harness/hold')\n\
    return 'tool:' .. tostring(ok) .. ':' .. err.kind\n```\n";

const ENDS: &str = "---\nname: ends\ndescription: d\nrunvil: 0\n---\n\n\
    ## Only\n\n```lua\nreturn 'ok'\n```\n";

const INFERS: &str = "---\nname: infers\ndescription: d\nrunvil: 0\n---\n\n\
    ## Only\n\n```lua\nreturn models.infer('held')\n```\n";

const RECEIVES: &str = "---\nname: receives\ndescription: d\nrunvil: 0\n---\n\n\
    ## Only\n\n```lua\nreturn tasks.receive()\n```\n";

const RECEIVES_TWICE: &str = "---\nname: receives\ndescription: d\nrunvil: 0\n---\n\n\
    ## Only\n\n```lua\n\
    local first = tasks.receive()\n\
    local second = tasks.receive()\n\
    local ok, err = pcall(models.infer, 'held')\n\
    return first .. second .. ':' .. tostring(ok) .. ':' .. err.kind\n```\n";

const STEERS_CHILD: &str = "---\nname: steers\ndescription: d\nrunvil: 0\n---\n\n\
    ## Main\n\n```lua\n\
    local child = tasks.spawn('../Child')\n\
    tasks.send(child, (tasks.receive()))\n\
    local _t, _ok, report = tasks.join_any({ child })\n\
    return report\n```\n\n\
    ## Child\n\n```lua\n\
    context:user('hold')\n\
    local ok, err = pcall(models.loop)\n\
    return tostring(ok) .. ':' .. err.kind\n```\n";

struct StopsAgainAsItNotes {
    records: Arc<MemoryRecorder>,
    control: Arc<OnceLock<RunControl>>,
    stopped: AtomicBool,
    again: AtomicBool,
}

impl RunRecorder for StopsAgainAsItNotes {
    fn begin_run(&self, meta: RunMeta) -> Result<RunId, Error> {
        self.records.begin_run(meta)
    }

    fn append(&self, run: RunId, record: &Record) -> Result<(), Error> {
        if record.kind == RecordKind::Event
            && let Some(control) = self.control.get()
            && !self.stopped.swap(true, Ordering::SeqCst)
        {
            control.stop_round();
        }
        self.records.append(run, record)
    }

    fn record_control(
        &self,
        run: RunId,
        point: ControlPoint,
        action: &Control,
    ) -> Result<(), Error> {
        if let Some(control) = self.control.get()
            && !self.again.swap(true, Ordering::SeqCst)
        {
            control.stop_round();
        }
        self.records.record_control(run, point, action)
    }

    fn end_run(&self, run: RunId, result: Result<String, Error>) -> Result<(), Error> {
        self.records.end_run(run, result)
    }
}

use harness_runner::recorder::{Control, ControlPoint};
