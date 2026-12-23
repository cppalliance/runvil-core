//! Single-take transcription on the in-process Realtime engine.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::io::AsyncRead;
use tokio_util::sync::CancellationToken;

use crate::assets::{AssetStore, Progress, Runtime};
use crate::{Error, ErrorCode, Ready, RealtimeSession, SpeechConfig, SpeechService, Unloaded};

#[cfg(feature = "microphone")]
mod microphone;
mod session;

#[cfg(feature = "microphone")]
pub use microphone::Microphone;
pub use session::{Finalizing, Listening, Session, Transcript};

/// Local speech recognition. Load once, then listen to as many takes as needed.
#[derive(Debug)]
pub struct Speech<State> {
    service: SpeechService<State>,
}

impl Speech<Unloaded> {
    /// Creates an unloaded service without touching the filesystem.
    #[must_use]
    pub fn local() -> Self {
        Self {
            service: SpeechService::new(),
        }
    }

    /// Loads the pinned runtime, base.en, small.en and Silero on a blocking worker.
    /// Uses `RUNVIL_SPEECH_CACHE` or `~/.cache/runvil-speech`.
    ///
    /// # Errors
    /// Returns a cache, download, verification or engine startup error.
    pub async fn load(self) -> Result<Speech<Ready>, Error> {
        self.load_with(LocalOptions::default()).await
    }

    /// Loads with custom provisioning options. Dropping the future requests cancellation.
    ///
    /// # Errors
    /// Returns a provisioning or startup error, or an error if the load worker failed.
    pub async fn load_with(self, options: LocalOptions) -> Result<Speech<Ready>, Error> {
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || {
            let config = options.provision(&cancel)?;
            let service = self
                .service
                .load(config, options.progress.as_ref(), &cancel)?;
            Ok(Speech { service })
        })
        .await
        .map_err(|cause| {
            Error::new(
                ErrorCode::Internal,
                "Speech startup worker exited",
                "Speech startup failed.",
            )
            .with_cause(&cause)
        })?
    }
}

impl Speech<Ready> {
    /// Streams raw mono 24 kHz signed little-endian PCM16. EOF commits the take.
    /// Call [`Session::finish`] to stop reading early. Dropping the session cancels capture.
    ///
    /// # Errors
    /// Returns a session admission or setup error. Read and decoding failures
    /// are reported by [`Session::next`].
    pub async fn listen_pcm16(
        &self,
        reader: impl AsyncRead + Unpin + Send + 'static,
    ) -> Result<Session<Listening>, Error> {
        Ok(Session::from_reader(self.open_take().await?, reader))
    }

    async fn open_take(&self) -> Result<RealtimeSession, Error> {
        let session = self.service.open_session()?;
        session.enable_captions().await?;
        Ok(session)
    }

    /// Stops active sessions and joins the decoder workers.
    ///
    /// # Errors
    /// Returns an error if shutdown could not start or a worker failed.
    pub async fn shutdown(self) -> Result<(), Error> {
        self.service.shutdown_async().await
    }
}

/// Options for [`Speech::load_with`]. The defaults match [`Speech::load`].
#[derive(Debug, Default)]
pub struct LocalOptions {
    cache: Option<PathBuf>,
    cpu_only: bool,
    library: Option<PathBuf>,
    progress: Option<Arc<dyn Progress>>,
}

impl LocalOptions {
    /// Overrides the default directory for verified binaries and models.
    #[must_use]
    pub fn cache_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.cache = Some(path.into());
        self
    }

    /// Disables GPU inference for both Whisper models.
    #[must_use]
    pub fn cpu_only(mut self) -> Self {
        self.cpu_only = true;
        self
    }

    /// Uses a trusted local CPU build instead of the pinned native runtime.
    /// Loading executes this library and its dependencies. Only models are verified.
    #[must_use]
    pub fn cpu_library(mut self, path: impl Into<PathBuf>) -> Self {
        self.library = Some(path.into());
        self.cpu_only()
    }

    /// Receives progress on the loading thread.
    #[must_use]
    pub fn progress(mut self, progress: impl Progress + 'static) -> Self {
        self.progress = Some(Arc::new(progress));
        self
    }

    fn provision(&self, cancel: &CancellationToken) -> Result<SpeechConfig, Error> {
        let cache = match &self.cache {
            None => AssetStore::default_root()?,
            Some(path) if path.as_os_str().is_empty() => {
                return Err(Error::new(
                    ErrorCode::InvalidPath,
                    "Empty speech cache path",
                    "Supply a writable directory.",
                ));
            }
            Some(path) => path.clone(),
        };
        let store = AssetStore::new(cache);
        let progress = self.progress.as_deref();
        let config = match &self.library {
            Some(path) => SpeechConfig::with_pinned_models(&store, path, progress, cancel)?,
            None => SpeechConfig::pinned(&store, Runtime::for_host()?, progress, cancel)?,
        };
        Ok(if self.cpu_only {
            config.cpu_only()
        } else {
            config
        })
    }
}

#[cfg(all(test, feature = "test-fixtures"))]
#[path = "live-tests.rs"]
mod tests;
