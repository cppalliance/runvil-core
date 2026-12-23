//! Drive the public API with real session queues and deterministic workers.

use std::io::Cursor;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

use super::*;
use crate::ErrorFact;
use crate::test_fixtures::{ScriptedDecoder, ScriptedModelFactory, scripted_service};

const TAKE_TIMEOUT: Duration = Duration::from_secs(5);

fn speech(final_pass: ScriptedDecoder) -> Result<Speech<Ready>, Error> {
    let interim = ScriptedDecoder::new();
    interim.push_text("preview");
    let factory = ScriptedModelFactory::new(interim).with_final(final_pass);
    let endpoint = scripted_service(factory, 15, 50)?;
    Ok(Speech {
        service: SpeechService::scripted(endpoint),
    })
}

fn audio() -> Vec<u8> {
    [0, 64].repeat(24_000)
}

async fn terminal(session: &mut Session<Listening>) -> Result<Option<Transcript>, Error> {
    loop {
        match session.next().await {
            Ok(Some(Transcript::Interim(_))) => {}
            result => return result,
        }
    }
}

#[tokio::test]
async fn listening_can_be_stopped_while_the_source_is_stalled() {
    let decoder = ScriptedDecoder::new();
    decoder.push_text("complete");
    let service = speech(decoder.clone()).unwrap();
    let (mut writer, reader) = tokio::io::duplex(48_001);
    let mut session = service.listen_pcm16(reader).await.unwrap();
    writer.write_all(&audio()).await.unwrap();
    writer.write_all(&[1]).await.unwrap();
    let caption = timeout(TAKE_TIMEOUT, session.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(caption, Some(Transcript::Interim("preview".into())));
    let finishing: Session<Finalizing> = session.finish();
    assert_eq!(
        timeout(TAKE_TIMEOUT, finishing.wait())
            .await
            .unwrap()
            .unwrap(),
        "complete"
    );
    assert_eq!(decoder.requests().len(), 1);
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn eof_commits_split_samples_once_and_ends_the_stream() {
    let decoder = ScriptedDecoder::new();
    decoder.push_text("final");
    let service = speech(decoder.clone()).unwrap();
    let (mut writer, reader) = tokio::io::duplex(4799);
    let mut session = service.listen_pcm16(reader).await.unwrap();
    writer.write_all(&audio()).await.unwrap();
    drop(writer);
    assert_eq!(
        timeout(TAKE_TIMEOUT, terminal(&mut session))
            .await
            .unwrap()
            .unwrap(),
        Some(Transcript::Final("final".into()))
    );
    assert_eq!(decoder.requests().len(), 1);
    assert_eq!(decoder.requests()[0].samples().len(), 16_000);
    assert_eq!(session.next().await.unwrap(), None);
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_and_truncated_inputs_are_terminal_runvil_errors() {
    let decoder = ScriptedDecoder::new();
    let service = speech(decoder.clone()).unwrap();
    let mut truncated = audio();
    truncated.push(0);
    let mut stream = service.listen_pcm16(Cursor::new(truncated)).await.unwrap();
    let error = timeout(TAKE_TIMEOUT, terminal(&mut stream))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidValue);
    assert!(error.message.contains("Incomplete PCM16"));
    assert_eq!(stream.next().await.unwrap(), None);
    let mut empty = service.listen_pcm16(tokio::io::empty()).await.unwrap();
    let error = timeout(TAKE_TIMEOUT, empty.next())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidValue);
    assert_eq!(error.facts[&ErrorFact::Reason], "input_audio_buffer_empty");
    assert!(decoder.requests().is_empty());
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn decoder_failures_retain_the_machine_readable_reason() {
    let decoder = ScriptedDecoder::new();
    decoder.push_error("decoder failed");
    let service = speech(decoder).unwrap();
    let mut session = service.listen_pcm16(Cursor::new(audio())).await.unwrap();
    let error = timeout(TAKE_TIMEOUT, terminal(&mut session))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Backend);
    assert_eq!(error.facts[&ErrorFact::Reason], "transcription_failed");
    assert_eq!(session.next().await.unwrap(), None);
    service.shutdown().await.unwrap();
}

#[tokio::test]
async fn drop_and_service_shutdown_release_unpolled_sources() {
    let service = speech(ScriptedDecoder::new()).unwrap();
    let (mut writer, reader) = tokio::io::duplex(1);
    drop(service.listen_pcm16(reader).await.unwrap());
    assert!(
        timeout(TAKE_TIMEOUT, writer.write_all(&[1, 2]))
            .await
            .unwrap()
            .is_err()
    );

    let (_writer, reader) = tokio::io::duplex(1);
    let mut session = service.listen_pcm16(reader).await.unwrap();
    timeout(TAKE_TIMEOUT, service.shutdown())
        .await
        .unwrap()
        .unwrap();
    let error = timeout(TAKE_TIMEOUT, session.next())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ScopeEnded);
    assert_eq!(session.next().await.unwrap(), None);
}

#[tokio::test]
async fn invalid_cache_is_rejected_before_loading() {
    let options = LocalOptions::default().cache_dir("");
    let error = Speech::local().load_with(options).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidPath);
}

#[cfg(feature = "microphone")]
#[test]
fn device_names_are_checked_before_capture() {
    for name in [" ", "bad\0name"] {
        assert_eq!(
            Microphone::named(name).unwrap_err().code,
            ErrorCode::InvalidValue
        );
    }
}
