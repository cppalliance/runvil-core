//! Run the actual driver and the batch path with deterministic workers.

use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

use runvil_speech::test_fixtures::{
    DecodeMode, ScriptedDecoder, ScriptedModelFactory, TranscribeError, generation_counts,
    scripted_service,
};
use runvil_speech::{CancellationToken, Error, Event, Session, Speech};
use tokio::time::{sleep, timeout};

const WAIT: Duration = Duration::from_secs(5);

fn service(interval_ms: u64) -> (Speech, ScriptedDecoder, ScriptedDecoder) {
    let interim = ScriptedDecoder::new();
    let final_pass = ScriptedDecoder::new();
    let factory = ScriptedModelFactory::new(interim.clone()).with_final(final_pass.clone());
    (
        scripted_service(factory, 15, interval_ms).expect("workers start"),
        interim,
        final_pass,
    )
}

async fn until(condition: impl Fn() -> bool) {
    timeout(WAIT, async {
        while !condition() {
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("worker reaches expected state");
}

async fn next(session: &mut Session) -> Event {
    timeout(WAIT, session.recv())
        .await
        .expect("event arrives")
        .expect("driver succeeds")
}

fn wav<T: hound::Sample + Copy>(format: hound::SampleFormat, rate: u32, samples: &[T]) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: rate,
        bits_per_sample: u16::try_from(size_of::<T>() * 8).expect("WAV bits fit"),
        sample_format: format,
    };
    let mut writer = hound::WavWriter::new(&mut bytes, spec).expect("writer builds");
    for &sample in samples {
        writer.write_sample(sample).expect("sample writes");
    }
    writer.finalize().expect("WAV finalizes");
    bytes.into_inner()
}

#[tokio::test]
async fn cancelled_preparation_stops_before_touching_the_cache() {
    let token = CancellationToken::new();
    token.cancel();
    let result = Speech::prepare(
        Path::new("unused-cache"),
        |_| panic!("already cancelled"),
        token,
    )
    .await;
    assert!(matches!(result, Err(Error::Cancelled)));
}

#[tokio::test]
async fn batch_normalizes_integers_preserves_float_and_passes_glossary_to_final_worker() {
    let (speech, interim, final_pass) = service(500);
    let int = wav(hound::SampleFormat::Int, 16_000, &[i16::MIN, 0, 16_384]);
    let float = wav(hound::SampleFormat::Float, 16_000, &[0.25_f32, -0.75]);
    final_pass.push_text("result");
    final_pass.push_text("result two");
    assert_eq!(
        speech
            .transcribe(&int, " WG21, , MCP ")
            .await
            .expect("int WAV"),
        "result"
    );
    assert_eq!(
        speech.transcribe(&float, "").await.expect("float WAV"),
        "result two"
    );
    let requests = final_pass.requests();
    assert!(interim.requests().is_empty());
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].mode(), DecodeMode::Final);
    assert_eq!(requests[0].guidance(), ["WG21", "MCP"]);
    assert_eq!(requests[0].samples(), &[-1.0, 0.0, 0.5]);
    assert!(requests[1].guidance().is_empty());
    assert_eq!(requests[1].samples(), &[0.25, -0.75]);
    let wrong_rate = wav(hound::SampleFormat::Int, 24_000, &[0_i16; 10]);
    assert!(matches!(
        speech.transcribe(&wrong_rate, "").await,
        Err(Error::UnsupportedAudio {
            sample_rate: 24_000,
            ..
        })
    ));
    assert!(matches!(
        speech.transcribe(b"bad", "").await,
        Err(Error::InvalidAudio(_))
    ));
    assert_eq!(final_pass.requests().len(), 2);
    speech.shutdown().await.expect("runtime drains");
}

#[tokio::test]
async fn capacity_errors_retain_the_worker_and_session_admission_causes() {
    let (speech, _, final_pass) = service(500);
    final_pass.push_overloaded();
    let audio = wav(hound::SampleFormat::Int, 16_000, &[8_192_i16; 256]);
    let overloaded = speech
        .transcribe(&audio, "")
        .await
        .expect_err("worker queue full");
    assert!(matches!(overloaded, Error::Capacity(_)));
    assert!(matches!(
        std::error::Error::source(&overloaded)
            .and_then(|cause| cause.downcast_ref::<TranscribeError>()),
        Some(TranscribeError::Overloaded { .. })
    ));

    let sessions: Vec<_> = (0..8)
        .map(|_| speech.listen("").expect("session admitted"))
        .collect();
    let full = speech.listen("").expect_err("session limit reached");
    assert!(matches!(full, Error::Capacity(_)));
    let cause = std::error::Error::source(&full).expect("session admission cause");
    assert_eq!(
        cause.to_string(),
        "the realtime transcription session limit is reached"
    );
    drop(sessions);
    speech.shutdown().await.expect("runtime drains");
}

#[tokio::test]
async fn clock_runs_while_capture_and_receiving_pause_and_commit_keeps_the_id() {
    let (speech, interim, final_pass) = service(30);
    interim.push_text("one two three");
    final_pass.push_text("One, two, three.");
    let mut session = speech.listen(" WG21, C++ ").expect("session");
    let id = session.append(&vec![8_192; 24_000]).await.expect("speech");
    until(|| interim.wait_for_completed(1, Duration::ZERO)).await;
    let Event::Hypothesis(update) = next(&mut session).await else {
        panic!("a hypothesis arrives first")
    };
    assert_eq!(update.take, id);
    assert_eq!(update.revision, 1);
    assert_eq!(update.audio_start_ms, 0);
    assert_eq!(update.audio_end_ms, 1_000);
    assert_eq!(update.tentative, "one two three");
    assert_eq!(interim.requests()[0].guidance(), ["WG21", "C++"]);
    assert!(
        timeout(Duration::from_millis(80), session.recv())
            .await
            .is_err()
    );
    assert_eq!(
        interim.requests().len(),
        1,
        "the same window is not resubmitted"
    );
    assert_eq!(session.commit().await.expect("commit"), id);
    let next_id = session.append(&[1; 480]).await.expect("next take");
    assert_ne!(next_id, id);
    session.clear().await.expect("clear next take");
    let Event::Completed {
        take, transcript, ..
    } = next(&mut session).await
    else {
        panic!("committed take completes")
    };
    assert_eq!(take, id);
    assert_eq!(transcript, "One, two, three.");
    assert_eq!(final_pass.requests()[0].guidance(), ["WG21", "C++"]);
    assert!(matches!(session.commit().await, Err(Error::NoInput)));
    speech.shutdown().await.expect("runtime drains");
    assert!(matches!(session.recv().await, Err(Error::Closed)));
}

#[tokio::test]
async fn clear_discards_already_queued_hypotheses_and_cancels_a_running_interim() {
    let (speech, interim, _) = service(25);
    let mut session = speech.listen("").expect("session");
    interim.push_text("discard me");
    let audio = vec![8_192; 24_000];
    session.append(&audio).await.expect("first take");
    until(|| interim.wait_for_completed(1, Duration::ZERO)).await;
    sleep(Duration::from_millis(40)).await;
    session.clear().await.expect("queued update clears");
    interim.park_next_until_cancelled(WAIT);
    session.append(&audio).await.expect("second take");
    until(|| interim.wait_for_requests(2, Duration::ZERO)).await;
    session.clear().await.expect("running update clears");
    until(|| interim.observed_cancellation()).await;
    interim.push_text("new take");
    let id = session.append(&audio).await.expect("replacement take");
    let Event::Hypothesis(update) = next(&mut session).await else {
        panic!("fresh hypothesis")
    };
    assert_eq!(update.take, id);
    assert_eq!(update.transcript, "new take");
    assert_eq!(update.revision, 1);
    speech.shutdown().await.expect("runtime drains");
}

#[tokio::test]
async fn rejected_append_preserves_all_accepted_audio_and_commit_is_retryable() {
    let (speech, _, final_pass) = service(500);
    final_pass.push_text("accepted");
    let mut session = speech.listen("").expect("session");
    let id = session.append(&[8_192; 1_200]).await.expect("first chunk");
    assert!(matches!(
        session.commit().await,
        Err(Error::TooShort { minimum_ms: 100 })
    ));
    assert_eq!(
        session
            .append(&vec![8_192; 22_800])
            .await
            .expect("second chunk"),
        id
    );
    assert!(matches!(
        session.append(&vec![1; 720_001]).await,
        Err(Error::Capacity(_))
    ));
    assert_eq!(session.commit().await.expect("prior audio commits"), id);
    let Event::Completed { take, seconds, .. } = next(&mut session).await else {
        panic!("one completion")
    };
    assert_eq!(id, take);
    assert!((seconds - 1.0).abs() < f64::EPSILON);
    speech.shutdown().await.expect("runtime drains");
}

#[tokio::test]
async fn dropping_one_session_cancels_its_commit_without_closing_other_sessions() {
    let (speech, _, final_pass) = service(500);
    let mut first = speech.listen("first").expect("first session");
    let mut second = speech.listen("second").expect("second session");
    final_pass.park_next_until_cancelled(WAIT);
    let audio = vec![8_192; 24_000];
    first.append(&audio).await.expect("first take");
    first.commit().await.expect("first commit");
    until(|| final_pass.wait_for_requests(1, Duration::ZERO)).await;
    drop(first);
    until(|| final_pass.observed_cancellation() && generation_counts(&speech) == (1, 0)).await;
    final_pass.push_text("independent");
    second.append(&audio).await.expect("second take");
    second.commit().await.expect("second commit");
    assert!(
        matches!(next(&mut second).await, Event::Completed { transcript, .. } if transcript == "independent")
    );
    assert_eq!(final_pass.requests()[1].guidance(), ["second"]);
    speech.shutdown().await.expect("runtime drains");
    assert!(final_pass.worker_dropped());
    assert!(matches!(speech.listen(""), Err(Error::Closed)));
}

#[tokio::test]
async fn shutdown_interrupts_a_running_decode_and_joins_the_worker() {
    let (speech, _, final_pass) = service(500);
    final_pass.park_next_until_cancelled(WAIT);
    let task = tokio::spawn({
        let speech = speech.clone();
        async move {
            let audio = wav(hound::SampleFormat::Int, 16_000, &[12_000_i16; 256]);
            speech.transcribe(&audio, "").await
        }
    });
    until(|| final_pass.wait_for_requests(1, Duration::ZERO)).await;
    timeout(WAIT, speech.shutdown())
        .await
        .expect("bounded shutdown")
        .expect("runtime drains");
    assert!(matches!(
        task.await.expect("decode joins"),
        Err(Error::Closed)
    ));
    assert!(final_pass.observed_cancellation());
    assert!(final_pass.worker_dropped());
    assert_eq!(generation_counts(&speech), (0, 0));
}

#[tokio::test]
async fn a_silent_take_finishes_while_an_earlier_final_is_blocked() {
    let (speech, _, final_pass) = service(1_000);
    final_pass.push_text("First.");
    let mut session = speech.listen("").expect("session");
    let first = session.append(&vec![8_192; 24_000]).await.expect("speech");
    final_pass
        .with_next_decode_blocked(
            WAIT,
            || async {
                assert_eq!(session.commit().await.expect("first commit"), first);
                &mut session
            },
            |session| async move {
                let second = session.append(&[0; 2_400]).await.expect("short silence");
                assert_eq!(session.commit().await.expect("second commit"), second);
                assert!(
                    matches!(next(session).await, Event::Completed { take, transcript, .. }
                if take == second && transcript.is_empty())
                );
            },
        )
        .await
        .expect("first decode starts");
    assert!(
        matches!(next(&mut session).await, Event::Completed { take, transcript, .. }
        if take == first && transcript == "First.")
    );
    speech.shutdown().await.expect("runtime drains");
}

#[tokio::test(start_paused = true)]
async fn a_full_event_queue_rejects_capture_without_deadlocking_or_losing_results() {
    let (speech, _, _) = service(500);
    let mut session = speech.listen("").expect("session");
    let mut committed = Vec::new();
    for _ in 0..40 {
        match session.append(&[0; 2_400]).await {
            Ok(id) => {
                assert_eq!(session.commit().await.expect("queued take"), id);
                committed.push(id);
            }
            Err(Error::Capacity(_)) => break,
            Err(other) => panic!("unexpected append error: {other}"),
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert!(
        (4..40).contains(&committed.len()),
        "the driver applies pressure"
    );
    for id in committed {
        assert!(matches!(next(&mut session).await, Event::Completed { take, .. } if take == id));
    }
    let id = session.append(&[0; 2_400]).await.expect("capacity reopens");
    assert_eq!(session.commit().await.expect("admitted again"), id);
    assert!(matches!(next(&mut session).await, Event::Completed { take, .. } if take == id));
    speech.shutdown().await.expect("runtime drains");
}

#[tokio::test]
async fn a_failed_final_reports_its_take_and_leaves_the_session_usable() {
    let (speech, _, final_pass) = service(1_000);
    final_pass.push_error("forced final failure");
    final_pass.push_text("Recovered.");
    let mut session = speech.listen("").expect("session");
    let audio = vec![8_192; 24_000];
    let failed = session.append(&audio).await.expect("first take");
    session.commit().await.expect("first commit");
    assert!(
        matches!(next(&mut session).await, Event::Failed { take, message } if take == failed && !message.is_empty())
    );
    let retried = session.append(&audio).await.expect("next take");
    session.commit().await.expect("next commit");
    assert!(
        matches!(next(&mut session).await, Event::Completed { take, transcript, .. }
        if take == retried && transcript == "Recovered.")
    );
    speech.shutdown().await.expect("runtime drains");
}
