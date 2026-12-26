//! Local speech recognition for complete WAV recordings and live dictation.
//!
//! Prepare one [`Speech`] per application. Its clones share workers, while
//! each [`Session`] owns an independent stream of audio and revisions.
//! Consume events even while capture pauses. A completed transcript replaces
//! every hypothesis for the same take.

mod admission;
mod audio;
mod batch;
mod generation;
mod guidance;
mod realtime;
mod segment;
mod take;
#[cfg(feature = "test-fixtures")]
pub mod test_fixtures;

use generation::GenerationState;
use realtime::SessionRegistry;
use speech_engine::{DecodeMode, DecodeRequest};
use std::path::Path;

pub use realtime::{Event, Hypothesis, LiveSession as Session, TakeId};
pub use speech_assets::Progress;
pub use tokio_util::sync::CancellationToken;

/// A failure preparing, using, or retiring speech recognition.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Preparing the local library or models failed.
    #[error("speech assets: {0}")]
    Assets(#[source] speech_assets::Error),
    /// The caller cancelled preparation.
    #[error("speech preparation cancelled")]
    Cancelled,
    /// The decoder workers failed to start, decode or shut down.
    #[error("speech decoder: {0}")]
    Engine(#[source] speech_engine::TranscribeError),
    /// The speech detector failed to load.
    #[error("speech detector: {0}")]
    SileroDetector(#[source] speech_engine::DetectorError),
    /// A blocking runtime task failed.
    #[error("speech runtime task: {0}")]
    Task(#[from] tokio::task::JoinError),
    /// A recording could not be decoded as WAV.
    #[error("invalid WAV: {0}")]
    InvalidAudio(#[source] hound::Error),
    /// The recording uses a different rate or channel layout.
    #[error("expected 16000 Hz mono WAV, got {sample_rate} Hz with {channels} channels")]
    UnsupportedAudio {
        /// Recording sample rate in Hz.
        sample_rate: u32,
        /// Recording channel count.
        channels: u16,
    },
    /// A runtime or live session has closed.
    #[error("speech recognition is closed")]
    Closed,
    /// A bounded queue or audio buffer is full. The rejected operation
    /// preserves previously accepted audio for commit or retry.
    #[error("{0}")]
    Capacity(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// Commit requires an uncommitted take.
    #[error("there is no uncommitted input")]
    NoInput,
    /// The current take needs more audio before it can be committed.
    #[error("committed audio must be at least {minimum_ms} milliseconds")]
    TooShort {
        /// Minimum take duration in milliseconds.
        minimum_ms: usize,
    },
    /// A session task, detector or interim decode failed.
    #[error("{0}")]
    Session(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Shared local decoder workers. Cloning a handle shares admission and shutdown.
#[derive(Clone, Debug)]
pub struct Speech {
    state: GenerationState,
    sessions: SessionRegistry,
}

impl Speech {
    fn new(state: GenerationState) -> Self {
        Self {
            state,
            sessions: SessionRegistry::default(),
        }
    }

    /// Prepare verified assets in `cache` and load the detector and workers.
    /// Call again with a fresh cancellation token to retry a failed preparation.
    ///
    /// # Errors
    /// Returns the asset, cancellation, detector or worker failure.
    pub async fn prepare(
        cache: &Path,
        progress: impl Fn(Progress) + Send + Sync + 'static,
        cancel: CancellationToken,
    ) -> Result<Self, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let progress = std::sync::Arc::new(progress);
        let downloads = progress.clone();
        let assets = speech_assets::prepare(cache, move |event| downloads(event), cancel.clone())
            .await
            .map_err(|error| match error {
                speech_assets::Error::Cancelled => Error::Cancelled,
                other => Error::Assets(other),
            })?;
        let state = tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let state = GenerationState::load(assets, move |label| {
                progress(Progress {
                    label,
                    downloaded: 0,
                    total: None,
                });
            })?;
            if cancel.is_cancelled() {
                state.shutdown()?;
                return Err(Error::Cancelled);
            }
            Ok(state)
        })
        .await??;
        Ok(Self::new(state))
    }

    /// Decode a complete 16 kHz mono WAV using the final model. The prompt
    /// is a comma-separated glossary; an empty prompt omits the glossary.
    ///
    /// # Errors
    /// Returns a recording, capacity, decoder or shutdown failure.
    pub async fn transcribe(&self, wav: &[u8], prompt: &str) -> Result<String, Error> {
        let lease = self.state.active().ok_or(Error::Closed)?;
        let samples = batch::decode_wav(wav)?;
        let mut terms = lease.guidance().to_vec();
        terms.extend(guidance::prompt_terms(prompt));
        let request = DecodeRequest::new(DecodeMode::Final, samples, terms, String::new());
        let result = lease.decode(request).await;
        if lease.epoch().is_cancelled() {
            return Err(Error::Closed);
        }
        result
            .map(speech_engine::DecodeOutput::into_text)
            .map_err(|error| match error {
                speech_engine::TranscribeError::Overloaded { .. } => {
                    Error::Capacity(Box::new(error))
                }
                other => Error::Engine(other),
            })
    }

    /// Start an independent dictation session on the current Tokio runtime.
    ///
    /// # Errors
    /// Returns [`Error::Capacity`] at eight active or retiring sessions,
    /// or [`Error::Closed`] if the workers are unavailable.
    pub fn listen(&self, prompt: &str) -> Result<Session, Error> {
        let lease = self
            .state
            .active()
            .filter(generation::GenerationLease::has_final_pass)
            .ok_or(Error::Closed)?;
        Session::open(&self.sessions, lease, prompt)
    }

    /// Stop admission, cancel live work and wait for worker threads to exit.
    /// Drain required completions from each session before calling this.
    ///
    /// # Errors
    /// Reports a failed worker or shutdown task.
    pub async fn shutdown(&self) -> Result<(), Error> {
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || state.shutdown()).await?
    }
}
