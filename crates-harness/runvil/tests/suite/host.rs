//! What a Host does around a run: it sends the run's main chain a
//! message that `tasks.receive()` reads, stops an in-flight round or
//! cancels a run through the Harness's control, and receives each piece
//! of a section round through `RunSetup::streaming` under the round id
//! the run records. Two runs that share one broker each receive only
//! their own pieces.

use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};

use harness_client::TokioTimer;
use runvil::harness::{MemoryRecorder, RecordKind};
use runvil::{Harness, RunSetup};
use runvil_types::{ModelId, OfflineInferenceBroker, StreamDelta};

use crate::support::{Started, SuiteBroker, launch};

/// Reads the operator's next message and returns it.
const RECEIVES: &str = concat!(
    "---\nname: receives\ndescription: Reads the operator's next message\nrunvil: 0\n",
    "uses:\n  - user\n",
    "---\n\n## Only\n\n```lua\n",
    "return tasks.receive()\n",
    "```\n",
);

/// Waits on one model round under a `pcall`, and returns the error kind
/// when the round fails.
const PATIENT: &str = concat!(
    "---\nname: patient\ndescription: Waits on the model\nrunvil: 0\n",
    "---\n\n## Only\n\n```lua\n",
    "local writer = models.get('default')\n",
    "local ok, err = pcall(models.infer, writer, 'Take your time.')\n",
    "return ok and 'answered' or err.kind\n",
    "```\n",
);

/// Runs one section round and returns the model's reply.
const CHATS: &str = concat!(
    "---\nname: chats\ndescription: Says hello to the model\nrunvil: 0\n",
    "---\n\n## Only\n\n```lua\n",
    "messages:user('Hello, desk.')\n",
    "models.loop(models.get('default'))\n",
    "return messages[#messages].content\n",
    "```\n",
);

/// Runs one section round as `CHATS` does, with another message, so that
/// two runs of one broker are told apart by what they send.
const CHATS_AGAIN: &str = concat!(
    "---\nname: chats-again\ndescription: Says goodbye to the model\nrunvil: 0\n",
    "---\n\n## Only\n\n```lua\n",
    "messages:user('Goodbye, desk.')\n",
    "models.loop(models.get('default'))\n",
    "return messages[#messages].content\n",
    "```\n",
);

fn stub_id() -> ModelId {
    let Ok(id) = ModelId::new("test", "stub-model") else {
        panic!("valid model id");
    };
    id
}

fn stuck_harness(source: &str) -> (Harness, Arc<Started>) {
    let (broker, started) = SuiteBroker::stuck(stub_id());
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        broker,
        Arc::new(TokioTimer),
    );
    (launch(source, setup), started)
}

fn streaming_setup(
    recorder: Arc<MemoryRecorder>,
    broker: Arc<SuiteBroker>,
    window: Sender<(u64, StreamDelta)>,
) -> RunSetup {
    RunSetup::new(recorder, broker, Arc::new(TokioTimer)).streaming(move |round, piece| {
        let _ = window.send((round.id.get(), piece));
    })
}

fn said(message: &str) -> [StreamDelta; 2] {
    [
        StreamDelta::Text("You said: ".to_owned()),
        StreamDelta::Text(message.to_owned()),
    ]
}

#[tokio::test]
async fn tasks_receive_returns_the_message_the_host_sends_byte_for_byte() {
    let typed = "Hello, desk.\r\n\"quoted\" 🦀";
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(OfflineInferenceBroker),
        Arc::new(TokioTimer),
    )
    .has_user(true);
    let harness = launch(RECEIVES, setup);
    assert!(
        harness.control().send(typed.to_owned()),
        "a run that has not started accepts the message"
    );

    let report = harness.run().await.expect("the run is reported");
    assert_eq!(report.result, Ok(typed.to_owned()));
    assert!(report.unread.is_empty(), "{:?}", report.unread);
}

#[tokio::test]
async fn stopping_an_in_flight_round_drops_the_call_and_the_prompts_pcall_catches_it() {
    let (harness, round_started) = stuck_harness(PATIENT);
    let control = harness.control();
    let (report, ()) = tokio::join!(harness.run(), async {
        round_started.wait().await;
        control.stop_round();
    });
    assert_eq!(
        report.expect("the run is reported").result,
        Ok("canceled".to_owned())
    );
}

#[tokio::test]
async fn a_run_canceled_before_it_begins_is_recorded_as_canceled_before_it_starts() {
    let recorder = Arc::new(MemoryRecorder::new());
    let harness = launch(
        PATIENT,
        RunSetup::new(
            recorder.clone(),
            Arc::new(OfflineInferenceBroker),
            Arc::new(TokioTimer),
        ),
    );
    harness.control().cancel();
    let report = harness.run().await.expect("the run is reported");
    assert!(
        report
            .result
            .as_ref()
            .is_err_and(runvil_types::Error::is_canceled),
        "the run ends canceled: {:?}",
        report.result
    );
    assert_eq!(recorder.result(report.run_id), Some(report.result));
    assert!(recorder.records(report.run_id).is_empty());
}

#[tokio::test]
async fn a_host_that_sets_streaming_receives_a_section_round_under_the_round_id_the_run_records() {
    let (window, shown) = channel();
    let recorder = Arc::new(MemoryRecorder::new());
    let broker = SuiteBroker::streaming(stub_id(), "stub-model");
    let setup = streaming_setup(recorder.clone(), broker, window);
    let report = launch(CHATS, setup)
        .run()
        .await
        .expect("the run is reported");

    let records = recorder.records(report.run_id);
    let reply = records
        .iter()
        .filter(|record| record.kind == RecordKind::Event)
        .find(|record| record.payload["kind"] == "assistant_reply")
        .expect("the run recorded its reply");
    let round = reply.payload["round"].as_u64().expect("a round id");
    let shown: Vec<(u64, StreamDelta)> = shown.try_iter().collect();
    assert_eq!(shown, said("Hello, desk.").map(|piece| (round, piece)));
}

#[tokio::test]
async fn two_runs_that_share_one_broker_each_receive_only_their_own_pieces() {
    let broker = SuiteBroker::streaming(stub_id(), "stub-model");
    let (first_window, first_shown) = channel();
    let (second_window, second_shown) = channel();
    let first = streaming_setup(
        Arc::new(MemoryRecorder::new()),
        Arc::clone(&broker),
        first_window,
    );
    let second = streaming_setup(Arc::new(MemoryRecorder::new()), broker, second_window);

    let (first_report, second_report) = tokio::join!(
        launch(CHATS, first).run(),
        launch(CHATS_AGAIN, second).run()
    );
    assert_eq!(
        first_report.expect("the first run is reported").result,
        Ok("You said: Hello, desk.".to_owned())
    );
    assert_eq!(
        second_report.expect("the second run is reported").result,
        Ok("You said: Goodbye, desk.".to_owned())
    );

    let first_shown: Vec<(u64, StreamDelta)> = first_shown.try_iter().collect();
    let second_shown: Vec<(u64, StreamDelta)> = second_shown.try_iter().collect();
    assert_eq!(first_shown, said("Hello, desk.").map(|piece| (0, piece)));
    assert_eq!(second_shown, said("Goodbye, desk.").map(|piece| (0, piece)));
}
