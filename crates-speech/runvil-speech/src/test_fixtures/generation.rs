//! Deterministic generation lifecycle fixtures.

use std::path::Path;

use crate::{Error, Speech};
use speech_engine::{DetectorError, EnergyDetector, EnginePolicy, SpeechDetector};

use super::ScriptedModelFactory;
use crate::generation::SileroSource;

/// Stands in for Silero in scripted runtimes: its detectors hear speech
/// wherever the audio is loud, whatever model path they are opened from.
#[derive(Debug)]
pub(crate) struct LoudnessSilero;

impl SileroSource for LoudnessSilero {
    fn load(&self, _model: &Path) -> Result<Box<dyn SpeechDetector>, DetectorError> {
        Ok(Box::new(EnergyDetector))
    }
}

/// Builds a speech service whose one initial load publishes scripted workers.
///
/// # Errors
/// Returns engine policy, startup, or worker construction failures.
pub fn scripted_service(
    factory: ScriptedModelFactory,
    window_seconds: u64,
    interval_ms: u64,
) -> Result<Speech, Error> {
    let policy = EnginePolicy::new(window_seconds, interval_ms, factory.gpu_available())
        .map_err(Error::Engine)?;
    Ok(Speech::new(crate::generation::GenerationState::scripted(
        factory, policy,
    )?))
}

/// Number of admitted requests and active decoder jobs.
#[must_use]
pub fn generation_counts(service: &Speech) -> (usize, usize) {
    service.state.counts()
}
