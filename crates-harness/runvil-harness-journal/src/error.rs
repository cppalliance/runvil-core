//! Error type returned by journal operations.

use std::io;

use runvil_journal::Error as BackendError;

/// Error returned by journal operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JournalError {
    /// Storage or publication failure. Reconcile an uncertain commit before retrying.
    #[error(transparent)]
    Database {
        /// Underlying backend error.
        source: BackendError,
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
    #[error("journal: run {0} has ended")]
    RunEnded(i64),
    /// Stored row is malformed or inconsistent.
    #[error("journal: corrupt row: {0}")]
    Corrupt(String),
    /// Another session holds the journal lock.
    #[error("journal: another session writes to this journal")]
    InUse,
    /// A writer changed the selected run before the session acquired it.
    #[error("journal: run {0} changed after selection; prepare the fork again")]
    Changed(i64),
    /// Session already began a run.
    #[error("journal: a session begins one run, so start another session")]
    Begun,
    /// Several runs require explicit selection.
    #[error("journal: multiple unfinished runs {0:?}; select a run id to fork or abandon")]
    Ambiguous(Vec<i64>),
    /// Another run in the journal is still unfinished.
    #[error("journal: run {0} is unfinished, so fork or abandon it before a new run begins")]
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
        matches!(
            self,
            Self::Io { .. }
                | Self::InUse
                | Self::Changed(_)
                | Self::Database {
                    source: BackendError::Storage { .. }
                }
        )
    }
}

impl From<BackendError> for JournalError {
    fn from(source: BackendError) -> Self {
        match source {
            BackendError::Busy(_) => Self::InUse,
            BackendError::Unknown(id) => Self::UnknownRun(id.get()),
            BackendError::Ended(id) => Self::RunEnded(id.get()),
            BackendError::Unfinished(id) => Self::Unfinished(id.get()),
            BackendError::Changed(id) => Self::Changed(id.get()),
            BackendError::Corrupt(reason) => Self::Corrupt(reason),
            source => Self::Database { source },
        }
    }
}

impl From<serde_json::Error> for JournalError {
    fn from(source: serde_json::Error) -> Self {
        JournalError::Payload { source }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_errors_are_distinguished_from_corruption_and_uncertain_commits() {
        let id = 1.try_into().unwrap();
        for error in [
            BackendError::Busy(None),
            BackendError::Changed(id),
            BackendError::Storage {
                run: Some(id),
                source: Box::new(io::Error::other("read")),
            },
        ] {
            assert!(JournalError::from(error).is_transient());
        }
        for error in [
            BackendError::Corrupt("bad row".into()),
            BackendError::Unknown(id),
            BackendError::CommitUnknown {
                run: Some(id),
                source: Box::new(io::Error::other("write")),
            },
        ] {
            assert!(!JournalError::from(error).is_transient());
        }
    }
}
