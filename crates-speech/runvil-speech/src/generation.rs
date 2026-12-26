//! Worker construction, shared ownership and shutdown.

use crate::Error;
use speech_engine::EnginePolicy;
use speech_whisper::{WhisperConfig, WhisperModelFactory};
use std::sync::Arc;

mod lease;
mod snapshot;

pub(crate) use lease::GenerationLease;
#[cfg(feature = "test-fixtures")]
pub(crate) use snapshot::SileroSource;
use snapshot::{SharedFactory, Silero, SpeechRuntime};

const WINDOW_SECONDS: u64 = 15;
pub(crate) const INTERVAL_MS: u64 = 500;

#[derive(Debug, Clone)]
pub(crate) struct GenerationState(Arc<SpeechRuntime>);

impl GenerationState {
    pub(crate) fn load(
        assets: speech_assets::Assets,
        progress: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        let report: Arc<dyn Fn(String) + Send + Sync> = Arc::new(progress);
        let config = WhisperConfig::new(
            assets.library,
            assets.interim,
            Some(assets.final_model),
            WINDOW_SECONDS,
        )
        .with_progress(Arc::downgrade(&report));
        let factory = Arc::new(WhisperModelFactory::new(config).map_err(Error::Engine)?);
        let policy = EnginePolicy::new(
            WINDOW_SECONDS,
            INTERVAL_MS,
            assets.gpu && factory.gpu_available(),
        )
        .map_err(Error::Engine)?;
        let silero = Silero {
            model: assets.silero,
            source: factory.clone(),
        };
        let runtime = SpeechRuntime::build(SharedFactory(factory), policy, silero, Vec::new())?;
        Ok(Self(Arc::new(runtime)))
    }

    pub(crate) fn active(&self) -> Option<GenerationLease> {
        let admission = self.0.admission.admit()?;
        Some(GenerationLease::new(Arc::clone(&self.0), admission))
    }

    pub(crate) fn shutdown(&self) -> Result<(), Error> {
        self.0.admission.shutdown();
        self.0.admission.wait_until_idle();
        self.0.shutdown()
    }

    #[cfg(feature = "test-fixtures")]
    pub(crate) fn scripted(
        factory: impl speech_engine::ModelFactory,
        policy: EnginePolicy,
    ) -> Result<Self, Error> {
        let silero = Silero {
            model: std::path::PathBuf::default(),
            source: Arc::new(crate::test_fixtures::LoudnessSilero),
        };
        let runtime = SpeechRuntime::build(factory, policy, silero, Vec::new())?;
        Ok(Self(Arc::new(runtime)))
    }

    #[cfg(test)]
    pub(crate) fn scripted_silero(
        model: std::path::PathBuf,
        source: Arc<dyn SileroSource>,
        guidance: Vec<String>,
    ) -> Result<Self, Error> {
        use speech_engine::test_fixtures::{ScriptedDecoder, ScriptedModelFactory};
        let factory = ScriptedModelFactory::new(ScriptedDecoder::new());
        let policy =
            EnginePolicy::new(WINDOW_SECONDS, INTERVAL_MS, false).map_err(Error::Engine)?;
        let runtime = SpeechRuntime::build(factory, policy, Silero { model, source }, guidance)?;
        Ok(Self(Arc::new(runtime)))
    }

    #[cfg(feature = "test-fixtures")]
    pub(crate) fn counts(&self) -> (usize, usize) {
        self.0.admission.counts()
    }

    #[cfg(test)]
    pub(crate) fn shutdown_admission(&self) {
        self.0.admission.shutdown();
    }
}
