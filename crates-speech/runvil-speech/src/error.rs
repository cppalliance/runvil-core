//! Errors shared by speech startup and request handling.

/// A speech preparation, lifecycle, or request failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum SpeechError {
    /// A caller or the asset manager could not provision the runtime.
    #[error(transparent)]
    Provision(#[from] crate::Error),

    /// Silero fixture provisioning failed.
    #[cfg(feature = "test-fixtures")]
    #[error("provision Silero VAD model")]
    Silero(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// The provisioned backend or worker pair could not be loaded.
    #[non_exhaustive]
    #[error("load STT engine")]
    Engine(#[source] runvil_speech_engine::TranscribeError),

    /// A worker failed while unloading the published engine.
    #[error("shut down STT engine")]
    Shutdown(#[source] runvil_speech_engine::TranscribeError),

    /// The provisioned Silero model did not open as a speech detector.
    #[non_exhaustive]
    #[error("open Silero speech detector")]
    SileroDetector(#[source] runvil_speech_engine::DetectorError),

    /// The one permitted initial speech load already ran.
    #[error("initial speech load was already attempted")]
    InitialLoadAttempted,

    /// The initial speech load was cancelled before publication.
    #[error("initial speech load was cancelled")]
    InitialLoadCancelled,

    /// Multipart framing could not be decoded.
    #[non_exhaustive]
    #[error("invalid multipart transcription request")]
    Multipart(#[source] axum::extract::multipart::MultipartError),

    /// A required form field was absent.
    #[non_exhaustive]
    #[error("missing multipart field {0}")]
    MissingField(&'static str),

    /// One form field had an unsupported value.
    #[non_exhaustive]
    #[error("invalid multipart field {field}: {value:.256}")]
    InvalidField {
        /// Literal field name.
        field: &'static str,
        /// Refused field value.
        value: String,
    },

    /// The requested response format is unsupported.
    #[non_exhaustive]
    #[error("unsupported transcription response format {0:.256}")]
    UnsupportedResponseFormat(String),

    /// The requested transcription language is not the one the speech
    /// engine transcribes.
    #[non_exhaustive]
    #[error("unsupported transcription language {0:.256}; only en is transcribed")]
    UnsupportedLanguage(String),

    /// The audio file exceeded 25 MiB.
    #[error("audio file exceeds the 25 MiB limit")]
    FileTooLarge,

    /// The requested model is not loaded in the active generation.
    #[non_exhaustive]
    #[error("unknown model {0:.256}")]
    ModelNotFound(String),

    /// WAV parsing failed.
    #[non_exhaustive]
    #[error("invalid WAV audio")]
    InvalidAudio(#[source] hound::Error),

    #[error("WAV audio must contain samples")]
    EmptyAudio,

    #[error("WAV audio contains a non-finite sample")]
    NonFiniteSample,

    /// The WAV sample rate or channel count is unsupported.
    #[non_exhaustive]
    #[error("audio must be 16 kHz mono, got {sample_rate} Hz and {channels} channels")]
    UnsupportedAudio {
        /// Input sample rate.
        sample_rate: u32,
        /// Input channel count.
        channels: u16,
    },

    /// The active worker rejected otherwise valid audio.
    #[non_exhaustive]
    #[error("transcribe audio")]
    Inference(#[source] runvil_speech_engine::TranscribeError),
}

impl From<SpeechError> for crate::Error {
    fn from(error: SpeechError) -> Self {
        let SpeechError::Provision(error) = error else {
            return speech_error_record(&error);
        };
        error
    }
}

fn speech_error_record(error: &SpeechError) -> crate::Error {
    use crate::ErrorCode;
    let (code, prose) = match error {
        SpeechError::InitialLoadCancelled => (ErrorCode::Canceled, "Speech startup was cancelled."),
        SpeechError::InitialLoadAttempted => {
            (ErrorCode::Conflict, "Speech startup was already attempted.")
        }
        SpeechError::Shutdown(_) => (
            ErrorCode::Internal,
            "A speech worker failed during shutdown.",
        ),
        SpeechError::Engine(source) if source.is_non_preemptible_startup_timeout() => (
            ErrorCode::Timeout,
            "Speech startup timed out. Model construction may still be running.",
        ),
        SpeechError::Engine(_) | SpeechError::SileroDetector(_) => (
            ErrorCode::Unavailable,
            "Speech models could not start. Check the runtime and model files.",
        ),
        #[cfg(feature = "test-fixtures")]
        SpeechError::Silero(_) => (
            ErrorCode::Unavailable,
            "The Silero model could not be loaded.",
        ),
        SpeechError::Inference(_) => (
            ErrorCode::Backend,
            "The speech model could not transcribe the audio.",
        ),
        SpeechError::ModelNotFound(_) => (ErrorCode::NotFound, "Choose a loaded speech model."),
        _ => (
            ErrorCode::InvalidValue,
            "Check the transcription request and audio format.",
        ),
    };
    let record = crate::Error::new(code, error.to_string(), prose).with_cause(error);
    match error {
        SpeechError::Engine(source) | SpeechError::Shutdown(source) => {
            worker_details(record, source)
        }
        _ => record,
    }
}

// Error::source follows a single chain. Worker startup and cleanup can
// have independent failures, all of which matter to the caller.
fn worker_details(
    mut record: crate::Error,
    source: &runvil_speech_engine::TranscribeError,
) -> crate::Error {
    use runvil_speech_engine::TranscribeError;
    let causes = match source {
        TranscribeError::StartupFailures { failures, .. } => failures,
        TranscribeError::StartupCleanup {
            startup, cleanup, ..
        } => {
            record = worker_details(record, startup);
            cleanup
        }
        TranscribeError::ShutdownFailures { cleanup, .. } => cleanup,
        _ => return record,
    };
    for cause in causes {
        record = record.with_cause(cause);
    }
    record
}
