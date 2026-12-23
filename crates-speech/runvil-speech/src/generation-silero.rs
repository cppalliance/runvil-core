//! Exclusive Silero streams for one speech runtime.

#[cfg(any(test, feature = "test-fixtures"))]
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use runvil_speech_backend_whisper::{SileroDetector, WhisperModelFactory};
use runvil_speech_engine::{DetectorError, SpeechDetector};

use crate::realtime::MAX_ACTIVE_REALTIME_SESSIONS;

/// Scripted tests can inject a load failure at startup or on a specific take.
#[cfg(any(test, feature = "test-fixtures"))]
pub(crate) trait SileroSource: fmt::Debug + Send + Sync {
    fn load(&self, model: &Path) -> Result<Box<dyn SpeechDetector>, DetectorError>;
}

type Idle = Arc<Mutex<Vec<SileroDetector>>>;

#[derive(Debug)]
pub(super) enum Silero {
    Native(Idle),
    #[cfg(any(test, feature = "test-fixtures"))]
    Scripted {
        model: std::path::PathBuf,
        source: Arc<dyn SileroSource>,
    },
}

impl Silero {
    /// Initializing a detector changes ggml's global log callback, which
    /// requires exclusive access even on CPU. Finish every load before
    /// starting Whisper workers. Each session has one open input at most.
    pub(super) fn preload(
        factory: &WhisperModelFactory,
        model: &Path,
        realtime: bool,
    ) -> Result<Self, DetectorError> {
        // Preserve model validation for batch-only configurations.
        let first = SileroDetector::new(factory.library(), model)?;
        let mut idle = Vec::new();
        if realtime {
            idle.reserve_exact(MAX_ACTIVE_REALTIME_SESSIONS);
            idle.push(first);
            for _ in 1..MAX_ACTIVE_REALTIME_SESSIONS {
                idle.push(SileroDetector::new(factory.library(), model)?);
            }
        }
        Ok(Self::Native(Arc::new(Mutex::new(idle))))
    }

    pub(super) fn detector(&self) -> Result<Box<dyn SpeechDetector>, DetectorError> {
        match self {
            Self::Native(idle) => {
                let mut detector = idle
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pop()
                    .ok_or_else(|| DetectorError::load("no idle Silero detector"))?;
                // Reset outside the pool lock, on the append's blocking thread.
                detector.reset();
                Ok(Box::new(Stream {
                    detector: Some(detector),
                    idle: Arc::clone(idle),
                }))
            }
            #[cfg(any(test, feature = "test-fixtures"))]
            Self::Scripted { model, source } => source.load(model),
        }
    }
}

#[derive(Debug)]
struct Stream {
    detector: Option<SileroDetector>,
    idle: Idle,
}

impl SpeechDetector for Stream {
    fn classify(&mut self, chunk: &[f32]) -> Result<bool, DetectorError> {
        self.detector
            .as_mut()
            .unwrap_or_else(|| unreachable!("live stream owns a detector"))
            .classify(chunk)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(detector) = self.detector.take() {
            self.idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(detector);
        }
    }
}
