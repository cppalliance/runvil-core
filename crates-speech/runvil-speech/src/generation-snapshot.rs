//! The one complete engine runtime and its immutable published facts.

use std::sync::Arc;
use std::time::Duration;

use runvil_speech_engine::{
    DecodeMode, DecodeOutput, DecodeRequest, EnginePolicy, ModelFactory, SttEngine, TranscribeError,
};

use super::silero::Silero;
use crate::admission::AdmissionGate;
use crate::error::SpeechError;
use crate::model::{ModelNames, SpeechModelInfo};
use crate::status::SpeechStatus;

#[derive(Debug)]
struct SharedFactory(Arc<dyn ModelFactory>);

impl ModelFactory for SharedFactory {
    fn create(
        &self,
        mode: DecodeMode,
    ) -> Result<Option<Box<dyn runvil_speech_engine::Decoder>>, TranscribeError> {
        self.0.create(mode)
    }
}

/// The smallest immutable runtime handle: engine, identity, guidance, the
/// Silero model, and admission ownership shared by every admitted request
/// and worker job.
#[derive(Debug)]
pub(super) struct SpeechRuntime {
    engine: SttEngine,
    names: ModelNames,
    pub(super) guidance: Arc<[String]>,
    pub(super) silero: Silero,
    pub(super) admission: Arc<AdmissionGate>,
}

impl SpeechRuntime {
    pub(super) fn build(
        factory: Arc<dyn ModelFactory>,
        policy: EnginePolicy,
        names: impl FnOnce(bool) -> ModelNames,
        guidance: Vec<String>,
        silero: Silero,
    ) -> Result<Self, SpeechError> {
        #[cfg(any(test, feature = "test-fixtures"))]
        if matches!(silero, Silero::Scripted { .. }) {
            drop(silero.detector().map_err(SpeechError::SileroDetector)?);
        }
        let engine = SttEngine::new(SharedFactory(factory), policy).map_err(SpeechError::Engine)?;
        Ok(Self {
            names: names(engine.has_final_pass()),
            engine,
            guidance: guidance.into(),
            silero,
            admission: Arc::new(AdmissionGate::default()),
        })
    }

    pub(super) fn shutdown(&self) -> Result<(), SpeechError> {
        self.engine.shutdown().map_err(SpeechError::Shutdown)
    }

    pub(super) fn status(&self) -> SpeechStatus {
        SpeechStatus::active(self.engine.gpu_transcription_available())
    }

    pub(super) fn models(&self) -> Vec<SpeechModelInfo> {
        self.names.infos()
    }

    pub(super) fn select(&self, name: &str) -> Option<DecodeMode> {
        self.names.select(name)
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
