//! Shared directory deduplication, regular-file scanning, and UTF-8 file reads.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use runvil_types::{Error, ErrorCode, ErrorFact, make_failure_error, with_fact};

/// Deduplicates search directories by canonical filesystem path.
#[derive(Debug, Default)]
pub(crate) struct CanonicalDirs {
    seen: BTreeSet<PathBuf>,
}

impl CanonicalDirs {
    pub(crate) fn insert(&mut self, dir: &Path) -> bool {
        let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        self.seen.insert(canonical)
    }
}

/// Lists regular files in `directory` matching `extension`, sorted by filename.
pub(crate) fn list_files_with_ext(
    directory: &Path,
    extension: &OsStr,
    keep_unstatable: bool,
) -> io::Result<Vec<(OsString, PathBuf)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension() != Some(extension) {
            continue;
        }
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => entries.push((entry.file_name(), path)),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) if keep_unstatable => entries.push((entry.file_name(), path)),
            Err(error) => return Err(error),
        }
    }
    entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    Ok(entries)
}

/// Creates `path`'s parent directory when `path` has a non-empty parent,
/// returning the parent path on failure for diagnostic context.
pub(crate) fn ensure_parent_dir(path: &Path) -> Result<(), (PathBuf, io::Error)> {
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|err| (parent.to_path_buf(), err))?;
    }
    Ok(())
}

/// Reads a UTF-8 file into memory, returning a [`runvil_types::Error`] with
/// model-facing `prose` and [`ErrorFact::Path`] / [`ErrorFact::Reason`].
pub(crate) fn read_utf8_file(
    path: &Path,
    label: &str,
    reason: &'static str,
) -> Result<String, Error> {
    fs::read_to_string(path).map_err(|error| {
        let code = match error.kind() {
            io::ErrorKind::NotFound => ErrorCode::NotFound,
            io::ErrorKind::InvalidData => ErrorCode::NotUtf8,
            _ => ErrorCode::Io,
        };
        let err = make_failure_error(
            code,
            format!("cannot read {label} {}: {error}", path.display()),
        );
        let err = with_fact(err, ErrorFact::Path, path.to_string_lossy().into_owned());
        with_fact(err, ErrorFact::Reason, reason)
    })
}
