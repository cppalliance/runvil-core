//! What a stop reaches depends on when the loop sees it: a stop
//! drops a timed `tasks.join_any` while the task it joins keeps
//! waiting on its inbox; a stop seen before a step's effects start drops
//! the round in flight and the run steps its chain on; a stop while the
//! main chain waits on its inbox spares the round after its message; and
//! a stop raised with nothing in flight changes nothing.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use harness_runner::recorder::{MemoryRecorder, RecordKind};
use harness_runner::{RunControl, RunSetup};
use serde_json::json;

use super::{
    FIRST_RUN, HookedRecorder, answers_to, bare_host, hooked_recorder, inbox_waits, is_store_write,
    launch, main_waits, run_beside, settle, setup, until,
};
use crate::scripted::{Held, HeldTimer, ScriptedBroker, held_broker};

/// A main section parked under a `pcall` on a 30-second timed
/// `tasks.join_any` over a child that waits on its inbox. Once the wait
/// ends, the main infers once, sends the child a message, joins the child
/// for it, and returns how the wait ended, the reply, and the message.
const STOPS_TIMED_JOIN: &str = "---\nname: timed\ndescription: d\nrunvil: 0\n\
    ---\n\n\
    ## Main\n\n```lua\n\
    local child = tasks.spawn('../Child')\n\
    local ok, err = pcall(tasks.join_any, { child }, { timeout = 30 })\n\
    local after = models.infer('after')\n\
    tasks.send(child, 'kept')\n\
    local _t, _ok, message = tasks.join_any({ child })\n\
    return tostring(ok) .. ':' .. err.kind .. '|' .. after .. '|' .. message\n```\n\n\
    ## Child\n\n```lua\nreturn (tasks.receive())\n```\n";

/// A main section that spawns a child parked under a `pcall` on a model
/// round, writes a store file, and then only waits on the child, returning
/// the child's report of how its round ended.
const STOPS_BEFORE_A_STEP: &str = "---\nname: before-step\ndescription: d\nrunvil: 0\n\
    ---\n\n\
    ## Main\n\n```lua\n\
    local child = tasks.spawn('../Child')\n\
    store.write('note.md', 'kept')\n\
    local _t, _ok, report = tasks.join_any({ child })\n\
    return report\n```\n\n\
    ## Child\n\n```lua\n\
    local ok, err = pcall(models.infer, 'held')\n\
    return 'chat:' .. tostring(ok) .. ':' .. err.kind\n```\n";

/// A prompt that hands the operator's next message to one model round.
const RECEIVES_THEN_INFERS: &str = "---\nname: receives-infers\ndescription: d\nrunvil: 0\n\
    uses:\n  - user\n---\n\n\
    ## Only\n\n```lua\nreturn models.infer((tasks.receive()))\n```\n";

/// A prompt that writes a store file, then runs one model round.
const WRITES_THEN_INFERS: &str = "---\nname: writes-infers\ndescription: d\nrunvil: 0\n\
    ---\n\n\
    ## Only\n\n```lua\nstore.write('note.md', 'kept')\nreturn models.infer('after')\n```\n";

/// A recorder over `records` that raises a stop as the loop appends the
/// effect record of each store write, which is before the loop performs
/// the write, through the control the returned slot holds, once the test
/// puts the run's control there. It counts each stop it raises in
/// `raised`.
fn stopping_at_each_store_write(
    records: &Arc<MemoryRecorder>,
    raised: &Arc<AtomicUsize>,
) -> (Arc<HookedRecorder>, Arc<OnceLock<RunControl>>) {
    let raised = Arc::clone(raised);
    hooked_recorder(records, move |record, control| {
        if is_store_write(record) {
            control.stop_round();
            raised.fetch_add(1, Ordering::SeqCst);
        }
    })
}

#[tokio::test]
async fn a_stop_drops_a_timed_join_any_and_its_pcall_resumes_while_the_joined_task_waits() {
    let timer = Arc::new(Held::default());
    let broker = ScriptedBroker::replying();
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = launch(
        bare_host(),
        STOPS_TIMED_JOIN,
        RunSetup {
            timer: Arc::new(HeldTimer(Arc::clone(&timer))),
            ..setup(recorder.clone(), broker)
        },
    );
    let (watched, waits) = (Arc::clone(&timer), Arc::clone(&recorder));

    let report = run_beside(harness, |control| async move {
        until(
            "the child waits on its inbox and the wait's timer is in flight",
            || inbox_waits(&waits.records(FIRST_RUN), "0.0") == 1 && watched.started() == 1,
        )
        .await;
        control.stop_round();
    })
    .await
    .expect("the run is reported");

    assert_eq!(
        report.result,
        Ok("false:canceled|re: after|kept".to_owned()),
        "the wait raised the canceled error, and the child's wait on its inbox outlived the stop"
    );
    assert_eq!(timer.dropped(), 1, "the stopped timer was torn down");
    let records = recorder.records(report.run_id);
    assert_eq!(answers_to(&records, "Timer"), [json!("Dropped")]);
    assert_eq!(
        inbox_waits(&records, "0.0"),
        1,
        "the child waited once, and the stop never woke it"
    );
}

#[tokio::test]
async fn a_stop_seen_before_a_steps_effects_start_drops_the_round_in_flight_and_its_pcall_resumes()
{
    let chat = Arc::new(Held::default());
    let records = Arc::new(MemoryRecorder::new());
    let raised = Arc::new(AtomicUsize::new(0));
    let (recorder, stops) = stopping_at_each_store_write(&records, &raised);
    let harness = launch(
        bare_host(),
        STOPS_BEFORE_A_STEP,
        setup(recorder, held_broker(&chat)),
    );
    stops.set(harness.control()).unwrap();

    // The write and the child's round are issued in one step, and the
    // write's effect record raises the stop before the loop performs the
    // write. The loop sees the stop before the next step's effects start,
    // and that step issues none: the main only waits on the child, whose
    // dropped round is all that can wake it.
    let report = run_beside(harness, |_control| async {})
        .await
        .expect("the run is reported");

    assert_eq!(
        report.result,
        Ok("chat:false:canceled".to_owned()),
        "the child's pcall caught its dropped round, and the main joined the child"
    );
    assert_eq!(
        raised.load(Ordering::SeqCst),
        1,
        "the one write's effect record raised the stop"
    );
    let records = records.records(report.run_id);
    assert_eq!(
        answers_to(&records, "Chat"),
        [json!("Dropped")],
        "the stop answered the round in flight Dropped"
    );
    let written = records
        .iter()
        .position(is_store_write)
        .expect("the write's effect is recorded");
    let asked = records
        .iter()
        .position(|record| {
            record.kind == RecordKind::Effect && record.payload.get("Chat").is_some()
        })
        .expect("the round's effect is recorded");
    assert!(
        written < asked,
        "the write's effect record raised the stop before the loop started the step's round: \
         {records:?}"
    );
}

#[tokio::test]
async fn a_stop_while_the_main_chain_waits_on_its_inbox_spares_the_round_after_its_message() {
    let broker = ScriptedBroker::replying();
    let rounds = broker.rounds();
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = launch(
        bare_host(),
        RECEIVES_THEN_INFERS,
        setup(recorder.clone(), broker).has_user(true),
    );
    let waits = Arc::clone(&recorder);

    let report = run_beside(harness, |control| async move {
        until("the main chain waits on its inbox", || {
            main_waits(&waits.records(FIRST_RUN)) == 1
        })
        .await;
        control.stop_round();
        settle().await;
        assert!(control.send("kept".to_owned()));
    })
    .await
    .expect("the run is reported");

    assert_eq!(
        report.result,
        Ok("re: kept".to_owned()),
        "the round after the message completed"
    );
    assert_eq!(
        rounds.lock().unwrap().len(),
        1,
        "the round reached the broker"
    );
    let records = recorder.records(report.run_id);
    let chats = answers_to(&records, "Chat");
    assert_eq!(chats.len(), 1, "one round: {chats:?}");
    assert_ne!(
        chats[0],
        json!("Dropped"),
        "the stop never reached the round"
    );
}

#[tokio::test]
async fn a_stop_raised_with_nothing_in_flight_changes_nothing_for_the_next_effect() {
    let broker = ScriptedBroker::replying();
    let rounds = broker.rounds();
    let records = Arc::new(MemoryRecorder::new());
    let raised = Arc::new(AtomicUsize::new(0));
    // The write is its step's one effect, and the loop answers it inline,
    // so nothing is in flight when its effect record raises the stop.
    let (recorder, stops) = stopping_at_each_store_write(&records, &raised);
    let harness = launch(bare_host(), WRITES_THEN_INFERS, setup(recorder, broker));
    stops.set(harness.control()).unwrap();

    let report = harness.run().await.expect("the run is reported");

    assert_eq!(
        report.result,
        Ok("re: after".to_owned()),
        "the round after the stop completed"
    );
    assert_eq!(
        raised.load(Ordering::SeqCst),
        1,
        "the one write's effect record raised the stop"
    );
    assert_eq!(
        rounds.lock().unwrap().len(),
        1,
        "the round reached the broker"
    );
    let records = records.records(report.run_id);
    let chats = answers_to(&records, "Chat");
    assert_eq!(chats.len(), 1, "one round: {chats:?}");
    assert_ne!(
        chats[0],
        json!("Dropped"),
        "the stop never reached the round"
    );
}

#[tokio::test]
async fn a_cancel_during_commit_events_drops_inline_vfs_unperformed() {
    let prompt = "---\nname: log-write\ndescription: d\nrunvil: 0\n---\n\n\
        ## Only\n\n```lua\nlog('before')\nstore.write('note.md', 'written')\nreturn 'done'\n```\n";
    let records = Arc::new(MemoryRecorder::new());
    let (recorder, slot) = hooked_recorder(&records, |record, control| {
        if record.kind == RecordKind::Event
            && record
                .payload
                .get("kind")
                .and_then(serde_json::Value::as_str)
                == Some("lua")
        {
            control.cancel();
        }
    });
    let harness = launch(
        bare_host(),
        prompt,
        setup(recorder, ScriptedBroker::replying()),
    );
    slot.set(harness.control()).unwrap();

    let report = harness.run().await.expect("the run is reported");
    crate::support::assert_canceled(&report.result);
    let recs = records.records(report.run_id);
    assert_eq!(
        answers_to(&recs, "Vfs"),
        [json!("Dropped")],
        "inline Vfs after a cancel during commit_events must be dropped unperformed: {recs:?}"
    );
}
