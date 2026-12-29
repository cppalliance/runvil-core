//! Convert local I/O failures without logging URLs or credential input.

use std::io;

use runvil_types::{Error, ErrorCode};

/// Run synchronous keyring or vault work away from the async executor.
pub(crate) async fn storage_task<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| Error::from_text(ErrorCode::Io, "credential storage task failed"))?
}

pub(crate) fn io_error(operation: &'static str) -> impl FnOnce(io::Error) -> Error {
    move |err| {
        Error::new(
            ErrorCode::Io,
            format!("{operation}: {}", err.kind()),
            operation,
        )
    }
}
