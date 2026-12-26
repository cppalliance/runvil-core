//! Read the cache and recording arguments shared by both examples.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
#[error("read {path}: {source}")]
struct RecordingError {
    path: PathBuf,
    source: std::io::Error,
}

pub(super) fn input() -> Result<(PathBuf, Vec<u8>), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let cache = PathBuf::from(args.next().ok_or("expected a speech cache directory")?);
    let path = PathBuf::from(args.next().ok_or("expected a recording")?);
    let bytes = std::fs::read(&path).map_err(|source| RecordingError { path, source })?;
    Ok((cache, bytes))
}
