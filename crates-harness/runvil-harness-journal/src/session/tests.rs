use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::{Observed, Selection, Session};
use crate::db::{Db, Stored};
use crate::debug::{RecordObserver, StopCondition};
use crate::error::JournalError;
use crate::history_codec;
use crate::inspect::RunStatus;
use crate::journal::{ForkPoint, Journal, Launch};
use runvil_context::{InferenceBroker, InferenceRequest, InferenceResponse, OfflineBroker};
use runvil_harness::effect::{Effect, EffectAnswer, ToolCallRequest, VfsReceipt};
use runvil_harness::event::Event;
use runvil_harness::harness::{
    FindTextPrompt, MemoryRecorder, Record, RecordKind, Replay, RunHistory, RunId, RunMeta,
    RunRecorder, StopAt, StopCheck, Timer,
};
use runvil_harness::ids::{ChainId, Provenance};
use runvil_harness::vfs::VfsOutcome;
use runvil_harness::{Harness, Host, RunControl, RunSeed, RunSetup};
use runvil_journal::{Position, Prefix};
use runvil_types::{
    BoxFuture, Error, ModelCatalog, ModelDescriptor, ModelId, StreamEventSink, ThinkingSupport,
    Timestamp, ToolCallOrigin, ToolCaller, ToolId, ToolOutput,
};
use serde_json::{Value, json};
use tokio::sync::Notify;
fn launch() -> Launch {
    Launch {
        prompt: "one.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    }
}

fn meta() -> RunMeta {
    RunMeta {
        started_at: Timestamp::UNIX_EPOCH,
        seed: RunSeed::from_bytes([7; 32]),
    }
}

fn replay_session(records: Vec<Stored>, stops: Vec<StopAt>) -> Session {
    let selection = (!records.is_empty() || !stops.is_empty()).then(|| Selection {
        inputs: super::inputs(&records, &Value::Null, &[]).unwrap(),
        prefix: Prefix {
            parent: 1.try_into().unwrap(),
            revision: vec![1].try_into().unwrap(),
            end: Position(records.len() as u64),
        },
        manifest: None,
        started_at: meta().started_at,
        seed: meta().seed,
        answers: records
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                history_codec::restore(row)
                    .ok()
                    .map(|answer| (index, answer))
            })
            .collect(),
        records,
        models: None,
        controls: stops
            .into_iter()
            .map(|s| {
                (
                    runvil_harness::harness::ControlPoint {
                        after: s.after,
                        at: s.at,
                        check: s.check,
                    },
                    runvil_harness::harness::Control::Stop(s.reached),
                )
            })
            .collect(),
    });
    Session::new(Db::memory(), launch(), selection)
}

#[test]
fn catalog_replay_compares_shape_order_and_options() {
    use runvil_harness::harness::{Control, ControlPoint};
    use runvil_types::{
        ModelBindingOptions, ModelRole, ModelRoleMember, ModelSelection, RoleAssignment,
    };

    let point = ControlPoint {
        after: 0,
        check: 1,
        at: StopCheck::BeforeStep,
    };
    let id = ModelId::new("test", "active").unwrap();
    let catalog = ModelCatalog::new([ModelDescriptor::new(id.clone(), "", None, None)]).unwrap();
    let member = |tokens| ModelRoleMember {
        id: id.clone(),
        options: ModelBindingOptions::new().with_max_tokens(NonZeroU32::new(tokens)),
    };
    let selection = |value| ModelSelection {
        selected_model: None,
        roles: [(ModelRole::new("writer").unwrap(), value)].into(),
    };
    let low = member(128);
    let high = member(512);
    for (saved, actual) in [
        (
            RoleAssignment::Scalar(low.clone()),
            RoleAssignment::Scalar(high.clone()),
        ),
        (
            RoleAssignment::Scalar(low.clone()),
            RoleAssignment::List(vec![low.clone()]),
        ),
        (
            RoleAssignment::List(vec![low.clone(), high.clone()]),
            RoleAssignment::List(vec![high, low]),
        ),
    ] {
        let session = replay_session(vec![], vec![]);
        {
            let mut state = session.shared.state();
            state.published = false;
            state.controls =
                Arc::from([(point, Control::Catalog(catalog.clone(), selection(saved)))]);
        }
        assert!(
            session
                .shared
                .catalog_changed(point, &catalog, &selection(actual))
                .is_err()
        );
        assert_eq!(session.shared.state().consumed, 0);
    }
}

#[test]
fn missing_terminal_stop_fails_immediately_even_with_zero_records() {
    let stop = StopAt {
        after: 0,
        check: 1,
        at: StopCheck::BeforeStep,
        reached: 0,
    };
    let session = replay_session(vec![], vec![stop]);
    let error = session.shared.ending(&Ok("done".into())).unwrap_err();
    assert!(error.contains("before its stop at check 1 before_step after record 0"));
    assert!(!session.replaying());
}

#[test]
fn historical_messages_drain_once_after_every_stop_at_the_boundary() {
    let stop = StopAt {
        after: 0,
        check: 1,
        at: StopCheck::BeforeStep,
        reached: 0,
    };
    let message = Stored {
        record: Record {
            task_id: "0".to_owned(),
            task_seq: 0,
            kind: RecordKind::Event,
            effect_id: None,
            payload: json!({"kind": "inbox_message", "text": "hello"}),
        },
        answer: Some(json!({"send_after": 0})),
    };
    let mut second = message.clone();
    second.record.payload["text"] = json!("world");
    let stops = [stop, StopAt { check: 2, ..stop }];
    let session = replay_session(vec![message, second], stops.to_vec());
    for stop in stops {
        assert!(session.shared.take_inbox().is_empty());
        assert_eq!(session.shared.stopped(stop), Ok(false));
    }
    assert_eq!(session.shared.take_inbox(), ["hello", "world"]);
    assert!(session.shared.take_inbox().is_empty());
}

#[test]
fn only_external_inbox_events_release_inputs_and_their_batch_must_be_possible() {
    let runtime = Stored {
        record: Record {
            task_id: "0".to_owned(),
            task_seq: 1,
            kind: RecordKind::Event,
            effect_id: None,
            payload: json!({"kind":"inbox_message","text":"internal"}),
        },
        answer: None,
    };
    let mut external = runtime.clone();
    external.record.task_seq = 2;
    external.answer = Some(json!({"send_after":1}));
    let inputs = super::inputs(&[runtime, external.clone()], &Value::Null, &[]).unwrap();
    assert_eq!(inputs.releases, [(1, 1)]);
    assert!(
        super::inputs(&[external], &Value::Null, &[]).is_err(),
        "release after delivery"
    );
}

fn record(kind: RecordKind, task_seq: u32, id: u64, payload: Value) -> Record {
    Record {
        task_id: "0".to_owned(),
        task_seq,
        kind,
        effect_id: Some(id),
        payload,
    }
}

#[test]
fn cancellation_survives_without_a_following_record_and_reads_legacy_zero_checks() {
    let saved = json!({"cancel":{"after":0,"checks_done":0,"at":"waiting"}});
    let point = super::inputs(&[], &saved, &[]).unwrap().cancel.unwrap();
    assert_eq!(point.check, 0);
    let old = Stored {
        record: record(RecordKind::Answer, 1, 1, json!("Dropped")),
        answer: Some(json!({"cancel":{"after":0,"check":0,"at":"waiting"}})),
    };
    assert_eq!(
        super::inputs(&[old], &Value::Null, &[]).unwrap().cancel,
        Some(point)
    );
    assert!(
        super::inputs(
            &[],
            &json!({"cancel":{"after":1,"checks_done":0,"at":"waiting"}}),
            &[],
        )
        .is_err()
    );
}

#[test]
fn cancel_send_releases_at_a_wait_and_only_drains_adjacent_answers() {
    let rows = [
        record(RecordKind::Effect, 1, 1, json!({"Timer":{"seconds":1.0}})),
        record(RecordKind::Effect, 2, 2, json!({"Timer":{"seconds":1.0}})),
        record(RecordKind::Answer, 1, 1, json!("Timer")),
    ]
    .map(|record| Stored {
        record,
        answer: None,
    });
    let saved = json!({"cancel":{
        "after":3, "checks_done":0, "at":"before_step",
        "wake":{"kind":"send", "released_after":2, "check":1, "texts":["pending"]}
    }});
    super::inputs(&rows, &saved, &[]).unwrap();
    for (field, value) in [
        ("/after", json!(1)),
        ("/after", json!(4)),
        ("/at", json!("waiting")),
        ("/checks_done", json!(1)),
        ("/wake/released_after", json!(1)), // crosses the second request
        ("/wake/released_after", json!(4)),
        ("/wake/check", json!(0)),
        ("/wake/check", json!(u64::MAX)),
        ("/wake/texts", json!([])),
    ] {
        let mut bad = saved.clone();
        *bad["cancel"].pointer_mut(field).unwrap() = value;
        assert!(super::inputs(&rows, &bad, &[]).is_err(), "accepted {field}");
    }

    let mut same = saved;
    same["cancel"]["after"] = json!(2);
    same["cancel"]["checks_done"] = json!(1);
    super::inputs(&rows[..2], &same, &[]).unwrap();
    same["cancel"]["at"] = json!("waiting");
    super::inputs(&rows[..2], &same, &[]).unwrap();
    same["cancel"]["wake"]["check"] = json!(2);
    assert!(super::inputs(&rows[..2], &same, &[]).is_err());
}

#[test]
fn identical_calls_replay_their_own_typed_answers_in_completion_order() {
    let call = Effect::ToolCall(ToolCallRequest {
        tool: ToolId::parse("demo/ask").unwrap(),
        alias: "ask".into(),
        args: json!({}),
        origin: ToolCallOrigin::new("Ask", ToolCaller::Model),
        model: None,
        survives_stop: false,
    });
    let live = replay_session(vec![], vec![]);
    let mut rows = Vec::new();
    let mut append = |record: Record, detail| {
        let Observed::Live { seq, answer } = live.shared.observe(&record, detail) else {
            panic!("expected live detail");
        };
        assert_eq!(usize::try_from(seq), Ok(rows.len()));
        assert!(answer.is_some());

        rows.push(Stored { record, answer });
    };
    for seq in [1, 2] {
        let payload = call.record();
        append(
            record(RecordKind::Effect, seq, u64::from(seq), payload.clone()),
            Some(history_codec::request(&call, &payload).unwrap()),
        );
    }
    for (seq, text) in [(2, "second"), (1, "first")] {
        let answer = EffectAnswer::ToolCall(Ok(ToolOutput::trusted(text)));

        append(
            record(RecordKind::Answer, seq, u64::from(seq), answer.record()),
            history_codec::answer(&answer, None).unwrap(),
        );
    }

    let session = replay_session(rows.clone(), vec![]);
    let mut answers = Vec::new();
    for (seq, id, expected) in [(1, 1, 3), (2, 2, 2)] {
        let current = record(RecordKind::Effect, seq, id, call.record());
        assert!(matches!(
            session.shared.observe(
                &current,
                Some(history_codec::request(&call, &current.payload).unwrap())
            ),
            Observed::Replayed
        ));
        let key = Provenance::new(ChainId::root().into(), seq);
        let (Replay::Recorded { at, answer }, files) = session.shared.replay(&key).unwrap() else {
            panic!("expected a recorded call");
        };
        assert!(files.is_empty());
        assert_eq!(at, expected);
        assert_eq!(answer.record(), rows[at].record.payload);
        answers.push((seq, id, at, answer));
    }
    for (seq, id, at, answer) in answers.into_iter().rev() {
        let current = record(RecordKind::Answer, seq, id, answer.record());
        let Observed::Replayed = session
            .shared
            .observe(&current, history_codec::answer(&answer, None).unwrap())
        else {
            panic!("expected a replayed answer");
        };
        assert_eq!(session.shared.state().cursor, at + 1);
    }
    assert!(session.replaying());
    assert_eq!(session.shared.state().cursor, rows.len());
    assert!(session.shared.state().outstanding.is_empty());
}

fn assert_replay_diverges(saved: &[Record], current: &[Record], at: usize) {
    let rows = saved
        .iter()
        .cloned()
        .map(|record| Stored {
            record,
            answer: None,
        })
        .collect();
    let session = replay_session(rows, vec![]);
    for record in &current[..at] {
        assert!(matches!(
            session.shared.observe(record, None),
            Observed::Replayed
        ));
    }
    assert!(matches!(
        session.shared.observe(&current[at], None),
        Observed::Diverged(_)
    ));
    assert_eq!(session.shared.state().cursor, at);
}

#[test]
fn swapping_identical_calls_or_their_answers_diverges_at_the_first_changed_id() {
    let records = [
        record(RecordKind::Effect, 1, 1, json!({"ToolCall": {}})),
        record(RecordKind::Effect, 2, 2, json!({"ToolCall": {}})),
        record(RecordKind::Answer, 2, 2, json!("Dropped")),
        record(RecordKind::Answer, 1, 1, json!("Dropped")),
    ];
    for first in [0, 2] {
        let mut saved = records.clone();
        saved[first].effect_id = records[first + 1].effect_id;
        saved[first + 1].effect_id = records[first].effect_id;
        assert_replay_diverges(&saved, &records, first);
    }
}

#[test]
fn matching_ids_still_require_an_outstanding_request_with_the_right_provenance() {
    let request = record(RecordKind::Effect, 1, 7, json!({"ToolCall": {}}));
    let mut other_task = record(RecordKind::Answer, 1, 7, json!("Dropped"));
    other_task.task_id = "0.1".to_owned();
    for invalid in [
        record(RecordKind::Effect, 2, 7, read(7, "/note")),
        record(RecordKind::Effect, 2, 8, read(9, "/note")),
        record(RecordKind::Answer, 1, 8, json!("Dropped")),
        record(RecordKind::Answer, 2, 7, json!("Dropped")),
        other_task,
    ] {
        let records = [request.clone(), invalid];
        assert_replay_diverges(&records, &records, 1);
    }
    let non_tool = [
        record(RecordKind::Effect, 1, 7, json!({"Timer": {}})),
        record(RecordKind::Effect, 2, 8, read(7, "/note")),
    ];
    assert_replay_diverges(&non_tool, &non_tool, 1);
}

#[test]
fn a_typed_mismatch_stops_replay_even_when_the_compact_request_matches() {
    let timer = Effect::Timer {
        duration: Duration::new(10, 17),
    };
    let current = record(RecordKind::Effect, 1, 1, timer.record());
    for answer in [None, Some(json!({"Timer": {"secs": 10, "nanos": 16}}))] {
        let row = Stored {
            record: current.clone(),
            answer,
        };
        let session = replay_session(vec![row], vec![]);

        let Observed::Diverged(reason) = session.shared.observe(
            &current,
            Some(history_codec::request(&timer, &current.payload).unwrap()),
        ) else {
            panic!("missing or changed timer detail was accepted");
        };
        assert!(reason.contains("typed detail"));
        assert!(!session.replaying());
        assert_eq!(session.shared.state().cursor, 0);
    }
}

fn read(call: u64, path: &str) -> Value {
    json!({"Vfs": {"call": call, "op": {"Read": {"path": path, "start": null, "end": null}}}})
}

#[test]
fn nested_files_keep_the_parent_call_id_and_their_own_receipt_id() {
    let receipt = EffectAnswer::VfsReceipt(Ok(VfsReceipt::Bytes(2)));
    let result = Ok(VfsOutcome::Text("hi".to_owned()));
    let detail = history_codec::answer(&receipt, Some(&result)).unwrap();
    let rows = vec![
        Stored {
            record: record(RecordKind::Effect, 1, 7, json!({"ToolCall": {}})),
            answer: None,
        },
        Stored {
            record: record(RecordKind::Effect, 2, 8, read(7, "/note")),
            answer: None,
        },
        Stored {
            record: record(RecordKind::Answer, 2, 8, receipt.record()),
            answer: detail.clone(),
        },
    ];
    for (parent, path, file_id, answer_id, bytes) in [
        (1, "/note", 8, 8, 2),
        (7, "/other", 8, 8, 2),
        (7, "/note", 2, 8, 2),
        (7, "/note", 8, 7, 2),
        (7, "/note", 8, 8, 3),
        (7, "/note", 8, 8, 2),
    ] {
        let session = replay_session(rows.clone(), vec![]);
        let shared = &session.shared;
        let call = record(RecordKind::Effect, 1, 7, json!({"ToolCall": {}}));
        assert!(matches!(shared.observe(&call, None), Observed::Replayed));
        let file = record(RecordKind::Effect, 2, file_id, read(parent, path));
        let observed = shared.observe(&file, None);
        if parent != 7 || path != "/note" || file_id != 8 {
            assert!(matches!(observed, Observed::Diverged(_)));
            continue;
        }
        assert!(matches!(observed, Observed::Replayed));

        let compact = json!({"VfsReceipt": {"Ok": {"Bytes": bytes}}});
        let answer = record(RecordKind::Answer, 2, answer_id, compact);
        let observed = shared.observe(&answer, detail.clone());
        if answer_id != 8 || bytes != 2 {
            assert!(matches!(observed, Observed::Diverged(_)));
        } else {
            assert!(matches!(observed, Observed::Replayed));
        }
    }
}

#[test]
fn before_section_ignores_replay_and_excludes_the_live_event() {
    let event = Record {
        kind: RecordKind::Event,
        task_id: "0".to_owned(),
        task_seq: 1,
        effect_id: None,
        payload: json!({"kind": "section_started", "section": "Work"}),
    };
    let row = Stored {
        record: event.clone(),
        answer: None,
    };
    let session = replay_session(vec![row], vec![]);
    session.set_stop_condition(StopCondition::BeforeSection {
        section: "Work".to_owned(),
        task_id: None,
    });
    let shared = &session.shared;
    assert!(matches!(shared.observe(&event, None), Observed::Replayed));
    assert!(session.breakpoint_hit().is_none());
    let next = Record {
        task_seq: 2,
        ..event
    };
    let Observed::Live { seq, .. } = shared.observe(&next, None) else {
        panic!("expected the next section to be live");
    };
    shared.check_breakpoint(seq, &next, None);
    assert_eq!(session.breakpoint_hit().unwrap().pause_seq, 1);
}

#[test]
fn a_live_breakpoint_waits_for_every_call_and_its_files() {
    let session = replay_session(vec![], vec![]);
    session.set_stop_condition(StopCondition::AfterRecords(1));
    let mut other = record(RecordKind::Effect, 1, 2, json!({"ToolCall": {}}));
    other.task_id = "0.1".to_owned();
    let mut done = record(RecordKind::Answer, 1, 2, json!({"ToolCall": {"Ok": {}}}));
    done.task_id = other.task_id.clone();
    let pending = [
        record(RecordKind::Effect, 1, 1, json!({"ToolCall": {}})),
        other,
        record(RecordKind::Effect, 2, 3, read(1, "/note")),
        record(
            RecordKind::Answer,
            2,
            3,
            json!({"VfsReceipt": {"Ok": {"Bytes": 2}}}),
        ),
        record(RecordKind::Answer, 1, 1, json!({"ToolCall": {"Ok": {}}})),
    ];
    for (seq, item) in (0..).zip(pending) {
        session.shared.check_breakpoint(seq, &item, None);
        assert!(session.breakpoint_hit().is_none());
    }
    session.shared.check_breakpoint(5, &done, None);
    let hit = session.breakpoint_hit().unwrap();
    assert_eq!(hit.task_id, "0");
    assert_eq!(hit.pause_seq, 6);
}

#[test]
fn a_pause_never_splits_a_stop_group() {
    let session = replay_session(vec![], vec![]);
    session.set_stop_condition(StopCondition::AfterRecords(1));
    let stop = StopAt {
        after: 0,
        check: 1,
        at: StopCheck::BeforeStep,
        reached: 2,
    };
    assert_eq!(session.shared.stopped(stop), Ok(true));
    for seq in 0..2 {
        let drop = record(
            RecordKind::Answer,
            u32::try_from(seq).unwrap(),
            seq,
            json!("Dropped"),
        );
        session.shared.check_breakpoint(seq, &drop, None);
        assert_eq!(
            session.breakpoint_hit().map(|hit| hit.pause_seq),
            (seq == 1).then_some(2)
        );
    }
}

#[test]
fn stale_zero_cut_rechecks_setup_stops_and_abandonment_at_admission() {
    for change in ["setup", "stop", "abandon"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let journal = Journal::open(&path).unwrap();
        let session = journal.start(launch());
        let host = Host::builder(FindTextPrompt::new("one.md", ONE_STEP_PROMPT)).build();
        let prompt = host.parse("one.md").unwrap();
        let mut setup = session.setup(Arc::new(ReplyBroker), Arc::new(StubTimer));
        session
            .shared
            .start_program(test_control(), &prompt, &mut setup)
            .unwrap();
        let recorder = session.test_recorder();
        let parent = recorder.begin_run(meta()).unwrap();
        let reopened = Journal::open_existing(&path).unwrap().unwrap();
        let stale = reopened.fork(parent, ForkPoint::Record(0), None).unwrap();
        if change == "setup" {
            session
                .shared
                .prepare_program(
                    parent,
                    json!({"roster":[],"tools":[],"plugins":[],"preludes":[]}),
                )
                .unwrap();
        }
        if change == "stop" {
            recorder
                .record_stop(
                    parent,
                    StopAt {
                        after: 0,
                        check: 1,
                        at: StopCheck::BeforeStep,
                        reached: 0,
                    },
                )
                .unwrap();
        }
        drop(recorder);
        if change == "abandon" {
            journal.abandon(parent, "closed after selection").unwrap();
        }
        let err = stale.test_recorder().begin_run(meta()).unwrap_err();
        assert!(
            err.message
                .contains(&JournalError::Changed(parent.get()).to_string()),
            "{err}"
        );
        assert!(stale.run_id().is_none());
        assert_eq!(reopened.runs().unwrap().len(), 1);
        assert!(journal.checkpoint().unwrap());
    }
}

#[tokio::test]
async fn dropping_a_live_child_releases_the_lease_and_preserves_the_interruption() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = run_one_step(&journal, &launch()).await;
    let child = journal.fork(parent, ForkPoint::Record(0), None).unwrap();
    let observer = Arc::new(EndCounter::default());
    child.set_observer(observer.clone());
    let entered = Arc::new(Notify::new());
    let mut notified = Box::pin(entered.notified());
    notified.as_mut().enable();
    let setup = child.setup(
        Arc::new(PendingChatBroker {
            entered: entered.clone(),
        }),
        Arc::new(StubTimer),
    );
    let host = Host::builder(FindTextPrompt::new("one.md", ONE_STEP_PROMPT)).build();
    let prompt = host.parse("one.md").unwrap();
    let harness = Harness::new(host, prompt, setup);
    let task = tokio::spawn(async move { harness.run().await });
    notified.await;
    let id = child.run_id().unwrap();
    assert!(matches!(
        journal.abandon(id, "busy"),
        Err(JournalError::InUse)
    ));
    task.abort();
    let _ = task.await;
    assert_eq!(observer.ended.load(Ordering::SeqCst), 0);
    assert_eq!(journal.unfinished().unwrap().unwrap().0, id);
    assert_eq!(journal.run_info(id).unwrap().status, RunStatus::Running);
    assert!(journal.fork(id, ForkPoint::PauseOrEnd, None).is_ok());
    journal.abandon_if_only(id, "interrupted").unwrap();
    assert_eq!(journal.run_info(id).unwrap().status, RunStatus::Failed);
    let next = run_one_step(&journal, &launch()).await;
    assert_eq!(next.get(), id.get() + 1);
}

#[tokio::test]
async fn selected_model_answers_have_one_owner_and_release_after_publication() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = run_one_step(&journal, &launch()).await;
    let fork = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    let count = fork.replayed_prefix_len();
    {
        let state = fork.shared.state();
        let (&at, _) = state
            .typed
            .iter()
            .find(|(_, answer)| matches!(answer, EffectAnswer::Chat(Ok(_))))
            .unwrap();
        assert!(state.old[at].answer.is_none());
        assert!(state.old[at].record.payload.is_null());
    }
    let setup = fork.setup(Arc::new(OfflineBroker), Arc::new(StubTimer));
    let host = Host::builder(FindTextPrompt::new("one.md", ONE_STEP_PROMPT)).build();
    let prompt = host.parse("one.md").unwrap();
    let report = Harness::new(host, prompt, setup).run().await.unwrap();
    assert_eq!(report.result.unwrap(), "ok");
    assert_eq!(fork.replayed_prefix_len(), count);
    assert_eq!(
        journal.stored_records(parent).unwrap(),
        journal.stored_records(report.run_id).unwrap()
    );
    let state = fork.shared.state();
    assert!(state.typed.is_empty() && state.old.is_empty() && state.answers.is_empty());
}

#[tokio::test]
async fn unbound_replay_is_rejected_before_ownership() {
    let journal = Journal::open(Path::new(":memory:")).unwrap();
    let parent = run_one_step(&journal, &launch()).await;
    let fork = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    let err = fork.test_recorder().begin_run(meta()).unwrap_err();
    assert!(err.message.contains(&JournalError::Unbound.to_string()));
    assert!(fork.run_id().is_none());
    assert!(!fork.replaying());
    assert_eq!(journal.runs().unwrap().len(), 1);
}

const ONE_STEP_PROMPT: &str = "\
---
name: one
description: One step prompt
runvil: 0
---

## Run

```lua
return models.infer('hello')
```
";

async fn run_one_step(journal: &Journal, launch: &Launch) -> RunId {
    let session = journal.start(launch.clone());
    let setup = session.setup(
        Arc::new(ReplyBroker),
        Arc::new(FixedTimer(Timestamp::from_unix_millis(1_000))),
    );
    let host = Host::builder(FindTextPrompt::new("one.md", ONE_STEP_PROMPT)).build();
    let parsed = host.parse("one.md").unwrap();
    let harness = Harness::new(host, parsed, setup);
    let report = harness.run().await.unwrap();
    assert_eq!(report.result.unwrap(), "ok");
    report.run_id
}

#[derive(Default)]
struct EndCounter {
    ended: AtomicUsize,
}

impl RecordObserver for EndCounter {
    fn on_record(
        &self,
        _run: RunId,
        _seq: u64,
        _record: &Record,
        _event: Option<&Event>,
        _replayed: bool,
    ) {
    }

    fn on_run_end(&self, _: RunId, _: &Result<String, Error>) {
        self.ended.fetch_add(1, Ordering::SeqCst);
    }
}

struct ReplyBroker;

impl InferenceBroker for ReplyBroker {
    fn model_selection(&self) -> runvil_types::ModelSelection {
        runvil_types::ModelSelection {
            selected_model: Some(ModelId::new("test", "stub-model").unwrap()),
            ..Default::default()
        }
    }

    fn catalog(&self) -> ModelCatalog {
        let window = NonZeroU32::new(131_072).unwrap();
        let catalog = ModelCatalog::new([ModelDescriptor::new(
            ModelId::new("test", "stub-model").unwrap(),
            "stub",
            window,
            ThinkingSupport::Never,
        )]);
        catalog.unwrap()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        request: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        Box::pin(async move { InferenceResponse::text(request.model().name(), "ok") })
    }
}

struct PendingChatBroker {
    entered: Arc<Notify>,
}

impl InferenceBroker for PendingChatBroker {
    fn model_selection(&self) -> runvil_types::ModelSelection {
        ReplyBroker.model_selection()
    }

    fn catalog(&self) -> ModelCatalog {
        ReplyBroker.catalog()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        _: InferenceRequest,
        _: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        let entered = Arc::clone(&self.entered);
        Box::pin(async move {
            entered.notify_waiters();
            std::future::pending().await
        })
    }
}

struct FixedTimer(Timestamp);

impl Timer for FixedTimer {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(duration))
    }

    fn now(&self) -> Timestamp {
        self.0
    }
}

struct StubTimer;

impl Timer for StubTimer {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(duration))
    }
}

fn test_control() -> RunControl {
    let host = Host::builder(Arc::new(|_: &str| {
        Ok("---\nname: stub\ndescription: stub\nrunvil: 0\n---\n\n## Only\n\n```lua\nreturn ''\n```\n".to_owned())
    }))
    .build();
    let prompt = host.parse("stub").unwrap();
    Harness::new(
        host,
        prompt,
        RunSetup::new(
            Arc::new(MemoryRecorder::new()),
            Arc::new(OfflineBroker),
            Arc::new(StubTimer),
        ),
    )
    .control()
}

#[test]
fn release_marks_unpublished_session_failed() {
    let stop = StopAt {
        after: 0,
        check: 1,
        at: StopCheck::BeforeStep,
        reached: 0,
    };
    let pending = replay_session(vec![], vec![stop]);
    assert!(pending.replaying());
    pending.shared.release();
    assert!(!pending.replaying());
}

#[tokio::test]
async fn zero_record_terminal_fail_replays_with_pre_start_send_and_nests() {
    for backend in [
        Arc::new(runvil_journal::SqliteJournal::memory().unwrap())
            as Arc<dyn runvil_journal::ForkJournal>,
        Arc::new(runvil_journal::MemoryJournal::new()),
    ] {
        verify_zero_record_terminal_fail(backend).await;
    }
}

async fn verify_zero_record_terminal_fail(backend: Arc<dyn runvil_journal::ForkJournal>) {
    let source = "---\nname: stub\ndescription: stub\nrunvil: 0\n---\n\n## Only\n\n```lua\nerror('must not run')\n```\n";
    let seed_source = "---\nname: stub\ndescription: stub\nrunvil: 0\n---\n\n## Only\n\n```lua\nreturn 'ok'\n```\n";
    let journal = crate::Journal::from_backend(backend.clone());
    let db = Db::from_backend(backend);
    let seed_host = Host::builder(Arc::new(move |_: &str| Ok(seed_source.to_owned()))).build();
    let seed_prompt = seed_host.parse("stub.md").unwrap();
    let seed_id = Harness::new(
        seed_host,
        seed_prompt,
        journal
            .start(launch())
            .setup(Arc::new(OfflineBroker), Arc::new(StubTimer)),
    )
    .run()
    .await
    .unwrap()
    .run_id;
    let mut saved = journal.manifest(seed_id).unwrap().unwrap();
    saved["sources"] = json!({"stub.md": source});
    saved["entry"] = json!("stub.md");
    if let Some(fields) = saved.as_object_mut() {
        fields.remove("unread");
        fields.remove("failure");
        fields.remove("vfs_unavailable");
    }
    let reason = runvil_types::Error::from_text(
        runvil_types::ErrorCode::RequirementsUnmet,
        "missing role at zero",
    );
    let zero_fail = {
        let mut writer = db
            .begin_archive(
                &launch(),
                meta().seed,
                meta().started_at,
                runvil_journal::Origin::Root,
                &saved,
            )
            .unwrap();
        saved.as_object_mut().unwrap().remove("sources");
        saved["models"] = Value::Null;
        writer
            .ready(
                &mut saved,
                &runvil_types::ModelCatalog::empty(),
                &runvil_types::ModelSelection::default(),
            )
            .unwrap();
        let point = runvil_harness::harness::ControlPoint {
            after: 0,
            check: 1,
            at: StopCheck::BeforeStep,
        };
        let alt = runvil_types::ModelCatalog::new([runvil_types::ModelDescriptor::new(
            runvil_types::ModelId::new("test", "alt").unwrap(),
            "alt",
            None,
            None,
        )])
        .unwrap();
        writer
            .switch(point, &alt, &runvil_types::ModelSelection::default())
            .unwrap();
        writer
            .refusal(
                point,
                &runvil_harness::harness::Control::Fail(reason.clone()),
            )
            .unwrap();
        writer
            .end_archive("failed", &reason.located_message(), None, &[], None)
            .unwrap();
        RunId::from_raw(writer.id())
    };
    let host = Host::builder(Arc::new(move |_: &str| Ok(source.to_owned()))).build();
    let prompt = host.parse("stub.md").unwrap();

    // Canceling a child before `Control::Fail` is verified leaves it unpublished
    // so a grandchild fork cannot drop the parent's fatal refusal.
    let canceled_fork = journal
        .fork(zero_fail, crate::ForkPoint::PauseOrEnd, None)
        .unwrap();
    let canceled_run = Harness::new(
        host.clone(),
        prompt.clone(),
        canceled_fork.setup(Arc::new(OfflineBroker), Arc::new(StubTimer)),
    );
    canceled_run.control().cancel();
    assert_eq!(
        canceled_run.run().await.unwrap_err().code,
        runvil_types::ErrorCode::RecorderFailed
    );
    let canceled_child = canceled_fork.run_id().unwrap();
    assert!(
        journal
            .fork(canceled_child, crate::ForkPoint::PauseOrEnd, None)
            .unwrap_err()
            .to_string()
            .contains("incomplete fork")
    );

    let mut parent = zero_fail;
    for _ in 0..2 {
        let fork = journal
            .fork(parent, crate::ForkPoint::PauseOrEnd, None)
            .unwrap();
        let run = Harness::new(
            host.clone(),
            prompt.clone(),
            fork.setup(Arc::new(OfflineBroker), Arc::new(StubTimer)),
        );
        assert!(run.control().send("early".to_owned()));
        let report = run.run().await.unwrap();
        assert_eq!(report.result, Err(reason.clone()));
        assert_eq!(report.unread, ["early"]);
        assert!(journal.records(report.run_id).unwrap().is_empty());
        assert!(!fork.replaying());
        parent = report.run_id;
    }

    // Even if a child crashes after `publish_prefix_with` and before `end_archive`
    // (`RunStatus::Running`), `PauseOrEnd` still preserves `Control::Fail`.
    let crashed_fork = journal
        .fork(parent, crate::ForkPoint::PauseOrEnd, None)
        .unwrap();
    let mut crashed_setup = crashed_fork.setup(Arc::new(OfflineBroker), Arc::new(StubTimer));
    crashed_fork
        .shared
        .start_program(test_control(), &prompt, &mut crashed_setup)
        .unwrap();
    let crashed_rec = crashed_fork.test_recorder();
    let crashed_id = crashed_rec.begin_run(meta()).unwrap();
    crashed_fork
        .shared
        .prepare_program(
            crashed_id,
            journal.manifest(parent).unwrap().unwrap()["packs"].clone(),
        )
        .unwrap();
    for (pt, ctrl) in crashed_setup.controls.clone() {
        crashed_rec.record_control(crashed_id, pt, &ctrl).unwrap();
    }
    drop(crashed_rec);
    assert_eq!(
        journal.run_info(crashed_id).unwrap().status,
        crate::RunStatus::Running
    );
    let recovered = journal
        .fork(crashed_id, crate::ForkPoint::PauseOrEnd, None)
        .unwrap();
    let recovered_report = Harness::new(
        host,
        prompt,
        recovered.setup(Arc::new(OfflineBroker), Arc::new(StubTimer)),
    )
    .run()
    .await
    .unwrap();
    assert_eq!(recovered_report.result, Err(reason));
}
