use runvil_harness::harness::RunRecorder;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::{ForkPoint, Journal, JournalError, Launch, RecordObserver, RunStatus, Session};
use runvil_context::OfflineBroker;
use runvil_harness::event::Event;
use runvil_harness::harness::{
    CancelWake, Control, ControlPoint, FindTextPrompt, Record, RunHistory, RunId, RunMeta,
    StopCheck, Timer,
};
use runvil_harness::{Harness, Host, Prompt, RunSeed, RunSetup};
use runvil_types::{BoxFuture, Error, ErrorCode, ErrorFact, Timestamp};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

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
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = harness(setup(&journal.start(launch())))
        .run()
        .await
        .unwrap();
    let session = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    drop(setup(&session));
    assert!(session.replaying());
    reject_version(&session).await;
    assert!(!session.replaying());
    assert!(harness(setup(&session)).run().await.is_err());
    assert!(session.run_id().is_none());
    assert_eq!(journal.runs().unwrap().len(), 1);
}

#[tokio::test]
async fn unsupported_version_on_a_second_setup_leaves_the_first_replay_alone() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = harness(setup(&journal.start(launch())))
        .run()
        .await
        .unwrap();
    let session = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let mut options = setup(&session);
    let host = Host::builder(FindTextPrompt::new("test.md", PROMPT)).build();
    let prompt = host.parse("test.md").unwrap();
    let control = harness(setup(&session)).control();
    let recorder = session.test_recorder();
    recorder
        .shared
        .start(control, &prompt, &mut options)
        .unwrap();
    let id = recorder.begin_run(meta()).unwrap();
    reject_version(&session).await;
    assert!(session.replaying());
    assert!(journal.records(id).unwrap().is_empty());
    assert!(matches!(
        journal.abandon(id, "busy"),
        Err(JournalError::InUse)
    ));
    drop(recorder);
    assert!(!session.replaying());
    assert_eq!(journal.runs().unwrap().len(), 2);
}

#[tokio::test]
async fn early_cancel_archives_the_program_unread_messages_and_failure() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let run = harness(setup(&journal.start(launch())));
    let control = run.control();
    assert!(control.send("first".to_owned()));
    assert!(control.send("second".to_owned()));
    control.cancel();

    let report = run.run().await.unwrap();
    let error = report.result.unwrap_err();
    assert!(error.is_canceled());
    let saved = journal.manifest(report.run_id).unwrap().unwrap();
    assert_eq!(saved["sources"]["test.md"], PROMPT);
    assert_eq!(saved["cancel"]["checks_done"], 0);
    assert_eq!(saved["cancel"]["after"], 0);
    assert!(journal.records(report.run_id).unwrap().is_empty());
    let child = journal
        .fork(report.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    let replay = harness(setup(&child)).run().await.unwrap();
    assert!(replay.result.unwrap_err().is_canceled());
    assert!(journal.records(replay.run_id).unwrap().is_empty());
    assert_eq!(saved["unread"], json!(["first", "second"]));
    assert_eq!(saved["failure"]["code"], error.code.tag());
    assert_eq!(saved["failure"]["message"], error.message);
    assert_eq!(saved["failure"]["prose"], error.prose);
    assert_eq!(
        journal.run_info(report.run_id).unwrap().status,
        RunStatus::Canceled
    );
}

#[tokio::test]
async fn an_empty_fork_must_verify_its_cancel_before_live_work_or_publication() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let run = harness(setup(&journal.start(launch())));
    run.control().cancel();
    let mut parent = run.run().await.unwrap().run_id;
    let saved = journal.manifest(parent).unwrap().unwrap();

    for remove in [true, false] {
        let child = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
        let mut options = setup(&child);
        assert!(matches!(&options.controls[..], [(_, Control::Cancel)]));
        if remove {
            options.controls.clear();
        } else {
            options.controls[0].0.check += 1;
        }
        let error = harness(options).run().await.unwrap_err();
        assert_eq!(error.code, ErrorCode::RecorderFailed);
        assert!(child.run_id().is_none());
    }

    // Even after opening the child, an empty prefix still owes its control.
    let child = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    let mut options = setup(&child);
    let host = Host::builder(FindTextPrompt::new("test.md", PROMPT)).build();
    let prompt = host.parse("test.md").unwrap();
    let control = harness(setup(&child)).control();
    let recorder = child.test_recorder();
    recorder
        .shared
        .start(control, &prompt, &mut options)
        .unwrap();
    let id = recorder.begin_run(meta()).unwrap();
    assert!(child.replaying());
    let wrong = Control::CancelWithWake(CancelWake::Send {
        released_after: 0,
        check: 1,
        texts: vec!["private marker".to_owned()],
    });
    assert!(!format!("{wrong:?}").contains("private marker"));
    let error = recorder
        .record_control(id, options.controls[0].0, &wrong)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    assert!(!error.message.contains("private marker"));
    assert_eq!(journal.run_info(id).unwrap().status, RunStatus::Failed);
    for point in [ForkPoint::PauseOrEnd, ForkPoint::Record(0)] {
        assert!(
            matches!(journal.fork(id, point, None), Err(JournalError::Corrupt(reason))
            if reason.contains("incomplete fork"))
        );
    }

    for _ in 0..2 {
        let child = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
        assert!(!child.replay_ready().unwrap());
        let replay = harness(setup(&child)).run().await.unwrap();
        assert!(replay.result.unwrap_err().is_canceled());
        parent = replay.run_id;
        assert!(journal.records(parent).unwrap().is_empty());
        assert_eq!(
            journal.manifest(parent).unwrap().unwrap()["cancel"],
            saved["cancel"]
        );
    }
}

#[test]
fn terminal_send_wake_gates_publication_at_the_exact_end() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let host = Host::builder(FindTextPrompt::new("test.md", PROMPT)).build();
    let prompt = host.parse("test.md").unwrap();
    let begin = |session: &Session| {
        let recorder = session.test_recorder();
        let mut options = setup(session);
        recorder
            .shared
            .start(harness(setup(session)).control(), &prompt, &mut options)
            .unwrap();
        let run = recorder.begin_run(meta()).unwrap();
        (recorder, run)
    };
    let point = ControlPoint {
        after: 0,
        check: 1,
        at: StopCheck::Waiting,
    };
    let wake = CancelWake::Send {
        released_after: point.after,
        check: point.check,
        texts: vec!["pending".to_owned()],
    };
    let cancel = Control::CancelWithWake(wake.clone());
    let (root, parent) = begin(&journal.start(launch()));
    root.record_control(parent, point, &cancel).unwrap();
    root.end_run(parent, Err(Error::canceled())).unwrap();
    let cut = journal.fork(parent, ForkPoint::Record(0), None).unwrap();
    assert!(setup(&cut).controls.is_empty());

    for matched in [false, true] {
        let session = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
        let (child, run) = begin(&session);
        assert!(session.replaying());
        if matched {
            child.record_control(run, point, &cancel).unwrap();
            assert!(!session.replaying());
            child.end_run(run, Err(Error::canceled())).unwrap();
            let next = journal.fork(run, ForkPoint::PauseOrEnd, None).unwrap();
            assert!(matches!(setup(&next).controls.as_slice(),
                [(saved, Control::CancelWithWake(batch))] if *saved == point && *batch == wake));
        } else {
            let error = child.end_run(run, Err(Error::canceled())).unwrap_err();
            assert_eq!(error.code, ErrorCode::RecorderFailed);
            assert!(error.message.contains("before its recorded cancellation"));
            assert!(matches!(journal.fork(run, ForkPoint::PauseOrEnd, None),
                Err(JournalError::Corrupt(reason)) if reason.contains("incomplete fork")));
        }
    }
}

#[tokio::test]
async fn only_a_validated_fork_with_its_stop_can_be_replayed_again() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let run = harness(setup(&journal.start(launch())));
    run.control().stop_round();
    let parent = run.run().await.unwrap().run_id;
    let original = journal.manifest(parent).unwrap().unwrap();
    let skipped = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    let mut missing_stop = setup(&skipped);
    let expected_stops = std::mem::take(&mut missing_stop.controls);
    assert_eq!(expected_stops.len(), 1);
    let error = harness(missing_stop).run().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RecorderFailed);
    let failed = skipped.run_id().unwrap();
    let info = journal.run_info(failed).unwrap();
    assert_eq!(info.status, RunStatus::Failed);
    assert_eq!(info.parent_run_id, Some(parent));
    assert_eq!(info.replayed_records, 0);
    assert_eq!(info.record_count, 0);
    assert!(!skipped.replaying());
    let saved = journal.manifest(failed).unwrap().unwrap();
    assert_eq!(saved["actual_cutoff"], skipped.replayed_prefix_len());
    assert_eq!(saved["ready"], true);
    assert_eq!(saved["failure"]["code"], ErrorCode::RecorderFailed.tag());
    for point in [ForkPoint::PauseOrEnd, ForkPoint::Record(0)] {
        assert!(journal.fork(failed, point, None).is_err());
    }

    let fork = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    let child = harness(setup(&fork)).run().await.unwrap();
    assert_eq!(child.result.unwrap(), "ok");
    assert!(!fork.replaying());
    let saved = journal.manifest(child.run_id).unwrap().unwrap();
    let info = journal.run_info(child.run_id).unwrap();
    assert_eq!(info.parent_run_id, Some(parent));
    assert_eq!(
        usize::try_from(info.replayed_records),
        Ok(info.record_count)
    );
    assert_eq!(saved["actual_cutoff"], info.replayed_records);
    assert_eq!(journal.manifest(parent).unwrap().unwrap(), original);
    let next = journal
        .fork(child.run_id, ForkPoint::PauseOrEnd, None)
        .unwrap();
    assert_eq!(setup(&next).controls[0].0, expected_stops[0].0);
}

struct Finished {
    journal: Journal,
    ends: AtomicUsize,
}
impl RecordObserver for Finished {
    fn on_record(&self, _: RunId, _: u64, _: &Record, _: Option<&Event>, _: bool) {}
    fn on_run_end(&self, run: RunId, _: &Result<String, Error>) {
        let info = self.journal.run_info(run).unwrap();
        assert!(info.ended_at.is_some());
        self.ends.fetch_add(1, Ordering::Relaxed);
    }
}

fn meta() -> RunMeta {
    RunMeta {
        seed: RunSeed::from_bytes([7; 32]),
        started_at: Timestamp::UNIX_EPOCH,
    }
}

#[test]
fn commit_and_checkpoint_finish_before_notifying_without_a_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
    let session = journal.start(launch());
    let finished = Arc::new(Finished {
        journal: journal.clone(),
        ends: AtomicUsize::new(0),
    });
    session.set_observer(finished.clone());
    let recorder = session.test_recorder();
    let run = recorder.begin_run(meta()).unwrap();
    recorder.end_run(run, Ok("saved".into())).unwrap();
    assert_eq!(finished.ends.load(Ordering::Relaxed), 1);
    assert!(!session.checkpoint_pending());
    assert_eq!(
        journal.run_info(run).unwrap().result.as_deref(),
        Some("saved")
    );
    assert!(recorder.end_run(run, Ok("repeated".into())).is_err());
    assert_eq!(finished.ends.load(Ordering::Relaxed), 1);
}

mod backend;
