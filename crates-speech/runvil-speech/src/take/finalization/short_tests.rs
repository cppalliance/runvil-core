//! Tests for speech runs shorter than the final window: a click the segmenter
//! skips and a short word the final pass decodes.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use runvil_speech_engine::DecodeRequest;
use tokio::sync::mpsc;

use super::{FINAL_SEGMENT_CAPACITY, FinalPipeline, run_final_pipeline};
use crate::take::{SPEECH_TAIL_SAMPLES, Take};

/// Appends `samples` of loud speech or digital silence and submits whatever
/// segments they close.
fn hear(take: &Take, loud: bool, samples: usize) {
    take.append(vec![if loud { 0.5 } else { 0.0 }; samples])
        .expect("the audio appends");
    take.submit_closed_segments();
}

async fn settle(take: &Take) {
    while take.pending_final_segments() > 0 {
        tokio::task::yield_now().await;
    }
}

/// A take whose final decodes return `outputs` in order and report each
/// request's sample count and history.
fn scripted_take(outputs: &[&'static str]) -> (Take, mpsc::UnboundedReceiver<(usize, String)>) {
    let (commands, receiver) = mpsc::channel(FINAL_SEGMENT_CAPACITY);
    let mut take = Take::without_final(Vec::new());
    let (report, requests) = mpsc::unbounded_channel();
    let mut outputs = outputs.iter().copied().collect::<VecDeque<_>>();
    let task = tokio::spawn(run_final_pipeline(
        receiver,
        Arc::from([]),
        Arc::clone(&take.state),
        Arc::clone(&take.whole_window),
        move |request: DecodeRequest| {
            let _ = report.send((request.samples().len(), request.finalized().to_owned()));
            let text = outputs.pop_front().unwrap_or_default().to_owned();
            async move { Some(Ok(text)) }
        },
    ));
    take.final_pipeline = Some(FinalPipeline {
        commands,
        task,
        pending_segments: Arc::new(AtomicUsize::new(0)),
    });
    (take, requests)
}

#[tokio::test]
async fn a_click_keeps_its_accepted_text_when_decoded_speech_follows() {
    let (take, mut requests) = scripted_take(&["The commit rule."]);

    hear(&take, false, 16_384);
    hear(&take, true, 3_584);
    hear(&take, false, 3_072);
    take.next_window_snapshot("Hey.", 0, 0, 19_968 + SPEECH_TAIL_SAMPLES)
        .expect("the word is accepted from a window that ends in its closing silence");
    hear(&take, false, 512);
    settle(&take).await;
    let consumed = take.consumed();
    assert_eq!(
        consumed, 21_568,
        "the 224 ms click closed as a skipped segment"
    );
    assert_eq!(
        take.finalized(),
        "Hey.",
        "the skipped segment keeps its accepted text"
    );

    hear(&take, true, 16_000);
    take.next_window_snapshot("The commit rule.", consumed, consumed, 39_552)
        .expect("the next sentence is accepted");
    let completed = take
        .finalization()
        .expect("the take owns a final pipeline")
        .await
        .expect("completion succeeds");
    assert_eq!(completed, "Hey. The commit rule.");
    assert_eq!(
        requests.try_recv().map(|(_, history)| history).as_deref(),
        Ok(""),
        "interim text conditions no final decode, since whisper copies its prompt's style"
    );
}

#[tokio::test]
async fn a_short_word_before_silence_settles_its_punctuated_final_over_the_interim_word() {
    let (take, mut requests) = scripted_take(&["Hey.", "The commit rule."]);

    hear(&take, false, 16_384);
    hear(&take, true, 6_656);
    hear(&take, false, 4_800);
    take.next_window_snapshot("Hey", 0, 0, 27_840)
        .expect("the unpunctuated interim word is accepted");
    hear(&take, false, 27_456);
    settle(&take).await;
    let consumed = take.consumed();
    assert_eq!(
        consumed, 24_640,
        "the 416 ms word closed after two seconds of silence"
    );
    assert_eq!(
        requests.try_recv(),
        Ok((16_256, String::new())),
        "the final pass decodes the word with its pre-roll and hangover"
    );
    let (snapshot, _) = take
        .refreshed_snapshot(0)
        .expect("the landed final refreshes the snapshot");
    let (transcript, finalized, _, _) = snapshot.into_parts();
    assert_eq!(
        (transcript.as_str(), finalized.as_str()),
        ("Hey.", "Hey."),
        "the punctuated final replaces the interim word"
    );

    hear(&take, true, 16_000);
    take.next_window_snapshot("the commit rule", consumed, consumed, 71_296)
        .expect("the next sentence is accepted");
    let completed = take
        .finalization()
        .expect("the take owns a final pipeline")
        .await
        .expect("completion succeeds");
    assert_eq!(
        completed, "Hey. The commit rule.",
        "the word completes once"
    );
    assert_eq!(
        requests.try_recv().map(|(_, history)| history).as_deref(),
        Ok("Hey."),
        "the word's final conditions the next final decode"
    );
}

#[tokio::test]
async fn a_full_buffer_decodes_every_forced_window() {
    for seconds in [21, 25, 30] {
        let mut reference = None;
        for chunk in [seconds * 16_000, 1_600] {
            let (take, mut requests) = scripted_take(&["one", "two", "three"]);
            for _ in 0..seconds * 16_000 / chunk {
                hear(&take, true, chunk);
                settle(&take).await;
            }
            let text = take
                .finalization()
                .expect("pipeline")
                .await
                .expect("decode");
            assert!(!text.is_empty());
            if let Some(previous) = reference.replace(text.clone()) {
                assert_eq!(text, previous);
            }
            assert_eq!(requests.try_recv().expect("first").0, 160_256);
            assert_eq!(requests.try_recv().expect("successor").0, 288_256);
            assert_eq!(
                requests.try_recv().expect("terminal").0,
                seconds * 16_000 - 192_512
            );
            assert!(requests.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn terminal_word_gets_a_minimum_window_but_clicks_and_silence_do_not() {
    for (speech, silence, expected) in [
        (6_400, 0, "Hello."),
        (6_400, 1_600, "Hello."),
        (3_200, 0, ""),
        (0, 6_400, ""),
    ] {
        let (take, mut requests) = scripted_take(&["Hello."]);
        hear(&take, true, speech);
        hear(&take, false, silence);
        let text = take
            .finalization()
            .expect("pipeline")
            .await
            .expect("decode");
        assert_eq!(text, expected);
        if !expected.is_empty() {
            assert_eq!(requests.try_recv().expect("word").0, 8_000);
        }
        assert!(requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn a_minute_of_idle_audio_before_and_between_words_keeps_the_clock() {
    let (take, mut requests) = scripted_take(&["Hello.", "Goodbye."]);
    for _ in 0..2 {
        for _ in 0..600 {
            hear(&take, false, 1_600);
            settle(&take).await;
        }
        hear(&take, true, 6_400);
    }
    assert!(take.consumed() > 110 * 16_000);
    let text = take
        .finalization()
        .expect("pipeline")
        .await
        .expect("decode");
    assert_eq!(text, "Hello. Goodbye.");
    assert_eq!(requests.len(), 2);
    assert!(requests.try_recv().expect("pre-roll").0 >= 8_000 + 6_400);
}

#[tokio::test]
async fn committing_silence_after_a_stride_does_not_decode_its_overlap_again() {
    // The stride ends two frames into a pause. The last 259 ms of
    // 4077-13751-0018 then contain silence alone. Decoding the overlap
    // again can revise or repeat words already covered by the stride.
    let (take, mut requests) = scripted_take(&["they shall read", "it shall read"]);
    hear(&take, true, 159_232);
    hear(&take, false, 1_024 + 4_144);

    let text = take
        .finalization()
        .expect("pipeline")
        .await
        .expect("decode");
    assert_eq!(requests.try_recv().expect("forced window").0, 160_256);
    assert!(requests.try_recv().is_err(), "the tail adds no speech");
    assert_eq!(text, "they shall read");
}
