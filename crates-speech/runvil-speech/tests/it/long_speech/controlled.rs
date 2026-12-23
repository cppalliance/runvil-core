//! Reproduce the sentence boundary that exposed the six-word CPU omission.
//! Only the caption is scripted. Silero, forced cuts, Whisper finals and
//! reconciliation all run on the same audio as the paced accuracy suite.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use runvil_speech::test_fixtures::{RealtimeSessionFixture, ScriptedDecoder, ScriptedModelFactory};
use runvil_speech_backend_whisper::{SileroDetector, WhisperConfig, WhisperModelFactory};
use runvil_speech_engine::{DecodeMode, Decoder, ModelFactory, TranscribeError};

use super::{CLIPS_VARIABLE, MISSING_RUN, clips_directory, missing_runs, model, read_clips, words};
use crate::common;
use crate::local_session::wire_samples;
use crate::native_session::recording::{Decode, Decodes, RecordingFactory, take_decodes};
use crate::native_session::{self, WINDOW_SECONDS};

const CLIP: &str = "4077-13751-0018";
const CAPTION: &str = "American schoolboys read with emotions of horror of the Albigenses.";

#[derive(Debug)]
struct ReplayFactory {
    captions: ScriptedModelFactory,
    finals: RecordingFactory,
}

impl ModelFactory for ReplayFactory {
    fn create(&self, mode: DecodeMode) -> Result<Option<Box<dyn Decoder>>, TranscribeError> {
        if mode == DecodeMode::Interim {
            self.captions.create(mode)
        } else {
            self.finals.create(mode)
        }
    }
}

fn load(decodes: Decodes) -> (runvil_speech::SpeechEndpoint, SileroDetector) {
    let path = model("RUNVIL_WHISPER_FINAL_MODEL");
    let config = WhisperConfig::new(
        common::require_library(),
        path.clone(),
        Some(path),
        WINDOW_SECONDS,
        None,
    )
    .with_cpu_only(true);
    let inner = WhisperModelFactory::new(config).expect("load CPU Whisper");
    let detector =
        SileroDetector::new(inner.library(), &common::require_silero()).expect("load Silero");
    let caption = ScriptedDecoder::new();
    caption.push_text(CAPTION);
    let service = native_session::load(ReplayFactory {
        captions: ScriptedModelFactory::new(caption),
        finals: RecordingFactory { inner, decodes },
    });
    (service, detector)
}

async fn stream(
    session: &mut RealtimeSessionFixture,
    detector: SileroDetector,
    pcm: &[i16],
) -> String {
    let mut detector = Some(detector);
    let mut bytes = Vec::new();
    let mut payload = String::new();
    for (index, chunk) in wire_samples(pcm).chunks(2_400).enumerate() {
        bytes.clear();
        bytes.extend(chunk.iter().copied().flat_map(i16::to_le_bytes));
        payload.clear();
        base64::engine::general_purpose::STANDARD.encode_string(&bytes, &mut payload);
        match detector.take() {
            Some(detector) => session.append_base64_detecting(&payload, Box::new(detector)),
            None => session.append_base64(&payload),
        }
        .expect("append 100 ms of speech");
        // At 5.5 seconds the pause at sample 87,040 is still open. The
        // punctuation lets the segmenter close it on the next append.
        if index + 1 == 55 {
            session
                .run_interim()
                .await
                .expect("decode caption")
                .expect("accept caption");
        }
        while session.pending_final_segments().is_some_and(|n| n > 0) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    let receipt = session.commit().expect("commit recording");
    session
        .finish_finalization(receipt.item_id())
        .await
        .expect("finish recording");
    let results = session.drain_results();
    assert_eq!(results.len(), 1);
    results[0]["transcript"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a transcript, got {results:?}"))
        .to_owned()
}

async fn replay(prompt: Option<&str>) {
    let dir = clips_directory(std::env::var_os(CLIPS_VARIABLE));
    let clip = read_clips(&dir)
        .into_iter()
        .find(|clip| clip.id == CLIP)
        .expect("controlled clip");
    let pcm = common::wav_pcm16(&dir.join(&clip.file));
    assert_eq!(pcm.len(), 417_840);
    let decodes = Decodes::default();
    let log = Arc::clone(&decodes);
    let (service, detector) = tokio::task::spawn_blocking(move || load(log))
        .await
        .expect("load native replay");
    let mut session = native_session::register(&service);
    if let Some(prompt) = prompt {
        let update = serde_json::json!({
            "type": "session.update",
            "session": {"type": "transcription", "audio": {"input": {"transcription": {"prompt": prompt}}}}
        });
        session
            .update_text(&update.to_string())
            .expect("set glossary");
    }
    let result = tokio::time::timeout(
        Duration::from_secs(240),
        stream(&mut session, detector, &pcm),
    )
    .await;
    drop(session);
    tokio::task::spawn_blocking(move || service.shutdown())
        .await
        .expect("shutdown completes");
    let transcript = result.expect("controlled replay completes");
    check_windows(&take_decodes(&decodes), prompt.is_some());
    check_transcript(&clip.text, &transcript);
}

fn check_windows(calls: &[Decode], guided: bool) {
    // No fourth decode for the silent tail after the second forced window.
    assert_eq!(
        calls
            .iter()
            .map(|call| (call.forced, call.samples))
            .collect::<Vec<_>>(),
        [
            (false, 88_640 - 192),
            (true, 253_440 - 88_640),
            (true, 413_696 - 125_440)
        ],
        "unexpected final windows for {CLIP}: {calls:#?}"
    );
    for call in calls {
        assert_eq!(call.guided, guided, "{call:?}");
        assert!(!call.has_history, "{call:?}");
    }
}

fn check_transcript(reference: &str, transcript: &str) {
    let heard = words(transcript);
    for phrase in ["driven beaten and killed with a", "shall read"] {
        let target = words(phrase);
        assert_eq!(
            heard
                .windows(target.len())
                .filter(|span| *span == target)
                .count(),
            1,
            "expected {phrase:?} once in {transcript:?}"
        );
    }
    let missing = missing_runs(&words(reference), &heard, MISSING_RUN);
    assert!(missing.is_empty(), "missing {missing:?} in {transcript:?}");
}

#[tokio::test]
#[ignore = "requires CPU Whisper, small.en, Silero and the long-speech clips"]
async fn plain() {
    replay(None).await;
}

#[tokio::test]
#[ignore = "requires CPU Whisper, small.en, Silero and the long-speech clips"]
async fn guided() {
    replay(Some("Runvil")).await;
}
