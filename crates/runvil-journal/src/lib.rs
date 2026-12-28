//! Durable ordered Host facts. See the crate README for recovery and retry semantics.
//!
//! ## Invariants
//! A submission owns one run. An open run excludes other runs in its stream.
//! A lease outlives all queued work. SQLite commits are the publication boundary.
//! The Host controls effects, encoding, disclosure and reconciliation.

mod database;
#[cfg(test)]
mod durability;
mod read;
mod write;

use serde::{Deserialize, Serialize};
use std::{num::NonZeroI64, str::FromStr};

pub use database::{Journal, Reader};
pub use write::{Begin, Writer};

/// Journal operation failure. After ambiguous I/O, look up the submission or
/// receipt before continuing. A storage retry never authorizes a Plugin call.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Database operation or persisted value decoding failed.
    #[error("journal database: {0}")]
    Database(#[from] rusqlite::Error),
    /// A file or writer lease was inaccessible.
    #[error("journal file: {0}")]
    File(#[from] std::io::Error),
    /// A blocking task failed. Check durable state before retrying.
    #[error("journal worker: {0}")]
    Worker(#[from] tokio::task::JoinError),
    /// Unsupported schema or inconsistent stored data.
    #[error("invalid Host journal: {0}")]
    Corrupt(&'static str),
    /// Caller supplied a blank identity.
    #[error("expected nonblank journal identity")]
    InvalidId,
    /// Reused submission or batch with different content.
    #[error("conflicting retry for run {0:?}")]
    Conflict(RunId),
    /// A different submission must wait for this run to finish.
    #[error("unfinished run {0:?}")]
    Unfinished(RunId),
    /// The run already has a writer.
    #[error("writer busy for run {0:?}")]
    Busy(RunId),
    /// Resume or append attempted after completion.
    #[error("run {0:?} already ended")]
    Ended(RunId),
    /// Unknown run.
    #[error("unknown run {0:?}")]
    Unknown(RunId),
    /// The writer lost ownership or missed a committed position.
    #[error("reacquire and reread run {0:?}")]
    Stale(RunId),
    /// Foreign generation, position beyond the end or missing facts.
    #[error("invalid cursor or gap, reload the stream from its snapshot")]
    Gap,
    /// A checkpoint could not finish. Committed receipts remain valid.
    #[error("checkpoint busy, retry after readers release the log")]
    CheckpointBusy,
}

type Result<T> = std::result::Result<T, Error>;

macro_rules! identity {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $name(String);

        impl TryFrom<String> for $name {
            type Error = Error;
            fn try_from(value: String) -> Result<Self> {
                if value.trim().is_empty() {
                    Err(Error::InvalidId)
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

/// Database-local run identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(try_from = "i64")]
pub struct RunId(NonZeroI64);

impl TryFrom<i64> for RunId {
    type Error = Error;
    fn try_from(id: i64) -> Result<Self> {
        NonZeroI64::new(id)
            .filter(|n| n.get() > 0)
            .map(Self)
            .ok_or(Error::Corrupt("invalid run identity"))
    }
}

/// Persist this token verbatim. Between pages it also fixes the upper bound.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    stream: Stream,
    generation: [u8; 16],
    position: i64,
    until: Option<i64>,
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

/// Atomic write. All payloads are opaque UTF-8, including empty strings.
#[derive(Clone, Debug)]
pub struct Batch {
    id: BatchId,
    facts: Vec<String>,
    /// Replacement private state for this run, retained until replaced.
    pub private: Option<String>,
    /// Public stream state through the last fact in this batch.
    pub snapshot: Option<String>,
    /// Public final outcome. Presence closes this run.
    pub terminal: Option<String>,
}
impl Batch {
    /// Start with a required first fact.
    #[must_use]
    pub fn new(id: BatchId, first: impl Into<String>) -> Self {
        Self {
            id,
            facts: vec![first.into()],
            private: None,
            snapshot: None,
            terminal: None,
        }
    }
    /// Append another fact in order.
    pub fn push(&mut self, fact: impl Into<String>) {
        self.facts.push(fact.into());
    }
}

/// One public fact with a reconnect position.
#[derive(Debug)]
pub struct Fact {
    /// Run which committed this fact.
    pub run: RunId,
    /// Resume after this item.
    pub cursor: Cursor,
    /// Host-encoded public value.
    pub value: String,
}

/// A consistent public view of a stream.
#[derive(Debug)]
pub struct Page {
    /// Latest public snapshot on initial load, including its position.
    pub snapshot: Option<Fact>,
    /// Ordered suffix after the snapshot or supplied cursor.
    pub facts: Vec<Fact>,
    /// Pass back to continue. Once equal to `high_water`, the next read polls for changes.
    pub next: Cursor,
    /// Fixed end of this pagination sequence.
    pub high_water: Cursor,
}

/// Durable public submission status.
#[derive(Debug)]
pub struct Status {
    /// Admitted run.
    pub run: RunId,
    /// Final Host outcome, or `None` while unfinished.
    pub terminal: Option<String>,
}

/// Explicit private recovery for one admitted run.
#[derive(Debug)]
pub struct Recovery {
    /// Associated stream.
    pub stream: Stream,
    /// Original submission key.
    pub submission: Submission,
    /// Original private input.
    pub input: String,
    /// Latest committed private replacement for this run.
    pub private: Option<String>,
    /// Outcome from the same database snapshot.
    pub status: Status,
}
