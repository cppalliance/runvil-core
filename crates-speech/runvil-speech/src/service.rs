//! Typestates for an owned local transcription service.

use std::marker::PhantomData;
use std::sync::Arc;

use runvil_speech_assets::{AssetStore, Progress, Runtime};
use tokio_util::sync::CancellationToken;

use crate::{Error, RealtimeSession, SpeechConfig, SpeechEndpoint, SpeechModelInfo, SpeechStatus};

/// The service has not loaded a runtime.
#[derive(Debug)]
pub struct Unloaded;

/// The service has loaded a runtime and can admit work.
#[derive(Debug)]
pub struct Ready;

/// An owned transcription service. Loading consumes the unloaded service,
/// and shutting down consumes the ready service.
/// Only [`SpeechService<Ready>`] can open sessions.
#[derive(Debug)]
pub struct SpeechService<State> {
    endpoint: SpeechEndpoint,
    state: PhantomData<State>,
}

impl Default for SpeechService<Unloaded> {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeechService<Unloaded> {
    /// Creates a service before loading the runtime.
    #[must_use]
    pub fn new() -> Self {
        Self {
            endpoint: SpeechEndpoint::new(),
            state: PhantomData,
        }
    }

    /// Loads a runtime and models that the caller has provisioned. Call on a blocking thread.
    ///
    /// # Errors
    /// Returns an error if the assets cannot be loaded or startup is cancelled.
    pub fn load(
        self,
        config: SpeechConfig,
        progress: Option<&Arc<dyn Progress>>,
        cancel: &CancellationToken,
    ) -> Result<SpeechService<Ready>, Error> {
        self.start(|| Ok(config), progress, cancel)
    }

    /// Provisions and loads the pinned Whisper runtime and the default pair
    /// of Whisper models plus Silero. Call on a blocking thread in an async application.
    ///
    /// # Errors
    /// Returns an error if provisioning or model startup fails or is cancelled.
    pub fn load_pinned(
        self,
        store: &AssetStore,
        runtime: Runtime,
        progress: Option<&Arc<dyn Progress>>,
        cancel: &CancellationToken,
    ) -> Result<SpeechService<Ready>, Error> {
        self.start(
            || SpeechConfig::pinned(store, runtime, progress.map(AsRef::as_ref), cancel),
            progress,
            cancel,
        )
    }

    fn start(
        self,
        provision: impl FnOnce() -> Result<SpeechConfig, Error>,
        progress: Option<&Arc<dyn Progress>>,
        cancel: &CancellationToken,
    ) -> Result<SpeechService<Ready>, Error> {
        self.endpoint
            .load_initial(|| provision().map(Some), progress, cancel)?;
        Ok(SpeechService {
            endpoint: self.endpoint,
            state: PhantomData,
        })
    }
}

impl SpeechService<Ready> {
    /// Opens an in-process live transcription session on the current Tokio runtime.
    ///
    /// # Errors
    /// Returns an error if the final model or Tokio runtime is unavailable
    /// or if the session limit has been reached.
    pub fn open_session(&self) -> Result<RealtimeSession, Error> {
        self.endpoint.open_session()
    }

    /// Accepts a transcription WebSocket after the application checks the request.
    /// See [`SpeechEndpoint::upgrade_realtime`] for admission and request policy.
    pub fn upgrade_realtime(
        &self,
        websocket: axum::extract::ws::WebSocketUpgrade,
    ) -> axum::response::Response {
        self.endpoint.upgrade_realtime(websocket)
    }

    /// Returns the transcription and Realtime routes.
    pub fn routes(&self) -> axum::Router {
        self.endpoint.routes()
    }

    /// Returns the physical and logical models served by this runtime.
    #[must_use]
    pub fn models(&self) -> Vec<SpeechModelInfo> {
        self.endpoint.models()
    }

    /// Returns the current runtime status.
    #[must_use]
    pub fn status(&self) -> SpeechStatus {
        self.endpoint.status()
    }

    /// Ends active work and joins the decoder workers. Call on a blocking thread.
    /// Worker failures are logged. Use [`Self::try_shutdown`] to handle them.
    pub fn shutdown(self) {
        self.endpoint.shutdown();
    }

    /// Ends active work and joins the decoder workers on the calling thread.
    ///
    /// # Errors
    /// Returns any worker join failure.
    pub fn try_shutdown(self) -> Result<(), Error> {
        self.endpoint.try_shutdown()
    }

    /// Ends active work and joins the decoder workers without blocking Tokio.
    ///
    /// # Errors
    /// Returns an error if the shutdown thread could not start or a worker failed.
    pub async fn shutdown_async(self) -> Result<(), Error> {
        self.endpoint.shutdown_async().await
    }
}

#[cfg(all(test, feature = "test-fixtures"))]
impl SpeechService<Ready> {
    pub(crate) fn scripted(endpoint: SpeechEndpoint) -> Self {
        assert!(endpoint.status().ready());
        Self {
            endpoint,
            state: PhantomData,
        }
    }
}
