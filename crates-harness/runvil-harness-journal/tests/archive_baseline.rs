//! Replay from captured archive commits. Frozen SQLite files exercise rejection
//! before a legacy database can be changed.

#![cfg(test)]

use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, OfflineBroker};
use runvil_harness::harness::{FindTextPrompt, PromptSet, RunId, Timer};
use runvil_harness::{Harness, Host, RunReport};
use runvil_harness_journal::{
    ForkPoint, Journal, JournalError, Launch, RunStatus, Session, StopCondition,
};
use runvil_journal::{ArchiveBatch, ArchiveReader, Batch, Origin, Position, Prefix, SqliteJournal};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ModelCatalog, ModelDescriptor, ModelId, StreamEventSink,
    ThinkingSupport, Timestamp,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fs, sync::Arc, time::Duration};

mod common;
use common::{Capture, Recording};

const SAMPLE: &str = "---\nname: sample\ndescription: Archive sample\nrunvil: 0\n---\n\n\
    ## Save\n\n```lua\nstore.write('note.md', 'memo')\n```\n\n\
    ## Finish\n\n```lua\nreturn 'done'\n```\n";
const CUT: usize = 10;
const TOTAL: usize = 17;

struct Clock;

impl Timer for Clock {
    fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
        unreachable!()
    }
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_millis(1_700_000_000_000)
    }
}

// Offer a real route so refusal is a recorded Chat answer. An empty
// catalog would reject the Lua call before the Engine issues a request.
struct Refusal;

impl InferenceBroker for Refusal {
    fn model_selection(&self) -> runvil_types::ModelSelection {
        runvil_types::ModelSelection {
            selected_model: Some(ModelId::new("test", "stub").unwrap()),
            ..Default::default()
        }
    }

    fn catalog(&self) -> ModelCatalog {
        ModelCatalog::new([ModelDescriptor::new(
            ModelId::new("test", "stub").unwrap(),
            "stub",
            None,
            ThinkingSupport::Never,
        )])
        .unwrap()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        _: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        Box::pin(async { Err(Error::from_text(ErrorCode::Io, "recorded refusal")) })
    }
}

async fn record(journal: &Journal, source: &str, pause: bool) -> RunReport {
    let host = Host::builder(FindTextPrompt::new("entry.md", source)).build();
    let prompt = host.parse("entry.md").unwrap();
    let session = journal.start(Launch {
        prompt: "entry.md".into(),
        args: "{}".into(),
        model: None,
    });
    if pause {
        session.set_stop_condition(StopCondition::BeforeSection {
            section: "Finish".into(),
            task_id: None,
        });
    }
    let setup = session.setup(Arc::new(Refusal), Arc::new(Clock));
    Harness::new(host, prompt, setup).run().await.unwrap()
}

async fn sample() -> Recording {
    let capture = Capture::new();
    let report = record(&capture.journal(), SAMPLE, false).await;
    assert_eq!(report.result.unwrap(), "done");
    capture.recording()
}

async fn interrupted() -> (Journal, RunId) {
    let db = Arc::new(SqliteJournal::memory().unwrap());
    let writer = sample().await.interrupt(db.as_ref(), Origin::Root, CUT);
    let id = RunId::from_raw(writer.id().get());
    drop(writer);
    (Journal::from_backend(db), id)
}

fn harness(journal: &Journal, id: RunId, session: &Session) -> Harness {
    let (entry, sources) = journal
        .prompt_sources(id)
        .expect("read prompt sources")
        .expect("archived prompt graph");
    assert_eq!(entry, "entry.md");
    let host = Host::builder(Arc::new(PromptSet::new())).build();
    let prompt = host
        .parse_with(&sources, &entry)
        .expect("parse archived prompt");
    let setup = session.setup(Arc::new(OfflineBroker), Arc::new(Clock));
    Harness::new(host, prompt, setup)
}

async fn replay(journal: &Journal, id: RunId, session: Session) -> RunReport {
    let report = harness(journal, id, &session).run().await.unwrap();
    assert_ne!(report.run_id, id);
    let child = journal.run_info(report.run_id).unwrap();
    assert_eq!(child.parent_run_id, Some(id));
    assert_eq!(
        child.replayed_records,
        u64::try_from(session.replayed_prefix_len()).unwrap()
    );
    report
}

#[test]
fn offline_replay_finishes_in_one_poll_and_keeps_new_messages_separate() {
    use std::task::{Context, Poll, Waker};

    fn immediate<F: Future>(future: F) -> F::Output {
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready(result) = std::pin::pin!(future).poll(&mut cx) else {
            panic!("the offline run parked without a runtime")
        };
        result
    }

    let journal = Journal::open(std::path::Path::new(":memory:")).unwrap();
    let source = SAMPLE.replace("'done'", "models.infer('hello')");
    let parent = immediate(record(&journal, &source, false));
    assert!(parent.result.is_err());
    let session = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let child = harness(&journal, parent.run_id, &session);
    assert!(child.control().send("new input".into()));
    let replayed = immediate(child.run()).unwrap();
    assert_eq!(replayed.result, parent.result);
    assert_eq!(replayed.unread, ["new input"]);
    assert_eq!(
        journal.stored_records(replayed.run_id).unwrap(),
        journal.stored_records(parent.run_id).unwrap()
    );
}

#[tokio::test]
async fn archived_pause_success_and_model_refusal_replay_offline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let journal = Journal::open(&path).unwrap();
    let paused = record(&journal, SAMPLE, true).await.run_id;
    let session = journal.fork(paused, ForkPoint::PauseOrEnd, None).unwrap();
    let completed = replay(&journal, paused, session).await;
    assert_eq!(completed.result.unwrap(), "done");
    let refused = record(
        &journal,
        &SAMPLE.replace("'done'", "models.infer('hello')"),
        false,
    )
    .await;
    let failure = refused.result.unwrap_err();
    drop(journal);
    let journal = Journal::open_existing(&path).unwrap().unwrap();
    let child = journal.run_info(completed.run_id).unwrap();
    assert_eq!(child.parent_run_id, Some(paused));
    assert_eq!(child.replayed_records, 10);
    assert_eq!(child.record_count, TOTAL);
    assert_eq!(journal.records(child.id).unwrap().len(), TOTAL);
    assert_eq!(journal.run_info(paused).unwrap().paused_at_seq, Some(10));
    for (id, status) in [
        (paused, RunStatus::Paused),
        (child.id, RunStatus::Completed),
        (refused.run_id, RunStatus::Failed),
    ] {
        let info = journal.run_info(id).unwrap();
        assert_eq!(info.status, status);
        let outputs = journal.outputs(id).unwrap().unwrap();
        assert_eq!(outputs.stores["0"]["note.md"], b"memo");
        let session = journal.fork(id, ForkPoint::PauseOrEnd, None).unwrap();
        let expected = if id == paused { CUT } else { info.record_count };
        assert_eq!(session.replayed_prefix_len(), expected);
        let report = replay(&journal, id, session).await;
        if status == RunStatus::Failed {
            assert_eq!(report.result.unwrap_err(), failure);
        } else {
            assert_eq!(report.result.unwrap(), "done");
        }
        assert_eq!(journal.outputs(report.run_id).unwrap().unwrap(), outputs);
    }
}

#[tokio::test]
async fn interrupted_prefix_is_preserved_while_the_child_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = SqliteJournal::open_or_create(&path).unwrap();
    drop(sample().await.interrupt(&db, Origin::Root, CUT));
    drop(db);
    let journal = Journal::open_existing(&path).unwrap().unwrap();
    let (id, _) = journal.unfinished().unwrap().unwrap();
    let before = journal.stored_records(id).unwrap();
    assert_eq!(before.len(), CUT);
    assert!(journal.outputs(id).unwrap().is_none());
    let session = journal.fork(id, ForkPoint::PauseOrEnd, None).unwrap();
    let report = replay(&journal, id, session).await;
    assert_eq!(report.result.unwrap(), "done");
    let child = journal.stored_records(report.run_id).unwrap();
    assert_eq!(child.len(), TOTAL);
    assert_eq!(child[..CUT], before);
    assert_eq!(
        journal.outputs(report.run_id).unwrap().unwrap().stores["0"]["note.md"],
        b"memo"
    );
    assert_eq!(journal.stored_records(id).unwrap(), before);
    assert!(journal.outputs(id).unwrap().is_none());
    assert_eq!(journal.unfinished().unwrap().unwrap().0, id);
}

#[tokio::test]
async fn reopening_an_interrupted_fork_requires_publication_of_the_selected_prefix() {
    let capture = Capture::new();
    let original = capture.journal();
    let parent = record(&original, SAMPLE, true).await.run_id;
    let root = capture.recording();
    let session = original.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    let child = replay(&original, parent, session).await.run_id;
    let fork = capture.recording();
    for published in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let db = SqliteJournal::open_or_create(&path).unwrap();
        root.restore_into(&db);
        let prefix = Prefix {
            parent: parent.get().try_into().unwrap(),
            revision: db.runs().unwrap().pop().unwrap().revision,
            end: Position(10),
        };
        let mut writer = fork.interrupt(&db, Origin::Fork(prefix), 0);
        assert_eq!(writer.id().get(), child.get());
        if published {
            assert_eq!(writer.publish_prefix().unwrap(), Position(10));
        }
        drop(writer);
        drop(db);
        let journal = Journal::open_existing(&path).unwrap().unwrap();
        assert_eq!(journal.unfinished().unwrap().unwrap().0, child);
        let interrupted = journal.run_info(child).unwrap();
        assert_eq!(interrupted.record_count, if published { CUT } else { 0 });
        assert_eq!(
            journal.records(child).unwrap().len(),
            interrupted.record_count
        );
        if published {
            let session = journal.fork(child, ForkPoint::PauseOrEnd, None).unwrap();
            let report = replay(&journal, child, session).await;
            assert_eq!(report.result.unwrap(), "done");
            let info = journal.run_info(report.run_id).unwrap();
            assert_eq!(info.replayed_records, 10);
            assert_eq!(info.record_count, TOTAL);
            assert_eq!(journal.run_info(child).unwrap(), interrupted);
            assert_eq!(
                journal.stored_records(report.run_id).unwrap(),
                original.stored_records(child).unwrap()
            );
        } else {
            for point in [ForkPoint::PauseOrEnd, ForkPoint::Record(0)] {
                let error = journal.fork(child, point, None).unwrap_err();
                assert!(matches!(error, JournalError::Corrupt(_)), "{error}");
            }
            journal.abandon(child, "interrupted").unwrap();
        }
    }
}

fn assert_rejected(path: &std::path::Path) {
    let before = fs::read(path).unwrap();
    for error in [
        Journal::open_read_only(path).unwrap_err(),
        Journal::open_existing(path).unwrap_err(),
        Journal::open(path).unwrap_err(),
    ] {
        assert!(matches!(error, JournalError::Corrupt(_)), "{error}");
    }
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn incompatible_versions_of_the_current_schema_are_refused_without_writes() {
    for version in [-1, 0, 2, i32::MAX] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        drop(Journal::open(&path).unwrap());
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", version)
            .unwrap();
        assert_rejected(&path);
    }
}

#[tokio::test]
async fn completed_child_does_not_hide_an_interrupted_parent() {
    use runvil_journal::ForkJournal;
    let db = Arc::new(SqliteJournal::memory().unwrap());
    let recording = sample().await;
    let parent = RunId::from_raw(
        recording
            .interrupt(db.as_ref(), Origin::Root, CUT)
            .id()
            .get(),
    );
    let journal = Journal::from_backend(db.clone());
    let fork = journal.prepare_fork(parent, ForkPoint::PauseOrEnd).unwrap();
    assert_eq!(fork.sources().unwrap().0, "entry.md");
    let report = replay(&journal, parent, fork.session(None)).await;
    assert_eq!(report.result.unwrap(), "done");
    assert_eq!(journal.unfinished().unwrap().unwrap().0, parent);
    assert_eq!(journal.records(parent).unwrap().len(), CUT);
    let parent_id = parent.get().try_into().unwrap();
    assert!(matches!(
        db.begin_archive(Origin::Root, &recording.input),
        Err(runvil_journal::Error::Unfinished(id)) if id == parent_id
    ));
    let prefix = Prefix {
        parent: parent_id,
        revision: db.archive(parent_id).unwrap().info().revision.clone(),
        end: Position(CUT as u64),
    };
    let input = db
        .archive(report.run_id.get().try_into().unwrap())
        .unwrap()
        .head()
        .input
        .clone();
    let another = RunId::from_raw(
        db.begin_archive(Origin::Fork(prefix), &input)
            .unwrap()
            .id()
            .get(),
    );
    assert!(matches!(
        journal.unfinished(),
        Err(JournalError::Ambiguous(_))
    ));
    assert!(matches!(
        journal.abandon_if_only(parent, "automatic"),
        Err(JournalError::Ambiguous(_))
    ));
    let open = journal.unfinished_runs().unwrap();
    assert_eq!(
        open.iter().map(|r| r.0).collect::<Vec<_>>(),
        [parent, another]
    );
    assert_eq!(
        journal.run_info(report.run_id).unwrap().status,
        RunStatus::Completed
    );
}

#[tokio::test]
async fn parent_progress_after_selection_refuses_child_publication() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let db = SqliteJournal::open_or_create(&path).unwrap();
    let recording = sample().await;
    let mut writer = recording.interrupt(&db, Origin::Root, CUT);
    let id = RunId::from_raw(writer.id().get());
    let journal = Journal::open_existing(&path).unwrap().unwrap();
    let fork = journal.prepare_fork(id, ForkPoint::PauseOrEnd).unwrap();
    let next = recording
        .batches
        .iter()
        .flat_map(|b| &b.changes.entries)
        .nth(CUT)
        .unwrap();
    writer
        .commit(&ArchiveBatch {
            changes: Batch {
                entries: vec![next.clone()],
                ..Batch::default()
            },
            ..ArchiveBatch::default()
        })
        .unwrap();
    drop(writer);
    assert_eq!(fork.parent().record_count, CUT);
    assert_selection_refused(&journal, id, fork.session(None)).await;
    assert_eq!(journal.runs().unwrap().len(), 1);
    assert_eq!(journal.run_info(id).unwrap().record_count, CUT + 1);
}

async fn assert_selection_refused(journal: &Journal, id: RunId, session: Session) {
    let error = harness(journal, id, &session).run().await.unwrap_err();
    assert_eq!(error.code.tag(), "recorder_failed");
    assert!(error.message.contains("changed after selection"), "{error}");
    assert!(session.run_id().is_none());
}

#[tokio::test]
async fn setup_stops_and_cancellation_each_invalidate_end_and_zero_cut_forks() {
    let recording = sample().await;
    for changes in 1..=4 {
        let db = Arc::new(SqliteJournal::memory().unwrap());
        let mut writer = recording.interrupt(db.as_ref(), Origin::Root, CUT);
        let id = RunId::from_raw(writer.id().get());
        let journal = Journal::from_backend(db.clone());
        let mut state: Value = serde_json::from_str(
            db.archive(writer.id())
                .unwrap()
                .head()
                .state
                .as_ref()
                .unwrap(),
        )
        .unwrap();
        state["fields"]["agent"] = json!({"updated": 1});
        let update = |state: &Value| ArchiveBatch {
            changes: Batch {
                state: Some(state.to_string()),
                ..Batch::default()
            },
            ..ArchiveBatch::default()
        };
        let stop = |check: u32| ArchiveBatch {
            notes: vec![
                json!({"kind":"stop", "check":check, "at":"after_step", "reached":0}).to_string(),
            ],
            ..ArchiveBatch::default()
        };
        let metadata = update(&state);
        state["fields"]["cancel"] = json!({"after": CUT, "checks_done":2, "at":"after_step"});
        let batches = [metadata, stop(1), stop(2), update(&state)];
        // Recreate each interruption to release the lease before starting
        // the child. Even the second note at the same position must fence it.
        for batch in &batches[..changes - 1] {
            writer.commit(batch).unwrap();
        }
        let before = journal.runs().unwrap();
        let end = journal.fork(id, ForkPoint::PauseOrEnd, None).unwrap();
        let zero = journal.fork(id, ForkPoint::Record(0), None).unwrap();
        assert_eq!(writer.commit(&batches[changes - 1]).unwrap(), Position(10));
        drop(writer);
        let saved = journal.manifest(id).unwrap();
        for session in [end, zero] {
            assert_selection_refused(&journal, id, session).await;
        }
        assert_eq!(journal.runs().unwrap(), before);
        assert_eq!(journal.manifest(id).unwrap(), saved);
        let retry = journal.fork(id, ForkPoint::Record(0), None).unwrap();
        let report = replay(&journal, id, retry).await;
        assert_eq!(report.result.unwrap(), "done");
        assert_eq!(journal.run_info(report.run_id).unwrap().replayed_records, 0);
    }
}

#[tokio::test]
async fn abandonment_invalidates_pending_forks_without_appending_records() {
    let (journal, id) = interrupted().await;
    let end = journal.fork(id, ForkPoint::PauseOrEnd, None).unwrap();
    let zero = journal.fork(id, ForkPoint::Record(0), None).unwrap();
    journal.abandon(id, "interrupted").unwrap();
    for session in [end, zero] {
        assert_selection_refused(&journal, id, session).await;
    }
    assert_eq!(journal.runs().unwrap().len(), 1);
    let info = journal.run_info(id).unwrap();
    assert_eq!((info.status, info.record_count), (RunStatus::Failed, CUT));
}

#[tokio::test]
async fn ancestor_settlement_preserves_child_fork_and_unrelated_writes_preserve_selection() {
    let (journal, parent) = interrupted().await;
    let fork = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    let child = replay(&journal, parent, fork).await;
    assert_eq!(child.result.unwrap(), "done");
    let grandchild = journal
        .fork(child.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let restart = journal.fork(parent, ForkPoint::Record(0), None).unwrap();

    journal.abandon(parent, "settled").unwrap();
    assert_selection_refused(&journal, parent, restart).await;
    let sibling = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    assert_eq!(sibling.replayed_prefix_len(), CUT);
    let copy = replay(&journal, child.run_id, grandchild).await;
    assert_eq!(copy.result.unwrap(), "done");
    assert_eq!(journal.run_info(copy.run_id).unwrap().replayed_records, 17);
    let report = replay(&journal, parent, sibling).await;
    assert_eq!(report.result.unwrap(), "done");
    assert_eq!(journal.run_info(parent).unwrap().status, RunStatus::Failed);
}

#[test]
fn opening_rejects_legacy_partial_and_foreign_archives_without_writes() {
    for change in [
        "",
        include_str!("archive-interrupted.sql"),
        include_str!("archive-legacy.sql"),
        "PRAGMA application_id=0; PRAGMA user_version=0",
        "PRAGMA application_id=0",
        "ALTER TABLE runs DROP COLUMN wall_started_at",
        "DROP TABLE records",
        "ALTER TABLE stops DROP COLUMN dropped",
        "DROP TABLE run_outputs",
        "ALTER TABLE run_sources RENAME COLUMN source TO body",
        "PRAGMA application_id=0x52564a4c",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(include_str!("archive-baseline.sql"))
            .unwrap();
        db.execute_batch(change).unwrap();
        drop(db);
        assert_rejected(&path);
    }
}
