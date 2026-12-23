//! Tests for the batch transcription endpoint and its response formats.

use super::*;
use crate::test_fixtures::{SCRIPTED_SILERO_MODEL, ScriptedSilero};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::StreamExt as _;
use runvil_speech_engine::DecodeMode;
use runvil_speech_engine::test_fixtures::{
    ScriptedDecoder, ScriptedDetector, ScriptedModelFactory,
};
use std::io::Cursor;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

fn wav(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(
            &mut bytes,
            hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .expect("writer builds");
        for sample in samples {
            writer.write_sample(*sample).expect("sample writes");
        }
        writer.finalize().expect("WAV finalizes");
    }
    bytes.into_inner()
}

#[test]
fn wav_decode_accepts_the_stt_wire_sample_rate() {
    let (samples, duration) = decode_wav(&wav(&[0, i16::MAX])).expect("WAV decodes");
    assert_eq!(samples.len(), 2);
    assert!(samples[1] > 0.99);
    assert!((duration - 2.0 / 16_000.0).abs() < f64::EPSILON);
}

#[tokio::test]
async fn verbose_json_always_has_one_clip_and_no_word_timestamps() {
    let (state, decoder) = guided_generation();
    for extra in [None, Some("word"), Some("segment")] {
        decoder.push_text("hello");
        let mut fields = vec![
            ("model", "scripted-interim"),
            ("response_format", "verbose_json"),
        ];
        if let Some(value) = extra {
            fields.push(("timestamp_granularities[]", value));
        }
        let (status, body) = post_to(&state, &fields).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            serde_json::json!({
                "task": "transcribe", "language": "en", "text": "hello", "duration": 1.0,
                "segments": [{"id": 0, "text": "hello", "start": 0.0, "end": 1.0}],
                "words": [],
            })
        );
    }
    state.shutdown();
}

#[tokio::test]
async fn compact_json_contains_only_text() {
    let (state, decoder) = guided_generation();
    decoder.push_text("hello");
    let (_, body) = post_to(&state, &[("model", "scripted-interim")]).await;
    assert_eq!(body, serde_json::json!({"text": "hello"}));
    state.shutdown();
}

fn multipart_body(file: &[u8], fields: &[(&str, &str)]) -> (String, Vec<u8>) {
    const BOUNDARY: &str = "runvil-speech-boundary";
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n\
          Content-Type: audio/wav\r\n\r\n",
    );
    body.extend_from_slice(file);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    (BOUNDARY.to_owned(), body)
}

#[tokio::test]
async fn an_unloaded_model_is_not_found() {
    let (boundary, body) = multipart_body(
        &wav(&vec![0; 16_000]),
        &[("model", "not-loaded"), ("response_format", "json")],
    );
    let response = routes(GenerationState::default())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/audio/transcriptions")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .expect("request builds"),
        )
        .await
        .expect("route answers");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

async fn post(fields: &[(&str, &str)]) -> (StatusCode, serde_json::Value) {
    post_to(&GenerationState::default(), fields).await
}

async fn post_to(
    state: &GenerationState,
    fields: &[(&str, &str)],
) -> (StatusCode, serde_json::Value) {
    post_file(state, &wav(&vec![0; 16_000]), fields).await
}

async fn post_file(
    state: &GenerationState,
    file: &[u8],
    fields: &[(&str, &str)],
) -> (StatusCode, serde_json::Value) {
    let (boundary, body) = multipart_body(file, fields);
    let response = routes(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/audio/transcriptions")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .expect("request builds"),
        )
        .await
        .expect("route answers");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body reads");
    (status, serde_json::from_slice(&body).expect("body is JSON"))
}

#[tokio::test]
async fn a_language_other_than_en_is_rejected_before_model_selection() {
    let (status, json) = post(&[("model", "not-loaded"), ("language", "fr")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"]["code"], "malformed_request");
    assert_eq!(
        json["error"]["message"],
        "malformed request: unsupported transcription language fr; only en is transcribed"
    );
}

#[tokio::test]
async fn the_en_language_passes_validation() {
    let (status, json) = post(&[("model", "not-loaded"), ("language", "en")]).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "en reaches model selection: {json}"
    );
}

#[tokio::test]
async fn an_audio_file_over_25_mib_is_rejected_before_decode() {
    let oversized = vec![0_u8; MAX_AUDIO_BYTES + 1];
    let (boundary, body) = multipart_body(&oversized, &[("model", "speech")]);
    let response = routes(GenerationState::default())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/audio/transcriptions")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .expect("request builds"),
        )
        .await
        .expect("route answers");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body reads");
    let json: serde_json::Value = serde_json::from_slice(&body).expect("body is JSON");
    assert_eq!(
        json["error"]["message"],
        "audio file exceeds the 25 MiB limit"
    );
}

/// A generation whose runtime holds `[stt] vocabulary = ["WG21"]`, and the
/// decoder that records the requests it serves.
fn guided_generation() -> (GenerationState, ScriptedDecoder) {
    let decoder = ScriptedDecoder::new();
    let state = GenerationState::default();
    state
        .publish_scripted_guided(
            decoder.clone(),
            PathBuf::from(SCRIPTED_SILERO_MODEL),
            ScriptedSilero::new(ScriptedDetector::new([])),
            vec!["WG21".to_owned()],
        )
        .expect("the scripted runtime loads");
    (state, decoder)
}

#[tokio::test]
async fn prompt_terms_follow_the_configured_vocabulary_into_the_decode_request() {
    let (state, decoder) = guided_generation();

    let (status, json) = post_to(
        &state,
        &[("model", "scripted-interim"), ("prompt", " MCP, , GGUF ")],
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    let requests = decoder.requests();
    assert_eq!(requests.len(), 1, "one decode serves the request");
    assert_eq!(
        requests[0].guidance(),
        ["WG21", "MCP", "GGUF"],
        "the configured terms lead the client's prompt terms"
    );
    state.shutdown();
}

#[tokio::test]
async fn a_request_without_a_prompt_decodes_with_the_configured_vocabulary_alone() {
    let (state, decoder) = guided_generation();

    let (status, json) = post_to(&state, &[("model", "scripted-interim")]).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(decoder.requests()[0].guidance(), ["WG21"]);
    state.shutdown();
}

/// A generation with both an interim and a final physical model, and the
/// decoders that record the requests each role serves.
fn paired_generation() -> (GenerationState, ScriptedDecoder, ScriptedDecoder) {
    let interim = ScriptedDecoder::new();
    let final_decoder = ScriptedDecoder::new();
    let state = GenerationState::default();
    let policy = EnginePolicy::new(15, 500, false).expect("the scripted policy is valid");
    state
        .load_scripted(
            ScriptedModelFactory::new(interim.clone()).with_final(final_decoder.clone()),
            policy,
            &CancellationToken::new(),
        )
        .expect("the scripted runtime loads");
    (state, interim, final_decoder)
}

#[tokio::test]
async fn the_realtime_transcribe_model_is_accepted_and_decodes_with_the_final_pass() {
    let (state, interim, final_decoder) = paired_generation();

    let (status, json) = post_to(&state, &[("model", "realtime-transcribe")]).await;

    assert_eq!(status, StatusCode::OK, "{json}");
    let requests = final_decoder.requests();
    assert_eq!(requests.len(), 1, "the final worker serves the request");
    assert_eq!(requests[0].mode(), DecodeMode::Final);
    assert!(
        interim.requests().is_empty(),
        "the interim worker serves nothing"
    );
    state.shutdown();
}

#[tokio::test]
async fn routers_share_batch_capacity_before_reading_the_form() {
    let state = GenerationState::default();
    let slots = state.batch_slots.0.try_acquire_many(2).expect("all slots");
    let (status, body) = post_to(&state, &[]).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "batch_at_capacity");
    drop(slots);
    assert_eq!(post_to(&state, &[]).await.0, StatusCode::BAD_REQUEST);
}

#[test]
fn a_truncated_wav_with_an_inflated_length_fails() {
    let mut bytes = wav(&[0, 1]);
    bytes[40..44].copy_from_slice(&0x7fff_fffe_u32.to_le_bytes());
    assert!(decode_wav(&bytes).is_err());
}

#[tokio::test]
async fn short_batch_clips_reach_the_final_decoder_without_changing_duration() {
    let (state, _, decoder) = paired_generation();
    decoder.push_text("yes");
    let (status, body) = post_file(
        &state,
        &wav(&vec![8000; 4000]),
        &[
            ("model", "scripted-final"),
            ("response_format", "verbose_json"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["duration"], 0.25);
    assert_eq!(body["segments"][0]["end"], 0.25);
    let requests = decoder.requests();
    assert_eq!(
        requests[0].samples().len(),
        EnginePolicy::MIN_WINDOW_SAMPLES
    );
    assert!(requests[0].samples()[4000..].iter().all(|s| *s == 0.0));
    state.shutdown();
}

#[tokio::test]
async fn a_full_decoder_queue_and_a_failed_decode_have_distinct_responses() {
    let (state, decoder) = guided_generation();
    decoder.push_overloaded();
    decoder.push_error("private error");
    let fields = &[("model", "scripted-interim")];
    let (status, body) = post_to(&state, fields).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "batch_at_capacity");
    let (status, body) = post_to(&state, fields).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["message"], "transcription failed");
    state.shutdown();
}

#[tokio::test]
async fn whole_body_limit_is_a_payload_error() {
    let (status, body) = post_file(&GenerationState::default(), &vec![0; BODY_LIMIT], &[]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["error"]["code"], "request_too_large");
}

#[tokio::test]
async fn a_large_rejected_field_has_a_bounded_diagnostic() {
    let (status, body) = post(&[("model", &"é".repeat(32_768))]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let message = body["error"]["message"].as_str().expect("diagnostic");
    assert!(message.starts_with("unknown model é"));
    assert!(message.len() < 1024);
}

#[test]
fn pcm16_normalization_matches_every_sample_and_stops_at_the_data_boundary() {
    let pcm: Vec<_> = (i16::MIN..=i16::MAX).collect();
    let mut bytes = wav(&pcm);
    bytes.extend_from_slice(b"JUNK\x04\0\0\0tail");
    let (decoded, _) = decode_wav(&bytes).unwrap();
    assert_eq!(decoded.len(), pcm.len());
    for (sample, value) in pcm.into_iter().zip(decoded) {
        assert_eq!(value.to_bits(), (f32::from(sample) / 32_768.0).to_bits());
    }
}

#[test]
fn pcm16_checks_header_and_data_before_allocating_the_full_clip() {
    assert!(matches!(
        decode_wav(&wav(&[])),
        Err(SpeechError::EmptyAudio)
    ));
    let mut bytes = wav(&[1, 2]);
    bytes.pop();
    assert!(matches!(
        decode_wav(&bytes),
        Err(SpeechError::InvalidAudio(_))
    ));

    let mut padded = wav(&[1, 2]);
    padded[28..32].copy_from_slice(&64_000_u32.to_le_bytes());
    padded[32..34].copy_from_slice(&4_u16.to_le_bytes());
    assert!(matches!(
        decode_wav(&padded),
        Err(SpeechError::InvalidAudio(_))
    ));
}

#[tokio::test]
async fn multipart_chunks_can_split_the_wav_header_and_pcm_samples() {
    let (state, decoder) = guided_generation();
    decoder.push_text("hello");
    let (boundary, body) = multipart_body(&wav(&[1, -2, 3, -4]), &[("model", "scripted-interim")]);
    let chunks = body
        .chunks(3)
        .map(|chunk| Ok::<_, std::io::Error>(Bytes::copy_from_slice(chunk)))
        .collect::<Vec<_>>();
    let response = routes(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/audio/transcriptions")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from_stream(futures_util::stream::iter(chunks).then(
                    |chunk| async move {
                        tokio::task::yield_now().await;
                        chunk
                    },
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        decoder.requests()[0].samples(),
        &[1.0, -2.0, 3.0, -4.0].map(|s| s / 32_768.0)
    );
    state.shutdown();
}
