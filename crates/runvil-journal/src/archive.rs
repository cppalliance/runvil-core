//! Versioned fork selection and bounded, privileged archive inspection.

use crate::{Batch, Journal, Position, Result, RunId, RunView, RunWriter};
use std::ops::Range;

token!(
    Revision,
    "Opaque identity of one committed archive version."
);

/// Trusted inspection without recording authority.
pub trait ArchiveReader: Send + Sync {
    /// List archives in admission order.
    ///
    /// # Errors
    /// Reports storage or schema failures.
    fn runs(&self) -> Result<Vec<ArchiveInfo>>;

    /// List unfinished archives in admission order.
    ///
    /// # Errors
    /// Reports storage or schema failures.
    fn unfinished_runs(&self) -> Result<Vec<ArchiveInfo>> {
        Ok(self
            .runs()?
            .into_iter()
            .filter(|info| !info.finished)
            .collect())
    }

    /// Pin one consistent version, including private data.
    ///
    /// # Errors
    /// Rejects missing or unreadable archives.
    fn archive(&self, run: RunId) -> Result<Box<dyn ArchiveView + '_>>;
}

/// Selection metadata and details from one snapshot.
pub trait ArchiveView: RunView {
    /// Version and published ancestry.
    fn info(&self) -> &ArchiveInfo;

    /// Read ordered boundary notes. Use `0..end + 1` for full inspection,
    /// and `0..cut` to exclude notes at a fork boundary.
    ///
    /// # Errors
    /// Rejects invalid ranges and reports unreadable notes.
    fn notes(&self, range: Range<Position>) -> Result<Vec<Note>>;

    /// Load one local group in name order.
    ///
    /// # Errors
    /// Reports storage failures.
    fn attachments(&self, group: &str) -> Result<Vec<Attachment>>;
}

/// Exclusive recording and settlement for archives.
pub trait ForkJournal: Journal + ArchiveReader {
    /// Check the selection under the archive lease. A root requires every archive
    /// to be finished. A fork may select an unfinished parent. The initial summary is the input.
    ///
    /// # Errors
    /// Returns [`crate::Error::Unfinished`] for a root blocked by an interrupted
    /// archive. Also rejects a busy archive, stale revision or out-of-bounds prefix.
    fn begin_archive(&self, origin: Origin, input: &str) -> Result<Box<dyn ArchiveWriter>>;

    /// Seal an interrupted archive with the supplied outcome as summary and terminal.
    ///
    /// # Errors
    /// Rejects busy, missing, finished or ambiguous selections.
    fn abandon(&self, run: RunId, guard: AbandonGuard, outcome: &str) -> Result<()>;
}

/// A child may record setup or failure before publishing verified ancestry.
pub trait ArchiveWriter: RunWriter<ArchiveBatch> {
    /// Publish the selected parent range together with verified boundary notes and attachments at `end`.
    ///
    /// # Errors
    /// Rejects roots, repeated publication, entry or terminal changes, sealed or stale writers.
    fn publish_prefix_with(&mut self, batch: &ArchiveBatch) -> Result<Position>;

    /// Publish the selected parent range exactly once after verification.
    ///
    /// # Errors
    /// Rejects roots, repeated publication, sealed or stale writers.
    fn publish_prefix(&mut self) -> Result<Position> {
        self.publish_prefix_with(&ArchiveBatch::default())
    }
}

/// Starting point for a new archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Ready at position zero.
    Root,
    /// Awaiting verification of the selected range.
    Fork(Prefix),
}

/// A half-open parent range starting at zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prefix {
    /// Selected archive.
    pub parent: RunId,
    /// Version observed at selection.
    pub revision: Revision,
    /// Number of inherited entries.
    pub end: Position,
}

/// Lightweight listing and fork selection metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveInfo {
    /// Archive identity.
    pub id: RunId,
    /// Changes with every publication, including a note-only commit.
    pub revision: Revision,
    /// Verified ancestry only.
    pub parent: Option<Prefix>,
    /// Next entry position.
    pub end: Position,
    /// Host-defined listing payload.
    pub summary: String,
    /// Whether the run has a terminal outcome.
    pub finished: bool,
}

/// Selection to recheck under the archive lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbandonGuard {
    /// Settle the named archive.
    Selected,
    /// Also require that this is the sole unfinished archive.
    OnlyUnfinished,
}

/// One atomic archive update.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveBatch {
    /// Ordered entries and state changes.
    pub changes: Batch,
    /// Replacement listing payload.
    pub summary: Option<String>,
    /// Ordered annotations before this batch's entries.
    pub notes: Vec<String>,
    /// Local named data to persist together with the update.
    pub attachments: Vec<Attachment>,
}

/// Annotation at an entry boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    /// Count of entries preceding the annotation.
    pub at: Position,
    /// Zero-based order among notes at this boundary.
    pub ordinal: u64,
    /// Host-defined contents.
    pub body: String,
}

/// Named binary object local to one archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    /// Independently readable collection.
    pub group: String,
    /// Key within the group.
    pub name: String,
    /// Host-defined contents.
    pub bytes: Vec<u8>,
}
