use runvil_harness::harness::RunRecorder;
use std::path::Path;
use std::sync::Arc;
use std::task::{Context, Waker};
use std::time::Duration;

use runvil_context::OfflineBroker;
use runvil_harness::event::Event;
use runvil_harness::harness::{FindTextPrompt, Record, RecordKind, RunId, RunMeta, Timer};
use runvil_harness::{Harness, Host, Prompt, RunSeed, RunSetup};
use runvil_types::{BoxFuture, Error, ErrorCode, ErrorFact, Timestamp};
use serde_json::json;
use tokio::sync::Notify;
use tokio::time::timeout;

use crate::db::Db;
use crate::session::{DbLock, Holder, LockFile, own};
use crate::{ForkPoint, Journal, JournalError, Launch, RecordObserver, RunStatus, Session};

const PROMPT: &str = "---\nname: test\ndescription: Recorder test\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n";

struct Clock;

impl Timer for Clock {
    fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
        unreachable!("the test prompt never sleeps")
    }
}

fn launch() -> Launch {
    Launch {
        prompt: "test.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    }
}

fn setup(session: &Session) -> RunSetup {
    session.setup(Arc::new(OfflineBroker), Arc::new(Clock))
}

fn harness(setup: RunSetup) -> Harness {
    let host = Host::builder(FindTextPrompt::new("test.md", PROMPT)).build();
    let prompt = host.parse("test.md").unwrap();
    Harness::new(host, prompt, setup)
}

async fn reject_version(session: &Session) {
    let host = Host::builder(FindTextPrompt::new("test.md", PROMPT)).build();
    let source = PROMPT.replace("runvil: 0", "runvil: 42");
    let prompt = Prompt::parse(&|_: &str| Ok(source.clone()), "test.md").unwrap();
    let error = Harness::new(host, Arc::new(prompt), setup(session))
        .run()
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::UnsupportedVersion);
    assert!(!error.facts.contains_key(&ErrorFact::Run));
}

#[tokio::test]
async fn unsupported_version_settles_replay_before_opening_a_child() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let parent = harness(setup(&journal.start(launch())))
        .run()
        .await
        .unwrap();
    let session = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    drop(setup(&session));
    assert!(session.replaying());
    let mut pending = std::pin::pin!(session.replayed());
    assert!(
        pending
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    reject_version(&session).await;
    assert_eq!(timeout(Duration::from_secs(1), pending).await, Ok(false));
    assert!(!session.replaying());
    assert!(harness(setup(&session)).run().await.is_err());
    assert!(session.run_id().is_none());
    assert_eq!(journal.runs().await.unwrap().len(), 1);
}

#[tokio::test]
async fn unsupported_version_on_a_second_setup_leaves_the_first_replay_alone() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let parent = harness(setup(&journal.start(launch())))
        .run()
        .await
        .unwrap();
    let session = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    // Hold the writer so the first attempt binds control but cannot commit.
    let recorder = session.test_recorder();
    let held = recorder.shared.db.lock().await;
    let mut first = std::pin::pin!(harness(setup(&session)).run());
    assert!(
        first
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    reject_version(&session).await;
    assert!(session.replaying());
    drop(held);
    assert_eq!(first.await.unwrap().result.unwrap(), "ok");
    reject_version(&session).await;
    assert!(session.replayed().await);
    assert_eq!(journal.runs().await.unwrap().len(), 2);
}

#[tokio::test]
async fn early_cancel_archives_the_program_unread_messages_and_failure() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let run = harness(setup(&journal.start(launch())));
    let control = run.control();
    assert!(control.send("first".to_owned()));
    assert!(control.send("second".to_owned()));
    control.cancel();

    let report = run.run().await.unwrap();
    let error = report.result.unwrap_err();
    assert!(error.is_canceled());
    let saved = journal.manifest(report.run_id).await.unwrap().unwrap();
    assert_eq!(saved["sources"]["test.md"], PROMPT);
    assert_eq!(saved["cancel"]["checks_done"], 0);
    assert_eq!(saved["cancel"]["after"], 0);
    assert!(journal.records(report.run_id).await.unwrap().is_empty());
    let child = journal
        .fork(report.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    let replay = harness(setup(&child)).run().await.unwrap();
    assert!(replay.result.unwrap_err().is_canceled());
    assert!(journal.records(replay.run_id).await.unwrap().is_empty());
    assert_eq!(saved["unread"], json!(["first", "second"]));
    assert_eq!(saved["failure"]["code"], error.code.tag());
    assert_eq!(saved["failure"]["message"], error.message);
    assert_eq!(saved["failure"]["prose"], error.prose);
    assert_eq!(
        journal.run_info(report.run_id).await.unwrap().status,
        RunStatus::Canceled
    );
}

#[tokio::test]
async fn only_a_validated_fork_with_its_stop_can_be_replayed_again() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let run = harness(setup(&journal.start(launch())));
    run.control().stop_round();
    let parent = run.run().await.unwrap().run_id;
    let original = journal.manifest(parent).await.unwrap().unwrap();
    let skipped = journal
        .fork(parent, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    let mut missing_stop = setup(&skipped);
    let expected_stops = std::mem::take(&mut missing_stop.stops);
    assert_eq!(expected_stops.len(), 1);
    let error = harness(missing_stop).run().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    let failed = skipped.run_id().unwrap();
    let info = journal.run_info(failed).await.unwrap();
    assert_eq!(info.status, RunStatus::Failed);
    assert_eq!(info.parent_run_id, Some(parent));
    assert_eq!(info.replayed_records, 0);
    assert_eq!(info.record_count, 0);
    assert!(!skipped.replayed().await);
    let saved = journal.manifest(failed).await.unwrap().unwrap();
    assert_eq!(saved["actual_cutoff"], skipped.replayed_prefix_len());
    assert_eq!(saved["ready"], true);
    assert_eq!(saved["failure"]["code"], ErrorCode::RecorderFailed.tag());
    for point in [ForkPoint::PauseOrEnd, ForkPoint::Record(0)] {
        assert!(journal.fork(failed, point, None).await.is_err());
    }

    let fork = journal
        .fork(parent, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    let child = harness(setup(&fork)).run().await.unwrap();
    assert_eq!(child.result.unwrap(), "ok");
    assert!(fork.replayed().await);
    let saved = journal.manifest(child.run_id).await.unwrap().unwrap();
    let info = journal.run_info(child.run_id).await.unwrap();
    assert_eq!(info.parent_run_id, Some(parent));
    assert_eq!(
        usize::try_from(info.replayed_records),
        Ok(info.record_count)
    );
    assert_eq!(saved["actual_cutoff"], info.replayed_records);
    assert_eq!(journal.manifest(parent).await.unwrap().unwrap(), original);
    let next = journal
        .fork(child.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    assert_eq!(setup(&next).stops, expected_stops);
}

#[derive(Default)]
struct Finished(Notify);

impl RecordObserver for Finished {
    fn on_record(&self, _: RunId, _: u64, _: &Record, _: Option<&Event>, _: bool) {}

    fn on_run_end(&self, _: RunId, _: &Result<String, Error>) {
        self.0.notify_one();
    }
}

fn standalone(id: u64) -> (Arc<DbLock>, LockFile, Session) {
    let db = Arc::new(DbLock::new(Db::open(Path::new(":memory:")).unwrap()));
    let lock = LockFile {
        path: None,
        id: Some(Holder::Memory(id)),
    };
    let session = Session::new(Arc::clone(&db), lock.clone(), launch(), None);
    (db, lock, session)
}

fn meta() -> RunMeta {
    RunMeta {
        seed: RunSeed::from_bytes([7; 32]),
        started_at: Timestamp::UNIX_EPOCH,
    }
}

#[tokio::test]
async fn dropping_end_during_a_contended_commit_keeps_writer_ownership() {
    let (db, lock, session) = standalone(u64::MAX - 1);
    let finished = Arc::new(Finished::default());
    session.set_observer(finished.clone());
    let recorder = session.test_recorder();
    let run = recorder.begin_run(meta()).await.unwrap();
    let held = db.lock().await;
    {
        let mut end = recorder.end_run(run, Ok("saved".to_owned()));
        assert!(
            end.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }
    drop(recorder);
    assert!(matches!(own(lock).await, Err(JournalError::InUse)));
    drop(held);
    timeout(Duration::from_secs(3), finished.0.notified())
        .await
        .unwrap();
    let info = db.lock().await.run_info(run.get()).unwrap();
    assert_eq!(info.status, RunStatus::Completed);
    assert_eq!(info.result.as_deref(), Some("saved"));
}

#[tokio::test]
async fn failed_commit_rolls_back_and_releases_even_a_retained_recorder() {
    let (db, lock, session) = standalone(u64::MAX - 2);
    let finished = Arc::new(Finished::default());
    session.set_observer(finished.clone());
    let recorder = session.test_recorder();
    let run = recorder.begin_run(meta()).await.unwrap();
    // The terminal transaction discovers the missing first record when
    // reconstructing outputs, after updating the run's status.
    let record = Record {
        task_id: "0".to_owned(),
        task_seq: 1,
        kind: RecordKind::Event,
        effect_id: None,
        payload: json!({}),
    };
    db.lock().await.append(run.get(), 1, &record, None).unwrap();
    let error = timeout(
        Duration::from_secs(3),
        recorder.end_run(run, Ok("unsaved".to_owned())),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(error.message.contains("gap"), "{}", error.message);
    let _next = own(lock).await.unwrap();
    let mut db = db.lock().await;
    assert_eq!(db.run_info(run.get()).unwrap().status, RunStatus::Running);
    assert!(db.outputs(run.get()).unwrap().is_none());
    assert!(
        std::pin::pin!(finished.0.notified())
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
}

#[test]
fn commit_and_checkpoint_share_a_single_blocking_thread() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let result = runtime.block_on(async {
        let journal = Journal::open(Path::new(":memory:")).await.unwrap();
        let session = journal.start(launch());
        let run = harness(setup(&session));
        let result = timeout(Duration::from_secs(3), run.run()).await;
        assert!(!session.checkpoint_pending());
        result
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    assert_eq!(result.unwrap().unwrap().result.unwrap(), "ok");
}
