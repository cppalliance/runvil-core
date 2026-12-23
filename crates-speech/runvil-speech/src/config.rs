//! Validated speech configuration and pinned defaults.

use std::path::{Path, PathBuf};

use runvil_speech_assets::{AssetStore, Model, Progress, Runtime};
use runvil_speech_engine::EnginePolicy;
use tokio_util::sync::CancellationToken;

use crate::model::ModelNames;
use crate::{Error, ErrorCode, ErrorFact, REALTIME_TRANSCRIBE_MODEL};

/// A caller-named Whisper model at a local path.
#[derive(Debug, Clone)]
pub struct SpeechModel {
    name: String,
    path: PathBuf,
}

impl SpeechModel {
    /// Associates a transcription model name with a local file.
    ///
    /// # Errors
    /// Rejects an empty name or path and the reserved Realtime model name.
    pub fn new(name: impl Into<String>, path: impl Into<PathBuf>) -> Result<Self, Error> {
        let name = name.into();
        let path = path.into();
        let reason = if name.trim().is_empty() {
            "The speech model name cannot be empty."
        } else if name == REALTIME_TRANSCRIBE_MODEL {
            "This model name is reserved for the logical Realtime model."
        } else if path.as_os_str().is_empty() {
            "The speech model path cannot be empty."
        } else {
            return Ok(Self { name, path });
        };
        let mut error = Error::new(ErrorCode::InvalidValue, reason, reason);
        error.facts.insert(ErrorFact::Name, name.into());
        Err(error)
    }
}

/// Validated live transcription timing and prompt vocabulary.
#[derive(Debug, Clone)]
pub struct SpeechTuning {
    policy: EnginePolicy,
    window_seconds: u64,
    vocabulary: Vec<String>,
}

impl Default for SpeechTuning {
    fn default() -> Self {
        Self {
            policy: EnginePolicy::default(),
            window_seconds: 15,
            vocabulary: Vec::new(),
        }
    }
}

impl SpeechTuning {
    /// Sets the maximum interim window, the cadence between interim decodes,
    /// and the vocabulary terms passed to Whisper.
    ///
    /// # Errors
    /// Rejects zero intervals and sizes that do not fit the audio sample count.
    pub fn new(
        window_seconds: u64,
        interval_ms: u64,
        vocabulary: Vec<String>,
    ) -> Result<Self, Error> {
        let policy = EnginePolicy::new(window_seconds, interval_ms, false).map_err(|cause| {
            Error::new(
                ErrorCode::InvalidValue,
                "Invalid speech timing",
                "Supply a positive interim window and interval.",
            )
            .with_cause(&cause)
        })?;
        Ok(Self {
            policy,
            window_seconds,
            vocabulary,
        })
    }
}

/// Local artifacts and validated settings for one speech service.
#[derive(Debug)]
pub struct SpeechConfig {
    pub(crate) cpu_only: bool,
    pub(crate) library: PathBuf,
    pub(crate) interim_model: PathBuf,
    pub(crate) final_model: Option<PathBuf>,
    pub(crate) silero: PathBuf,
    pub(crate) names: ModelNames,
    pub(crate) guidance: Vec<String>,
    pub(crate) window_seconds: u64,
    pub(crate) policy: EnginePolicy,
}

impl SpeechConfig {
    /// Configures a runtime with local artifacts. Provide a final model to
    /// enable live transcription.
    ///
    /// # Errors
    /// Rejects missing native asset paths or duplicate model names.
    pub fn new(
        library: PathBuf,
        silero: PathBuf,
        interim: SpeechModel,
        final_model: Option<SpeechModel>,
        tuning: SpeechTuning,
    ) -> Result<Self, Error> {
        if library.as_os_str().is_empty() || silero.as_os_str().is_empty() {
            return Err(Error::new(
                ErrorCode::InvalidPath,
                "A speech runtime or Silero path is empty.",
                "Supply the whisper.cpp library and Silero model paths.",
            ));
        }
        let (final_name, final_model) =
            final_model.map_or((None, None), |model| (Some(model.name), Some(model.path)));
        if final_name.as_deref() == Some(&interim.name) {
            let mut error = Error::new(
                ErrorCode::InvalidValue,
                "The interim and final model names are identical.",
                "Use a different name for each speech model.",
            );
            error.facts.insert(ErrorFact::Name, interim.name.into());
            return Err(error);
        }
        let names = ModelNames::new(interim.name, final_name);
        Ok(Self {
            cpu_only: false,
            library,
            silero,
            interim_model: interim.path,
            final_model,
            names,
            guidance: tuning.vocabulary,
            window_seconds: tuning.window_seconds,
            policy: tuning.policy,
        })
    }

    /// Runs both Whisper models on the CPU, even with a Metal-capable runtime.
    /// Silero always uses the CPU. Use [`Runtime::for_host`] for a runtime
    /// that does not require CUDA.
    #[must_use]
    pub fn cpu_only(mut self) -> Self {
        self.cpu_only = true;
        self
    }

    /// Provisions the pinned runtime and models for local transcription.
    ///
    /// # Errors
    /// Returns an error when an asset cannot be provisioned or the load is cancelled.
    pub fn pinned(
        store: &AssetStore,
        runtime: Runtime,
        progress: Option<&dyn Progress>,
        cancel: &CancellationToken,
    ) -> Result<Self, Error> {
        let library = store.install_runtime(runtime, progress, cancel)?;
        Self::install_models(store, library, progress, cancel)
    }

    /// Provisions the pinned base.en, small.en and Silero models for a local
    /// whisper.cpp library. Only pass a trusted build of the pinned ABI.
    /// Loading the service executes that library and its dependencies. The
    /// asset store verifies the models only. Use [`Self::pinned`] to have it
    /// verify and provision the runtime too.
    ///
    /// # Errors
    /// Rejects an unavailable library file before downloading models. Returns
    /// an error if model provisioning fails or is cancelled.
    pub fn with_pinned_models(
        store: &AssetStore,
        library: &Path,
        progress: Option<&dyn Progress>,
        cancel: &CancellationToken,
    ) -> Result<Self, Error> {
        // A bare filename passed to dlopen searches the loader path.
        let path = library
            .canonicalize()
            .and_then(|path| {
                if path.metadata()?.is_file() {
                    Ok(path)
                } else {
                    Err(std::io::Error::other("Expected a regular file"))
                }
            })
            .map_err(|cause| {
                let mut error = Error::new(
                    ErrorCode::InvalidPath,
                    format!("Cannot open speech runtime {}", library.display()),
                    "Supply the path to a trusted whisper.cpp library file.",
                )
                .with_cause(&cause);
                error
                    .facts
                    .insert(ErrorFact::Path, library.display().to_string().into());
                error
            })?;
        Self::install_models(store, path, progress, cancel)
    }

    fn install_models(
        store: &AssetStore,
        library: PathBuf,
        progress: Option<&dyn Progress>,
        cancel: &CancellationToken,
    ) -> Result<Self, Error> {
        let model = |pin: Model| {
            let path = store.install_model(pin, progress, cancel)?;
            SpeechModel::new(pin.name(), path)
        };
        let interim = model(Model::BaseEn)?;
        let final_model = model(Model::SmallEn)?;
        let silero = store.install_model(Model::Silero, progress, cancel)?;
        Self::new(
            library,
            silero,
            interim,
            Some(final_model),
            SpeechTuning::default(),
        )
    }
}
