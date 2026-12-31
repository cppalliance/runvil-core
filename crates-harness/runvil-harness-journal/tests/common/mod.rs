//! Capture real Harness commits so tests can interrupt or alter a recording
//! without depending on the SQLite schema.

use runvil_harness_journal::Journal;
use runvil_journal::{
    AbandonGuard, ArchiveBatch, ArchiveInfo, ArchiveReader, ArchiveView, ArchiveWriter, Attachment,
    Entry, Error, ForkJournal, Head, Journal as Backend, Note, Origin, Position, Result, RunId,
    RunView, RunWriter, SqliteJournal,
};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub(crate) struct Recording {
    pub input: String,
    pub batches: Vec<ArchiveBatch>,
}

impl Recording {
    pub(crate) fn restore_into(&self, db: &dyn ForkJournal) {
        let mut writer = db.begin_archive(Origin::Root, &self.input).unwrap();
        for batch in &self.batches {
            writer.commit(batch).unwrap();
        }
    }

    /// Stop just before the next entry at `cut`, including any intervening
    /// notes but excluding finalization. The caller can append or drop the lease.
    pub(crate) fn interrupt(
        &self,
        db: &dyn ForkJournal,
        origin: Origin,
        cut: usize,
    ) -> Box<dyn ArchiveWriter> {
        let mut writer = db.begin_archive(origin, &self.input).unwrap();
        let mut remaining = cut;
        for batch in &self.batches {
            if batch.changes.terminal.is_some() {
                break;
            }
            if batch.changes.entries.len() > remaining {
                let mut last = batch.clone();
                last.changes.entries.truncate(remaining);
                if last != ArchiveBatch::default() {
                    writer.commit(&last).unwrap();
                }
                remaining = 0;
                break;
            }
            writer.commit(batch).unwrap();
            remaining -= batch.changes.entries.len();
        }
        assert_eq!(remaining, 0, "cut beyond captured history");
        writer
    }
}

pub(crate) struct Capture {
    db: SqliteJournal,
    last: Arc<Mutex<Recording>>,
    pub short_read: AtomicBool,
    pub fail_publish: bool,
    pub fail_switch: bool,
}

impl Capture {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            db: SqliteJournal::memory().unwrap(),
            last: Arc::default(),
            short_read: AtomicBool::new(false),
            fail_publish: false,
            fail_switch: false,
        })
    }

    pub(crate) fn journal(self: &Arc<Self>) -> Journal {
        Journal::from_backend(self.clone())
    }

    pub(crate) fn recording(&self) -> Recording {
        self.last.lock().unwrap().clone()
    }
}

impl Backend for Capture {
    fn start(&self, input: &str) -> Result<Box<dyn RunWriter>> {
        self.db.start(input)
    }

    fn snapshot(&self, id: RunId) -> Result<Box<dyn RunView + '_>> {
        self.db.snapshot(id)
    }
}

impl ArchiveReader for Capture {
    fn runs(&self) -> Result<Vec<ArchiveInfo>> {
        self.db.runs()
    }

    fn unfinished_runs(&self) -> Result<Vec<ArchiveInfo>> {
        self.db.unfinished_runs()
    }

    fn archive(&self, id: RunId) -> Result<Box<dyn ArchiveView + '_>> {
        let view = self.db.archive(id)?;
        if self.short_read.load(Ordering::Relaxed) {
            return Ok(Box::new(ShortRead(view)));
        }
        Ok(view)
    }
}

struct ShortRead<'a>(Box<dyn ArchiveView + 'a>);

impl RunView for ShortRead<'_> {
    fn head(&self) -> &Head {
        self.0.head()
    }

    fn entries(&self, range: Range<Position>) -> Result<Vec<Entry>> {
        let mut entries = self.0.entries(range)?;
        if entries.len() > 1 {
            entries.remove(1);
        }
        Ok(entries)
    }
}

impl ArchiveView for ShortRead<'_> {
    fn info(&self) -> &ArchiveInfo {
        self.0.info()
    }

    fn notes(&self, range: Range<Position>) -> Result<Vec<Note>> {
        self.0.notes(range)
    }

    fn attachments(&self, group: &str) -> Result<Vec<Attachment>> {
        self.0.attachments(group)
    }
}

impl ForkJournal for Capture {
    fn begin_archive(&self, origin: Origin, input: &str) -> Result<Box<dyn ArchiveWriter>> {
        let writer = self.db.begin_archive(origin, input)?;
        *self.last.lock().unwrap() = Recording {
            input: input.to_owned(),
            batches: Vec::new(),
        };
        Ok(Box::new(CaptureWriter {
            writer,
            last: self.last.clone(),
            fail_publish: self.fail_publish,
            fail_switch: self.fail_switch,
        }))
    }

    fn abandon(&self, id: RunId, guard: AbandonGuard, outcome: &str) -> Result<()> {
        self.db.abandon(id, guard, outcome)
    }
}

struct CaptureWriter {
    writer: Box<dyn ArchiveWriter>,
    last: Arc<Mutex<Recording>>,
    fail_publish: bool,
    fail_switch: bool,
}

impl RunWriter<ArchiveBatch> for CaptureWriter {
    fn id(&self) -> RunId {
        self.writer.id()
    }

    fn commit(&mut self, batch: &ArchiveBatch) -> Result<Position> {
        if self.fail_switch
            && batch
                .notes
                .iter()
                .any(|body| body.contains("catalog_switch"))
        {
            assert_eq!(batch.attachments.len(), 1);
            assert_eq!(batch.attachments[0].group, "models");
            return Err(Error::Invalid("injected switch failure".into()));
        }
        let end = self.writer.commit(batch)?;
        self.last.lock().unwrap().batches.push(batch.clone());
        Ok(end)
    }
}

impl ArchiveWriter for CaptureWriter {
    fn publish_prefix_with(&mut self, batch: &ArchiveBatch) -> Result<Position> {
        if self.fail_publish {
            return Err(Error::Invalid("injected prefix publication failure".into()));
        }
        let end = self.writer.publish_prefix_with(batch)?;
        if !batch.notes.is_empty()
            || !batch.attachments.is_empty()
            || batch.changes.state.is_some()
            || batch.summary.is_some()
        {
            self.last.lock().unwrap().batches.push(batch.clone());
        }
        Ok(end)
    }
}
