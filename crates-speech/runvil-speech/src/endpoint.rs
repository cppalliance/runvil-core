//! Cloneable service facade for speech lifecycle, facts, and routes.

#[cfg(feature = "test-fixtures")]
use std::fmt;
use std::sync::Arc;

use runvil_speech_assets::Progress;
use tokio_util::sync::CancellationToken;

use crate::error::SpeechError;
use crate::generation::GenerationState;
use crate::model::SpeechModelInfo;
#[cfg(feature = "test-fixtures")]
use crate::realtime::ForcedPrecommitFailure;
use crate::realtime::{RoutePolicy, SessionRegistry};
use crate::status::SpeechStatus;
use crate::{Error, SpeechConfig};

/// Scripted workers a test-fixture facade publishes on its one initial load
/// instead of the Whisper backend.
#[cfg(feature = "test-fixtures")]
#[derive(Debug, Clone)]
struct ScriptedInitialLoad {
    factory: Arc<dyn runvil_speech_engine::ModelFactory>,
    policy: runvil_speech_engine::EnginePolicy,
    silero: Option<ScriptedSilero>,
}

/// A mountable transcription endpoint for applications that serve routes
/// while provisioning speech in the background.
#[derive(Debug, Clone, Default)]
pub struct SpeechEndpoint {
    pub(crate) state: GenerationState,
    sessions: SessionRegistry,
    realtime_policy: RoutePolicy,
    #[cfg(feature = "test-fixtures")]
    scripted: Option<Arc<ScriptedInitialLoad>>,
}

impl SpeechEndpoint {
    /// Creates an inactive service.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Arms the empty facade to publish `factory`'s deterministic workers on
    /// its one initial load, replacing the Whisper backend for route,
    /// embedder, and boot-path tests.
    #[cfg(feature = "test-fixtures")]
    #[must_use]
    pub fn with_scripted_initial_load(
        mut self,
        factory: impl runvil_speech_engine::ModelFactory,
        policy: runvil_speech_engine::EnginePolicy,
    ) -> Self {
        self.scripted = Some(Arc::new(ScriptedInitialLoad {
            factory: Arc::new(factory),
            policy,
            silero: None,
        }));
        self
    }

    /// Injects Silero provisioning into a scripted load for startup tests.
    #[cfg(feature = "test-fixtures")]
    #[must_use]
    pub fn with_scripted_silero(
        mut self,
        provision: impl Fn(
            &CancellationToken,
        )
            -> Result<std::path::PathBuf, Box<dyn std::error::Error + Send + Sync>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        if let Some(scripted) = &mut self.scripted {
            Arc::make_mut(scripted).silero = Some(ScriptedSilero(Arc::new(provision)));
        }
        self
    }

    /// Attempts the process's one initial speech load from caller-selected, provisioned assets.
    ///
    /// The facade starts empty and publishes at most one runtime. The attempt
    /// is spent whether it publishes, fails, or is cancelled: speech remains
    /// unavailable until process restart, and every later call is rejected.
    /// The provisioning callback runs once after the initial load is claimed.
    /// Returning `None` leaves the service inactive. Run this blocking method
    /// on a dedicated thread in an async application.
    ///
    /// # Errors
    /// Returns the provisioning or worker startup error, a cancellation
    /// before publication, or a conflict after the first attempt.
    pub fn load_initial(
        &self,
        provision: impl FnOnce() -> Result<Option<SpeechConfig>, Error>,
        progress: Option<&Arc<dyn Progress>>,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        #[cfg(feature = "test-fixtures")]
        if let Some(scripted) = &self.scripted {
            return self
                .state
                .load_scripted_shared(
                    Arc::clone(&scripted.factory),
                    scripted.policy,
                    scripted.silero.as_ref(),
                    cancel,
                )
                .map_err(Into::into);
        }
        self.state
            .load_initial(
                || provision().map_err(SpeechError::Provision),
                progress,
                cancel,
            )
            .map_err(Into::into)
    }

    /// Stops admitting work and waits for the published runtime to unload.
    /// Call on a blocking thread. This logs worker failures. Use
    /// [`Self::try_shutdown`] to handle them or [`Self::shutdown_async`] from Tokio.
    ///
    /// Shutdown is permanent. An initial load still in progress cleans up its
    /// own workers and returns an error instead of publishing. Shutdown does
    /// not wait for an outstanding provisioning callback.
    ///
    /// Closing admission sets the cancellation flag every admitted decode
    /// carries, so a decoder that watches it can stop early.
    pub fn shutdown(&self) {
        self.state.shutdown();
    }

    /// Shuts down on the calling thread, waiting for active sessions and workers.
    ///
    /// # Errors
    /// Returns any worker join failure, including on subsequent calls.
    pub fn try_shutdown(&self) -> Result<(), Error> {
        self.state.try_shutdown()
    }

    /// Shuts down while allowing the executor to drain active sessions.
    ///
    /// # Errors
    /// Returns an error if the shutdown thread could not start or a worker failed.
    pub async fn shutdown_async(&self) -> Result<(), Error> {
        // Draining can depend on a queued blocking append. A dedicated thread
        // keeps that append runnable even with a single blocking pool thread.
        let state = self.state.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("stt-shutdown".to_owned())
            .spawn(move || {
                let _ = tx.send(state.try_shutdown());
            })
            .map_err(|cause| {
                Error::new(
                    crate::ErrorCode::Io,
                    "Start speech shutdown thread",
                    "Could not start speech shutdown.",
                )
                .with_cause(&cause)
            })?;
        rx.await.map_err(|cause| {
            Error::new(
                crate::ErrorCode::Internal,
                "Speech shutdown thread exited",
                "Speech shutdown did not complete.",
            )
            .with_cause(&cause)
        })?
    }

    /// Returns one point-in-time status snapshot.
    #[must_use]
    pub fn status(&self) -> SpeechStatus {
        self.state.status()
    }

    /// Returns physical batch models and any ready logical model from one snapshot.
    #[must_use]
    pub fn models(&self) -> Vec<SpeechModelInfo> {
        self.state.models()
    }

    /// Blocks Realtime sends after `successful_sends` for deadline tests.
    #[cfg(feature = "test-fixtures")]
    pub fn block_realtime_send_after(&mut self, successful_sends: usize) {
        self.realtime_policy = RoutePolicy::blocking_after(successful_sends);
    }

    /// Forces a typed precommit transcription failure for route tests.
    #[cfg(feature = "test-fixtures")]
    pub fn fail_realtime_precommit(&mut self) {
        self.realtime_policy
            .force_precommit_failure(ForcedPrecommitFailure::Transcription);
    }

    /// Makes the Realtime completion pass fail as soon as a session holds a
    /// committed item, to test how a session ends on failure.
    #[cfg(feature = "test-fixtures")]
    pub fn fail_realtime_finish_ready(&mut self) {
        self.realtime_policy.force_finish_ready_failure();
    }

    /// Closes admission on the published runtime the way [`Self::shutdown`]
    /// does - cancelling the session epoch - without draining or retiring
    /// it, so a test can observe cancelled work while worker ownership
    /// persists.
    #[cfg(feature = "test-fixtures")]
    pub fn shutdown_admission(&self) {
        self.state.shutdown_admission();
    }

    /// Starts a live transcription session using the calling Tokio runtime.
    ///
    /// # Errors
    /// Returns an error when the model pair is unavailable, the session
    /// limit has been reached, or the caller is outside a Tokio runtime.
    pub fn open_session(&self) -> Result<crate::RealtimeSession, Error> {
        crate::realtime::open_local(&self.state, &self.sessions, self.realtime_policy.clone())
            .map_err(Into::into)
    }

    /// Accepts an Axum WebSocket upgrade for transcription on an application route.
    ///
    /// The caller checks authentication, Origin, subprotocols and any query
    /// parameters first. The route itself selects transcription. No
    /// `intent` parameter is required here. The standard [`Self::routes`]
    /// handler still requires `?intent=transcription`.
    ///
    /// Returns HTTP 503 while the model pair is unavailable or HTTP 429
    /// when all session slots are occupied. Accepted sockets share the same
    /// session limit and shutdown as [`Self::open_session`].
    pub fn upgrade_realtime(
        &self,
        websocket: axum::extract::ws::WebSocketUpgrade,
    ) -> axum::response::Response {
        crate::realtime::upgrade_realtime(
            &self.state,
            &self.sessions,
            self.realtime_policy.clone(),
            websocket,
        )
    }

    /// Returns the batch and Realtime routes.
    ///
    /// Each endpoint admits two batch uploads at a time through worker
    /// retirement. Additional batch requests receive HTTP 429.
    pub fn routes(&self) -> axum::Router {
        crate::batch::routes(self.state.clone()).merge(crate::realtime::routes(self.clone()))
    }
}

#[cfg(feature = "test-fixtures")]
type SileroProvision = dyn Fn(&CancellationToken) -> Result<std::path::PathBuf, Box<dyn std::error::Error + Send + Sync>>
    + Send
    + Sync;

#[cfg(feature = "test-fixtures")]
#[derive(Clone)]
pub(crate) struct ScriptedSilero(pub(crate) Arc<SileroProvision>);

#[cfg(feature = "test-fixtures")]
impl fmt::Debug for ScriptedSilero {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ScriptedSilero")
            .finish_non_exhaustive()
    }
}
