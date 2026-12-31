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

struct Reject<T> {
    inner: T,
    publication: bool,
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
    fn archive(&self, run: storage::RunId) -> Result<Box<dyn ArchiveView + '_>> {
        self.inner.archive(run)
    }
}

impl ForkJournal for Reject<SqliteJournal> {
    fn begin_archive(&self, origin: Origin, input: &str) -> Result<Box<dyn ArchiveWriter>> {
        Ok(Box::new(Reject {
            inner: self.inner.begin_archive(origin, input)?,
            publication: self.publication,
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
        if !self.publication && batch.changes.terminal.is_some() {
            assert!(batch.summary.is_some());
            assert!(batch.attachments.iter().any(|file| file.group == "final"));
            return Err(Error::Invalid("terminal write refused".into()));
        }
        self.inner.commit(batch)
    }
}

impl ArchiveWriter for Reject<Box<dyn ArchiveWriter>> {
    fn publish_prefix(&mut self) -> Result<Position> {
        if self.publication {
            return Err(Error::Invalid("publication refused".into()));
        }
        self.inner.publish_prefix()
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
        publication: true,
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

    // Zero-record fork with cut-position controls publishes in prepare_inputs and
    // must still seal as Failed on publication failure.
    let backend2 = SqliteJournal::memory().unwrap();
    let journal2 = Journal::from_backend(Arc::new(backend2.clone()));
    let seed = harness(setup(&journal2.start(launch())))
        .run()
        .await
        .unwrap()
        .run_id;
    let mut saved = journal2.manifest(seed).unwrap().unwrap();
    if let Some(fields) = saved.as_object_mut() {
        fields.remove("unread");
        fields.remove("failure");
        fields.remove("vfs_unavailable");
    }
    saved["cancel"] = serde_json::json!({
        "after": 0, "checks_done": 1, "at": "before_step"
    });
    let db2 = crate::db::Db::from_backend(Arc::new(backend2.clone()));
    let zero_parent = {
        let mut writer = db2
            .begin_archive(
                &launch(),
                meta().seed,
                meta().started_at,
                Origin::Root,
                &saved,
            )
            .unwrap();
        writer
            .stop(runvil_harness::harness::StopAt {
                after: 0,
                check: 1,
                at: runvil_harness::harness::StopCheck::BeforeStep,
                reached: 0,
            })
            .unwrap();
        saved.as_object_mut().unwrap().remove("sources");
        saved["models"] = serde_json::Value::Null;
        writer
            .ready(
                &mut saved,
                &runvil_types::ModelCatalog::empty(),
                &runvil_types::ModelSelection::default(),
            )
            .unwrap();
        RunId::from_raw(writer.id())
    };
    let failing2 = Journal::from_backend(Arc::new(Reject {
        inner: backend2,
        publication: true,
    }));
    let child = failing2
        .fork(zero_parent, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let finished = Arc::new(Finished {
        journal: journal2.clone(),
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
    assert_eq!(journal2.run_info(id).unwrap().status, RunStatus::Failed);
    assert!(!child.replaying());
}

#[test]
fn terminal_failure_releases_even_a_retained_recorder() {
    let backend = SqliteJournal::memory().unwrap();
    let reader = Journal::from_reader(Arc::new(backend.clone()));
    let journal = Journal::from_backend(Arc::new(Reject {
        inner: backend,
        publication: false,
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
