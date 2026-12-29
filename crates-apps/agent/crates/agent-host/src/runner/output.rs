//! Atomic output file writing offloaded to blocking worker threads.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

use runvil_types::{Error, ErrorCode, ErrorFact, make_failure_error, with_fact};

use crate::discovery::ensure_parent_dir;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes `content` atomically to `path` via a synced sibling temporary file on
/// a blocking thread so `sync_all` never stalls the async executor.
pub(super) async fn write_output_atomic_async(path: PathBuf, content: String) -> Result<(), Error> {
    tokio::task::spawn_blocking(move || write_output_atomic(&path, &content))
        .await
        .map_err(|error| {
            let err =
                make_failure_error(ErrorCode::Io, format!("output writer task failed: {error}"));
            with_fact(err, ErrorFact::Reason, "output_write")
        })?
}

fn write_output_atomic(path: &Path, content: &str) -> Result<(), Error> {
    ensure_parent_dir(path).map_err(|(parent, error)| {
        output_error(
            "output_dir",
            &parent,
            format!(
                "cannot create output directory {}: {error}",
                parent.display()
            ),
        )
    })?;

    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (temp_path, mut file) = create_temp_file_in(parent).map_err(|error| {
        output_error(
            "output_temp",
            parent,
            format!(
                "cannot create temporary file in {}: {error}",
                parent.display()
            ),
        )
    })?;

    let write_result = (|| -> io::Result<()> {
        file.write_all(content.as_bytes())?;
        file.sync_all()
    })();
    drop(file);

    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(output_error(
            "output_write",
            path,
            format!("cannot write output file {}: {error}", path.display()),
        ));
    }

    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(output_error(
            "output_rename",
            path,
            format!(
                "cannot move temporary file into {}: {error}",
                path.display()
            ),
        ));
    }

    Ok(())
}

fn output_error(reason: &'static str, path: &Path, message: String) -> Error {
    let err = make_failure_error(ErrorCode::Io, message);
    let err = with_fact(err, ErrorFact::Path, path.to_string_lossy().into_owned());
    with_fact(err, ErrorFact::Reason, reason)
}

fn create_temp_file_in(parent: &Path) -> io::Result<(PathBuf, File)> {
    let pid = process::id();
    for _ in 0..64 {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".runvil-agent-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary output file",
    ))
}
