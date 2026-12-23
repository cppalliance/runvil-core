//! Downloads and verifies the native runtime and models used by Runvil speech.

mod install;
mod pins;

pub use pins::{Model, Runtime, WHISPER_RELEASE};
pub use runvil_types::{Error, ErrorCode, ErrorFact};

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

/// Optional status reports during acquisition and model loading.
pub trait Progress: fmt::Debug + Send + Sync {
    /// Reports the current activity.
    fn set_text(&self, text: &str);
}

/// An error acquiring a pinned speech asset.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum AssetError {
    /// Provisioning was cancelled.
    #[error("speech asset installation cancelled")]
    Cancelled,
    /// This OS and CPU architecture have no requested build.
    #[error("no packaged whisper.cpp runtime for {os}/{arch} (CUDA requested: {cuda})")]
    UnsupportedRuntime {
        /// Target operating system.
        os: &'static str,
        /// Target architecture.
        arch: &'static str,
        /// Whether CUDA was requested.
        cuda: bool,
    },
    /// The x86-64 build needs extensions this CPU does not support.
    #[error("the packaged whisper.cpp runtime requires SSE4.2, AVX, AVX2, BMI2, FMA and F16C")]
    UnsupportedCpu,
    /// A transfer or HTTP status error.
    #[error("download speech asset")]
    Download(#[from] reqwest::Error),
    /// The managed directory or file could not be accessed.
    #[error("access speech asset {path}")]
    Io {
        /// Path being read, written or published.
        path: PathBuf,
        /// Filesystem error.
        #[source]
        source: std::io::Error,
    },
    /// Downloaded or cached content differs from the pin.
    #[error("SHA-256 mismatch for {path}, expected {expected}, got {actual}")]
    Digest {
        /// The file that failed verification.
        path: PathBuf,
        /// Expected SHA-256.
        expected: String,
        /// Observed SHA-256.
        actual: String,
    },
    /// A non-regular entry, unsafe name, or inconsistent runtime cache was found.
    #[error("invalid speech asset entry {0}")]
    InvalidEntry(PathBuf),
    /// The runtime archive could not be read.
    #[error("read whisper.cpp zip archive")]
    Zip(#[from] zip::result::ZipError),
}

impl AssetError {
    fn io(path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }
}

impl From<AssetError> for Error {
    fn from(error: AssetError) -> Self {
        let (code, prose) = match &error {
            AssetError::Cancelled => (
                ErrorCode::Canceled,
                "Speech asset installation was cancelled.",
            ),
            AssetError::UnsupportedRuntime { .. } | AssetError::UnsupportedCpu => (
                ErrorCode::RequirementsUnmet,
                "This machine cannot run the requested speech runtime.",
            ),
            AssetError::Download(source) if source.is_timeout() => {
                (ErrorCode::Timeout, "The speech asset download timed out.")
            }
            AssetError::Download(_) => (
                ErrorCode::Transport,
                "The speech asset could not be downloaded.",
            ),
            AssetError::Io { .. } => (
                ErrorCode::Io,
                "The speech cache could not be read or written.",
            ),
            AssetError::InvalidEntry(_) => (
                ErrorCode::InvalidPath,
                "The speech asset contains an invalid file or directory.",
            ),
            AssetError::Zip(_) | AssetError::Digest { .. } => (
                ErrorCode::MalformedResponse,
                "The speech asset did not match the pinned release.",
            ),
        };
        let mut report = Self::new(code, error.to_string(), prose).with_cause(&error);
        if let AssetError::Io { path, .. }
        | AssetError::Digest { path, .. }
        | AssetError::InvalidEntry(path) = &error
        {
            report
                .facts
                .insert(ErrorFact::Path, path.display().to_string().into());
        }
        report
    }
}

/// A caller-selected directory for speech assets. Pass an application-owned
/// directory with write access limited to the user running the application.
///
/// Installations are addressed by version and digest. Upgrading does not
/// replace the files returned to an existing service.
#[derive(Debug, Clone)]
pub struct AssetStore {
    root: PathBuf,
}

impl AssetStore {
    /// Resolves the shared dictation cache without touching the filesystem.
    ///
    /// Uses `RUNVIL_SPEECH_CACHE` when set, otherwise `~/.cache/runvil-speech`.
    ///
    /// # Errors
    /// Returns an error for an empty override or a missing home directory.
    pub fn default_root() -> Result<PathBuf, Error> {
        std::env::var_os("RUNVIL_SPEECH_CACHE")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".cache/runvil-speech")))
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::InvalidPath,
                    "Set RUNVIL_SPEECH_CACHE to a writable directory.",
                    "No speech cache directory could be determined.",
                )
            })
    }

    /// Creates a store handle. Directories are created on first use.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Checks a cached model against its pin without writing or downloading.
    /// Returns `None` when the installation is absent.
    ///
    /// # Errors
    /// Returns an error on cancellation or an unreadable or invalid installation.
    pub fn cached_model(
        &self,
        model: Model,
        cancel: &CancellationToken,
    ) -> Result<Option<PathBuf>, Error> {
        self.cached(
            &model.parents(),
            &model.cache_version(),
            &model.pin(),
            cancel,
        )
    }

    /// Checks the cached archive and all extracted libraries without writing
    /// or downloading. Returns `None` when the installation is absent.
    ///
    /// # Errors
    /// Returns an error on cancellation or an unreadable or invalid installation.
    pub fn cached_runtime(
        &self,
        runtime: Runtime,
        cancel: &CancellationToken,
    ) -> Result<Option<PathBuf>, Error> {
        self.cached(
            &runtime.parents(),
            &runtime.cache_version(),
            &runtime.pin(),
            cancel,
        )
    }

    fn cached(
        &self,
        parents: &[&str],
        version: &str,
        pin: &install::Pin<'_>,
        cancel: &CancellationToken,
    ) -> Result<Option<PathBuf>, Error> {
        let parent = match self.directory(parents, false, cancel) {
            Ok(path) => path,
            Err(AssetError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        install::cached(&parent.join(version), pin, cancel).map_err(Into::into)
    }

    /// Installs or re-verifies a pinned model and returns its local path.
    ///
    /// This is blocking work. Use a dedicated thread in an async application.
    ///
    /// # Errors
    /// Returns an error on cancellation, transfer, verification or publication failure.
    pub fn install_model(
        &self,
        model: Model,
        progress: Option<&dyn Progress>,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, Error> {
        self.install_model_with_seed(model, None, progress, cancel)
    }

    /// Installs a pinned model, using an existing local copy of the download
    /// when its SHA-256 matches.
    ///
    /// # Errors
    /// Returns an error on cancellation, transfer, verification or publication failure.
    pub fn install_model_with_seed(
        &self,
        model: Model,
        seed: Option<&Path>,
        progress: Option<&dyn Progress>,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, Error> {
        self.install(
            &model.parents(),
            &model.cache_version(),
            &model.pin(),
            seed,
            progress,
            cancel,
        )
    }

    /// Installs or re-verifies a pinned runtime and returns the main library path.
    ///
    /// This is blocking work. Use a dedicated thread in an async application.
    ///
    /// # Errors
    /// Returns an error on cancellation, transfer, verification, archive or publication failure.
    pub fn install_runtime(
        &self,
        runtime: Runtime,
        progress: Option<&dyn Progress>,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, Error> {
        self.install_runtime_with_seed(runtime, None, progress, cancel)
    }

    /// Installs a pinned runtime, using an existing local copy of the download
    /// when its SHA-256 matches.
    ///
    /// # Errors
    /// Returns an error on cancellation, transfer, verification or publication failure.
    pub fn install_runtime_with_seed(
        &self,
        runtime: Runtime,
        seed: Option<&Path>,
        progress: Option<&dyn Progress>,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, Error> {
        self.install(
            &runtime.parents(),
            &runtime.cache_version(),
            &runtime.pin(),
            seed,
            progress,
            cancel,
        )
    }

    fn install(
        &self,
        parents: &[&str],
        version: &str,
        pin: &install::Pin<'_>,
        seed: Option<&Path>,
        progress: Option<&dyn Progress>,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, Error> {
        let parent = self.directory(parents, true, cancel)?;
        install::acquire(&parent, version, pin, seed, progress, cancel).map_err(Into::into)
    }

    fn directory(
        &self,
        components: &[&str],
        create: bool,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, AssetError> {
        install::check_cancel(cancel)?;
        if create {
            fs::create_dir_all(&self.root).map_err(|source| AssetError::io(&self.root, source))?;
        }
        install::require_directory(&self.root)?;
        let mut path =
            fs::canonicalize(&self.root).map_err(|source| AssetError::io(&self.root, source))?;
        for component in components {
            path.push(component);
            if create
                && let Err(source) = fs::create_dir(&path)
                && source.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(AssetError::io(&path, source));
            }
            install::require_directory(&path)?;
        }
        Ok(path)
    }
}

impl Model {
    fn parents(self) -> [&'static str; 2] {
        ["models", self.name()]
    }

    fn cache_version(self) -> String {
        format!("{}-{}", self.version(), self.sha256())
    }

    fn pin(self) -> install::Pin<'static> {
        install::Pin {
            url: self.source().into(),
            digest: self.sha256(),
            filename: self.filename().into(),
            runtime: None,
        }
    }
}

impl Runtime {
    fn cache_version(self) -> String {
        match self.cpu_library() {
            Some(cpu) => format!("{}-{}", self.sha256(), cpu.digest),
            None => self.sha256().into(),
        }
    }

    fn parents(self) -> [&'static str; 3] {
        ["whisper.cpp", WHISPER_RELEASE, self.platform()]
    }

    fn pin(self) -> install::Pin<'static> {
        install::Pin {
            url: self.source(),
            digest: self.sha256(),
            filename: self.archive_name(),
            runtime: Some(self),
        }
    }
}
