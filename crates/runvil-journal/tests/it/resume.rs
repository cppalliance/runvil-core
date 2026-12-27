use std::error::Error;
#[cfg(unix)]
use std::ffi::OsStr;
use std::fs;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
#[cfg(unix)]
use std::process;
#[cfg(unix)]
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::thread;
use std::time::Duration;

use runvil_harness::harness::{RecordKind, RunId};
use runvil_harness::ids::{ChainId, TaskId};
use runvil_journal::{ForkPoint, Journal, JournalError, Launch};
use runvil_types::ErrorCode;
use serde_json::json;
#[cfg(unix)]
use tokio::runtime;
use tokio::task::yield_now;
use tokio::time::{sleep, timeout};

use crate::support::{
    BARE, BURSTS, DESK, DONE, FileProbe, KEEPS, MODEL, ONCE, OTHER_MODEL, Phase, Reply, Step,
    TASKS, WAITS, blocked_note, direct_harness, harness_of, journal, journal_path, note, remove,
    run_to_end, started, unfinished, uninterrupted,
};

#[tokio::test]
async fn a_resumed_conversation_replays_its_answers_and_continues_where_it_stopped() {
    let path = journal_path("continues");
    let first = [
        Step::Wait(1),
        Step::Send("What do the notes say?"),
        Step::Wait(2),
        Step::Send("Thanks."),
        Step::Wait(3),
    ];
    let second = [Step::Send("When do we ship?"), Step::Wait(4)];
    let replies = [
        Reply::Read,
        Reply::Text("The notes say to ship on Friday."),
        Reply::Text("Noted."),
        Reply::Text("On Friday."),
    ];
    let whole = uninterrupted(
        DESK,
        &replies,
        &[first.as_slice(), second.as_slice()].concat(),
    )
    .await;

    let phase = Phase::journaled(&path, DESK, &replies[..3]).await;
    phase.play(&first).await;
    let before = phase.cut().await;
    assert_eq!((before.requests.len(), before.reads), (3, 1));

    let phase = Phase::journaled(&path, DESK, &replies[3..]).await;
    phase.replayed().await;
    assert_eq!((phase.requests(), phase.reads()), (0, 0));
    phase.play(&second).await;
    let after = phase.cut().await;

    assert_eq!(after.requests[..], whole.requests[3..]);
    assert_eq!(after.reads, 0);
    assert_eq!(after.records, whole.records);
    assert_eq!(journal(&path).await, whole.records);
    remove(&path);
}

#[tokio::test]
async fn replay_matches_successful_and_failed_tool_replies_and_reuses_the_model_answer() {
    let path = journal_path("tool-replies");
    let answer = "Only the first read succeeded.";
    let phase = Phase::journaled(&path, DESK, &[Reply::MixedReads, Reply::Text(answer)]).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Read twice."), Step::Wait(2)])
        .await;
    let before = phase.cut().await;
    assert_eq!((before.requests.len(), before.reads), (2, 2));

    let stored = journal(&path).await;
    let messages = stored
        .iter()
        .filter_map(|(_, _, _, payload)| payload.pointer("/Chat/messages"))
        .nth(1)
        .unwrap()
        .as_array()
        .unwrap();
    let replies = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| &message["blocks"][0])
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 2);
    for (reply, id, failed) in [
        (replies[0], "read-ok", false),
        (replies[1], "read-failed", true),
    ] {
        assert_eq!(reply["type"], "tool_reply");
        assert_eq!(reply["call_id"], id);
        assert_eq!(reply["is_error"], failed);
    }

    let phase = Phase::journaled(&path, DESK, &[Reply::Text("Continuing.")]).await;
    phase.replayed().await;
    assert_eq!((phase.requests(), phase.reads()), (0, 0));
    phase.play(&[Step::Send("Continue."), Step::Wait(3)]).await;
    let after = phase.cut().await;
    assert!(after.records.starts_with(&stored));
    assert_eq!((after.requests.len(), after.reads), (1, 0));
    assert!(after.requests[0].starts_with(&before.requests[1]));
    assert!(
        after.requests[0]
            .iter()
            .any(|message| message.contains(answer))
    );
    remove(&path);
}

#[tokio::test]
async fn two_calls_alike_and_a_failed_round_each_get_their_own_answer_back() {
    let path = journal_path("alike");
    let first = [
        Step::Wait(1),
        Step::Send("Read it twice."),
        Step::Wait(2),
        Step::Send("Now fail."),
        Step::Wait(3),
    ];
    let second = [Step::Send("Once more?"), Step::Wait(4)];
    let replies = [
        Reply::ReadTwice,
        Reply::Text("Both reads agree."),
        Reply::Fail,
        Reply::Text("No need."),
    ];
    let whole = uninterrupted(
        DESK,
        &replies,
        &[first.as_slice(), second.as_slice()].concat(),
    )
    .await;

    let phase = Phase::journaled(&path, DESK, &replies[..3]).await;
    phase.play(&first).await;
    let before = phase.cut().await;
    assert_eq!((before.requests.len(), before.reads), (3, 2));
    let history = Journal::open(&path).await.unwrap();
    let saved = history.stored_records(RunId::from_raw(1)).await.unwrap();
    let calls = saved
        .iter()
        .find_map(|row| {
            row.answer
                .as_ref()?
                .pointer("/Ok/output/0/blocks")?
                .as_array()
                .filter(|blocks| blocks[0]["type"] == "tool_call")
        })
        .unwrap();
    assert_eq!(calls.len(), 2);
    for call in calls {
        assert_eq!(
            call["replay"]["payload"],
            format!("signature-{}", call["id"].as_str().unwrap())
        );
    }
    assert!(saved.iter().any(|row| {
        row.record.payload.pointer("/Chat/Err").is_some()
            && row
                .answer
                .as_ref()
                .is_some_and(|detail| detail.get("Err").is_some())
    }));
    drop(history);

    let phase = Phase::journaled(&path, DESK, &replies[3..]).await;
    phase.replayed().await;
    assert_eq!((phase.requests(), phase.reads()), (0, 0));
    phase.play(&second).await;
    let after = phase.cut().await;

    assert_eq!(after.requests[..], whole.requests[3..]);
    assert_eq!(journal(&path).await, whole.records);
    remove(&path);
}

#[tokio::test]
async fn resume_refuses_an_edited_source_before_recording_or_dispatch() {
    let path = journal_path("diverges");
    let phase = Phase::journaled(
        &path,
        DESK,
        &[Reply::Read, Reply::Text("The notes say to ship on Friday.")],
    )
    .await;
    phase
        .play(&[
            Step::Wait(1),
            Step::Send("What do the notes say?"),
            Step::Wait(2),
        ])
        .await;
    phase.cut().await;
    let recorded = journal(&path).await;

    let phase = Phase::journaled(&path, BARE, &[]).await;
    assert!(!phase.caught_up().await);
    let (report, outcome) = phase.ended().await;

    let error = report.unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(
        error
            .message
            .contains("resume requires the recorded prompt graph; fork to edit a prompt"),
        "{error}"
    );
    assert!(outcome.records.is_empty());
    assert_eq!(
        (outcome.catalogs, outcome.renders, outcome.reads),
        (0, 0, 0)
    );
    assert_eq!(outcome.requests.len(), 0);
    assert_eq!(journal(&path).await, recorded);
    assert_eq!(resume_failure(&path, DESK).await, None);
    remove(&path);
}

#[tokio::test]
async fn resume_replays_the_render_and_answer_with_an_empty_local_catalog() {
    let path = journal_path("unlisted");
    let phase = Phase::journaled(&path, DESK, &[Reply::Text("Hello.")]).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Hello."), Step::Wait(2)])
        .await;
    let original = phase.cut().await;
    assert_eq!(
        (original.catalogs, original.requests.len(), original.renders),
        (1, 1, 1)
    );
    let recorded = journal(&path).await;

    let phase = Phase::unlisted(&path, DESK).await;
    phase.replayed().await;
    let replay = phase.cut().await;
    assert_eq!(
        (replay.catalogs, replay.requests.len(), replay.renders),
        (0, 0, 0)
    );
    // The recorder sees this run's effects. An unbound role has no
    // effective provider options, while the archive keeps the original.
    let mut expected = original.records;
    let effective = expected
        .iter_mut()
        .find_map(|(_, _, _, payload)| payload.pointer_mut("/Chat/effective"))
        .unwrap();
    assert_eq!(effective.take(), json!({}));
    assert_eq!(replay.records, expected);
    assert_eq!(journal(&path).await, recorded);
    remove(&path);
}

#[tokio::test]
async fn resume_tolerates_changed_deployment_labels_but_rejects_changed_requested_options() {
    let path = journal_path("request_detail");
    let phase = Phase::journaled(&path, BARE, &[Reply::Text("Hello.")]).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Hi."), Step::Wait(2)])
        .await;
    phase.cut().await;
    let run = RunId::from_raw(1);
    let rows = Journal::open(&path)
        .await
        .unwrap()
        .stored_records(run)
        .await
        .unwrap();
    let (seq, mut detail) = rows
        .iter()
        .enumerate()
        .find_map(|(seq, row)| {
            let detail = row.answer.as_ref()?;
            detail.pointer("/Chat/binding")?;
            Some((i64::try_from(seq).unwrap(), detail.clone()))
        })
        .unwrap();
    let change = |detail: &serde_json::Value| {
        let count = connect(&path)
            .execute(
                "UPDATE records SET answer = ?1 WHERE run_id = 1 AND seq = ?2",
                rusqlite::params![detail.to_string(), seq],
            )
            .unwrap();
        assert_eq!(count, 1);
    };
    detail["Chat"]["binding"]["id"]["name"] = json!("renamed");
    detail["Chat"]["binding"]["provider"] = json!("another-provider");
    change(&detail);
    let replay = Phase::unlisted(&path, BARE).await;
    replay.replayed().await;
    let outcome = replay.cut().await;
    assert_eq!((outcome.catalogs, outcome.requests.len()), (0, 0));

    detail["Chat"]["binding"]["requested_options"] = json!({"max_tokens": 64});
    change(&detail);
    let phase = Phase::journaled(&path, BARE, &[]).await;
    assert!(!phase.caught_up().await);
    let (report, outcome) = phase.ended().await;
    let error = report.unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(error.message.contains("replay diverged"), "{error}");
    assert_eq!((outcome.catalogs, outcome.requests.len()), (0, 0));
    assert_eq!(unfinished(&path).await, Some(run.get()));
    remove(&path);
}

#[tokio::test]
async fn a_round_in_flight_at_the_exit_is_asked_again() {
    let path = journal_path("in-flight");
    let whole = uninterrupted(
        DESK,
        &[Reply::Text("Hello again.")],
        &[Step::Send("Hello."), Step::Wait(1)],
    )
    .await;

    let phase = Phase::journaled(&path, DESK, &[Reply::Stuck]).await;
    phase.play(&[Step::Send("Hello."), Step::Started(1)]).await;
    let before = phase.cut().await;
    assert_eq!(before.requests.len(), 1);

    let phase = Phase::journaled(&path, DESK, &[Reply::Text("Hello again.")]).await;
    phase.replayed().await;
    phase.play(&[Step::Wait(1)]).await;
    let after = phase.cut().await;

    assert_eq!(after.requests, whole.requests);
    assert_eq!(journal(&path).await, whole.records);
    remove(&path);
}

#[tokio::test]
async fn a_stopped_round_is_stopped_again_on_replay() {
    let path = journal_path("stopped");
    let first = [
        Step::Wait(1),
        Step::Send("First."),
        Step::Started(1),
        Step::Stop,
        Step::Wait(2),
        Step::Send("Second."),
        Step::Wait(3),
    ];
    let second = [Step::Send("Third."), Step::Wait(4)];
    let replies = [
        Reply::Stuck,
        Reply::Text("Second answer."),
        Reply::Text("Third answer."),
    ];
    let whole = uninterrupted(
        DESK,
        &replies,
        &[first.as_slice(), second.as_slice()].concat(),
    )
    .await;

    let phase = Phase::journaled(&path, DESK, &replies[..2]).await;
    phase.play(&first).await;
    phase.cut().await;

    let phase = Phase::journaled(&path, DESK, &replies[2..]).await;
    phase.replayed().await;
    assert_eq!(phase.requests(), 0);
    phase.play(&second).await;
    let after = phase.cut().await;

    assert_eq!(after.requests[..], whole.requests[2..]);
    assert_eq!(journal(&path).await, whole.records);
    remove(&path);
}

#[tokio::test]
async fn a_message_that_steered_a_round_steers_it_again_on_replay() {
    let path = journal_path("steered");
    let first = [
        Step::Wait(1),
        Step::Send("First."),
        Step::Started(1),
        Step::Send("Also this."),
        Step::Wait(2),
    ];
    let second = [Step::Send("Later?"), Step::Wait(3)];
    let replies = [
        Reply::Stuck,
        Reply::Text("Both read."),
        Reply::Text("Later."),
    ];
    let whole = uninterrupted(
        DESK,
        &replies,
        &[first.as_slice(), second.as_slice()].concat(),
    )
    .await;

    let phase = Phase::journaled(&path, DESK, &replies[..2]).await;
    phase.play(&first).await;
    phase.cut().await;

    let phase = Phase::journaled(&path, DESK, &replies[2..]).await;
    phase.replayed().await;
    assert_eq!(phase.requests(), 0);
    phase.play(&second).await;
    let after = phase.cut().await;

    assert_eq!(after.requests[..], whole.requests[2..]);
    assert_eq!(journal(&path).await, whole.records);
    remove(&path);
}

#[tokio::test]
async fn messages_sent_back_to_back_are_taken_together_again_on_replay() {
    let path = journal_path("back_to_back");
    let replies = [Reply::Text("Read both."), Reply::Text("Read again.")];
    let phase = Phase::journaled(&path, DESK, &replies).await;
    phase
        .play(&[
            Step::Wait(1),
            Step::Send("First."),
            Step::Send("Second."),
            Step::Wait(2),
        ])
        .await;
    phase.cut().await;
    let whole = journal(&path).await;

    let failure = resume_failure(&path, DESK).await;
    assert_eq!((failure, journal(&path).await), (None, whole));
    remove(&path);
}

#[tokio::test]
async fn messages_taken_at_waits_on_either_side_of_a_stop_replay_on_their_own_sides() {
    let path = journal_path("messages_around_a_stop");
    let phase = Phase::journaled(&path, WAITS, &[]).await;
    phase
        .play(&[
            Step::Event("task_started", 1),
            Step::Send("Before."),
            Step::Event("inbox_message", 1),
            Step::Stop,
            Step::Noted,
            Step::Send("After."),
            Step::Event("inbox_message", 2),
            // The surviving call is still open at the second message.
            Step::Release,
            Step::Wait(1),
        ])
        .await;
    phase.cut().await;
    let whole = journal(&path).await;

    let failure = resume_failure(&path, WAITS).await;
    assert_eq!((failure, journal(&path).await), (None, whole));
    remove(&path);
}

#[tokio::test]
async fn two_stops_around_a_surviving_calls_later_answer_replay_at_their_own_checks() {
    let path = journal_path("stops_around_an_answer");
    let phase = Phase::journaled(&path, WAITS, &[]).await;
    phase
        .play(&[
            Step::Event("task_started", 1),
            Step::StopOn(|record| record.payload["kind"] == "inbox_message"),
            Step::Send("Before."),
            Step::Noted,
            Step::Pause(Duration::from_millis(50)),
            Step::StopOn(|record| {
                record.kind == RecordKind::Answer && record.payload.get("ToolCall").is_some()
            }),
            Step::Release,
            Step::Wait(1),
        ])
        .await;
    phase.cut().await;
    let whole = journal(&path).await;

    let failure = resume_failure(&path, WAITS).await;
    assert_eq!((failure, journal(&path).await), (None, whole));
    remove(&path);
}

#[tokio::test]
async fn eighty_turns_of_parallel_calls_replay_whatever_one_poll_of_the_run_takes() {
    let path = journal_path("many_parallel");
    let replies = (0..80)
        .flat_map(|_| [Reply::QuietTwice, Reply::Text("Read.")])
        .collect::<Vec<_>>();
    let phase = Phase::journaled(&path, DESK, &replies).await;
    let mut steps = Vec::from([Step::Wait(1)]);
    for turn in 0..80 {
        steps.push(Step::Send("Read the notes."));
        steps.push(Step::Wait(turn + 2));
    }
    phase.play(&steps).await;
    phase.cut().await;
    let whole = journal(&path).await;

    let failure = resume_failure(&path, DESK).await;
    assert_eq!((failure, journal(&path).await), (None, whole));
    remove(&path);
}

#[tokio::test]
async fn eighty_turns_of_parallel_calls_beside_a_held_round_replay_whatever_each_wake_takes() {
    let path = journal_path("parallel_beside_held");
    let replies = [Reply::Stuck]
        .into_iter()
        .chain((0..80).flat_map(|_| [Reply::QuietTwice, Reply::Text("Read.")]))
        .collect::<Vec<_>>();
    let phase = Phase::journaled(&path, TASKS, &replies).await;
    let mut steps = Vec::from([Step::Wait(1)]);
    for turn in 0..80 {
        steps.push(Step::Send("Read the notes."));
        steps.push(Step::Wait(turn + 2));
    }
    phase.play(&steps).await;
    phase.cut().await;
    let whole = journal(&path).await;

    let resumed = Phase::journaled(&path, TASKS, &[Reply::Stuck]).await;
    let caught_up = resumed.caught_up().await;
    resumed.cut().await;
    assert_eq!((caught_up, journal(&path).await), (true, whole));
    remove(&path);
}

#[tokio::test]
async fn tasks_timers_and_the_store_replay_in_their_recorded_order() {
    let path = journal_path("tasks");
    let first = [
        Step::Wait(1),
        Step::Release,
        Step::Event("task_succeeded", 2),
        Step::Send("Hello."),
        Step::Wait(2),
    ];
    let second = [Step::Send("Again."), Step::Wait(3)];
    let replies = [
        Reply::Held("Slow answer."),
        Reply::Text("Hello there."),
        Reply::Text("Again there."),
    ];
    let whole = uninterrupted(
        TASKS,
        &replies,
        &[first.as_slice(), second.as_slice()].concat(),
    )
    .await;

    let phase = Phase::journaled(&path, TASKS, &replies[..2]).await;
    phase.play(&first).await;
    let before = phase.cut().await;
    assert_eq!(before.reads, 1);
    assert!(before.sleeps > 0);
    assert!(
        before
            .records
            .iter()
            .any(|(_, _, kind, payload)| *kind == "answer" && payload == "Timer")
    );

    let phase = Phase::journaled(&path, TASKS, &replies[2..]).await;
    phase.replayed().await;
    assert_eq!((phase.requests(), phase.reads()), (0, 0));
    phase.play(&second).await;
    let after = phase.cut().await;

    assert_eq!(after.sleeps, 0);
    assert_eq!(after.requests[..], whole.requests[2..]);
    assert_eq!(journal(&path).await, whole.records);
    remove(&path);
}

#[tokio::test]
async fn a_finished_run_is_closed_and_the_next_start_is_a_new_run() {
    let path = journal_path("finished");
    let phase = Phase::journaled(&path, ONCE, &[]).await;
    phase.play(&[Step::Send("Early.")]).await;
    let (report, _) = phase.ended().await;
    let report = report.unwrap();
    assert_eq!(
        (report.run_id.get(), report.result),
        (1, Ok("You said: Early.".to_owned()))
    );
    assert_eq!(unfinished(&path).await, None);

    let phase = Phase::journaled(&path, ONCE, &[]).await;
    phase.play(&[Step::Send("Again.")]).await;
    let (report, _) = phase.ended().await;
    let report = report.unwrap();
    assert_eq!(
        (report.run_id.get(), report.result),
        (2, Ok("You said: Again.".to_owned()))
    );
    remove(&path);
}

#[tokio::test]
async fn a_round_in_flight_in_another_task_waits_for_the_replay_to_end() {
    let path = journal_path("in-flight-task");
    let first = [Step::Wait(1), Step::Send("Hello."), Step::Wait(2)];
    let second = [
        Step::Event("task_succeeded", 2),
        Step::Send("Again."),
        Step::Wait(3),
    ];
    let whole = uninterrupted(
        TASKS,
        &[
            Reply::Held("Slow answer."),
            Reply::Text("Hello there."),
            Reply::Text("Again there."),
        ],
        &[first.as_slice(), &[Step::Release], second.as_slice()].concat(),
    )
    .await;

    let replies = [Reply::Stuck, Reply::Text("Hello there.")];
    let phase = Phase::journaled(&path, TASKS, &replies).await;
    phase.play(&first).await;
    let before = phase.cut().await;
    assert_eq!(before.requests.len(), 2);

    let replies = [Reply::Text("Slow answer."), Reply::Text("Again there.")];
    let phase = Phase::journaled(&path, TASKS, &replies).await;
    phase.replayed().await;
    phase.play(&second).await;
    let after = phase.cut().await;

    assert_eq!(
        after.requests,
        [whole.requests[0].clone(), whole.requests[2].clone()]
    );
    assert_eq!(journal(&path).await, whole.records);
    remove(&path);
}

#[tokio::test]
async fn a_resumed_run_keeps_tool_output_free_of_guard_tags() {
    let path = journal_path("nonce");
    let replies = [
        Reply::Read,
        Reply::Text("The notes say to ship on Friday."),
        Reply::Text("On Friday."),
    ];

    let phase = Phase::journaled(&path, DESK, &replies[..2]).await;
    phase
        .play(&[
            Step::Wait(1),
            Step::Send("What do the notes say?"),
            Step::Wait(2),
        ])
        .await;
    let before = phase.cut().await;
    assert!(before.nonces.is_empty());

    let phase = Phase::journaled(&path, DESK, &replies[2..]).await;
    phase.replayed().await;
    phase
        .play(&[Step::Send("When do we ship?"), Step::Wait(3)])
        .await;
    let after = phase.cut().await;

    assert_eq!(after.nonces, before.nonces);
    remove(&path);
}

#[tokio::test]
async fn resume_uses_the_current_default_even_after_the_original_model_disappears() {
    let path = journal_path("model");
    let phase = Phase::journaled(&path, BARE, &[Reply::Text("Hello.")]).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Hi."), Step::Wait(2)])
        .await;
    let before = phase.cut().await;
    assert_eq!(before.bound, [MODEL]);

    let phase = Phase::listing(&path, BARE, &[Reply::Text("Again.")], &[OTHER_MODEL, MODEL]).await;
    phase.replayed().await;
    assert_eq!(phase.requests(), 0);
    phase.play(&[Step::Send("Once more."), Step::Wait(3)]).await;
    let after = phase.cut().await;
    assert_eq!(after.bound, [OTHER_MODEL]);
    assert_eq!(after.catalogs, 1);
    assert!(after.records.starts_with(&before.records));
    assert!(
        after.requests[0]
            .iter()
            .any(|message| message.contains("Hello."))
    );

    let recorded = journal(&path).await;
    let phase = Phase::listing(&path, BARE, &[Reply::Text("Still here.")], &[OTHER_MODEL]).await;
    phase.replayed().await;
    assert_eq!(phase.requests(), 0);
    phase.play(&[Step::Send("Again?"), Step::Wait(4)]).await;
    let after = phase.cut().await;
    assert_eq!(after.catalogs, 1);
    assert_eq!(after.bound, [OTHER_MODEL]);
    assert!(
        after.requests[0]
            .iter()
            .any(|message| message.contains("Again."))
    );
    assert_eq!(after.records[..recorded.len()], recorded);
    assert_eq!(journal(&path).await, after.records);
    remove(&path);
}

#[tokio::test]
async fn an_unanswered_first_round_retries_the_same_messages_on_the_current_model() {
    let path = journal_path("model-first-round");
    let phase = Phase::journaled(&path, BARE, &[Reply::Stuck]).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Hi."), Step::Started(1)])
        .await;
    let before = phase.cut().await;
    assert_eq!(before.bound, [MODEL]);

    let phase = Phase::listing(&path, BARE, &[Reply::Text("Hello.")], &[OTHER_MODEL]).await;
    phase.replayed().await;
    phase.play(&[Step::Wait(2)]).await;
    let after = phase.cut().await;

    assert_eq!(after.bound, [OTHER_MODEL]);
    assert_eq!(after.catalogs, 1);
    assert_eq!(after.requests, before.requests);
    assert!(after.records.starts_with(&before.records));
    remove(&path);
}

#[tokio::test]
async fn a_call_whose_file_read_answers_otherwise_on_resume_still_replays() {
    let path = journal_path("changed_read");
    let phase = Phase::journaled(&path, DESK, &[Reply::Read, Reply::Text("Friday.")]).await;
    phase
        .play(&[
            Step::Wait(1),
            Step::Send("What do the notes say?"),
            Step::Wait(2),
        ])
        .await;
    let before = phase.cut().await;
    assert_eq!(before.reads, 1);
    assert!(before.records.iter().any(|(_, _, _, payload)| {
        payload.pointer("/VfsReceipt/Ok/Bool") == Some(&json!(false))
    }));
    replay_over_changed_files(&path, note()).await;
    remove(&path);
}

#[tokio::test]
async fn a_recorded_write_replays_even_when_its_destination_is_now_a_directory() {
    let path = journal_path("changed_write");
    let phase = Phase::journaled(&path, DESK, &[Reply::Write, Reply::Text("Saved.")]).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Save the note."), Step::Wait(2)])
        .await;
    let before = phase.cut().await;
    assert_eq!(before.reads, 1);
    assert!(
        before
            .records
            .iter()
            .any(|(_, _, _, payload)| { payload["VfsReceipt"]["Ok"] == "Done" })
    );
    replay_over_changed_files(&path, blocked_note()).await;
    remove(&path);
}

async fn replay_over_changed_files(path: &Path, files: runvil_harness::vfs::VfsRef) {
    let recorded = journal(path).await;
    let probe = FileProbe::default();
    let phase = Phase::over_files(path, DESK, probe.mount(files)).await;
    phase.replayed().await;
    let outcome = phase.cut().await;
    probe.assert_operations(&[]);
    assert_eq!(
        (
            outcome.catalogs,
            outcome.requests.len(),
            outcome.renders,
            outcome.reads
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(outcome.records, recorded);
    assert_eq!(journal(path).await, recorded);
}

#[tokio::test]
async fn a_forged_file_drop_conflicting_with_its_recorded_outcome_is_refused() {
    let path = journal_path("dropped_read");
    let phase = Phase::journaled(&path, DESK, &[Reply::Read, Reply::Text("Friday.")]).await;
    phase
        .play(&[
            Step::Wait(1),
            Step::Send("What do the notes say?"),
            Step::Wait(2),
        ])
        .await;
    let before = phase.cut().await;
    let receipt = before
        .records
        .iter()
        .position(|(_, _, _, payload)| payload.get("VfsReceipt").is_some())
        .unwrap();
    let changed = connect(&path)
        .execute(
            "UPDATE records SET payload = '\"Dropped\"' WHERE seq = ?1 AND answer IS NOT NULL",
            [i64::try_from(receipt).unwrap()],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let recorded = journal(&path).await;
    let probe = FileProbe::default();
    let phase = Phase::over_files(&path, DESK, probe.mount(note())).await;
    let (report, outcome) = phase.ended().await;
    let error = report.unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(
        error
            .message
            .contains("inconsistent recorded answer and detail"),
        "{error}"
    );
    probe.assert_operations(&[]);
    assert_eq!(
        (outcome.catalogs, outcome.requests.len(), outcome.reads),
        (0, 0, 0)
    );
    assert_eq!(journal(&path).await, recorded);
    remove(&path);
}

#[tokio::test]
async fn the_first_event_of_a_kind_on_a_task_reads_back_without_the_rest_of_the_run() {
    let path = journal_path("first_event");
    let phase = Phase::journaled(&path, DESK, &[Reply::Read, Reply::Text("Friday.")]).await;
    phase
        .play(&[
            Step::Wait(1),
            Step::Send("What do the notes say?"),
            Step::Wait(2),
            Step::Send("Thanks."),
        ])
        .await;
    phase.cut().await;

    let journal = Journal::open(&path).await.unwrap();
    let run = RunId::from_raw(1);
    let main = TaskId::from(ChainId::root()).to_string();
    let first = journal
        .first_event(run, &main, "inbox_message")
        .await
        .unwrap();
    assert_eq!(
        first.as_ref().map(|event| &event["text"]),
        Some(&json!("What do the notes say?"))
    );
    assert_eq!(
        journal
            .first_event(run, &main, "no_such_kind")
            .await
            .unwrap(),
        None
    );
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn find_event_scans_only_matching_events_and_stops_at_the_first_pick() {
    let path = journal_path("find_event");
    let phase = Phase::journaled(
        &path,
        DESK,
        &[Reply::Read, Reply::Text("Friday."), Reply::Text("Ok.")],
    )
    .await;
    phase
        .play(&[
            Step::Wait(1),
            Step::Send("   "),
            Step::Wait(2),
            Step::Send("Second message."),
            Step::Wait(3),
        ])
        .await;
    phase.cut().await;

    let conn = connect(&path);
    conn.execute(
        "UPDATE records SET answer = 'not-json' WHERE kind = 'answer'",
        [],
    )
    .unwrap();
    drop(conn);

    let journal = Journal::open(&path).await.unwrap();
    let run = RunId::from_raw(1);
    let main = TaskId::from(ChainId::root()).to_string();
    assert!(journal.records(run).await.is_err());

    let mut visited = 0usize;
    let found = journal
        .find_event(run, &main, "inbox_message", |payload| {
            visited += 1;
            payload["text"]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        })
        .await
        .unwrap();
    assert_eq!((visited, found), (2, Some(String::from("Second message."))));
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn a_round_that_panicked_fails_as_internal_again_on_replay_and_leaves_the_other_task_running()
{
    let path = journal_path("panicked");
    let first = [
        Step::Wait(1),
        Step::Send("Hello."),
        Step::Wait(2),
        Step::Release,
        Step::Event("task_succeeded", 2),
    ];
    let second = [Step::Send("Again."), Step::Wait(3)];
    let replies = [
        Reply::Held("Slow answer."),
        Reply::Panic,
        Reply::Text("Again there."),
    ];
    let whole = uninterrupted(
        TASKS,
        &replies,
        &[first.as_slice(), second.as_slice()].concat(),
    )
    .await;

    let phase = Phase::journaled(&path, TASKS, &replies[..2]).await;
    phase.play(&first).await;
    let before = phase.cut().await;
    let history = Journal::open(&path).await.unwrap();
    let records = history.records(RunId::from_raw(1)).await.unwrap();
    drop(history);
    // The quick task can drop a timer before the panicked chat. Match both
    // scripted rounds to their answers by effect identity and task provenance.
    let rounds = records
        .iter()
        .filter(|r| r.kind == RecordKind::Effect && r.payload.get("Chat").is_some())
        .collect::<Vec<_>>();
    let [slow, panicked] = rounds.as_slice() else {
        panic!("expected the held and panicked rounds, got {rounds:?}")
    };
    assert_ne!(slow.task_id, panicked.task_id);
    let answered_at = |request: &runvil_harness::harness::Record| {
        let id = request.effect_id.unwrap();
        records
            .iter()
            .position(|r| {
                r.kind == RecordKind::Answer
                    && r.effect_id == Some(id)
                    && r.task_id == request.task_id
                    && r.task_seq == request.task_seq
            })
            .unwrap()
    };
    let drop_at = answered_at(panicked);
    let success_at = answered_at(slow);
    assert!(drop_at < success_at);
    assert_eq!(
        records[drop_at].payload,
        serde_json::json!({
            "Chat": {
                "Err": {
                    "kind": "internal",
                    "message": "the model round panicked",
                }
            }
        })
    );
    assert!(records[success_at].payload.pointer("/Chat/Ok").is_some());

    let phase = Phase::journaled(&path, TASKS, &replies[2..]).await;
    phase.replayed().await;
    assert_eq!(phase.requests(), 0);
    phase.play(&second).await;
    let after = phase.cut().await;

    assert_eq!(after.records[drop_at], before.records[drop_at]);
    assert_eq!(after.records[success_at], before.records[success_at]);
    assert_eq!((after.catalogs, after.sleeps, after.reads), (1, 0, 0));
    assert_eq!(after.requests[..], whole.requests[2..]);
    assert_eq!(journal(&path).await, whole.records);
    remove(&path);
}

#[tokio::test]
async fn a_stop_raised_as_a_call_asks_for_files_drops_it_again_after_its_last_answered_request() {
    let path = journal_path("stopped_asking");
    let first = [
        Step::Wait(1),
        Step::Send("Scan the notes."),
        Step::StopOnScan,
        Step::Wait(2),
    ];
    let second = [Step::Send("Thanks."), Step::Wait(3)];
    let replies = [Reply::Scan, Reply::Text("Welcome.")];
    let whole = uninterrupted(
        DESK,
        &replies,
        &[first.as_slice(), second.as_slice()].concat(),
    )
    .await;
    let drop = whole
        .records
        .iter()
        .position(|(_, _, kind, payload)| *kind == "answer" && payload == "Dropped")
        .unwrap();
    let requested_later = whole.records[drop..]
        .iter()
        .filter(|(_, _, _, payload)| payload["Vfs"].get("call").is_some())
        .count();
    assert_eq!(
        (
            &whole.records[drop - 2].3["Vfs"]["op"],
            whole.records[drop - 1].3.get("VfsReceipt").is_some(),
            requested_later
        ),
        (&json!({ "Exists": { "path": "/note.md" } }), true, 0)
    );

    let phase = Phase::journaled(&path, DESK, &replies[..1]).await;
    phase.play(&first).await;
    phase.cut().await;

    let phase = Phase::journaled(&path, DESK, &replies[1..]).await;
    phase.replayed().await;
    assert_eq!(phase.requests(), 0);
    phase.play(&second).await;
    let after = phase.cut().await;

    assert_eq!(after.requests[..], whole.requests[1..]);
    assert_eq!(journal(&path).await, whole.records);
    remove(&path);
}

#[tokio::test]
async fn a_stop_seen_after_a_step_beside_another_tasks_round_drops_that_round_again() {
    let path = journal_path("stopped_after_step");
    let replies = [
        Reply::Held("Slow answer."),
        Reply::Read,
        Reply::Text("Done."),
    ];
    let phase = Phase::journaled(&path, TASKS, &replies).await;
    phase
        .play(&[
            Step::Wait(1),
            Step::StopOn(|record| record.payload["kind"] == "assistant_tool_calls"),
            Step::Send("Hello."),
            Step::Wait(2),
        ])
        .await;
    phase.cut().await;

    assert_eq!(resume_failure(&path, TASKS).await, None);
    remove(&path);
}

#[tokio::test]
async fn a_stop_seen_before_a_step_after_an_inline_store_answer_drops_the_same_round_again() {
    let path = journal_path("stopped_before_step");
    let replies = [Reply::Held("Slow answer."), Reply::Text("Hi.")];
    let phase = Phase::journaled(&path, TASKS, &replies).await;
    phase
        .play(&[
            Step::StopOn(|record| {
                (record.task_id.as_str(), record.task_seq, &record.payload)
                    == ("0", 9, &json!({ "Vfs": { "Ok": "Unit" } }))
            }),
            Step::Wait(1),
            Step::Send("Hello."),
            Step::Wait(2),
        ])
        .await;
    phase.cut().await;

    assert_eq!(resume_failure(&path, TASKS).await, None);
    remove(&path);
}

#[tokio::test]
async fn a_surviving_call_that_panics_right_after_a_stop_replays_its_failure_after_the_note() {
    let path = journal_path("burst");
    let phase = Phase::journaled(&path, BURSTS, &[]).await;
    phase
        .play(&[
            Step::StopOn(|record| record.payload == json!("Timer")),
            Step::Wait(1),
        ])
        .await;
    phase.cut().await;
    let failed = journal(&path)
        .await
        .iter()
        .position(|(task, _, kind, payload)| {
            task == "0.0"
                && *kind == "answer"
                && *payload
                    == json!({
                        "ToolCall": {
                            "Err": {
                                "kind": "internal",
                                "message": "the tool call panicked",
                            }
                        }
                    })
        })
        .unwrap();

    assert_eq!(
        (stops(&path), resume_failure(&path, BURSTS).await),
        (Vec::from([(i64::try_from(failed).unwrap(), 0)]), None)
    );
    remove(&path);
}

#[tokio::test]
async fn a_stop_the_host_raises_during_a_replay_is_refused_and_never_stored() {
    let path = journal_path("host_stop_in_replay");
    let replies = [Reply::Held("Slow answer."), Reply::Text("Hi.")];
    let phase = Phase::journaled(&path, TASKS, &replies).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Hello."), Step::Wait(2)])
        .await;
    phase.cut().await;
    let resumed = Phase::journaled(&path, TASKS, &replies).await;
    resumed
        .play(&[Step::StopOn(|record| {
            record.payload == json!({ "Timer": { "seconds": 0.05 } })
        })])
        .await;
    let (report, _) = resumed.ended().await;
    let refused = report.is_err_and(|error| error.code == ErrorCode::RecorderFailed);

    assert_eq!(
        (refused, stops(&path), resume_failure(&path, TASKS).await),
        (true, Vec::new(), None)
    );
    remove(&path);
}

#[tokio::test]
async fn a_stop_that_lands_as_one_of_two_parallel_calls_asks_drops_both_again() {
    for at in [14, 15, 16, 17] {
        let path = journal_path(&format!("stopped_two_asking_{at}"));
        let phase =
            Phase::journaled(&path, DESK, &[Reply::ScanTwiceAt(at), Reply::Text("Done.")]).await;
        phase
            .play(&[
                Step::Wait(1),
                Step::Send("Scan the notes."),
                Step::StopOnScan,
                Step::Wait(2),
            ])
            .await;
        phase.cut().await;

        assert_eq!((at, resume_failure(&path, DESK).await), (at, None));
        remove(&path);
    }
}

#[tokio::test]
async fn a_stop_that_lands_as_a_call_asks_beside_another_tasks_round_drops_both_again() {
    let path = journal_path("stopped_asking_beside");
    let replies = [
        Reply::Held("Slow answer."),
        Reply::ScanAt(31),
        Reply::Text("Done."),
    ];
    let phase = Phase::journaled(&path, TASKS, &replies).await;
    phase
        .play(&[
            Step::Wait(1),
            Step::Send("Scan the notes."),
            Step::StopOnScan,
            Step::Wait(2),
        ])
        .await;
    phase.cut().await;

    assert_eq!(resume_failure(&path, TASKS).await, None);
    remove(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stops_at_any_instant_of_a_two_task_run_on_four_threads_replay() {
    let mut failures = Vec::new();
    for round in 0..80_u64 {
        let path = journal_path(&format!("stopped_anytime_{round}"));
        let replies = [
            Reply::Held("Slow answer."),
            Reply::Read,
            Reply::Text("Done."),
        ];
        let phase = Phase::journaled(&path, TASKS, &replies).await;
        phase
            .play(&[
                Step::Wait(1),
                Step::Send("Hello."),
                Step::StopAfter(Duration::from_micros(round * 40)),
                Step::Wait(2),
            ])
            .await;
        phase.cut().await;
        if let Some(failure) = resume_failure(&path, TASKS).await {
            failures.push((round, failure));
        }
        remove(&path);
    }
    assert_eq!(failures, []);
}

#[tokio::test]
async fn a_stop_and_its_dropped_answers_are_an_indivisible_replay_boundary() {
    let scanning: &[Step] = &[
        Step::Wait(1),
        Step::Send("Scan the notes."),
        Step::StopOnScan,
        Step::Wait(2),
    ];
    let storing: &[Step] = &[
        Step::StopOn(|record| {
            (record.task_id.as_str(), record.task_seq, &record.payload)
                == ("0", 9, &json!({ "Vfs": { "Ok": "Unit" } }))
        }),
        Step::Wait(1),
        Step::Send("Hello."),
        Step::Wait(2),
    ];
    let timing: &[Step] = &[
        Step::StopOn(|record| record.payload == json!("Timer")),
        Step::Wait(1),
        Step::Send("Hello."),
        Step::Wait(2),
    ];
    let scenarios = [
        (
            DESK,
            Vec::from([Reply::ScanTwiceAt(15), Reply::Text("Done.")]),
            scanning,
        ),
        (
            TASKS,
            Vec::from([Reply::Held("Slow answer."), Reply::Text("Hi.")]),
            storing,
        ),
        (
            TASKS,
            Vec::from([Reply::Held("Slow answer."), Reply::Text("Hi.")]),
            timing,
        ),
    ];
    let mut failures = Vec::new();
    for (scenario, (source, replies, steps)) in scenarios.iter().enumerate() {
        for past in 0..4 {
            let path = journal_path(&format!("cut_after_stop_{scenario}_{past}"));
            let phase = Phase::journaled(&path, source, replies).await;
            phase.play(steps).await;
            phase.cut().await;
            let whole = journal(&path).await;
            let (after, dropped) = stops(&path)[0];
            let connection = connect(&path);
            let cut = after + past;
            connection
                .execute("DELETE FROM records WHERE seq >= ?1", [cut])
                .unwrap();
            connection
                .execute("DELETE FROM stops WHERE position > ?1", [cut])
                .unwrap();
            drop(connection);

            let cut = usize::try_from(cut).unwrap();
            let end = usize::try_from(after + dropped).unwrap();
            let prefix = &whole[..cut];
            assert!(
                whole[usize::try_from(after).unwrap()..end]
                    .iter()
                    .all(|(_, _, kind, payload)| *kind == "answer" && payload == "Dropped")
            );
            let open = prefix.iter().any(|(task, seq, kind, payload)| {
                *kind == "effect"
                    && (payload.get("ToolCall").is_some() || payload.get("Vfs").is_some())
                    && !prefix
                        .iter()
                        .any(|(other, n, kind, _)| *kind == "answer" && (task, seq) == (other, n))
            });
            if cut < end || open {
                let history = Journal::open(&path).await.unwrap();
                let error = history.resume(RunId::from_raw(1)).await.unwrap_err();
                let JournalError::Corrupt(detail) = error else {
                    panic!("{error}")
                };
                let reason = if cut < end {
                    "incomplete stop and drop group"
                } else {
                    "unanswered tool call or file operation"
                };
                assert!(
                    detail.contains(&format!(
                        "unsafe replay cutoff at record {cut}: {reason}; nearest safe position: "
                    )),
                    "{detail}"
                );
                assert_eq!(journal(&path).await, prefix);
                drop(history);
                remove(&path);
                continue;
            }
            let failure = resume_failure(&path, source).await;
            let resumed = journal(&path).await;
            if failure.is_some() || resumed.get(..cut) != Some(prefix) {
                failures.push((scenario, past, failure));
            }
            remove(&path);
        }
    }
    assert_eq!(failures, []);
}

#[tokio::test]
async fn a_stop_that_drops_nothing_beside_a_call_that_survives_it_replays_that_calls_answer_after_the_stop()
 {
    let path = journal_path("survivor_beside_stop");
    let phase = Phase::journaled(&path, KEEPS, &[]).await;
    phase
        .play(&[
            Step::StopOn(|record| record.payload == json!("Timer")),
            Step::Wait(1),
        ])
        .await;
    phase.cut().await;
    let whole = journal(&path).await;
    let kept = whole
        .iter()
        .position(|(_, _, kind, payload)| {
            *kind == "answer" && payload["ToolCall"]["Ok"]["text"] == "Kept."
        })
        .unwrap();
    let noted = stops(&path);

    let failure = resume_failure(&path, KEEPS).await;
    assert_eq!(
        (noted, failure, journal(&path).await),
        (Vec::from([(i64::try_from(kept).unwrap(), 0)]), None, whole)
    );
    remove(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn a_hard_link_to_a_journal_in_use_is_refused_in_the_same_process() {
    let path = journal_path("hard_linked");
    let phase = Phase::journaled(&path, DESK, &[Reply::Stuck]).await;
    phase.play(&[Step::Send("Hello."), Step::Started(1)]).await;
    phase.cut().await;
    let first = Phase::journaled(&path, DESK, &[Reply::Stuck]).await;
    first.replayed().await;

    let linked = path.with_extension("linked");
    fs::hard_link(&path, &linked).unwrap();
    let through = Journal::open(&linked).await.unwrap();
    let (run, _) = through.unfinished().await.unwrap().unwrap();
    let resumed = through
        .resume(run)
        .await
        .map(drop)
        // lint-allow(flattened-error): test asserts exact rendered error text
        .map_err(|error| error.to_string());
    first.cut().await;
    drop(through);
    let mut linked_lock = linked.clone().into_os_string();
    linked_lock.push("-lck");
    fs::remove_file(&linked).unwrap();
    // lint-allow(drop-call-result): best-effort removal of optional sidecar lock file
    let _ = fs::remove_file(linked_lock);

    assert_eq!(
        resumed,
        Err("journal: another session writes to this journal".to_owned())
    );
    remove(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn a_second_session_on_a_journal_in_use_is_refused_before_it_writes() {
    let path = journal_path("in_use");
    let phase = Phase::journaled(&path, DESK, &[Reply::Stuck]).await;
    phase.play(&[Step::Send("Hello."), Step::Started(1)]).await;
    phase.cut().await;
    let before = journal(&path).await;
    let first = Phase::journaled(&path, DESK, &[Reply::Stuck]).await;
    first.replayed().await;

    let linked = path.with_extension("linked");
    symlink(&path, &linked).unwrap();
    let journal_again = Journal::open(&linked).await.unwrap();
    let (run, _) = journal_again.unfinished().await.unwrap().unwrap();
    let resumed = journal_again
        .resume(run)
        .await
        .map(drop)
        // lint-allow(flattened-error): test asserts exact rendered error text
        .map_err(|error| error.to_string());
    let abandoned = journal_again
        .abandon(run, "abandoned while in use")
        .await
        // lint-allow(flattened-error): test asserts exact rendered error text
        .map_err(|error| error.to_string());
    let beside = started(&path, DESK)
        .await
        .map(drop)
        // lint-allow(flattened-error): test asserts exact rendered error text
        .map_err(|error| error.to_string());
    first.cut().await;
    fs::remove_file(&linked).unwrap();

    let in_use = "journal: another session writes to this journal";
    assert_eq!(
        (resumed, abandoned, beside, journal(&path).await),
        (
            Err(in_use.to_owned()),
            Err(in_use.to_owned()),
            Err(format!(
                "the run could not be recorded: the run recorder failed: {in_use}"
            )),
            before
        )
    );
    remove(&path);
}

#[tokio::test]
async fn a_resumed_session_holds_its_journal_from_its_runs_start_and_only_as_it_read_it() {
    let path = journal_path("read_then_changed");
    let phase = Phase::journaled(&path, DESK, &[Reply::Text("Hello there.")]).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Hello."), Step::Wait(2)])
        .await;
    phase.cut().await;
    let journal_again = Journal::open(&path).await.unwrap();
    let (run, _) = journal_again.unfinished().await.unwrap().unwrap();
    let idle = journal_again.resume(run).await.unwrap();

    let second = Phase::journaled(&path, DESK, &[Reply::Text("Hello again.")]).await;
    second.replayed().await;
    second.play(&[Step::Send("Again."), Step::Wait(3)]).await;
    second.cut().await;
    let watcher = idle.clone();
    let stale = run_to_end(idle, DESK)
        .await
        .map(drop)
        // lint-allow(flattened-error): test asserts exact rendered error text
        .map_err(|error| error.to_string());
    let settled = timeout(Duration::from_secs(1), watcher.replayed()).await;

    assert_eq!(
        (settled, stale),
        (
            Ok(false),
            Err(format!(
                "the run could not be recorded: the run recorder failed: journal: run {} changed after this session read it, so resume it again",
                run.get()
            ))
        )
    );
    drop(watcher);
    drop(journal_again);
    remove(&path);
}

#[tokio::test]
async fn a_resumed_session_is_stale_if_the_launch_label_changed_after_it_read_the_row() {
    let path = journal_path("label_since_read");
    let phase = Phase::journaled(&path, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;
    let journal_again = Journal::open(&path).await.unwrap();
    let (run, _) = journal_again.unfinished().await.unwrap().unwrap();
    let idle = journal_again.resume(run).await.unwrap();
    let connection = connect(&path);
    let changed = connection
        .execute(
            "UPDATE runs SET model = 'other-model' WHERE run_id = 1 AND model IS NULL",
            [],
        )
        .unwrap();
    drop(connection);

    let refused = run_to_end(idle, DESK)
        .await
        .map(drop)
        .map_err(|error| error.message);
    assert_eq!(
        (changed, refused),
        (
            1,
            Err("the run could not be recorded: the run recorder failed: journal: run 1 changed after this session read it, so resume it again".to_owned())
        )
    );
    drop(journal_again);
    remove(&path);
}

#[tokio::test]
async fn a_resume_the_harness_refuses_before_any_record_settles_its_replay_as_diverged() {
    let path = journal_path("refused_before_records");
    let phase = Phase::journaled(&path, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;
    let connection = connect(&path);
    connection
        .execute(
            "INSERT INTO stops (run_id, position, ordinal, place, dropped) VALUES (1, 0, 1, 'after_step', 0)",
            [],
        )
        .unwrap();
    drop(connection);
    let journal_again = Journal::open(&path).await.unwrap();
    let (run, _) = journal_again.unfinished().await.unwrap().unwrap();
    let session = journal_again.resume(run).await.unwrap();

    let refused = run_to_end(session.clone(), DESK)
        .await
        .map(drop)
        .map_err(|error| error.message);
    let settled = timeout(Duration::from_secs(1), session.replayed()).await;
    assert_eq!(
        (refused, settled),
        (
            Err("the run could not be recorded: the run differs from the stop it was given at check 1 after_step after record 0, which reached 0 effects: the loop was at check 1 before_step after record 0".to_owned()),
            Ok(false)
        )
    );
    drop(session);
    drop(journal_again);
    remove(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn a_journal_opened_through_a_link_once_its_writer_closed_holds_the_same_run() {
    let path = journal_path("linked_after");
    let phase = Phase::journaled(&path, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;
    let whole = journal(&path).await;
    let linked = path.with_extension("linked");
    symlink(&path, &linked).unwrap();

    let through = unfinished(&linked).await;
    fs::remove_file(&linked).unwrap();
    assert_eq!((through, journal(&path).await), (Some(1), whole));
    remove(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reads_through_the_sessions_journal_never_hold_up_its_first_round() {
    let path = journal_path("busy_reads");
    let journal = Journal::open(&path).await.unwrap();
    let session = journal.start(Launch {
        prompt: "desk.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    });
    let reading = Arc::new(AtomicBool::new(true));
    let readers = (0..2)
        .map(|_| {
            let (journal, reading) = (journal.clone(), Arc::clone(&reading));
            tokio::spawn(async move {
                while reading.load(Ordering::SeqCst) {
                    let _ = journal.records(RunId::from_raw(1)).await;
                }
            })
        })
        .collect::<Vec<_>>();

    let ran = timeout(
        Duration::from_secs(5),
        harness_of(&session, INFERS).unwrap().run(),
    )
    .await
    .map(|report| report.is_ok());
    reading.store(false, Ordering::SeqCst);
    for reader in readers {
        reader.await.unwrap();
    }

    assert_eq!(ran, Ok(true));
    drop(session);
    drop(journal);
    remove(&path);
}

#[tokio::test]
async fn a_session_that_has_a_run_refuses_to_make_or_begin_another() {
    let path = journal_path("begun_twice");
    let session = Journal::open(&path).await.unwrap().start(Launch {
        prompt: "desk.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    });
    let first = run_to_end(session.clone(), DONE)
        .await
        .map(|report| report.result)
        // lint-allow(flattened-error): test asserts exact rendered error text
        .map_err(|error| error.to_string());
    let records = records_of(&path).await;

    let made = harness_of(&session, DONE)
        .map(drop)
        .map_err(|error| error.message);
    let begun = direct_harness(&session, DONE)
        .run()
        .await
        .map(drop)
        .map_err(|error| error.message);
    let one_run = "journal: a session makes one Harness and begins one run, so start or resume another session";
    assert_eq!(
        (first, made, begun, records_of(&path).await),
        (
            Ok(Ok("Done.".to_owned())),
            Err(format!("the run recorder failed: {one_run}")),
            Err(format!(
                "the run could not be recorded: the run recorder failed: {one_run}"
            )),
            records
        )
    );
    drop(session);
    remove(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn a_journal_made_through_a_link_to_a_missing_file_keeps_its_run_in_that_file() {
    let path = journal_path("dangling_link");
    let linked = path.with_extension("linked");
    symlink(&path, &linked).unwrap();
    let phase = Phase::journaled(&linked, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;

    let through = (unfinished(&linked).await, unfinished(&path).await);
    fs::remove_file(&linked).unwrap();
    assert_eq!(through, (Some(1), Some(1)));
    remove(&path);
}

#[tokio::test]
async fn a_new_run_is_refused_while_the_journals_latest_run_is_unfinished() {
    let path = journal_path("hidden_run");
    let phase = Phase::journaled(&path, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;
    let before = journal(&path).await;

    let refused = started(&path, DESK)
        .await
        .map(drop)
        .map_err(|error| error.message);
    assert_eq!(
        (refused, journal(&path).await),
        (
            Err("the run could not be recorded: the run recorder failed: journal: run 1 is unfinished, so resume or abandon it before a new run begins".to_owned()),
            before
        )
    );
    remove(&path);
}

#[tokio::test]
async fn a_second_run_on_a_resumed_session_is_refused_and_leaves_the_first_one_as_it_was() {
    let path = journal_path("second_beside_first");
    let phase = Phase::journaled(&path, DESK, &[Reply::Text("Hello there.")]).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Hello."), Step::Wait(2)])
        .await;
    phase.cut().await;
    let journal_again = Journal::open(&path).await.unwrap();
    let (run, _) = journal_again.unfinished().await.unwrap().unwrap();
    let before = journal_again.stored_records(run).await.unwrap();
    let session = journal_again.resume(run).await.unwrap();
    // Session::setup is sufficient even when the Host builds its own Harness.
    let first = tokio::spawn(direct_harness(&session, DESK).run());
    let replayed = timeout(Duration::from_secs(10), session.replayed())
        .await
        .unwrap();

    let second = direct_harness(&session, DESK)
        .run()
        .await
        .map(drop)
        .map_err(|error| error.message);
    let still = session.replayed().await;
    assert!(!first.is_finished());
    assert!(matches!(
        journal_again.resume(run).await,
        Err(JournalError::InUse)
    ));
    first.abort();
    let _ = first.await;
    assert_eq!(journal_again.stored_records(run).await.unwrap(), before);
    assert_eq!(
        (replayed, second, still),
        (
            true,
            Err("the run could not be recorded: the run recorder failed: journal: a session makes one Harness and begins one run, so start or resume another session".to_owned()),
            true
        )
    );
    drop(session);
    drop(journal_again);
    remove(&path);
}

#[tokio::test]
async fn a_stop_note_of_the_wrong_type_refuses_the_resume_as_a_corrupt_row() {
    let path = journal_path("corrupt_stop");
    let phase = Phase::journaled(&path, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;
    let connection = connect(&path);
    connection
        .execute(
            "INSERT INTO stops (run_id, position, ordinal, place, dropped) VALUES (1, 'abc', 1, 'waiting', 0)",
            [],
        )
        .unwrap();
    drop(connection);

    let journal_again = Journal::open(&path).await.unwrap();
    let (run, _) = journal_again.unfinished().await.unwrap().unwrap();
    let refused = journal_again
        .resume(run)
        .await
        .map(drop)
        // lint-allow(flattened-error): test asserts exact rendered error text
        .map_err(|error| error.to_string());
    assert!(
        refused.as_ref().is_err_and(|message| {
            message.starts_with(
                "journal: corrupt row: expected the position of a stop as stored, found a value of another type:",
            )
        }),
        "{refused:?}"
    );
    drop(journal_again);
    remove(&path);
}

#[tokio::test]
async fn a_gap_in_the_records_seq_refuses_the_resume_as_a_corrupt_row() {
    let path = journal_path("seq_gap");
    let phase = Phase::journaled(&path, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;
    let connection = connect(&path);
    for shift in [
        "UPDATE records SET seq = seq + 1000 WHERE seq >= 1",
        "UPDATE records SET seq = seq - 999 WHERE seq >= 1000",
    ] {
        connection.execute(shift, []).unwrap();
    }
    drop(connection);

    let journal_again = Journal::open(&path).await.unwrap();
    let (run, _) = journal_again.unfinished().await.unwrap().unwrap();
    let refused = journal_again
        .resume(run)
        .await
        .map(drop)
        // lint-allow(flattened-error): test asserts exact rendered error text
        .map_err(|error| error.to_string());
    assert_eq!(
        refused,
        Err("journal: corrupt row: expected the records' seq to count from 0 without a gap, found 2 at record 1".to_owned())
    );
    drop(journal_again);
    remove(&path);
}

#[tokio::test]
async fn an_in_memory_journal_refuses_an_abandon_while_its_session_runs() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let launch = Launch {
        prompt: "desk.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    };
    let session = journal.start(launch);
    let running = tokio::spawn(harness_of(&session, DESK).unwrap().run());
    let run = timeout(Duration::from_secs(10), async {
        loop {
            if let Some((run, _)) = journal.unfinished().await.unwrap() {
                break run;
            }
            yield_now().await;
        }
    })
    .await
    .unwrap();
    let abandoned = journal
        .abandon(run, "abandoned while in use")
        .await
        // lint-allow(flattened-error): test asserts exact rendered error text
        .map_err(|error| error.to_string());
    running.abort();

    assert_eq!(
        abandoned,
        Err("journal: another session writes to this journal".to_owned())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_journal_path_that_is_not_a_regular_file_is_refused_without_blocking() {
    let path = journal_path("fifo");
    let made = Command::new("mkfifo").arg(&path).status().unwrap();
    let (sent, received) = mpsc::channel();
    let fifo = path.clone();
    thread::spawn(move || {
        let executor = runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let opened = executor.block_on(Journal::open(&fifo));
        let _ = sent.send(
            opened
                .map(drop)
                // lint-allow(flattened-error): test asserts exact error and source display text
                .map_err(|error| (error.to_string(), error.source().map(ToString::to_string))),
        );
    });
    let opened = received.recv_timeout(Duration::from_secs(5));
    let context = format!("journal file: resolve {}", path.display());
    remove(&path);

    assert_eq!(
        (made.success(), opened),
        (
            true,
            Ok(Err((
                context,
                Some("journal path is not a regular file".to_owned())
            )))
        )
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_journal_path_that_is_not_utf8_is_refused_before_any_file_is_made() {
    let beside = journal_path("not_utf8");
    let path = beside.with_file_name(OsStr::from_bytes(b"\xffjournal.db"));
    let refused = Journal::open(&path)
        .await
        .map(drop)
        // lint-allow(flattened-error): test asserts exact rendered error text
        .map_err(|error| error.to_string());
    let made = fs::read_dir(beside.parent().unwrap()).unwrap().count();
    remove(&beside);

    assert_eq!(
        (refused, made),
        (Err(format!("journal file: open {}", path.display())), 0)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_path_that_only_starts_like_memory_is_a_locked_file_journal() {
    let name = format!(":memory:locked-{}", process::id());
    let _removed = Removed(Vec::from([
        name.clone(),
        format!("{name}-wal"),
        format!("{name}-lck"),
    ]));
    let path = Path::new(&name);
    let first = Phase::journaled(path, DESK, &[]).await;
    first.play(&[Step::Wait(1)]).await;
    let beside = started(path, DESK)
        .await
        .map(drop)
        // lint-allow(flattened-error): test asserts exact rendered error text
        .map_err(|error| error.to_string());
    first.cut().await;

    assert_eq!(
        (path.exists(), beside),
        (
            true,
            Err("the run could not be recorded: the run recorder failed: journal: another session writes to this journal".to_owned())
        )
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_journal_whose_name_leaves_room_only_for_the_wal_suffix_runs() {
    let beside = journal_path("long_name");
    // SQLite reserves 8 bytes for its `-journal` sidecar suffix, leaving 247 bytes of NAME_MAX (255).
    let path = beside.with_file_name(format!("{}.db", "j".repeat(244)));
    let phase = Phase::journaled(&path, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;
    let left = unfinished(&path).await;
    remove(&beside);

    assert_eq!(left, Some(1));
}

#[tokio::test]
async fn an_in_memory_journal_runs_and_leaves_no_file() {
    let phase = Phase::journaled(Path::new(":memory:"), DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;
    assert_eq!(
        [":memory:", ":memory:-wal", ":memory:-lck"].map(|name| Path::new(name).exists()),
        [false; 3]
    );
}

#[tokio::test]
async fn a_stop_note_the_run_never_reaches_refuses_the_resume_at_its_record() {
    let path = journal_path("unreached_stop");
    let phase = Phase::journaled(&path, DESK, &[Reply::Text("Hello there.")]).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Hello."), Step::Wait(2)])
        .await;
    phase.cut().await;
    let before = journal(&path).await;
    let at = before
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, (_, _, kind, _))| *kind == "event")
        .map(|(at, _)| at)
        .expect("the run records an event after its first record");
    let connection = connect(&path);
    connection
        .execute(
            "INSERT INTO stops (run_id, position, ordinal, place, dropped) VALUES (1, ?1, 9, 'waiting', 0)",
            [i64::try_from(at).unwrap()],
        )
        .unwrap();
    drop(connection);

    let failure = resume_failure(&path, DESK).await;
    assert_eq!(
        (
            failure.as_deref().and_then(|failure| failure.split(": the run produced").next()),
            journal(&path).await
        ),
        (
            Some(format!(
                "the run could not be recorded: the run recorder failed: replay diverged at record {at} of run 1"
            ))
            .as_deref(),
            before
        )
    );
    remove(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_handle_reads_the_journal_while_its_run_appends() {
    let path = journal_path("second_handle");
    let phase = Phase::journaled(
        &path,
        DESK,
        &[Reply::Read, Reply::Text("Friday."), Reply::Text("Bye.")],
    )
    .await;
    phase.play(&[Step::Wait(1)]).await;
    let reading = Arc::new(AtomicBool::new(true));
    let reader = tokio::spawn({
        let path = path.clone();
        let reading = Arc::clone(&reading);
        async move {
            let main = TaskId::from(ChainId::root()).to_string();
            let mut reads = 0;
            while reading.load(Ordering::SeqCst) {
                let journal = Journal::open(&path).await?;
                let (run, _) = journal.unfinished().await?.ok_or("no unfinished run")?;
                journal.first_event(run, &main, "inbox_message").await?;
                reads += 1;
            }
            Ok::<_, Box<dyn Error + Send + Sync>>(reads)
        }
    });
    phase
        .play(&[
            Step::Send("What do the notes say?"),
            Step::Wait(2),
            Step::Send("Thanks."),
            Step::Wait(3),
        ])
        .await;
    reading.store(false, Ordering::SeqCst);
    let reads = reader.await.unwrap().unwrap();
    phase.cut().await;

    assert_ne!(reads, 0);
    remove(&path);
}

#[tokio::test]
async fn an_abandoned_run_is_closed_and_the_next_start_is_a_new_run() {
    let path = journal_path("abandoned");
    let phase = Phase::journaled(&path, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;
    assert_eq!(unfinished(&path).await, Some(1));

    let journal = Journal::open(&path).await.unwrap();
    assert_eq!(
        journal
            .abandon(RunId::from_raw(9), "abandoned by the operator")
            .await
            .map_err(|error| error.to_string()),
        Err("journal: unknown run 9".to_owned())
    );
    journal
        .abandon(RunId::from_raw(1), "abandoned by the operator")
        .await
        .unwrap();
    assert_eq!(unfinished(&path).await, None);

    let phase = Phase::journaled(&path, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;
    assert_eq!(unfinished(&path).await, Some(2));
    drop(journal);
    remove(&path);
}

#[tokio::test(start_paused = true)]
async fn a_replay_that_waits_for_a_record_the_run_never_makes_ends_the_run_after_its_stall_timeout()
{
    let path = journal_path("stalled");
    let phase = Phase::journaled(&path, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    phase.cut().await;
    let recorded = journal(&path).await.len();
    let connection = connect(&path);
    connection
        .execute(
            "INSERT INTO records (run_id, seq, task_id, task_seq, kind, payload) \
             VALUES (1, ?1, '0', 999, 'event', '{\"kind\":\"never_made\"}')",
            [i64::try_from(recorded).unwrap()],
        )
        .unwrap();
    drop(connection);

    let phase = Phase::journaled(&path, DESK, &[]).await;
    phase.play(&[Step::Wait(1)]).await;
    sleep(Duration::from_secs(31)).await;
    let (report, _) = phase.ended().await;

    let error = report.unwrap_err();
    assert_eq!(
        (error.code, error.message),
        (
            ErrorCode::RecorderFailed,
            format!(
                "the run could not be recorded: the run recorder failed: replay stalled at \
                 record {recorded} of the journal's {} records of run 1: it made no progress \
                 for 30 s",
                recorded + 1
            )
        )
    );
    remove(&path);
}

#[tokio::test(start_paused = true)]
async fn resume_skips_a_catalog_lookup_that_would_outlast_the_stall_timeout() {
    let path = journal_path("slow_listing");
    let phase = Phase::journaled(&path, DESK, &[Reply::Text("Hello there.")]).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Hello."), Step::Wait(2)])
        .await;
    phase.cut().await;

    let phase = Phase::slow(&path, DESK, Duration::from_secs(31)).await;

    assert!(phase.caught_up().await);
    let replay = phase.cut().await;
    assert_eq!((replay.catalogs, replay.requests.len()), (0, 0));
    remove(&path);
}

#[tokio::test]
async fn preflight_rejects_every_cut_inside_a_tool_write_with_the_safe_positions() {
    let path = journal_path("interrupted_write_call");
    let phase = Phase::journaled(&path, DESK, &[Reply::Write, Reply::Text("Saved.")]).await;
    phase
        .play(&[Step::Wait(1), Step::Send("Save the note."), Step::Wait(2)])
        .await;
    phase.cut().await;

    let recorded = journal(&path).await;
    let tool = recorded
        .iter()
        .position(|(_, _, kind, payload)| *kind == "effect" && payload.get("ToolCall").is_some())
        .unwrap();
    let write = recorded
        .iter()
        .position(|(_, _, kind, payload)| {
            *kind == "effect" && payload.pointer("/Vfs/op/Write").is_some()
        })
        .unwrap();
    let tool_answer = recorded
        .iter()
        .position(|(_, _, kind, payload)| *kind == "answer" && payload.get("ToolCall").is_some())
        .expect("the run recorded the tool call answer");
    assert!(tool < write && write + 1 < tool_answer);
    assert_eq!(recorded[write + 1].3["VfsReceipt"]["Ok"], "Done");
    let safe = tool_answer + 1;
    let history = Journal::open(&path).await.unwrap();
    let run = RunId::from_raw(1);
    for cut in [tool, safe] {
        let fork = history
            .fork(run, ForkPoint::Record(cut), None)
            .await
            .unwrap();
        assert_eq!(fork.replayed_prefix_len(), cut);
    }
    for cut in tool + 1..safe {
        let error = history
            .fork(run, ForkPoint::Record(cut), None)
            .await
            .unwrap_err();
        let JournalError::ForkPointNotFound { run, detail } = error else {
            panic!("{error}")
        };
        assert_eq!(run, 1);
        assert_eq!(
            detail,
            format!(
                "unsafe replay cutoff at record {cut}: unanswered tool call or file operation; nearest safe positions: {tool} and {safe}"
            )
        );
    }
    assert_eq!(history.runs().await.unwrap().len(), 1);
    assert_eq!(journal(&path).await, recorded);
    drop(history);

    // Simulate a crash after the receipt, after the request, then before any file work.
    for cut in (tool + 1..safe).rev() {
        connect(&path)
            .execute(
                "DELETE FROM records WHERE run_id = 1 AND seq >= ?1",
                [i64::try_from(cut).unwrap()],
            )
            .unwrap();
        let history = Journal::open(&path).await.unwrap();
        let error = history.resume(run).await.unwrap_err();
        let JournalError::Corrupt(detail) = error else {
            panic!("{error}")
        };
        assert_eq!(
            detail,
            format!(
                "run 1: unsafe replay cutoff at record {cut}: unanswered tool call or file operation; nearest safe position: {tool}"
            )
        );
        assert_eq!(journal(&path).await, recorded[..cut]);
        assert_eq!(unfinished(&path).await, Some(1));
    }
    remove(&path);
}

#[tokio::test]
async fn open_existing_returns_none_without_mutating_missing_zero_byte_or_partial_files() {
    let missing = journal_path("open_existing_missing");
    assert!(Journal::open_existing(&missing).await.unwrap().is_none());
    assert!(!missing.exists());
    remove(&missing);

    let empty = journal_path("open_existing_empty");
    fs::write(&empty, b"").unwrap();
    let empty_before = fs::metadata(&empty).unwrap();
    assert!(Journal::open_existing(&empty).await.unwrap().is_none());
    let empty_after = fs::metadata(&empty).unwrap();
    assert_eq!(
        (empty_after.len(), empty_after.modified().ok()),
        (0, empty_before.modified().ok())
    );
    remove(&empty);

    let partial = journal_path("open_existing_partial");
    let connection = connect(&partial);
    connection
        .execute("CREATE TABLE runs (run_id INTEGER PRIMARY KEY)", [])
        .unwrap();
    drop(connection);
    let partial_before = fs::metadata(&partial).unwrap();
    assert!(Journal::open_existing(&partial).await.unwrap().is_none());
    let partial_after = fs::metadata(&partial).unwrap();
    assert_eq!(
        (partial_after.len(), partial_after.modified().ok()),
        (partial_before.len(), partial_before.modified().ok())
    );
    let check_conn = connect(&partial);
    let present: i64 = check_conn
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name IN ('runs', 'records', 'stops')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(present, 1);
    drop(check_conn);
    remove(&partial);
}

#[tokio::test]
async fn dropping_the_harness_releases_the_journal_lock_while_session_remains_alive() {
    let path = journal_path("lock_released_with_session_alive");
    let journal = Journal::open(&path).await.unwrap();
    let session = journal.start(Launch {
        prompt: "desk.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    });
    let first = harness_of(&session, DONE)
        .unwrap()
        .run()
        .await
        .map(|report| report.result);
    let second = started(&path, DONE).await.map(|report| report.result);
    drop(session);
    drop(journal);

    assert_eq!((first.is_ok(), second.is_ok()), (true, true));
    remove(&path);
}

async fn resume_failure(path: &Path, source: &'static str) -> Option<String> {
    failure_of(Phase::journaled(path, source, &[]).await).await
}

async fn failure_of(phase: Phase) -> Option<String> {
    let caught_up = timeout(Duration::from_secs(45), phase.caught_up())
        .await
        .unwrap();
    if caught_up {
        phase.cut().await;
        return None;
    }
    let (report, _) = phase.ended().await;
    Some(match report {
        Ok(report) => format!("{:?}", report.result),
        Err(error) => error.message,
    })
}

fn connect(path: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(path).unwrap()
}

fn stops(path: &Path) -> Vec<(i64, i64)> {
    let connection = connect(path);
    let mut stmt = connection
        .prepare("SELECT position, dropped FROM stops ORDER BY position, ordinal")
        .unwrap();
    stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

async fn records_of(path: &Path) -> usize {
    let journal = Journal::open(path).await.unwrap();
    journal.records(RunId::from_raw(1)).await.unwrap().len()
}

const INFERS: &str = concat!(
    "---\nname: desk\ndescription: Asks the model once\nrunvil: 0\n",
    "---\n\n## Only\n\n```lua\n",
    "return models.infer('hi')\n",
    "```\n",
);

#[cfg(unix)]
struct Removed(Vec<String>);

#[cfg(unix)]
impl Drop for Removed {
    fn drop(&mut self) {
        for name in &self.0 {
            // lint-allow(drop-call-result): best-effort test fixture cleanup in Drop
            let _ = fs::remove_file(name);
        }
    }
}
