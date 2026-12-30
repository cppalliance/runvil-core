//! Keyed chat admission, recovery and subscriber projection.

use crate::{Error, Journal, Result, RunId, RunWriter};
use serde::{Deserialize, Serialize};
use std::{fmt, num::NonZeroU32, str::FromStr};

macro_rules! identity {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $name(String);

        impl TryFrom<String> for $name {
            type Error = Error;
            fn try_from(value: String) -> Result<Self> {
                if value.trim().is_empty() {
                    Err(Error::Invalid(concat!("blank ", stringify!($name)).into()))
                } else {
                    Ok(Self(value))
                }
            }
        }
        impl FromStr for $name {
            type Err = Error;
            fn from_str(value: &str) -> Result<Self> {
                value.to_owned().try_into()
            }
        }
        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}
identity!(Stream, "Stable Host stream name.");
identity!(Submission, "Input idempotency key within a stream.");
identity!(BatchId, "Commit idempotency key within a run.");
token!(
    Cursor,
    "Persist verbatim. A mid-page cursor fixes the upper bound."
);

/// Exclusive keyed recording handle.
pub type StreamWriter = dyn RunWriter<StreamBatch, Receipt>;

/// Host operations for one active turn per stream.
pub trait StreamJournal: Journal {
    /// Admit private input or recover its identity on an identical retry.
    ///
    /// # Errors
    /// Changed retries conflict. Another unfinished submission blocks admission.
    fn admit(&self, stream: &Stream, key: &Submission, input: &str) -> Result<Admission>;

    /// Resolve an admission after a lost acknowledgment.
    ///
    /// # Errors
    /// Returns a storage failure if status cannot be read.
    fn status(&self, stream: &Stream, key: &Submission) -> Result<Option<Status>>;

    /// Resolve a commit. Absence during a competing write is inconclusive.
    ///
    /// # Errors
    /// Reports unreadable or inconsistent receipts.
    fn receipt(&self, run: RunId, key: &BatchId) -> Result<Option<Receipt>>;

    /// List unfinished runs in this stream, including live owners.
    ///
    /// # Errors
    /// Reports storage failures.
    fn unfinished(&self, stream: &Stream) -> Result<Vec<RunId>>;

    /// Reacquire recording. Reread private state and receipts under ownership.
    ///
    /// # Errors
    /// Rejects unknown, busy or sealed runs.
    fn resume(&self, run: RunId) -> Result<Box<StreamWriter>>;

    /// Restrict a subscriber to public payloads in one stream.
    ///
    /// # Errors
    /// Reports storage failures.
    fn reader(&self, stream: &Stream) -> Result<Box<dyn StreamReader>>;
}

/// Subscriber access, scoped at creation.
pub trait StreamReader: Send + Sync {
    /// Load the latest public snapshot and suffix, or continue after a cursor.
    ///
    /// # Errors
    /// [`Error::Gap`] means reload from the latest snapshot.
    fn read(&self, after: Option<&Cursor>, limit: NonZeroU32) -> Result<Page>;
}

/// Only a fresh admission grants a writer.
pub enum Admission {
    /// Newly persisted submission.
    New(Box<StreamWriter>),
    /// Identical retry. Inspect before acting.
    Existing(RunId),
}

impl fmt::Debug for Admission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::New(writer) => f.debug_tuple("New").field(&writer.id()).finish(),
            Self::Existing(run) => f.debug_tuple("Existing").field(run).finish(),
        }
    }
}

/// Atomic publication of one or more public facts and optional private state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamBatch {
    /// Stable retry key.
    pub id: BatchId,
    /// Required first public fact.
    pub first: String,
    /// Further public facts in order.
    pub rest: Vec<String>,
    /// Replacement private state for this run.
    pub private: Option<String>,
    /// Public stream state through the last fact in this batch.
    pub snapshot: Option<String>,
    /// Final outcome, available through Host status.
    pub terminal: Option<String>,
}

impl StreamBatch {
    /// Start with a required first fact.
    #[must_use]
    pub fn new(id: BatchId, first: impl Into<String>) -> Self {
        Self {
            id,
            first: first.into(),
            rest: Vec::new(),
            private: None,
            snapshot: None,
            terminal: None,
        }
    }

    /// Append another fact in order.
    pub fn push(&mut self, fact: impl Into<String>) {
        self.rest.push(fact.into());
    }
}

/// Durable submission status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// Admitted run.
    pub run: RunId,
    /// Final outcome, or `None` while unfinished.
    pub terminal: Option<String>,
}

/// Inclusive committed range. A receipt describes storage, not remote dispatch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// Owning run.
    pub run: RunId,
    /// First fact in this batch.
    pub first: Cursor,
    /// Last fact in this batch.
    pub last: Cursor,
}

/// One public fact with a reconnect position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fact {
    /// Run which committed this fact.
    pub run: RunId,
    /// Resume after this item.
    pub cursor: Cursor,
    /// Host-encoded public value.
    pub value: String,
}

/// A consistent public view of a stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// Latest public snapshot on initial load.
    pub snapshot: Option<Fact>,
    /// Ordered suffix after the snapshot or supplied cursor.
    pub facts: Vec<Fact>,
    /// Pass back to continue. At `high_water`, the next read polls for changes.
    pub next: Cursor,
    /// Fixed end of this pagination sequence.
    pub high_water: Cursor,
}
