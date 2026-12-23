//! Request and worker ownership for one admitted speech runtime.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use runvil_speech_engine::{
    DecodeMode, DecodeOutput, DecodeRequest, DetectorError, SpeechDetector, TranscribeError,
};

#[cfg(feature = "test-fixtures")]
use crate::admission::JobLease;
use crate::admission::{AdmissionLease, SessionEpoch};

use super::snapshot::SpeechRuntime;

/// One explicitly counted request or session borrowing a complete runtime.
#[derive(Debug)]
pub(crate) struct GenerationLease {
    runtime: Option<Arc<SpeechRuntime>>,
    admission: AdmissionLease,
}

impl Clone for GenerationLease {
    fn clone(&self) -> Self {
        Self {
            runtime: self.runtime.as_ref().map(Arc::clone),
            admission: self.admission.clone(),
        }
    }
}

impl Drop for GenerationLease {
    fn drop(&mut self) {
        drop(self.runtime.take());
    }
}

impl GenerationLease {
    pub(super) fn new(runtime: Arc<SpeechRuntime>, admission: AdmissionLease) -> Self {
        Self {
            runtime: Some(runtime),
            admission,
        }
    }

    fn runtime(&self) -> &SpeechRuntime {
        self.runtime
            .as_deref()
            .unwrap_or_else(|| unreachable!("generation lease is live until drop"))
    }

    pub(crate) fn guidance(&self, terms: Vec<String>) -> Arc<[String]> {
        let configured = &self.runtime().guidance;
        if terms.is_empty() {
            return Arc::clone(configured);
        }
        configured.iter().cloned().chain(terms).collect()
    }

    /// Acquires an exclusive, fresh stream for the open input.
    pub(crate) fn speech_detector(&self) -> Result<Box<dyn SpeechDetector>, DetectorError> {
        self.runtime().silero.detector()
    }

    pub(super) fn select(&self, name: &str) -> Option<DecodeMode> {
        self.runtime().select(name)
    }

    pub(crate) fn has_final_pass(&self) -> bool {
        self.runtime().has_final_pass()
    }

    pub(crate) fn window_samples(&self) -> usize {
        self.runtime().window_samples()
    }

    pub(crate) fn interval(&self) -> Duration {
        self.runtime().interval()
    }

    pub(crate) fn epoch(&self) -> &SessionEpoch {
        self.admission.epoch()
    }

    pub(crate) async fn cancelled(&self) {
        self.epoch().cancelled().await;
    }

    #[cfg(feature = "test-fixtures")]
    pub(crate) fn own_job(&self) -> Option<GenerationJob> {
        let ownership = self.admission.own_job()?;
        Some(GenerationJob {
            runtime: self.runtime.as_ref().map(Arc::clone),
            ownership: Some(ownership),
        })
    }

    pub(crate) async fn decode(
        &self,
        request: DecodeRequest,
    ) -> Result<DecodeOutput, TranscribeError> {
        let job = self
            .admission
            .own_job()
            .ok_or_else(generation_unavailable)?;
        let flag = self.epoch().cancellation_flag();
        let mut cancellation = CancelOnDrop(Some(Arc::clone(&flag)));
        // Keep ownership with the worker even when dropping this future
        // closes its reply channel before a native call has returned.
        let request = request
            .without_word_timings()
            .with_cancellation(flag)
            .with_lifetime_guard(job);
        tokio::select! {
            biased;
            () = self.cancelled() => Err(generation_unavailable()),
            result = self.runtime().decode(request) => {
                cancellation.0 = None;
                result
            }
        }
    }
}

struct CancelOnDrop(Option<Arc<AtomicBool>>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(flag) = &self.0 {
            flag.store(true, Ordering::Release);
        }
    }
}

#[cfg(feature = "test-fixtures")]
/// One worker job whose count outlives cancellation of its request future.
#[derive(Debug)]
pub(crate) struct GenerationJob {
    runtime: Option<Arc<SpeechRuntime>>,
    ownership: Option<JobLease>,
}

#[cfg(feature = "test-fixtures")]
impl Drop for GenerationJob {
    fn drop(&mut self) {
        drop(self.runtime.take());
        drop(self.ownership.take());
    }
}

fn generation_unavailable() -> TranscribeError {
    TranscribeError::inference(std::io::Error::other(
        "speech generation admission is closed",
    ))
}
