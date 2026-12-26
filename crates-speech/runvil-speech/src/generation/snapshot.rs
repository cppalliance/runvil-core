//! The one complete engine runtime and its immutable published facts.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use speech_engine::{
    DecodeMode, DecodeOutput, DecodeRequest, DetectorError, EnginePolicy, ModelFactory,
    SpeechDetector, SttEngine, TranscribeError,
};
use speech_whisper::{SileroDetector, WhisperModelFactory};

use crate::Error;
use crate::admission::AdmissionGate;
#[derive(Debug)]
pub(super) struct SharedFactory(pub(super) Arc<dyn ModelFactory>);

impl ModelFactory for SharedFactory {
    fn create(
        &self,
        mode: DecodeMode,
    ) -> Result<Option<Box<dyn speech_engine::Decoder>>, TranscribeError> {
        self.0.create(mode)
    }
}

/// Loads the Silero detector each take classifies with.
pub(crate) trait SileroSource: fmt::Debug + Send + Sync {
    /// Loads a detector from the digest-verified model at `model`.
    fn load(&self, model: &Path) -> Result<Box<dyn SpeechDetector>, DetectorError>;
}

impl SileroSource for WhisperModelFactory {
    fn load(&self, model: &Path) -> Result<Box<dyn SpeechDetector>, DetectorError> {
        Ok(Box::new(SileroDetector::new(self.library(), model)?))
    }
}

/// A generation's verified Silero model and the source each take loads it
/// through.
#[derive(Debug, Clone)]
pub(super) struct Silero {
    pub(super) model: PathBuf,
    pub(super) source: Arc<dyn SileroSource>,
}

/// One immutable worker pair shared by sessions and batch requests.
#[derive(Debug)]
pub(super) struct SpeechRuntime {
    engine: SttEngine,
    pub(super) guidance: Arc<[String]>,
    pub(super) silero: Silero,
    pub(super) admission: Arc<AdmissionGate>,
}

impl SpeechRuntime {
    pub(super) fn build(
        factory: impl ModelFactory,
        policy: EnginePolicy,
        silero: Silero,
        guidance: Vec<String>,
    ) -> Result<Self, Error> {
        // Validate the shared library and model now. Each take gets fresh detector state.
        drop(
            silero
                .source
                .load(&silero.model)
                .map_err(Error::SileroDetector)?,
        );
        let engine = SttEngine::new(factory, policy).map_err(Error::Engine)?;
        Ok(Self {
            engine,
            guidance: guidance.into(),
            silero,
            admission: Arc::new(AdmissionGate::default()),
        })
    }

    pub(super) fn shutdown(&self) -> Result<(), Error> {
        self.engine.shutdown().map_err(Error::Engine)
    }

    pub(super) fn has_final_pass(&self) -> bool {
        self.engine.has_final_pass()
    }

    pub(super) fn window_samples(&self) -> usize {
        self.engine.window_samples()
    }

    pub(super) fn interval(&self) -> Duration {
        self.engine.interval()
    }

    pub(super) async fn decode(
        &self,
        request: DecodeRequest,
    ) -> Result<DecodeOutput, TranscribeError> {
        self.engine.decode(request).await
    }
}
