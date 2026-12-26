//! Verified whisper.cpp, English speech models and Silero for local recognition.
//!
//! ## Invariants
//!
//! - A published download matches the release's SHA-256, including after a resume.
//! - Publishers share advisory locks and the same cache keys across processes.
//! - The loader sees the complete runtime directory, including its sibling libraries.

#![forbid(unsafe_code)]

mod cache;
mod download;
mod install;
mod pins;
mod platform;

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pins::{Pin, Runtime};
use reqwest::Client;
use tokio_util::sync::CancellationToken;

/// Ready-to-use paths in the application's cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assets {
    /// The whisper.cpp shared library.
    pub library: PathBuf,
    /// The low-latency `base.en` model.
    pub interim: PathBuf,
    /// The `small.en` model for completed recordings.
    pub final_model: PathBuf,
    /// The Silero voice activity detector.
    pub silero: PathBuf,
    /// Whether the selected runtime uses CUDA or Metal.
    pub gpu: bool,
}

/// One update for a download, verification or extraction stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    /// Operation and asset name.
    pub label: String,
    /// Bytes processed in this stage, including a resumed prefix.
    pub downloaded: u64,
    /// Size of the stage in bytes, when known.
    pub total: Option<u64>,
}

/// Why speech preparation stopped.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The caller requested cancellation.
    #[error("speech preparation cancelled")]
    Cancelled,
    /// The machine cannot execute any of the pinned builds.
    #[error("unsupported speech platform: {0}")]
    Unsupported(String),
    /// A cache entry would leave the cache or resolve through a link.
    #[error("invalid speech cache path: {0}")]
    UnsafePath(PathBuf),
    /// Access to a cache file or directory failed.
    #[error("speech cache {0}: {1}")]
    Io(PathBuf, #[source] io::Error),
    /// The transfer failed before verification.
    #[error("speech download {0}: {1}")]
    Download(String, #[source] reqwest::Error),
    /// A digest, size or archive member violated the release contract.
    #[error("invalid speech asset: {0}")]
    Invalid(String),
    /// The ZIP reader could not open the archive or decode a member.
    #[error("read whisper.cpp archive: {0}")]
    Archive(#[from] zip::result::ZipError),
    /// The preparation worker failed to return a result.
    #[error("speech preparation worker: {0}")]
    Worker(#[from] tokio::task::JoinError),
}

trait At<T> {
    fn at(self, path: &Path) -> Result<T, Error>;
}

impl<T> At<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T, Error> {
        self.map_err(|error| Error::Io(path.to_owned(), error))
    }
}

/// Selects the machine's runtime and prepares all four assets in a dedicated,
/// user-private cache shared by the application's processes. Run on Tokio.
/// The callback runs on a blocking worker and should return promptly.
/// Retrying after cancellation resumes eligible partial downloads.
///
/// # Errors
/// Returns [`Error::Cancelled`] on cancellation. Unsupported hardware, cache
/// errors, failed downloads and integrity failures also stop preparation.
pub async fn prepare(
    cache: &Path,
    progress: impl Fn(Progress) + Send + Sync + 'static,
    cancel: CancellationToken,
) -> Result<Assets, Error> {
    let cancel = cancel.child_token();
    let _stop_on_drop = cancel.clone().drop_guard();
    let root = cache.to_owned();
    tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let client = Client::builder()
            .user_agent(concat!("speech-assets/", env!("CARGO_PKG_VERSION")))
            .https_only(true)
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_hours(2))
            .build()
            .map_err(|error| Error::Download("HTTP client".to_owned(), error))?;
        let work = Work {
            root: std::path::absolute(&root).at(&root)?,
            client,
            progress: Box::new(progress),
            cancel,
        };
        let (runtime, fallback) = platform::select(&work)?;
        work.acquire(runtime, fallback, pins::MODELS)
    })
    .await?
}

struct Work {
    root: PathBuf,
    client: Client,
    progress: Box<dyn Fn(Progress) + Send + Sync>,
    cancel: CancellationToken,
}

impl Work {
    // Only the blocking worker drives these futures. Interrupt the wait
    // itself so a stalled peer or a held lock cannot delay cancellation.
    fn wait<T>(&self, future: impl Future<Output = T>) -> Result<T, Error> {
        tokio::runtime::Handle::current()
            .block_on(self.cancel.run_until_cancelled(future))
            .ok_or(Error::Cancelled)
    }

    fn check(&self) -> Result<(), Error> {
        if self.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        Ok(())
    }

    fn report(&self, label: &str, downloaded: u64, total: Option<u64>) -> Result<(), Error> {
        self.check()?;
        (self.progress)(Progress {
            label: label.to_owned(),
            downloaded,
            total,
        });
        self.check()
    }

    fn acquire(
        &self,
        runtime: Runtime<'_>,
        fallback: Option<Runtime<'_>>,
        [interim, final_model, silero]: [Pin<'_>; 3],
    ) -> Result<Assets, Error> {
        self.check()?;
        cache::open(&self.root)?;
        let (library, gpu) = match (self.library(runtime), fallback) {
            (Ok(library), _) => (library, runtime.gpu),
            (Err(Error::Download(..)), Some(cpu)) => {
                self.report("CUDA download unavailable, using CPU", 0, None)?;
                (self.library(cpu)?, cpu.gpu)
            }
            (Err(error), _) => return Err(error),
        };
        let assets = Assets {
            library,
            gpu,
            interim: self.model(interim)?,
            final_model: self.model(final_model)?,
            silero: self.model(silero)?,
        };
        self.check()?;
        Ok(assets)
    }
}

#[cfg(test)]
#[path = "lib-tests.rs"]
mod tests;
