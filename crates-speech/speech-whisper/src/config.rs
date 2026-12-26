//! Safe Whisper backend construction values.

use std::path::PathBuf;
use std::sync::{Arc, Weak};

/// Provisioned Whisper runtime, model paths, interim window, and optional
/// load progress.
#[derive(Debug, Clone)]
pub struct WhisperConfig {
    pub(crate) library: PathBuf,
    pub(crate) interim_model: PathBuf,
    pub(crate) final_model: Option<PathBuf>,
    /// The configured interim window, which sizes the interim decode's
    /// encoder context and token budget.
    pub(crate) window_seconds: u64,
    /// The factory can outlive the load that requested progress.
    progress: Option<Weak<dyn Fn(String) + Send + Sync>>,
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
    ) -> Self {
        Self {
            library,
            interim_model,
            final_model,
            window_seconds,
            progress: None,
        }
    }

    /// Sends load messages from the decoder workers to the caller.
    ///
    /// Keep the callback alive through worker startup. Later decoder builds
    /// skip reporting once the caller drops its last strong reference.
    #[must_use]
    pub fn with_progress(mut self, progress: Weak<dyn Fn(String) + Send + Sync>) -> Self {
        self.progress = Some(progress);
        self
    }

    /// The caller's callback for the duration of this decoder build.
    pub(crate) fn live_progress(&self) -> Option<Arc<dyn Fn(String) + Send + Sync>> {
        self.progress.as_ref().and_then(Weak::upgrade)
    }
}
