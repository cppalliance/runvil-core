//! Safe Whisper backend construction values.

use std::path::PathBuf;
use std::sync::{Arc, Weak};

use runvil_speech_assets::Progress;

/// Provisioned Whisper runtime, model paths, interim window, and optional
/// load progress.
#[derive(Debug, Clone)]
pub struct WhisperConfig {
    pub(crate) cpu_only: bool,
    pub(crate) library: PathBuf,
    pub(crate) interim_model: PathBuf,
    pub(crate) final_model: Option<PathBuf>,
    /// The configured interim window, which sizes the interim decode's
    /// encoder context and token budget.
    pub(crate) window_seconds: u64,
    /// The load's activity, weakly held: the factory outlives the load, so
    /// a decoder built after the caller's guard dropped reports nothing.
    progress: Option<Weak<dyn Progress>>,
}

impl WhisperConfig {
    /// Creates a backend configuration from provisioned artifact paths and
    /// the configured interim window.
    #[must_use]
    pub fn new(
        library: PathBuf,
        interim_model: PathBuf,
        final_model: Option<PathBuf>,
        window_seconds: u64,
        progress: Option<Weak<dyn Progress>>,
    ) -> Self {
        Self {
            cpu_only: false,
            library,
            interim_model,
            final_model,
            window_seconds,
            progress,
        }
    }

    /// Disables GPU inference for both Whisper decoders.
    #[must_use]
    pub fn with_cpu_only(mut self, cpu_only: bool) -> Self {
        self.cpu_only = cpu_only;
        self
    }

    /// The load's activity while its owner's guard is alive, `None` once the
    /// guard dropped or no progress was configured, so a decoder built
    /// after the load ended reports nothing.
    pub(crate) fn live_progress(&self) -> Option<Arc<dyn Progress>> {
        self.progress.as_ref().and_then(Weak::upgrade)
    }
}
