//! Synchronous, ordered Host storage. Release snapshots before replay,
//! callbacks or external work. The Host owns execution and reconciliation.

use serde::{Deserialize, Serialize};
use std::{num::NonZeroI64, ops::Range};

/// Result of a journal operation.
pub type Result<T> = std::result::Result<T, Error>;

/// A rejection publishes nothing. For [`Error::CommitUnknown`], stop dispatch,
/// drop the writer and reconcile under ownership before continuing.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A run lease, archive lease or checkpoint is busy.
    #[error("journal busy (run: {0:?})")]
    Busy(Option<RunId>),
    /// Reused submission or batch with different content.
    #[error("conflicting retry for run {0:?}")]
    Conflict(RunId),
    /// This run blocks a new submission, root archive or unambiguous abandonment.
    #[error("unfinished run {0:?}")]
    Unfinished(RunId),
    /// Resume or append attempted after completion.
    #[error("run {0:?} already ended")]
    Ended(RunId),
    /// Unknown run.
    #[error("unknown run {0:?}")]
    Unknown(RunId),
    /// The selected revision or writer ownership has changed.
    #[error("reselect or reacquire run {0:?}")]
    Changed(RunId),
    /// Foreign generation, position beyond the end or missing facts.
    #[error("invalid cursor or gap, reload the stream from its snapshot")]
    Gap,
    /// The request violates a journal precondition.
    #[error("invalid journal request: {0}")]
    Invalid(String),
    /// The persisted schema or contents are inconsistent.
    #[error("invalid journal: {0}")]
    Corrupt(String),
    /// Storage failed outside the publication boundary.
    #[error("journal storage (run: {run:?}): {source}")]
    Storage {
        /// Affected run when known.
        run: Option<RunId>,
        /// Original backend failure.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// Storage may have committed even though acknowledgment failed.
    #[error("journal commit uncertain (run: {run:?}): {source}")]
    CommitUnknown {
        /// An already committed identity. New admissions report `None` because
        /// an uncommitted ID can be reused for unrelated input.
        run: Option<RunId>,
        /// Original backend failure.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

macro_rules! token {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
        #[serde(try_from = "Vec<u8>")]
        pub struct $name(Vec<u8>);

        impl TryFrom<Vec<u8>> for $name {
            type Error = crate::Error;
            fn try_from(value: Vec<u8>) -> crate::Result<Self> {
                if value.is_empty() {
                    Err(crate::Error::Invalid(
                        concat!("empty ", stringify!($name)).into(),
                    ))
                } else {
                    Ok(Self(value))
                }
            }
        }
        impl AsRef<[u8]> for $name {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
    };
}

pub mod archive;
mod memory;
pub mod stream;
pub use archive::*;
pub use memory::MemoryJournal;
pub use stream::*;

#[cfg(feature = "sqlite")]
mod database;
#[cfg(feature = "sqlite")]
pub use database::{SqliteJournal, SqliteReader};

/// Database-local run identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "i64")]
pub struct RunId(NonZeroI64);

impl RunId {
    /// Return the persisted representation.
    #[must_use]
    pub fn get(self) -> i64 {
        self.0.get()
    }
}

impl TryFrom<i64> for RunId {
    type Error = Error;
    fn try_from(id: i64) -> Result<Self> {
        NonZeroI64::new(id)
            .filter(|n| n.get() > 0)
            .map(Self)
            .ok_or_else(|| Error::Invalid("expected a positive run identity".into()))
    }
}

/// Number of committed entries, including verified ancestry.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
pub struct Position(pub u64);

/// Minimum storage contract for a Host.
pub trait Journal: Send + Sync {
    /// Admit an input and grant exclusive recording.
    ///
    /// # Errors
    /// Returns a storage or admission failure.
    fn start(&self, input: &str) -> Result<Box<dyn RunWriter>>;

    /// Pin a privileged snapshot of one run.
    ///
    /// # Errors
    /// Returns [`Error::Unknown`] for a missing run or a storage failure.
    fn snapshot(&self, run: RunId) -> Result<Box<dyn RunView + '_>>;
}

/// Exclusive recording lease. Drop to release an unfinished run.
pub trait RunWriter<B = Batch, R = Position>: Send {
    /// Run owned by this writer.
    fn id(&self) -> RunId;

    /// Publish the whole batch atomically. A terminal commit seals the run.
    ///
    /// # Errors
    /// Rejects empty changes, stale ownership and writes after completion.
    /// Reconcile [`Error::CommitUnknown`] before any external action.
    fn commit(&mut self, batch: &B) -> Result<R>;
}

/// Consistent, privileged view of a single run.
pub trait RunView {
    /// Metadata and private state at selection.
    fn head(&self) -> &Head;

    /// Read a half-open range within the selected head.
    ///
    /// # Errors
    /// Rejects invalid bounds and reports missing or unreadable entries.
    fn entries(&self, range: Range<Position>) -> Result<Vec<Entry>>;
}

/// One committed version of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    /// Selected run.
    pub id: RunId,
    /// Next entry position.
    pub end: Position,
    /// Original private input.
    pub input: String,
    /// Latest private recovery state.
    pub state: Option<String>,
    /// Sealed outcome, if any.
    pub terminal: Option<String>,
}

/// Opaque Host record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Host-defined discriminator.
    pub kind: String,
    /// Host-defined contents.
    pub body: String,
}

/// One publication boundary. State-only commits leave the position unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Batch {
    /// Ordered suffix.
    pub entries: Vec<Entry>,
    /// Replacement private state when present.
    pub state: Option<String>,
    /// Final outcome when present.
    pub terminal: Option<String>,
}
