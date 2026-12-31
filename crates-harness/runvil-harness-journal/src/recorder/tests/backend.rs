//! Inject failures at contract boundaries, independent of SQLite's schema.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use runvil_harness::harness::{RunId, RunRecorder};
use runvil_journal as storage;
use storage::{
    AbandonGuard, ArchiveBatch, ArchiveInfo, ArchiveReader, ArchiveView, ArchiveWriter, Error,
    ForkJournal, Origin, Position, Result, RunView, RunWriter, SqliteJournal,
};

use super::{Finished, harness, launch, meta, setup};
use crate::{ForkPoint, Journal, JournalError, RunStatus};

#[derive(Clone, Copy)]
enum RejectMode {
    Publication,
    Terminal,
    Sources,
    AmbiguousAdmit,
}

struct Reject<T> {
    inner: T,
    mode: RejectMode,
}

impl storage::Journal for Reject<SqliteJournal> {
    fn start(&self, input: &str) -> Result<Box<dyn RunWriter>> {
        self.inner.start(input)
    }
    fn snapshot(&self, run: storage::RunId) -> Result<Box<dyn RunView + '_>> {
        self.inner.snapshot(run)
    }
}

impl ArchiveReader for Reject<SqliteJournal> {
    fn runs(&self) -> Result<Vec<ArchiveInfo>> {
        self.inner.runs()
    }
    fn unfinished_runs(&self) -> Result<Vec<ArchiveInfo>> {
        self.inner.unfinished_runs()
    }
    fn archive(&self, run: storage::RunId) -> Result<Box<dyn ArchiveView + '_>> {
        self.inner.archive(run)
    }
}

impl ForkJournal for Reject<SqliteJournal> {
    fn begin_archive(&self, origin: Origin, input: &str) -> Result<Box<dyn ArchiveWriter>> {
        if matches!(self.mode, RejectMode::AmbiguousAdmit) {
            return Err(Error::CommitUnknown {
                run: None,
                source: Box::new(std::io::Error::other("ambiguous admission")),
            });
        }
        Ok(Box::new(Reject {
            inner: self.inner.begin_archive(origin, input)?,
            mode: self.mode,
        }))
    }
    fn abandon(&self, run: storage::RunId, guard: AbandonGuard, outcome: &str) -> Result<()> {
        self.inner.abandon(run, guard, outcome)
    }
}

impl RunWriter<ArchiveBatch> for Reject<Box<dyn ArchiveWriter>> {
    fn id(&self) -> storage::RunId {
        self.inner.id()
    }
    fn commit(&mut self, batch: &ArchiveBatch) -> Result<Position> {
        if matches!(self.mode, RejectMode::Terminal) && batch.changes.terminal.is_some() {
            assert!(batch.summary.is_some());
            assert!(batch.attachments.iter().any(|file| file.group == "final"));
            return Err(Error::Invalid("terminal write refused".into()));
        }
        if matches!(self.mode, RejectMode::Sources)
            && batch.attachments.iter().any(|file| file.group == "sources")
        {
            return Err(Error::Invalid("source capture refused".into()));
        }
        self.inner.commit(batch)
    }
}

impl ArchiveWriter for Reject<Box<dyn ArchiveWriter>> {
    fn publish_prefix_with(&mut self, batch: &ArchiveBatch) -> Result<Position> {
        if matches!(self.mode, RejectMode::Publication) {
            return Err(Error::Invalid("publication refused".into()));
        }
        self.inner.publish_prefix_with(batch)
    }
}

#[tokio::test]
async fn publication_failure_seals_an_unverified_child_even_at_zero() {
    let backend = SqliteJournal::memory().unwrap();
    let journal = Journal::from_backend(Arc::new(backend.clone()));
    let parent = harness(setup(&journal.start(launch())))
        .run()
        .await
        .unwrap()
        .run_id;
    let failing = Journal::from_backend(Arc::new(Reject {
        inner: backend,
        mode: RejectMode::Publication,
    }));
    for point in [ForkPoint::Record(0), ForkPoint::PauseOrEnd] {
        let child = failing.fork(parent, point, None).unwrap();
        let finished = Arc::new(Finished {
            journal: journal.clone(),
            ends: AtomicUsize::new(0),
        });
        child.set_observer(finished.clone());
        let error = harness(setup(&child)).run().await.unwrap_err();
        assert!(
            error.message.contains("could not publish replay"),
            "{error}"
        );
        assert_eq!(finished.ends.load(Ordering::Relaxed), 1);
        let id = child.run_id().unwrap();
        let info = journal.run_info(id).unwrap();
        assert_eq!(info.status, RunStatus::Failed);
        assert_eq!(info.parent_run_id, Some(parent));
        assert_eq!(info.replayed_records, 0);
        assert_eq!(info.record_count, 0);
        assert!(journal.fork(id, ForkPoint::Record(0), None).is_err());
    }
    let retry = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    assert_eq!(
        harness(setup(&retry)).run().await.unwrap().result.unwrap(),
        "ok"
    );
}

#[test]
fn terminal_failure_releases_even_a_retained_recorder() {
    let backend = SqliteJournal::memory().unwrap();
    let reader = Journal::from_reader(Arc::new(backend.clone()));
    let journal = Journal::from_backend(Arc::new(Reject {
        inner: backend,
        mode: RejectMode::Terminal,
    }));
    let session = journal.start(launch());
    let finished = Arc::new(Finished {
        journal: reader.clone(),
        ends: AtomicUsize::new(0),
    });
    session.set_observer(finished.clone());
    let recorder = session.test_recorder();
    let id = recorder.begin_run(meta()).unwrap();
    assert!(recorder.end_run(id, Ok("unsaved".into())).is_err());
    assert_eq!(reader.run_info(id).unwrap().status, RunStatus::Running);
    assert!(reader.outputs(id).unwrap().is_none());
    assert_eq!(finished.ends.load(Ordering::Relaxed), 0);
    assert!(reader.abandon(id, "read only").is_err());
    assert!(
        reader
            .start(launch())
            .test_recorder()
            .begin_run(meta())
            .is_err()
    );
    journal.abandon_if_only(id, "interrupted").unwrap();
    assert_eq!(reader.run_info(id).unwrap().status, RunStatus::Failed);
    for invalid in [i64::MIN, -1, 0] {
        assert!(
            matches!(reader.run_info(RunId::from_raw(invalid)), Err(JournalError::UnknownRun(id)) if id == invalid)
        );
    }
}

#[tokio::test]
async fn setup_attachment_failure_retains_confirmed_child_id_without_guessing_on_ambiguous_admit() {
    let backend = SqliteJournal::memory().unwrap();
    let journal = Journal::from_backend(Arc::new(backend.clone()));
    // Create an interrupted parent run (open/unfinished) with a clean zero prefix.
    let parent = {
        let session = journal.start(launch());
        let recorder = session.test_recorder();
        recorder.begin_run(meta()).unwrap()
    };
    assert_eq!(journal.unfinished().unwrap(), Some((parent, launch())));

    // Fork the interrupted parent and fail the first `sources` attachment commit.
    let failing = Journal::from_backend(Arc::new(Reject {
        inner: backend.clone(),
        mode: RejectMode::Sources,
    }));
    let child = failing.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    let err = harness(setup(&child)).run().await.unwrap_err();
    assert_eq!(err.code, runvil_types::ErrorCode::RecorderFailed);
    let child_id = child
        .run_id()
        .expect("confirmed child id must remain visible after source capture failure");
    assert_ne!(child_id, parent);
    let info = journal.run_info(child_id).unwrap();
    assert_eq!(info.status, RunStatus::Running);
    assert_eq!(info.parent_run_id, Some(parent));

    // Ownership was released, so abandoning the failed child leaves only the parent unfinished.
    journal.abandon(child_id, "setup failed").unwrap();
    assert_eq!(
        journal.run_info(child_id).unwrap().status,
        RunStatus::Failed
    );
    assert_eq!(journal.unfinished().unwrap(), Some((parent, launch())));

    // A subsequent fork from the intact interrupted parent succeeds.
    let retry = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    assert_eq!(
        harness(setup(&retry)).run().await.unwrap().result.unwrap(),
        "ok"
    );

    // Ambiguous admission must never guess or expose a run id.
    let ambiguous = Journal::from_backend(Arc::new(Reject {
        inner: backend,
        mode: RejectMode::AmbiguousAdmit,
    }));
    let session = ambiguous.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    let err = harness(setup(&session)).run().await.unwrap_err();
    assert_eq!(err.code, runvil_types::ErrorCode::RecorderFailed);
    assert!(session.run_id().is_none());
}
