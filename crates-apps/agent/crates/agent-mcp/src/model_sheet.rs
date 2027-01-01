//! On-disk cache and cancellable 24-hour background refresh for
//! `cloud-provider-models.json.gz`.
//!
//! Stores the exact gzipped bytes returned by `fetch_model_sheet` (so this
//! crate needs no `flate2` dependency) alongside a small JSON sidecar holding
//! the `ETag`, fetch timestamp, and sheet `generated_at`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use runvil_host::client::{DEFAULT_MODEL_SHEET_URL, ModelSheetFetch, fetch_model_sheet};
use runvil_host::providers::{ModelSheet, install_model_sheet};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

const CACHE_FILE_NAME: &str = "cloud-provider-models.json.gz";
const META_FILE_NAME: &str = "cloud-provider-models.meta.json";
const MAX_COMPRESSED_CACHE_BYTES: u64 = 2 * 1024 * 1024;
const REFRESH_INTERVAL: Duration = Duration::from_hours(24);
const ERROR_RETRY_INTERVAL: Duration = Duration::from_hours(1);
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CacheMeta {
    #[serde(default)]
    etag: Option<String>,
    fetched_at_unix_secs: u64,
    generated_at: String,
}

/// Default cache directory (`~/.runvil/cache`) when a home directory exists.
pub(crate) fn default_cache_dir() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".runvil").join("cache"))
}

/// Loads any cached sheet and optionally starts the 24-hour refresh loop.
pub(crate) fn start_for_server(
    refresh: bool,
    cache_dir: Option<&Path>,
    url: Option<String>,
    shutdown_rx: &watch::Sender<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    let dir = cache_dir
        .map(Path::to_path_buf)
        .or_else(|| refresh.then(default_cache_dir).flatten());
    load_cached(dir.as_deref());
    refresh.then(|| spawn_refresh_loop(dir, effective_url(url), shutdown_rx.subscribe()))
}

/// Loads `cloud-provider-models.json.gz` from `cache_dir` if present and valid,
/// installing it when strictly newer than the active in-memory sheet.
///
/// Missing or corrupt cache files are ignored cleanly so startup never fails.
pub(crate) fn load_cached(cache_dir: Option<&Path>) -> bool {
    let Some(dir) = cache_dir else {
        return false;
    };
    let Some(sheet) = read_cached_sheet(dir) else {
        return false;
    };
    install_model_sheet(sheet)
}

/// Spawns one background refresh task that stops promptly when `shutdown_rx` changes.
pub(crate) fn spawn_refresh_loop(
    cache_dir: Option<PathBuf>,
    url: String,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let wait = initial_wait(cache_dir.as_deref(), now_unix_secs());
            if !wait.is_zero() && wait_or_shutdown(wait, &mut shutdown_rx).await {
                break;
            }
            let outcome = tokio::select! {
                biased;
                _ = shutdown_rx.changed() => break,
                res = refresh_once(cache_dir.as_deref(), &url, now_unix_secs()) => res,
            };
            let next_wait = match outcome {
                Ok(_) => REFRESH_INTERVAL,
                Err(_) => ERROR_RETRY_INTERVAL,
            };
            if wait_or_shutdown(next_wait, &mut shutdown_rx).await {
                break;
            }
        }
    })
}

/// Outcome of a single refresh attempt (used by unit tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshOutcome {
    Updated { installed: bool },
    NotModified,
}

pub(crate) async fn refresh_once(
    cache_dir: Option<&Path>,
    url: &str,
    now_secs: u64,
) -> Result<RefreshOutcome, runvil_types::Error> {
    // Only send a cached ETag when the corresponding gzip file is present and valid,
    // so a missing or corrupt cache forces a fresh download rather than a 304.
    let etag = cache_dir.and_then(usable_etag);
    match fetch_model_sheet(url, etag.as_deref(), FETCH_TIMEOUT).await? {
        ModelSheetFetch::NotModified => {
            if let Some(dir) = cache_dir
                && let Some(mut meta) = read_meta(dir)
            {
                meta.fetched_at_unix_secs = now_secs;
                let _ = write_meta(dir, &meta);
            }
            Ok(RefreshOutcome::NotModified)
        }
        ModelSheetFetch::Updated {
            sheet,
            raw_gzip,
            etag,
        } => {
            let generated_at = sheet.generated_at().to_owned();
            // Do not downgrade an existing valid on-disk cache if a CDN serves an older copy.
            let should_persist = cache_dir
                .and_then(read_cached_sheet)
                .is_none_or(|cached| !cached.is_newer_than(&sheet));
            let installed = install_model_sheet(sheet);
            if should_persist && let Some(dir) = cache_dir {
                let _ = write_atomic(dir, CACHE_FILE_NAME, &raw_gzip);
                let meta = CacheMeta {
                    etag,
                    fetched_at_unix_secs: now_secs,
                    generated_at,
                };
                let _ = write_meta(dir, &meta);
            }
            Ok(RefreshOutcome::Updated { installed })
        }
    }
}

pub(crate) fn effective_url(override_url: Option<String>) -> String {
    override_url.unwrap_or_else(|| DEFAULT_MODEL_SHEET_URL.to_owned())
}

fn initial_wait(cache_dir: Option<&Path>, now_secs: u64) -> Duration {
    let Some(dir) = cache_dir else {
        return Duration::ZERO;
    };
    if !has_valid_cache(dir) {
        return Duration::ZERO;
    }
    let Some(meta) = read_meta(dir) else {
        return Duration::ZERO;
    };
    let elapsed = Duration::from_secs(now_secs.saturating_sub(meta.fetched_at_unix_secs));
    REFRESH_INTERVAL.saturating_sub(elapsed)
}

fn read_cached_sheet(dir: &Path) -> Option<ModelSheet> {
    let bytes = read_bounded(dir.join(CACHE_FILE_NAME), MAX_COMPRESSED_CACHE_BYTES)?;
    ModelSheet::parse_gzip(&bytes).ok()
}

fn read_bounded(path: PathBuf, max_bytes: u64) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= max_bytes).then_some(bytes)
}

fn has_valid_cache(dir: &Path) -> bool {
    read_cached_sheet(dir).is_some()
}

fn usable_etag(dir: &Path) -> Option<String> {
    if !has_valid_cache(dir) {
        return None;
    }
    read_meta(dir)?.etag.filter(|s| !s.trim().is_empty())
}

fn read_meta(dir: &Path) -> Option<CacheMeta> {
    let raw = fs::read(dir.join(META_FILE_NAME)).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn write_meta(dir: &Path, meta: &CacheMeta) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(meta).map_err(io::Error::other)?;
    write_atomic(dir, META_FILE_NAME, &bytes)
}

fn write_atomic(dir: &Path, file_name: &str, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let target = dir.join(file_name);
    let (temp_path, mut file) = create_temp_file_in(dir, file_name)?;
    let result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(err) = result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    if let Err(err) = rename_replacing(&temp_path, &target) {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    #[cfg(unix)]
    if let Ok(folder) = File::open(dir) {
        let _ = folder.sync_all();
    }
    Ok(())
}

fn create_temp_file_in(parent: &Path, file_name: &str) -> io::Result<(PathBuf, File)> {
    let pid = process::id();
    for _ in 0..64 {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate temporary cache file",
    ))
}

fn rename_replacing(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut retries = 3;
        loop {
            match fs::rename(from, to) {
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied && retries > 0 => {
                    retries -= 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }
    #[cfg(not(windows))]
    fs::rename(from, to)
}

async fn wait_or_shutdown(delay: Duration, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        biased;
        changed = shutdown_rx.changed() => changed.is_err() || *shutdown_rx.borrow(),
        () = tokio::time::sleep(delay) => false,
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
#[path = "model_sheet-tests.rs"]
mod tests;
