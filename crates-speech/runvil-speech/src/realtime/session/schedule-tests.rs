//! Revision and window timing tests.
use std::ops::Range;

use serde_json::Value;
use speech_engine::DecodeOutput;

use super::{InterimTaskOutput, Session, sample_millis};
use crate::realtime::registry::SessionRegistry;
use crate::realtime::session::InterimEpoch;

#[path = "schedule-tests-interim.rs"]
mod interim;

#[test]
fn sample_milliseconds_are_exact_across_the_prior_multiplication_overflow() {
    assert_eq!(sample_millis(18_446_744_073_709_550), 1_152_921_504_606_846);
    assert_eq!(sample_millis(18_446_744_073_709_551), 1_152_921_504_606_846);
    assert_eq!(sample_millis(18_446_744_073_709_552), 1_152_921_504_606_847);
    assert_eq!(sample_millis(18_446_744_073_709_553), 1_152_921_504_606_847);
    assert_eq!(sample_millis(u64::MAX), 1_152_921_504_606_846_975);
}

fn append_committable(session: &mut Session) {
    session
        .append(&[0; 2_400])
        .expect("committable audio appends");
}

fn hypothesis_session() -> Session {
    let registration = SessionRegistry::default()
        .register()
        .expect("session registers");
    let mut session = Session::new(registration, None);
    append_committable(&mut session);
    session
}
fn accept_event(
    session: &mut Session,
    epoch: InterimEpoch,
    window: Range<u64>,
    transcript: &str,
) -> Option<Value> {
    let item_id = session.input().expect("input exists").item_id().to_owned();
    session
        .accept_scheduled_interim(InterimTaskOutput::Decode {
            epoch,
            item_id,
            segment_start: 0,
            audio_start: window.start,
            audio_end: window.end,
            transcript: Ok(DecodeOutput::new(transcript)),
        })
        .expect("interim is accepted")
        .map(|event| serde_json::to_value(event).expect("hypothesis serializes"))
}

fn accept(
    session: &mut Session,
    epoch: InterimEpoch,
    window: Range<u64>,
    transcript: &str,
) -> Option<u64> {
    accept_event(session, epoch, window, transcript).map(|event| {
        event["revision"]
            .as_u64()
            .expect("hypothesis carries a revision")
    })
}

#[test]
fn an_unchanged_snapshot_keeps_the_current_revision() {
    let mut session = hypothesis_session();
    let epoch = session.begin_interim().expect("epoch begins");
    assert_eq!(
        accept(&mut session, epoch, 0..16_000, "alpha beta"),
        Some(1)
    );
    assert_eq!(
        accept(&mut session, epoch, 0..24_000, "alpha beta"),
        Some(2),
        "agreement half a second later moves the text from tentative to agreed"
    );
    assert_eq!(
        accept(&mut session, epoch, 0..32_000, "alpha beta"),
        Some(2)
    );
}

#[test]
fn a_suppressed_snapshot_keeps_the_revision_and_the_next_change_takes_the_next_number() {
    let mut session = hypothesis_session();
    let epoch = session.begin_interim().expect("epoch begins");
    assert_eq!(
        accept(&mut session, epoch, 0..16_000, "alpha beta"),
        Some(1)
    );
    assert_eq!(
        accept(&mut session, epoch, 8_000..24_000, "zulu yankee"),
        None,
        "a sliding window with no rebase overlap is suppressed"
    );
    assert_eq!(session.hypothesis_revision, 1);
    assert_eq!(
        accept(&mut session, epoch, 0..20_000, "alpha beta gamma"),
        Some(2)
    );
}

#[test]
fn a_new_input_after_clear_or_commit_starts_again_at_revision_one() {
    let mut session = hypothesis_session();
    let epoch = session.begin_interim().expect("epoch begins");
    assert_eq!(
        accept(&mut session, epoch, 0..16_000, "alpha beta"),
        Some(1)
    );
    session.clear().expect("input clears");

    append_committable(&mut session);
    let epoch = session.begin_interim().expect("epoch begins after clear");
    assert_eq!(
        accept(&mut session, epoch, 0..16_000, "alpha beta"),
        Some(1)
    );
    session.commit().expect("input commits");
    append_committable(&mut session);
    let epoch = session.begin_interim().expect("epoch begins after commit");
    assert_eq!(
        accept(&mut session, epoch, 0..16_000, "alpha beta"),
        Some(1)
    );
}

fn finalized_update(session: &mut Session) -> Option<Value> {
    session
        .finalized_update()
        .expect("the finalized update is composed")
        .map(|event| serde_json::to_value(event).expect("update serializes"))
}

fn record_final(session: &Session, text: &str, samples: Option<u64>) {
    session
        .input()
        .expect("input exists")
        .take()
        .record_finalized_through(text, samples);
}

#[test]
fn a_landed_final_reaches_a_hypothesis_client_without_another_interim_decode() {
    let mut session = hypothesis_session();
    let epoch = session.begin_interim().expect("epoch begins");
    assert_eq!(accept(&mut session, epoch, 0..16_000, "ask not."), Some(1));
    assert_eq!(accept(&mut session, epoch, 0..24_000, "ask not."), Some(2));
    assert_eq!(
        finalized_update(&mut session),
        None,
        "no final has landed since the last hypothesis"
    );

    record_final(&session, "Ask not.", Some(24_000));
    let event = finalized_update(&mut session).expect("the landed final is sent");
    assert_eq!(event["revision"], 3);
    assert_eq!(event["finalized"], "Ask not.");
    assert_eq!(event["agreed"], "");
    assert_eq!(
        event["tentative"], "",
        "the tentative last word is now final"
    );
    assert_eq!(
        (&event["audio_start_ms"], &event["audio_end_ms"]),
        (&Value::from(1_500), &Value::from(1_500)),
        "no window was decoded, so the span is empty at the latest window's end"
    );
    assert_eq!(
        finalized_update(&mut session),
        None,
        "each outcome is sent once"
    );
}

#[test]
fn an_outcome_that_changes_nothing_shown_sends_nothing() {
    let mut session = hypothesis_session();
    record_final(&session, "", None);
    assert_eq!(
        finalized_update(&mut session),
        None,
        "an empty take shows nothing before its first hypothesis"
    );

    let epoch = session.begin_interim().expect("epoch begins");
    assert_eq!(
        accept(&mut session, epoch, 0..16_000, "alpha beta"),
        Some(1)
    );
    record_final(&session, "", None);
    assert_eq!(finalized_update(&mut session), None);
    assert_eq!(session.hypothesis_revision, 1);
}

#[test]
fn an_unchanged_hypothesis_keeps_its_revision_for_a_new_window() {
    let mut session = hypothesis_session();
    let epoch = session.begin_interim().expect("epoch begins");
    assert_eq!(
        accept(&mut session, epoch, 0..16_000, "alpha beta"),
        Some(1)
    );
    assert_eq!(
        accept(&mut session, epoch, 0..24_000, "alpha beta"),
        Some(2)
    );
    session
        .input()
        .expect("input exists")
        .take()
        .record_finalized_through("", None);
    assert_eq!(
        accept(&mut session, epoch, 0..32_000, "alpha beta"),
        Some(2)
    );
}

#[tokio::test]
async fn finish_ready_isolates_panicking_finalization_from_other_committed_items() {
    use crate::realtime::result_mailbox::ItemResult;

    let registration = SessionRegistry::default()
        .register()
        .expect("session registers");
    let mut session = Session::new(registration, None);

    append_committable(&mut session);
    let failed_id = session
        .commit()
        .expect("first item commits")
        .item_id()
        .to_owned();
    append_committable(&mut session);
    let ok_id = session
        .commit()
        .expect("second item commits")
        .item_id()
        .to_owned();

    session
        .replace_finalization(&failed_id, async {
            panic!("simulated finalization task panic");
        })
        .expect("panicking task attaches");
    session
        .replace_finalization(&ok_id, async { Ok("second transcript".to_owned()) })
        .expect("healthy task attaches");

    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !session
            .committed
            .values()
            .all(crate::realtime::item::CommittedItem::finalization_finished)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both finalization tasks settle");

    let results = session.finish_ready().await;
    assert_eq!(results.len(), 2);
    assert!(results.iter().any(|result| matches!(
        result,
        ItemResult::Failed { item_id, failure }
            if item_id == &failed_id && !failure.diagnostic().is_empty()
    )));
    assert!(results.iter().any(|result| matches!(
        result,
        ItemResult::Completed { item_id, transcript, .. }
            if item_id == &ok_id && transcript == "second transcript"
    )));
    assert_eq!(session.committed_count(), 0);
    assert_eq!(session.finalizing_count(), 0);
    assert!(session.finish_ready().await.is_empty());
}
