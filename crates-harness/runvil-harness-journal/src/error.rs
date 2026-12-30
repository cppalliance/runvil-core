//! Error type returned by journal operations.

use std::io;

use rusqlite::ErrorCode as SqliteCode;

/// Error returned by journal operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JournalError {
    /// Underlying SQLite database error.
    #[error("journal database")]
    Database {
        /// Underlying SQLite error.
        #[source]
        source: rusqlite::Error,
    },
    /// Filesystem I/O error.
    #[error("journal file: {context}")]
    Io {
        /// Operation description.
        context: String,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// JSON serialization or deserialization error.
    #[error("journal payload")]
    Payload {
        /// Underlying `serde_json` error.
        #[source]
        source: serde_json::Error,
    },
    /// Requested run id does not exist.
    #[error("journal: unknown run {0}")]
    UnknownRun(i64),
    /// Requested run has already ended.
    #[error("journal: run {0} has ended, so it cannot be resumed")]
    RunEnded(i64),
    /// Stored row is malformed or inconsistent.
    #[error("journal: corrupt row: {0}")]
    Corrupt(String),
    /// Another session holds the journal lock.
    #[error("journal: another session writes to this journal")]
    InUse,
    /// A writer changed the selected run before the session acquired it.
    #[error("journal: run {0} changed after selection; prepare the fork or resume again")]
    Changed(i64),
    /// Session already began a run.
    #[error("journal: a session begins one run, so start or resume another session")]
    Begun,
    /// Several runs require explicit selection.
    #[error("journal: multiple unfinished runs {0:?}; select a run id to resume or abandon")]
    Ambiguous(Vec<i64>),
    /// Another run in the journal is still unfinished.
    #[error("journal: run {0} is unfinished, so resume or abandon it before a new run begins")]
    Unfinished(i64),
    /// Replay was started without the history supplied by [`crate::Session::setup`].
    #[error("journal: pass the setup returned by Session::setup to the Harness for replay")]
    Unbound,
    /// Requested fork cutoff point was not found in the parent run.
    #[error("journal: fork point not found in run {run}: {detail}")]
    ForkPointNotFound {
        /// Parent run id that was searched.
        run: i64,
        /// Explanation of which section, task, or record offset was missing.
        detail: String,
    },
}

impl JournalError {
    /// Returns whether the failure may succeed on retry without the journal files changing.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Io { .. } | Self::InUse | Self::Changed(_) => true,
            Self::Database { source } => matches!(
                source.sqlite_error_code(),
                Some(
                    SqliteCode::DatabaseBusy
                        | SqliteCode::DatabaseLocked
                        | SqliteCode::OperationInterrupted
                        | SqliteCode::SystemIoFailure
                )
            ),
            _ => false,
        }
    }
}

impl From<rusqlite::Error> for JournalError {
    fn from(source: rusqlite::Error) -> Self {
        JournalError::Database { source }
    }
}

impl From<serde_json::Error> for JournalError {
    fn from(source: serde_json::Error) -> Self {
        JournalError::Payload { source }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::num::NonZeroI32;

    use rusqlite::ffi::{Error as FfiError, ErrorCode as FfiCode};

    use super::JournalError;

    fn sqlite_err(code: FfiCode) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            FfiError {
                code,
                extended_code: NonZeroI32::new(code as i32).unwrap_or(NonZeroI32::MIN),
            },
            None,
        )
    }

    #[test]
    fn transient_errors_are_distinguished_from_corrupt_contents() {
        let transient = [
            JournalError::Io {
                context: String::from("read"),
                source: io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
            },
            JournalError::InUse,
            JournalError::Changed(1),
            JournalError::from(sqlite_err(FfiCode::DatabaseBusy)),
            JournalError::from(sqlite_err(FfiCode::DatabaseLocked)),
            JournalError::from(sqlite_err(FfiCode::OperationInterrupted)),
            JournalError::from(sqlite_err(FfiCode::SystemIoFailure)),
        ];
        let permanent = [
            JournalError::Corrupt(String::from("bad row")),
            JournalError::from(sqlite_err(FfiCode::DatabaseCorrupt)),
            JournalError::from(sqlite_err(FfiCode::NotADatabase)),
            JournalError::from(sqlite_err(FfiCode::SchemaChanged)),
        ];

        assert_eq!(
            transient
                .iter()
                .map(JournalError::is_transient)
                .collect::<Vec<_>>(),
            [true; 7]
        );
        assert_eq!(
            permanent
                .iter()
                .map(JournalError::is_transient)
                .collect::<Vec<_>>(),
            [false; 4]
        );
    }
}
