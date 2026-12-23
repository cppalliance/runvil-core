//! In-process transcription uses the same take lifecycle as the socket.

#![expect(
    clippy::expect_used,
    reason = "the test names the missing session transition or fixture"
)]

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use runvil_speech::assets::{AssetStore, Runtime};
use runvil_speech::test_fixtures::{ScriptedDecoder, ScriptedModelFactory, scripted_service};
use runvil_speech::{
    Ready, RealtimeSession, SpeechConfig, SpeechModel, SpeechService, SpeechTuning,
};
use tokio_util::sync::CancellationToken;

pub(crate) async fn native_service(interim: PathBuf, final_model: PathBuf) -> SpeechService<Ready> {
    tokio::task::spawn_blocking(move || {
        let config = SpeechConfig::new(
            crate::common::require_library(),
            crate::common::require_silero(),
            SpeechModel::new("interim", interim)?,
            Some(SpeechModel::new("final", final_model)?),
            SpeechTuning::default(),
        )?;
        SpeechService::new().load(config, None, &CancellationToken::new())
    })
    .await
    .expect("native startup thread")
    .expect("load Whisper and Silero")
}

pub(crate) async fn next_event(session: &mut RealtimeSession) -> serde_json::Value {
    let event = session.next_event().await.expect("session stays open");
    assert!(
        !matches!(
            event["type"].as_str(),
            Some("error" | "conversation.item.input_audio_transcription.failed")
        ),
        "{event}"
    );
    event
}

pub(crate) async fn commit(session: &mut RealtimeSession, wait: Duration) -> String {
    session.commit().await.expect("send commit");
    tokio::time::timeout(wait, async {
        loop {
            let event = next_event(session).await;
            if event["type"] == "conversation.item.input_audio_transcription.completed" {
                return event["transcript"]
                    .as_str()
                    .expect("completed transcript")
                    .to_owned();
            }
        }
    })
    .await
    .expect("transcription finishes within the test deadline")
}

pub(crate) fn wire_samples(pcm: &[i16]) -> Vec<i16> {
    // Interpolate the 16 kHz fixture onto the 24 kHz wire clock.
    pcm.chunks(2)
        .flat_map(|pair| {
            let first = pair[0];
            let second = pair.get(1).copied().unwrap_or(first);
            let middle = i16::try_from(i32::midpoint(i32::from(first), i32::from(second)))
                .expect("midpoint fits in i16");
            [first, middle, second]
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires the packaged runtime, Whisper, Silero and jfk.wav"]
async fn native_silero_and_whisper_stream_live_captions_and_a_final() {
    let model = crate::common::require_model();
    let service = native_service(model.clone(), model).await;
    check_live_transcription(service, &crate::common::jfk_pcm16()).await;
}

async fn check_live_transcription(service: SpeechService<Ready>, pcm: &[i16]) {
    let mut session = service.open_session().expect("admit native session");
    session
        .send(serde_json::json!({
            "type": "session.update",
            "session": {
                "type": "transcription",
                "include": ["item.input_audio_transcription.hypothesis"]
            }
        }))
        .await
        .expect("enable hypotheses");
    let audio = wire_samples(pcm);
    // Pause during the first phrase so an interim must arrive before
    // committing or giving the final worker the rest of the recording.
    let (first, rest) = audio.split_at(2 * 24_000);
    session.append_pcm16(first).await.expect("append speech");
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let event = next_event(&mut session).await;
            if event["type"] == "conversation.item.input_audio_transcription.hypothesis" {
                assert!(
                    event["transcript"]
                        .as_str()
                        .is_some_and(|t| !t.trim().is_empty()),
                    "{event}"
                );
                assert_eq!(event["finalized"], "", "{event}");
                break;
            }
        }
    })
    .await
    .expect("live caption before commit");
    session
        .append_pcm16(rest)
        .await
        .expect("append remaining speech");
    let text = commit(&mut session, Duration::from_secs(120))
        .await
        .to_ascii_lowercase();
    eprintln!("Final transcript: {text}");
    assert!(
        text.contains("fellow americans") && text.contains("country"),
        "{text}"
    );
    session
        .append_pcm16(&vec![0; 24_000])
        .await
        .expect("append silence");
    assert_eq!(commit(&mut session, Duration::from_secs(30)).await, "");
    drop(session);
    tokio::task::spawn_blocking(move || service.shutdown())
        .await
        .expect("shutdown completes");
}

#[tokio::test]
async fn a_committed_local_take_returns_the_final_transcript() {
    let decoder = ScriptedDecoder::new();
    decoder.push_text("Hello from the final model.");
    let factory = ScriptedModelFactory::new(ScriptedDecoder::new()).with_final(decoder);
    let service = scripted_service(factory, 15, 500).expect("scripted service");
    let mut session = service.open_session().expect("admit local session");
    assert_eq!(
        session.next_event().await.expect("created event")["type"],
        "session.created"
    );
    session
        .append_pcm16(&vec![16_384; 24_000])
        .await
        .expect("append audio");
    assert_eq!(
        commit(&mut session, Duration::from_secs(3)).await,
        "Hello from the final model."
    );
    drop(session);
    tokio::task::spawn_blocking(move || service.shutdown())
        .await
        .expect("shutdown completes");
}

// Keep the CPU check runnable with Cargo alone on every packaged host.
fn managed_audio(directory: &std::path::Path) -> anyhow::Result<Vec<i16>> {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let path = if let Some(path) = std::env::var_os("RUNVIL_WHISPER_AUDIO") {
        PathBuf::from(path)
    } else {
        let path = directory.join("jfk.wav");
        let audio = reqwest::blocking::get(
            "https://raw.githubusercontent.com/ggml-org/whisper.cpp/b4938/samples/jfk.wav",
        )?
        .error_for_status()?
        .bytes()?;
        std::fs::write(&path, audio).with_context(|| format!("writing {}", path.display()))?;
        path
    };
    let mut digest = String::new();
    for byte in
        Sha256::digest(std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?)
    {
        write!(digest, "{byte:02x}")?;
    }
    anyhow::ensure!(
        digest == "59dfb9a4acb36fe2a2affc14bacbee2920ff435cb13cc314a08c13f66ba7860e",
        "unexpected JFK recording at {}",
        path.display()
    );
    Ok(crate::common::wav_pcm16(&path))
}

#[tokio::test]
#[ignore = "downloads the pinned host runtime, base.en, small.en, Silero and JFK recording"]
async fn native_managed_assets_transcribe_in_process() -> anyhow::Result<()> {
    let temp = tempfile::tempdir().context("creating the managed speech test directory")?;
    let directory = temp.path().to_owned();
    let (service, pcm) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let runtime = Runtime::for_host()?;
        eprintln!("CPU inference with {}", runtime.platform());
        let pcm = managed_audio(&directory)?;
        let cache = std::env::var_os("RUNVIL_SPEECH_CACHE")
            .map_or_else(|| directory.join("speech cache"), PathBuf::from);
        let cancel = CancellationToken::new();
        let config = SpeechConfig::pinned(&AssetStore::new(cache), runtime, None, &cancel)?;
        let service = SpeechService::new().load(config.cpu_only(), None, &cancel)?;
        Ok((service, pcm))
    })
    .await??;
    assert!(service.status().ready());
    assert!(!service.status().gpu());
    check_live_transcription(service, &pcm).await;
    Ok(())
}

#[test]
fn invalid_local_runtime_fails_before_model_provisioning() {
    let directory = tempfile::tempdir().expect("temporary asset cache");
    let root = directory.path().join("speech");
    let store = AssetStore::new(&root);
    for library in [directory.path(), &root.join("absent")] {
        let error =
            SpeechConfig::with_pinned_models(&store, library, None, &CancellationToken::new())
                .expect_err("expected a local library file");
        assert_eq!(error.code, runvil_speech::ErrorCode::InvalidPath);
        assert!(!root.exists());
    }
}

#[test]
fn cancelled_owned_startup_returns_the_common_error_before_provisioning() {
    let directory = tempfile::tempdir().expect("temporary asset cache");
    let root = directory.path().join("speech");
    let store = AssetStore::new(&root);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error: runvil_speech::Error = SpeechService::new()
        .load_pinned(&store, Runtime::LinuxX86, None, &cancel)
        .expect_err("cancelled startup never becomes ready");
    assert_eq!(error.code, runvil_speech::ErrorCode::Canceled);
    assert!(
        !root.exists(),
        "cancelled startup did not provision any assets"
    );
}

#[tokio::test]
async fn separate_input_can_fill_both_queues_while_events_are_drained() {
    let factory =
        ScriptedModelFactory::new(ScriptedDecoder::new()).with_final(ScriptedDecoder::new());
    let service = scripted_service(factory, 15, 500).expect("scripted service");
    let mut session = service.open_session().expect("admit session");
    let input = session.input();
    let producer = tokio::spawn(async move {
        for _ in 0..32 {
            input.clear().await.expect("queue clear");
        }
        input
    });
    next_event(&mut session).await;
    for _ in 0..32 {
        assert_eq!(
            next_event(&mut session).await["type"],
            "input_audio_buffer.cleared"
        );
    }
    let input = producer.await.expect("producer finished");
    drop(session);
    tokio::time::timeout(Duration::from_secs(2), async {
        while input.clear().await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("input closes when the reader drops");
}
