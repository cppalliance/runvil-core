//! One-time publication and owned admission for the single speech runtime.

use std::sync::{Arc, PoisonError, RwLock};

use runvil_speech_assets::Progress;
use runvil_speech_backend_whisper::{WhisperConfig, WhisperModelFactory};
use runvil_speech_engine::DecodeMode;
#[cfg(any(test, feature = "test-fixtures"))]
use runvil_speech_engine::EnginePolicy;
#[cfg(feature = "test-fixtures")]
use runvil_speech_engine::ModelFactory;
use tokio_util::sync::CancellationToken;

#[cfg(any(test, feature = "test-fixtures"))]
use crate::model::ModelNames;
use crate::model::SpeechModelInfo;
use crate::status::SpeechStatus;
use crate::{SpeechConfig, SpeechError};

#[path = "generation-lease.rs"]
mod lease;
#[path = "generation-silero.rs"]
mod silero;
#[path = "generation-snapshot.rs"]
mod snapshot;

#[cfg(feature = "test-fixtures")]
pub(crate) use lease::GenerationJob;
pub(crate) use lease::GenerationLease;
use silero::Silero;
#[cfg(any(test, feature = "test-fixtures"))]
pub(crate) use silero::SileroSource;
use snapshot::SpeechRuntime;

/// A claim is spent even when provisioning fails or returns no models.
/// Shutdown and publication use the same lock so a late load cannot reopen
/// the endpoint after its owner has stopped it.
#[derive(Debug, Default)]
enum Publication {
    #[default]
    Unclaimed,
    Claimed,
    Active(Arc<SpeechRuntime>),
    Stopped {
        configured: bool,
        failure: Option<Box<crate::Error>>,
    },
}

impl Publication {
    fn runtime(&self) -> Option<&Arc<SpeechRuntime>> {
        match self {
            Self::Active(runtime) => Some(runtime),
            _ => None,
        }
    }
}

/// Cloneable internal state used by service methods and private handlers.
#[derive(Debug, Clone, Default)]
pub(crate) struct GenerationState {
    publication: Arc<RwLock<Publication>>,
    pub(crate) batch_slots: crate::batch::BatchSlots,
}

impl GenerationState {
    fn read(&self) -> std::sync::RwLockReadGuard<'_, Publication> {
        self.publication
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Publication> {
        self.publication
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Claims the one initial load, builds the boot runtime, and publishes it.
    ///
    /// The attempt is spent whether it publishes, fails, or is cancelled, so
    /// speech remains unavailable until process restart after any outcome
    /// other than success.
    pub(crate) fn load_initial(
        &self,
        provision: impl FnOnce() -> Result<Option<SpeechConfig>, SpeechError>,
        progress: Option<&Arc<dyn Progress>>,
        cancel: &CancellationToken,
    ) -> Result<(), SpeechError> {
        self.claim_initial_load()?;
        if cancel.is_cancelled() {
            return Err(SpeechError::InitialLoadCancelled);
        }
        let prepared = provision()?;
        self.check_startup(cancel)?;
        if let Some(activity) = progress
            && prepared.is_some()
        {
            activity.set_text("Loading speech models");
        }
        let runtime = prepared
            .map(|prepared| build_whisper(prepared, progress))
            .transpose()?;
        self.publish_initial(runtime, cancel)
    }

    /// Claims the one initial load and publishes deterministic scripted workers.
    #[cfg(feature = "test-fixtures")]
    pub(crate) fn load_scripted(
        &self,
        factory: impl ModelFactory,
        policy: EnginePolicy,
        cancel: &CancellationToken,
    ) -> Result<(), SpeechError> {
        self.load_scripted_shared(Arc::new(factory), policy, None, cancel)
    }

    /// [`Self::load_scripted`] over a shared factory, for the facade's armed
    /// scripted load, provisioning `silero` first when it is given. Its
    /// takes detect speech by loudness in place of Silero.
    #[cfg(feature = "test-fixtures")]
    pub(crate) fn load_scripted_shared(
        &self,
        factory: Arc<dyn ModelFactory>,
        policy: EnginePolicy,
        silero: Option<&crate::endpoint::ScriptedSilero>,
        cancel: &CancellationToken,
    ) -> Result<(), SpeechError> {
        self.claim_initial_load()?;
        if cancel.is_cancelled() {
            return Err(SpeechError::InitialLoadCancelled);
        }
        let model = silero
            .map(|silero| (silero.0)(cancel).map_err(SpeechError::Silero))
            .transpose()?
            .unwrap_or_default();
        self.check_startup(cancel)?;
        let silero = Silero::Scripted {
            model,
            source: Arc::new(crate::test_fixtures::LoudnessSilero),
        };
        let runtime =
            SpeechRuntime::build(factory, policy, ModelNames::scripted, Vec::new(), silero)?;
        self.publish_initial(Some(runtime), cancel)
    }

    /// Claims the one initial load and publishes scripted interim workers
    /// whose takes load their Silero detector from `model` through `source`.
    #[cfg(test)]
    pub(crate) fn publish_scripted_silero(
        &self,
        model: std::path::PathBuf,
        source: Arc<dyn SileroSource>,
    ) -> Result<(), SpeechError> {
        use runvil_speech_engine::test_fixtures::ScriptedDecoder;

        self.publish_scripted_guided(ScriptedDecoder::new(), model, source, Vec::new())
    }

    /// [`Self::publish_scripted_silero`] over `decoder`, for a runtime that
    /// holds `guidance` as its configured `[stt] vocabulary`.
    #[cfg(test)]
    pub(crate) fn publish_scripted_guided(
        &self,
        decoder: runvil_speech_engine::test_fixtures::ScriptedDecoder,
        model: std::path::PathBuf,
        source: Arc<dyn SileroSource>,
        guidance: Vec<String>,
    ) -> Result<(), SpeechError> {
        use runvil_speech_engine::test_fixtures::ScriptedModelFactory;

        self.claim_initial_load()?;
        let runtime = SpeechRuntime::build(
            Arc::new(ScriptedModelFactory::new(decoder)),
            EnginePolicy::default(),
            ModelNames::scripted,
            guidance,
            Silero::Scripted { model, source },
        )?;
        self.publish_initial(Some(runtime), &CancellationToken::new())
    }

    fn check_startup(&self, cancel: &CancellationToken) -> Result<(), SpeechError> {
        if cancel.is_cancelled() || matches!(*self.read(), Publication::Stopped { .. }) {
            Err(SpeechError::InitialLoadCancelled)
        } else {
            Ok(())
        }
    }

    fn claim_initial_load(&self) -> Result<(), SpeechError> {
        let mut publication = self.write();
        match *publication {
            Publication::Unclaimed => {
                *publication = Publication::Claimed;
                Ok(())
            }
            Publication::Stopped { .. } => Err(SpeechError::InitialLoadCancelled),
            _ => Err(SpeechError::InitialLoadAttempted),
        }
    }

    fn publish_initial(
        &self,
        runtime: Option<SpeechRuntime>,
        cancel: &CancellationToken,
    ) -> Result<(), SpeechError> {
        let mut publication = self.write();
        if cancel.is_cancelled() || matches!(*publication, Publication::Stopped { .. }) {
            // Worker cleanup may block. Keep status and shutdown available.
            drop(publication);
            if let Some(runtime) = runtime
                && let Err(error) = runtime.shutdown()
            {
                tracing::error!(error = %error, "cancelled initial speech load cleanup failed");
            }
            return Err(SpeechError::InitialLoadCancelled);
        }
        if let Some(runtime) = runtime {
            *publication = Publication::Active(Arc::new(runtime));
        }
        Ok(())
    }

    /// Prevents publication, closes admission and joins any published workers.
    pub(crate) fn shutdown(&self) {
        if let Err(error) = self.try_shutdown() {
            tracing::error!(%error, "speech runtime shutdown failed");
        }
    }

    pub(crate) fn try_shutdown(&self) -> Result<(), crate::Error> {
        let generation = {
            let mut publication = self.write();
            match &*publication {
                Publication::Active(runtime) => Arc::clone(runtime),
                Publication::Stopped { failure, .. } => {
                    return failure
                        .as_deref()
                        .map_or(Ok(()), |error| Err(error.clone()));
                }
                Publication::Unclaimed | Publication::Claimed => {
                    *publication = Publication::Stopped {
                        configured: false,
                        failure: None,
                    };
                    return Ok(());
                }
            }
        };
        generation.admission.shutdown();
        generation.admission.wait_until_idle();
        // Keep the runtime reachable until its workers have joined. Concurrent
        // shutdown callers can safely wait on the same engine's worker locks.
        let result = generation.shutdown().map_err(crate::Error::from);
        *self.write() = Publication::Stopped {
            configured: true,
            failure: result.as_ref().err().cloned().map(Box::new),
        };
        result
    }

    pub(crate) fn active(&self) -> Option<GenerationLease> {
        let publication = self.read();
        let runtime = publication.runtime()?;
        let admission = runtime.admission.admit()?;
        Some(GenerationLease::new(Arc::clone(runtime), admission))
    }

    pub(crate) fn select(&self, name: &str) -> Option<(GenerationLease, DecodeMode)> {
        let runtime = self.active()?;
        let mode = runtime.select(name)?;
        Some((runtime, mode))
    }

    pub(crate) fn status(&self) -> SpeechStatus {
        match &*self.read() {
            Publication::Active(runtime) if runtime.admission.is_open() => runtime.status(),
            Publication::Active(_) => SpeechStatus::unready(true),
            Publication::Stopped { configured, .. } => SpeechStatus::unready(*configured),
            Publication::Unclaimed | Publication::Claimed => SpeechStatus::unready(false),
        }
    }

    pub(crate) fn models(&self) -> Vec<SpeechModelInfo> {
        self.read()
            .runtime()
            .filter(|runtime| runtime.admission.is_open())
            .map_or_else(Vec::new, |runtime| runtime.models())
    }

    #[cfg(feature = "test-fixtures")]
    pub(crate) fn counts(&self) -> Option<(usize, usize)> {
        self.read()
            .runtime()
            .map(|runtime| runtime.admission.counts())
    }

    /// Closes admission on the published runtime the way
    /// [`Self::shutdown`] does - cancelling the session epoch - without
    /// draining or retiring it, so a test can observe cancelled work while
    /// worker ownership persists.
    #[cfg(feature = "test-fixtures")]
    pub(crate) fn shutdown_admission(&self) {
        let runtime = self.read().runtime().cloned();
        if let Some(runtime) = runtime {
            runtime.admission.shutdown();
        }
    }
}

fn build_whisper(
    prepared: SpeechConfig,
    progress: Option<&Arc<dyn Progress>>,
) -> Result<SpeechRuntime, SpeechError> {
    let realtime = prepared.final_model.is_some();
    let backend_config = WhisperConfig::new(
        prepared.library,
        prepared.interim_model,
        prepared.final_model,
        prepared.window_seconds,
        progress.map(Arc::downgrade),
    )
    .with_cpu_only(prepared.cpu_only);
    let factory = Arc::new(WhisperModelFactory::new(backend_config).map_err(SpeechError::Engine)?);
    let policy = prepared.policy.with_gpu_available(factory.gpu_available());
    let silero = Silero::preload(&factory, &prepared.silero, realtime)
        .map_err(SpeechError::SileroDetector)?;
    SpeechRuntime::build(
        factory,
        policy,
        |_| prepared.names,
        prepared.guidance,
        silero,
    )
}
