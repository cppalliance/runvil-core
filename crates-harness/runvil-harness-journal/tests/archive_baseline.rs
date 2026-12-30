//! Frozen SQLite inputs exercise readers independently of the current writer.

#![cfg(test)]

use runvil_context::OfflineBroker;
use runvil_harness::harness::{PromptSet, RunId, Timer};
use runvil_harness::{Harness, Host, RunReport};
use runvil_harness_journal::{ForkPoint, Journal, JournalError, RunStatus, Session};
use runvil_types::{BoxFuture, Timestamp};
use rusqlite::Connection;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, fs, process, sync::Arc, time::Duration};

struct Clock;

impl Timer for Clock {
    fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
        unreachable!()
    }
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_millis(1_700_000_000_000)
    }
}

fn fixture(name: &str, variant: &str) -> std::path::PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = env::temp_dir().join(format!(
        "archive-{name}-{}-{}",
        process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&dir).expect("create fixture directory");
    let path = dir.join("journal.db");
    let db = Connection::open(&path).expect("open fixture database");
    db.execute_batch(include_str!("archive-baseline.sql"))
        .expect("load baseline archive");
    db.execute_batch(variant).expect("apply fixture variant");
    path
}

async fn replay(journal: &Journal, id: RunId, session: Session) -> RunReport {
    let (entry, sources) = journal
        .prompt_sources(id)
        .await
        .expect("read prompt sources")
        .expect("archived prompt graph");
    assert_eq!(entry, "entry.md");
    let host = Host::builder(Arc::new(PromptSet::new())).build();
    let prompt = host
        .parse_with(&sources, &entry)
        .expect("parse archived prompt");
    let setup = session.setup(Arc::new(OfflineBroker), Arc::new(Clock));
    Harness::new(host, prompt, setup)
        .run()
        .await
        .expect("replay archive")
}

#[tokio::test]
async fn archived_pause_success_and_model_refusal_replay_offline() {
    let path = fixture("current", "");
    let journal = Journal::open_existing(&path).await.unwrap().unwrap();
    let paused = RunId::from_raw(1);
    let child = journal.run_info(RunId::from_raw(2)).await.unwrap();
    assert_eq!(child.parent_run_id, Some(paused));
    assert_eq!(child.replayed_records, 10);
    assert_eq!(
        journal.run_info(paused).await.unwrap().paused_at_seq,
        Some(10)
    );
    for (id, status, prefix) in [
        (paused, RunStatus::Paused, 10),
        (child.id, RunStatus::Completed, 17),
        (RunId::from_raw(3), RunStatus::Failed, 16),
    ] {
        let info = journal.run_info(id).await.unwrap();
        assert_eq!(info.status, status);
        let outputs = journal.outputs(id).await.unwrap().unwrap();
        assert_eq!(outputs.stores["0"]["note.md"], b"memo");
        let session = journal.fork(id, ForkPoint::PauseOrEnd, None).await.unwrap();
        if status == RunStatus::Failed {
            // Run 3 in the frozen pre-effect baseline recorded a legacy
            // `model_decisions` refusal instead of an `Effect::Models` /
            // `Effect::Chat` record, so replaying it fails gracefully as a
            // replay divergence without any schema error.
            let (entry, sources) = journal.prompt_sources(id).await.unwrap().unwrap();
            let host = Host::builder(Arc::new(PromptSet::new())).build();
            let prompt = host.parse_with(&sources, &entry).unwrap();
            let setup = session.setup(Arc::new(OfflineBroker), Arc::new(Clock));
            let err = Harness::new(host, prompt, setup).run().await.unwrap_err();
            assert_eq!(err.code.tag(), "recorder_failed");
            assert!(err.message.contains("replay diverged"), "{err}");
            continue;
        }
        let report = replay(&journal, id, session).await;
        let copy = journal.run_info(report.run_id).await.unwrap();
        assert_eq!(copy.replayed_records, prefix);
        assert_eq!(copy.parent_run_id, Some(id));
        assert_eq!(report.result.unwrap(), "done");
    }
    drop(journal);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn interrupted_prefix_resumes_in_place() {
    let path = fixture("interrupted", include_str!("archive-interrupted.sql"));
    let journal = Journal::open_existing(&path).await.unwrap().unwrap();
    let (id, _) = journal.unfinished().await.unwrap().unwrap();
    assert_eq!(journal.records(id).await.unwrap().len(), 10);
    assert!(journal.outputs(id).await.unwrap().is_none());
    let session = journal.resume(id).await.unwrap();
    let report = replay(&journal, id, session).await;
    assert_eq!(report.run_id, id);
    assert_eq!(report.result.unwrap(), "done");
    assert_eq!(journal.records(id).await.unwrap().len(), 17);
    assert_eq!(
        journal.outputs(id).await.unwrap().unwrap().stores["0"]["note.md"],
        b"memo"
    );
    drop(journal);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn legacy_inspection_preserves_bytes_and_replay_refuses_missing_setup() {
    let path = fixture("legacy", include_str!("archive-legacy.sql"));
    let before = fs::read(&path).unwrap();
    let reader = Journal::open_read_only(&path).await.unwrap().unwrap();
    let id = RunId::from_raw(2);
    assert_eq!(
        reader.run_info(id).await.unwrap().result.as_deref(),
        Some("done")
    );
    assert_eq!(reader.records(id).await.unwrap().len(), 17);
    assert!(reader.prompt_sources(id).await.unwrap().is_none());
    assert!(reader.outputs(id).await.unwrap().is_none());
    drop(reader);
    assert_eq!(fs::read(&path).unwrap(), before);
    let journal = Journal::open_existing(&path).await.unwrap().unwrap();
    let restart = journal.fork(id, ForkPoint::Record(0), None).await.unwrap();
    assert!(!restart.replay_ready().unwrap());
    drop(restart);
    assert!(matches!(
        journal.fork(id, ForkPoint::PauseOrEnd, None).await,
        Err(JournalError::Corrupt(_))
    ));
    assert_eq!(journal.runs().await.unwrap().len(), 3);
    drop(journal);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn completed_child_does_not_hide_an_interrupted_parent() {
    let path = fixture("parent", include_str!("archive-interrupted.sql"));
    let journal = Journal::open(&path).await.unwrap();
    let parent = RunId::from_raw(1);
    let fork = journal
        .prepare_fork(parent, ForkPoint::PauseOrEnd)
        .await
        .unwrap();
    assert_eq!(fork.sources().unwrap().0, "entry.md");
    let report = replay(&journal, parent, fork.session(None)).await;
    assert_eq!(report.result.unwrap(), "done");
    assert_eq!(journal.unfinished().await.unwrap().unwrap().0, parent);
    assert_eq!(journal.records(parent).await.unwrap().len(), 10);
    let conn = Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE runs SET ended_at=NULL, status=NULL, result=NULL WHERE run_id=?1",
        [report.run_id.get()],
    )
    .unwrap();
    drop(conn);
    assert!(matches!(
        journal.unfinished().await,
        Err(JournalError::Ambiguous(_))
    ));
    assert!(matches!(
        journal.abandon_if_only(parent, "automatic").await,
        Err(JournalError::Ambiguous(_))
    ));
    let open = journal.unfinished_runs().await.unwrap();
    assert_eq!(
        open.iter().map(|r| r.0).collect::<Vec<_>>(),
        [parent, report.run_id]
    );
    drop(journal);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn parent_progress_after_selection_refuses_child_publication() {
    let path = fixture("progress", include_str!("archive-interrupted.sql"));
    let journal = Journal::open(&path).await.unwrap();
    let id = RunId::from_raw(1);
    let fork = journal
        .prepare_fork(id, ForkPoint::PauseOrEnd)
        .await
        .unwrap();
    let other = Journal::open_existing(&path).await.unwrap().unwrap();
    let report = replay(&other, id, other.resume(id).await.unwrap()).await;
    assert_eq!(report.result.unwrap(), "done");
    drop(other);

    assert_eq!(fork.parent().record_count, 10);
    let (entry, sources) = fork.sources().unwrap();
    let mut prompts = PromptSet::new();
    for (name, source) in sources {
        prompts.insert(name, source);
    }
    let host = Host::builder(Arc::new(prompts)).build();
    let prompt = host.parse(&entry).unwrap();
    let session = fork.session(None);
    let setup = session.setup(Arc::new(OfflineBroker), Arc::new(Clock));
    let error = Harness::new(host, prompt, setup).run().await.unwrap_err();
    assert!(error.to_string().contains("changed"), "{error:?}");
    assert_eq!(journal.runs().await.unwrap().len(), 1);
    assert_eq!(journal.run_info(id).await.unwrap().record_count, 17);
    drop(session);
    drop(journal);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn same_length_record_edit_invalidates_resume_and_fork_before_begin() {
    let path = fixture("stale", include_str!("archive-interrupted.sql"));
    let journal = Journal::open(&path).await.unwrap();
    let id = RunId::from_raw(1);
    let resume = journal.resume(id).await.unwrap();
    let fork = journal
        .prepare_fork(id, ForkPoint::Record(0))
        .await
        .unwrap();
    let (entry, sources) = journal.prompt_sources(id).await.unwrap().unwrap();
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE records SET task_id='1' WHERE seq=9 AND task_id='0'",
            []
        )
        .unwrap(),
        1
    );
    drop(conn);
    for session in [resume, fork.session(None)] {
        let host = Host::builder(Arc::new(PromptSet::new())).build();
        let prompt = host.parse_with(&sources, &entry).unwrap();
        let setup = session.setup(Arc::new(OfflineBroker), Arc::new(Clock));
        let error = Harness::new(host, prompt, setup).run().await.unwrap_err();
        assert!(error.to_string().contains("changed"), "{error:?}");
    }
    assert_eq!(journal.runs().await.unwrap().len(), 1);
    assert_eq!(journal.unfinished().await.unwrap().unwrap().0, id);
    drop(journal);
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn opening_never_repairs_partial_or_foreign_archives() {
    for change in [
        "DROP TABLE records",
        "ALTER TABLE stops DROP COLUMN dropped",
        "DROP TABLE run_outputs",
        "ALTER TABLE run_sources RENAME COLUMN source TO body",
        "PRAGMA application_id=0x52564a4c",
    ] {
        let path = fixture("partial", change);
        let before = fs::read(&path).unwrap();
        assert!(Journal::open(&path).await.is_err(), "{change}");
        assert!(Journal::open_existing(&path).await.is_err(), "{change}");
        assert!(Journal::open_read_only(&path).await.is_err(), "{change}");
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
