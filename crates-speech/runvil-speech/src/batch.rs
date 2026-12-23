//! OpenAI-compatible multipart transcription handling.

use std::sync::Arc;
use tokio::sync::Semaphore;

use axum::body::Bytes;
use axum::extract::multipart::{Field, MultipartRejection};
use axum::extract::{Multipart, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use runvil_speech_engine::{DecodeRequest, EnginePolicy, TranscribeError};
use serde::Serialize;

use crate::error::SpeechError;
use crate::generation::GenerationState;
use crate::guidance::prompt_terms;

const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;
const BODY_LIMIT: usize = MAX_AUDIO_BYTES + 1024 * 1024;
/// A 25 MiB 8-bit mono upload can expand to 100 MiB of floats.
/// Share two slots across all routers for a service, from multipart
/// ingestion through worker retirement, including abandoned requests.
#[derive(Clone, Debug)]
pub(crate) struct BatchSlots(Arc<Semaphore>);

impl Default for BatchSlots {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(2)))
    }
}

/// The whisper workers decode with this language fixed.
const LANGUAGE: &str = "en";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseFormat {
    Json,
    VerboseJson,
}

#[derive(Debug)]
struct TranscriptionForm {
    file: Bytes,
    model: String,
    prompt: String,
    format: ResponseFormat,
}

#[derive(Serialize)]
struct JsonTranscription<'a> {
    text: &'a str,
}

#[derive(Serialize)]
struct TranscriptionSegment<'a> {
    id: u32,
    start: f64,
    end: f64,
    text: &'a str,
}

#[derive(Serialize)]
struct VerboseJsonTranscription<'a> {
    task: &'static str,
    language: &'static str,
    duration: f64,
    text: &'a str,
    segments: [TranscriptionSegment<'a>; 1],
    words: [(); 0],
}

pub(crate) fn routes(state: GenerationState) -> Router {
    Router::new()
        .route("/v1/audio/transcriptions", post(handler))
        .layer(axum::extract::DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(state)
}

async fn handler(
    State(state): State<GenerationState>,
    multipart: Result<Multipart, MultipartRejection>,
) -> Response {
    let multipart = match multipart {
        Ok(multipart) => multipart,
        Err(error) => {
            return openai_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "malformed_request",
                &format!("malformed request: {error}"),
            );
        }
    };
    match transcribe(&state, multipart).await {
        Ok(response) => response,
        Err(error) => error_response(&error),
    }
}

async fn transcribe(
    state: &GenerationState,
    multipart: Multipart,
) -> Result<Response, SpeechError> {
    let Ok(slot) = Arc::clone(&state.batch_slots.0).try_acquire_owned() else {
        return Ok(at_capacity());
    };
    let TranscriptionForm {
        file,
        model,
        prompt,
        format,
    } = parse_form(multipart).await?;
    let Some((generation, mode)) = state.select(&model) else {
        return Err(SpeechError::ModelNotFound(model));
    };
    drop(model);
    let (slot, decoded, terms) =
        tokio::task::spawn_blocking(move || (slot, decode_wav(&file), prompt_terms(&prompt)))
            .await
            .map_err(|error| SpeechError::Inference(TranscribeError::inference(error)))?;
    let (mut samples, duration) = decoded?;
    // The final decoder skips windows shorter than half a second. Keep the
    // clip's original duration in the response, as for short live takes.
    if mode == runvil_speech_engine::DecodeMode::Final
        && samples.len() < EnginePolicy::MIN_WINDOW_SAMPLES
    {
        samples.resize(EnginePolicy::MIN_WINDOW_SAMPLES, 0.0);
    }
    let guidance = generation.guidance(terms);
    let text = generation
        .decode(DecodeRequest::from_shared(mode, samples, guidance, None).with_lifetime_guard(slot))
        .await
        .map_err(SpeechError::Inference)?
        .into_text();
    Ok(response(format, &text, duration))
}

async fn parse_form(mut multipart: Multipart) -> Result<TranscriptionForm, SpeechError> {
    let mut file = None;
    let mut model = None;
    let mut prompt = String::new();
    let mut format = ResponseFormat::Json;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(SpeechError::Multipart)?
    {
        match field.name().unwrap_or_default() {
            "file" => file = Some(file_bytes(field).await?),
            "model" => model = Some(field_text(field).await?),
            "language" => {
                let value = field_text(field).await?;
                if value != LANGUAGE {
                    return Err(SpeechError::UnsupportedLanguage(value));
                }
            }
            "response_format" => {
                let value = field_text(field).await?;
                format = match value.as_str() {
                    "json" => ResponseFormat::Json,
                    "verbose_json" => ResponseFormat::VerboseJson,
                    _ => return Err(SpeechError::UnsupportedResponseFormat(value)),
                };
            }
            // Gateway accepts both values for compatibility. Verbose replies
            // always describe the whole clip and have no word timestamps.
            "timestamp_granularities[]" => {
                let value = field_text(field).await?;
                if !matches!(value.as_str(), "word" | "segment") {
                    return Err(SpeechError::InvalidField {
                        field: "timestamp_granularities[]",
                        value,
                    });
                }
            }
            "temperature" => {
                let value = field_text(field).await?;
                if !value
                    .parse::<f32>()
                    .is_ok_and(|n| n.is_finite() && n >= 0.0)
                {
                    return Err(SpeechError::InvalidField {
                        field: "temperature",
                        value,
                    });
                }
            }
            // The prompt's comma-separated terms join the configured
            // vocabulary as decode guidance.
            "prompt" => prompt = field_text(field).await?,
            _ => {}
        }
    }
    Ok(TranscriptionForm {
        file: file.ok_or(SpeechError::MissingField("file"))?,
        model: model.ok_or(SpeechError::MissingField("model"))?,
        prompt,
        format,
    })
}

/// Keep a contiguous multipart field as-is. Only assemble a new
/// buffer when a second chunk arrives.
async fn file_bytes(mut field: Field<'_>) -> Result<Bytes, SpeechError> {
    let Some(first) = field.chunk().await.map_err(SpeechError::Multipart)? else {
        return Ok(Bytes::new());
    };
    if first.len() > MAX_AUDIO_BYTES {
        return Err(SpeechError::FileTooLarge);
    }
    let Some(second) = field.chunk().await.map_err(SpeechError::Multipart)? else {
        return Ok(first);
    };
    let mut file = Vec::from(first);
    let mut next = Some(second);
    while let Some(chunk) = next {
        if file.len().saturating_add(chunk.len()) > MAX_AUDIO_BYTES {
            return Err(SpeechError::FileTooLarge);
        }
        file.extend_from_slice(&chunk);
        next = field.chunk().await.map_err(SpeechError::Multipart)?;
    }
    Ok(file.into())
}

async fn field_text(field: Field<'_>) -> Result<String, SpeechError> {
    field.text().await.map_err(SpeechError::Multipart)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "PCM normalization and clip duration intentionally convert bounded audio counts to floating point"
)]
fn decode_wav(bytes: &[u8]) -> Result<(Vec<f32>, f64), SpeechError> {
    const SAMPLE_RATE_U32: u32 = 16_000;
    let mut reader = hound::WavReader::new(bytes).map_err(SpeechError::InvalidAudio)?;
    let spec = reader.spec();
    if spec.channels != 1 || spec.sample_rate != SAMPLE_RATE_U32 {
        return Err(SpeechError::UnsupportedAudio {
            sample_rate: spec.sample_rate,
            channels: spec.channels,
        });
    }
    if spec.sample_format == hound::SampleFormat::Int && spec.bits_per_sample == 16 {
        // A successful first read also verifies the container width.
        // Extensible WAV can store fewer valid bits than the block size.
        let count = reader.len() as usize;
        let first = reader
            .samples::<i16>()
            .next()
            .ok_or(SpeechError::EmptyAudio)?
            .map_err(SpeechError::InvalidAudio)?;
        let (pairs, _) = reader.into_inner().as_chunks::<2>();
        let remaining =
            pairs
                .get(..count - 1)
                .ok_or(SpeechError::InvalidAudio(hound::Error::FormatError(
                    "truncated PCM16 data",
                )))?;
        let mut samples = Vec::with_capacity(count);
        samples.push(f32::from(first) / 32_768.0);
        samples.extend(
            remaining
                .iter()
                .map(|&pair| f32::from(i16::from_le_bytes(pair)) / 32_768.0),
        );
        return Ok((samples, count as f64 / EnginePolicy::SAMPLE_RATE as f64));
    }
    // The WAV header can advertise more samples than the upload holds.
    let width = usize::from(spec.bits_per_sample).div_ceil(8).max(1);
    let capacity = (reader.len() as usize).min(bytes.len() / width);
    let mut samples = Vec::with_capacity(capacity);
    match spec.sample_format {
        hound::SampleFormat::Float => {
            for sample in reader.samples::<f32>() {
                let sample = sample.map_err(SpeechError::InvalidAudio)?;
                if !sample.is_finite() {
                    return Err(SpeechError::NonFiniteSample);
                }
                samples.push(sample);
            }
        }
        hound::SampleFormat::Int => {
            let denominator = 2_f32.powi(i32::from(spec.bits_per_sample.saturating_sub(1)));
            for sample in reader.samples::<i32>() {
                samples.push(sample.map_err(SpeechError::InvalidAudio)? as f32 / denominator);
            }
        }
    }
    if samples.is_empty() {
        return Err(SpeechError::EmptyAudio);
    }
    let duration = samples.len() as f64 / EnginePolicy::SAMPLE_RATE as f64;
    Ok((samples, duration))
}

fn response(format: ResponseFormat, text: &str, duration: f64) -> Response {
    match format {
        ResponseFormat::Json => Json(JsonTranscription { text }).into_response(),
        ResponseFormat::VerboseJson => Json(VerboseJsonTranscription {
            task: "transcribe",
            language: LANGUAGE,
            duration,
            text,
            segments: [TranscriptionSegment {
                id: 0,
                start: 0.0,
                end: duration,
                text,
            }],
            words: [],
        })
        .into_response(),
    }
}

fn at_capacity() -> Response {
    openai_error_response(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limit_error",
        "batch_at_capacity",
        "Batch transcription is at capacity. Retry later.",
    )
}

fn error_response(error: &SpeechError) -> Response {
    let (status, code, message) = match error {
        SpeechError::ModelNotFound(_) => {
            (StatusCode::NOT_FOUND, "model_not_found", error.to_string())
        }
        SpeechError::FileTooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "file_too_large",
            error.to_string(),
        ),
        SpeechError::Multipart(source) if source.status() == StatusCode::PAYLOAD_TOO_LARGE => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            source.body_text(),
        ),
        SpeechError::Inference(TranscribeError::Overloaded { .. }) => return at_capacity(),
        SpeechError::Inference(source) => {
            tracing::error!(error = %source, "batch transcription failed");
            return openai_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "transcription_error",
                "transcription failed",
            );
        }
        _ => (
            StatusCode::BAD_REQUEST,
            "malformed_request",
            format!("malformed request: {error}"),
        ),
    };
    openai_error_response(status, "invalid_request_error", code, &message)
}

fn openai_error_response(
    status: StatusCode,
    kind: &'static str,
    code: &'static str,
    message: &str,
) -> Response {
    (
        status,
        Json(serde_json::json!({
            "error": {
                "message": message,
                "type": kind,
                "code": code,
            }
        })),
    )
        .into_response()
}

#[cfg(all(test, not(miri)))]
#[path = "batch-native-tests.rs"]
mod native_tests;

#[cfg(test)]
#[path = "batch-tests.rs"]
mod tests;
