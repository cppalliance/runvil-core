use std::env;
use std::fs;
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use runvil_context::OfflineBroker;
use runvil_harness::harness::{
    CancelWake, Control, Record, RecordKind, RunId, RunMeta, RunRecorder, StopAt, StopCheck, Timer,
};
use runvil_harness::{PromptFinder, RunSeed};
use runvil_journal::{Origin, Position, Prefix};
use runvil_types::{BoxFuture, Timestamp};
use serde_json::{Value, json};

use super::{ForkPoint, Journal, Launch, lineage, replay};
use crate::db::{Db, DbWriter, RunRow, Stored};
use crate::debug::SafePause;
use crate::error::JournalError;
use crate::inspect::RunStatus;

mod sources;

const ARCHIVED: &str = "---\nname: entry\ndescription: Archived\nrunvil: 0\nuses: [example/absent]\n---\n\n## Run\n\n```lua\nerror('inspection must not run me')\n```\r\n";

fn launch() -> Launch {
    Launch {
        prompt: "entry.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    }
}

fn setup() -> Value {
    json!({
        "version": 3, "entry": "entry.md", "sources": {"entry.md": ARCHIVED},
        "ready": true,"models":1, "agent": null,
        "config": {
            "journal_version": "test", "has_user": false,
            "resource_override": false, "max_tool_calls_in_flight": 4,
            "vfs": "memory",
            "limits": {
                "max_tool_iterations": 10, "tool_iterations_ceiling": 1000,
                "max_concurrency": 10, "max_idle_tasks": 20, "lua_memory_bytes": 1024
            }
        },
        "packs": {"plugins": [], "roster": [], "preludes": [], "tools": []}
    })
}

fn begin(db: &Db) -> DbWriter {
    db.begin_archive(
        &launch(),
        RunSeed::from_bytes([1; 32]),
        Timestamp::from_unix_millis(10),
        Origin::Root,
        &setup(),
    )
    .unwrap()
}

fn empty_row() -> RunRow {
    RunRow {
        id: 1,
        started_at: Timestamp::UNIX_EPOCH,
        paused_at_seq: None,
        seed: RunSeed::from_bytes([1; 32]),
    }
}

fn fork_origin(db: &Db, parent: i64, count: u64) -> Origin {
    Origin::Fork(Prefix {
        parent: parent.try_into().unwrap(),
        end: Position(count),
        revision: db.view(parent).unwrap().info().revision.clone(),
    })
}

fn effect(id: u32, payload: Value) -> Stored {
    Stored {
        record: Record {
            task_id: "0".to_owned(),
            task_seq: id,
            effect_id: Some(u64::from(id)),
            kind: RecordKind::Effect,
            payload,
        },
        answer: None,
    }
}

fn answer(id: u32, payload: Value) -> Stored {
    let mut stored = effect(id, payload);
    stored.record.kind = RecordKind::Answer;
    stored
}

fn timer(id: u32) -> Stored {
    let mut stored = effect(id, json!({"Timer":{"seconds":1.0}}));
    stored.answer = Some(json!({"Timer":{"secs":1,"nanos":0}}));
    stored
}

fn append(writer: &mut DbWriter, records: &[Stored]) {
    for (index, stored) in records.iter().enumerate() {
        writer
            .append(
                u64::try_from(index).unwrap(),
                &stored.record,
                stored.answer.as_ref(),
            )
            .unwrap();
    }
}

fn interrupted(db: &Db, records: &[Stored]) -> RunId {
    let mut writer = begin(db);
    append(&mut writer, records);
    RunId::from_raw(writer.id())
}

fn finished(db: &Db, records: &[Stored], status: &str, pause: Option<usize>) -> RunId {
    let mut writer = begin(db);
    append(&mut writer, records);
    writer
        .end_archive(status, "result", pause, &[], None)
        .unwrap();
    RunId::from_raw(writer.id())
}

fn canceled(db: &Db, records: &[Stored], cancel: Value) -> RunId {
    let mut saved = setup();
    saved.as_object_mut().unwrap().remove("sources");
    saved["cancel"] = cancel;
    let mut writer = begin(db);
    saved["models"] = json!(writer.id());
    append(&mut writer, records);
    writer.set_metadata(&saved).unwrap();
    writer
        .end_archive("canceled", "canceled", None, &[], None)
        .unwrap();
    RunId::from_raw(writer.id())
}

fn calls() -> Vec<Stored> {
    let mut receipt = answer(4, json!({"VfsReceipt":{"Ok":"Done"}}));
    receipt.answer = Some(json!({"Ok":"Unit"}));
    vec![
        effect(1, json!({"Chat":{}})),
        effect(2, json!({"ToolCall":{}})),
        effect(3, json!({"ToolCall":{}})),
        effect(
            4,
            json!({"Vfs":{"call":2, "op":{"Append":{"path":"x","contents":"!"}}}}),
        ),
        receipt,
        answer(2, json!({"ToolCall":{"Ok":{}}})),
        answer(3, json!("Dropped")),
    ]
}

#[test]
fn live_and_historical_cuts_wait_for_every_tool_but_not_for_inference() {
    let row = empty_row();
    let records = calls();
    let mut pause = SafePause::default();
    for (index, stored) in records.iter().enumerate() {
        let cut = index + 1;
        let allowed = cut == 1 || cut == records.len();
        assert_eq!(pause.observe(&stored.record), allowed);
        let result = replay::validate_cut(&row, &records, &[], cut);
        if allowed {
            result.unwrap();
        } else {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("nearest safe positions: 1 and 7"), "{error}");
            assert!(replay::validate_cut(&row, &records[..cut], &[], cut).is_err());
        }
    }
}

#[test]
fn a_missing_or_uncertain_child_cannot_be_repaired_by_a_parent_answer() {
    let row = empty_row();
    for case in 0..6 {
        let mut records = calls();
        match case {
            0 => records[3].record.payload["Vfs"]["call"] = json!(1),
            1 => records[4].answer = None,
            2 => records[4] = answer(4, json!("Dropped")),
            3 => records[4].record.task_seq = 7,
            4 => records.swap(4, 5),
            _ => {
                records.remove(4);
            }
        }
        let error = replay::validate_cut(&row, &records, &[], records.len()).unwrap_err();
        assert!(error.to_string().contains("nearest safe position: 1"));
    }
}

#[test]
fn a_stop_can_be_excluded_or_replayed_whole() {
    let row = empty_row();
    let records = [
        effect(1, json!({"Chat":{}})),
        effect(2, json!({"Chat":{}})),
        answer(1, json!("Dropped")),
        answer(2, json!("Dropped")),
    ];
    let stops = [StopAt {
        after: 2,
        check: 1,
        at: StopCheck::Waiting,
        reached: 2,
    }];
    replay::validate_cut(&row, &records, &stops, 2).unwrap();
    replay::validate_cut(&row, &records, &stops, records.len()).unwrap();
    assert!(replay::validate_cut(&row, &records, &[], 3).is_err());
    let error = replay::validate_cut(&row, &records, &stops, 3).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("nearest safe positions: 2 and 4")
    );
    // An interruption right after the stop can still fork before the
    // note. After one drop the group has started and must finish.
    replay::validate_cut(&row, &records[..2], &stops, 2).unwrap();
    assert!(replay::validate_cut(&row, &records[..3], &stops, 3).is_err());
}

#[test]
fn only_a_completed_end_requires_answers_to_every_timer() {
    let journal = Journal::from_db(Db::memory());
    let records = [
        timer(1),
        timer(2),
        answer(2, json!("Timer")),
        answer(1, json!("Timer")),
    ];
    let intact = finished(&journal.db, &records, "completed", None);
    let truncated = finished(&journal.db, &records[..3], "completed", None);
    for cut in 0..=records.len() {
        let fork = journal.fork(intact, ForkPoint::Record(cut), None).unwrap();
        assert_eq!(fork.replayed_prefix_len(), cut);
    }
    let pending = journal.fork(truncated, ForkPoint::Record(1), None).unwrap();
    assert_eq!(pending.replayed_prefix_len(), 1);
    for point in [ForkPoint::PauseOrEnd, ForkPoint::Record(3)] {
        let error = journal.fork(truncated, point, None).unwrap_err();
        assert!(
            matches!(error, JournalError::Corrupt(ref text) if text.contains("missing an answer"))
        );
    }
    assert_eq!(journal.runs().unwrap().len(), 2);
}

#[test]
fn pauses_cancellation_and_interrupted_rounds_allow_pending_retriable_work() {
    let journal = Journal::from_db(Db::memory());
    let paused = finished(
        &journal.db,
        &[timer(1), answer(1, json!("Dropped"))],
        "paused",
        Some(1),
    );
    let canceled = finished(&journal.db, &[timer(1)], "canceled", None);
    let pending = interrupted(&journal.db, &[effect(1, json!({"Chat":{}}))]);
    for id in [paused, canceled, pending] {
        let fork = journal.fork(id, ForkPoint::PauseOrEnd, None).unwrap();
        assert_eq!(fork.replayed_prefix_len(), 1);
        assert!(fork.replaying());
    }
    assert_eq!(journal.unfinished().unwrap(), Some((pending, launch())));
}

#[test]
fn a_retired_render_answer_is_rejected_only_when_the_cut_includes_it() {
    let (request, failed, retired) = crate::history_codec::tests::render_failure_records();
    let journal = Journal::from_db(Db::memory());
    let run = interrupted(&journal.db, &[request.clone(), retired]);
    let before = journal.fork(run, ForkPoint::Record(1), None).unwrap();
    assert_eq!(before.replayed_prefix_len(), 1);
    assert!(matches!(
        journal.prepare_fork(run, ForkPoint::Record(2)),
        Err(JournalError::Corrupt(reason)) if reason.contains("answer differs from its issued effect")
    ));
    assert_eq!(journal.runs().unwrap().len(), 1);

    let journal = Journal::from_db(Db::memory());
    let control = interrupted(&journal.db, &[request, failed]);
    let after = journal.fork(control, ForkPoint::Record(2), None).unwrap();
    assert_eq!(after.replayed_prefix_len(), 2);
}

#[test]
fn malformed_pairings_fail_before_creating_a_session() {
    let tick = || answer(1, json!("Timer"));
    let mut wrong_task = tick();
    wrong_task.record.task_id = "0.1".to_owned();
    let mut wrong_seq = tick();
    wrong_seq.record.task_seq = 2;
    let mut missing_id = tick();
    missing_id.record.effect_id = None;
    let mut duplicate = timer(2);
    duplicate.record.task_seq = 1;
    for rows in [
        vec![tick(), timer(1)],
        vec![timer(1), tick(), tick()],
        vec![timer(1), tick(), timer(1)],
        vec![timer(1), duplicate],
        vec![timer(1), wrong_task],
        vec![timer(1), wrong_seq],
        vec![timer(1), missing_id],
        vec![timer(1), answer(2, json!("Dropped"))],
        vec![timer(1), answer(1, json!({"Render":[]}))],
        vec![
            effect(1, json!({"Chat":{}})),
            answer(1, json!({"Chat":{"Ok":{}}})),
        ],
    ] {
        let journal = Journal::from_db(Db::memory());
        let run = interrupted(&journal.db, &rows);
        assert!(
            matches!(
                journal.fork(run, ForkPoint::PauseOrEnd, None),
                Err(JournalError::Corrupt(_))
            ),
            "{rows:?}"
        );
        assert_eq!(journal.runs().unwrap().len(), 1);
    }
}

#[test]
fn replay_rejects_obsolete_catalogs_and_model_choices() {
    let mut saved = setup();
    let id = json!({"server": "test", "name": "one"});
    for (models, selected, roles) in [
        (
            json!({"catalog": [], "roles": {}}),
            id.clone(),
            json!({"strong": id}),
        ),
        (
            json!({"catalog": [null]}),
            json!(["test", "one"]),
            Value::Null,
        ),
        (Value::Null, Value::Null, json!(false)),
    ] {
        saved["models"] = models;
        saved["config"]["selected_model"] = selected;
        saved["config"]["role_models"] = roles;
        assert!(replay::validate_setup(1, Some(&saved), true).is_err());
    }
}

#[test]
fn a_nonempty_prefix_requires_complete_configuration_and_packs() {
    let mut saved = setup();
    replay::validate_setup(1, Some(&saved), true).unwrap();
    assert!(replay::validate_setup(1, None, true).is_err());
    for old_version in [1, 2] {
        let mut legacy = saved.clone();
        legacy["version"] = json!(old_version);
        assert!(replay::validate_setup(1, Some(&legacy), true).is_err());
    }
    for key in ["config", "agent", "packs", "models"] {
        let mut broken = saved.clone();
        broken.as_object_mut().unwrap().remove(key);
        assert!(replay::validate_setup(1, Some(&broken), true).is_err());
    }
    for key in ["plugins", "roster", "preludes", "tools"] {
        let mut broken = saved.clone();
        broken["packs"][key] = json!([null]);
        assert!(replay::validate_setup(1, Some(&broken), true).is_err());
    }
    let mut corrupted = saved.clone();
    corrupted["config"]["limits"]["lua_memory_bytes"] = json!(0);
    assert!(replay::validate_setup(1, Some(&corrupted), true).is_err());
    for mode in [Value::Null, json!("unknown"), json!("external")] {
        let mut invalid = saved.clone();
        invalid["config"]["vfs"] = mode;
        invalid["config"]["vfs_from"] = json!(3);
        assert!(replay::validate_setup(1, Some(&invalid), true).is_err());
    }
    saved["ready"] = json!(false);
    assert!(replay::validate_setup(1, Some(&saved), true).is_err());
    replay::validate_setup(1, Some(&saved), false).unwrap();
}

#[test]
fn an_interrupted_comparison_cannot_become_a_fresh_run() {
    let journal = Journal::from_db(Db::memory());
    let parent = interrupted(&journal.db, &[timer(1), timer(2)]);
    let child = {
        let manifest = lineage::for_fork(Some(setup()), ForkPoint::PauseOrEnd, 2);
        let writer = journal
            .db
            .begin_archive(
                &launch(),
                RunSeed::from_bytes([1; 32]),
                Timestamp::UNIX_EPOCH,
                fork_origin(&journal.db, parent.get(), 2),
                &manifest,
            )
            .unwrap();
        RunId::from_raw(writer.id())
    };
    assert_ne!(child, parent);
    assert!(journal.records(child).unwrap().is_empty());
    assert!(journal.fork(child, ForkPoint::PauseOrEnd, None).is_err());
    assert!(journal.fork(child, ForkPoint::Record(0), None).is_err());
    assert!(matches!(
        journal.abandon_if_only(parent, "ambiguous"),
        Err(JournalError::Ambiguous(ids)) if ids == [parent.get(), child.get()]
    ));
    journal.abandon(child, "interrupted").unwrap();
    assert!(journal.fork(child, ForkPoint::PauseOrEnd, None).is_err());
    assert_eq!(journal.unfinished().unwrap(), Some((parent, launch())));
    assert_eq!(journal.records(parent).unwrap().len(), 2);
    journal.abandon_if_only(parent, "interrupted").unwrap();
    assert_eq!(journal.unfinished().unwrap(), None);
}

#[test]
fn terminal_cancellation_and_stop_use_different_fork_boundaries() {
    let journal = Journal::from_db(Db::memory());
    let stop = StopAt {
        after: 0,
        check: 1,
        at: StopCheck::BeforeStep,
        reached: 0,
    };
    let mut saved = setup();
    saved["cancel"] = json!({
        "after":stop.after,"checks_done":stop.check,"at":stop.at.as_str()
    });
    let run = {
        let mut writer = begin(&journal.db);
        writer.stop(stop).unwrap();
        saved.as_object_mut().unwrap().remove("sources");
        writer.set_metadata(&saved).unwrap();
        RunId::from_raw(writer.id())
    };
    let end = journal.prepare_fork(run, ForkPoint::PauseOrEnd).unwrap();
    assert!(end.selection.controls.is_empty());
    assert_eq!(end.selection.manifest.unwrap()["cancel"], saved["cancel"]);
    let fresh = journal.prepare_fork(run, ForkPoint::Record(0)).unwrap();
    assert!(fresh.selection.controls.is_empty());
    assert!(fresh.selection.manifest.unwrap().get("cancel").is_none());
    assert_eq!(journal.db.stops(run.get()).unwrap(), [stop]);
}

#[test]
fn cancel_wake_is_selected_by_the_cancellation_not_the_send_release() {
    let journal = Journal::from_db(Db::memory());
    let records = [timer(1), answer(1, json!("Timer"))];
    for texts in [json!(["pending"]), Value::Null] {
        let cancel = json!({
            "after":2, "checks_done":0, "at":"before_step",
            "wake":{"kind":"send", "released_after":1, "check":1, "texts":texts}
        });
        let run = canceled(&journal.db, &records, cancel);
        for cut in [1, 2] {
            let fork = journal.fork(run, ForkPoint::Record(cut), None).unwrap();
            assert!(fork.replaying());
            let options = fork.setup(Arc::new(OfflineBroker), Arc::new(NoTimer));
            assert!(options.controls.is_empty());
        }
        let end = journal.fork(run, ForkPoint::PauseOrEnd, None);
        if texts.is_null() {
            assert!(matches!(end, Err(JournalError::Corrupt(_))));
        } else {
            let fork = end.unwrap();
            let options = fork.setup(Arc::new(OfflineBroker), Arc::new(NoTimer));
            let [
                (
                    _,
                    Control::CancelWithWake(CancelWake::Send {
                        released_after,
                        check,
                        texts,
                    }),
                ),
            ] = options.controls.as_slice()
            else {
                panic!("expected a canceled send at the exact end")
            };
            assert_eq!((*released_after, *check), (1, 1));
            assert_eq!(texts, &["pending"]);
        }
    }
}

#[test]
fn cancel_wake_after_a_stop_requires_the_root_render_and_matching_checkpoint() {
    let journal = Journal::from_db(Db::memory());
    let stop = StopAt {
        after: 2,
        check: 1,
        at: StopCheck::BeforeStep,
        reached: 0,
    };
    for (task, checks, preceding) in [
        ("0", 1, None),
        ("0", 1, Some(StopAt { after: 1, ..stop })),
        (
            "0",
            1,
            Some(StopAt {
                at: StopCheck::Waiting,
                ..stop
            }),
        ),
        ("0", 1, Some(StopAt { check: 2, ..stop })),
        ("0", 2, Some(StopAt { check: 2, ..stop })),
        ("1", 1, Some(stop)),
    ] {
        let mut rows = [
            effect(1, json!({"Render":{}})),
            answer(1, json!({"Render":[]})),
        ];
        let mut writer = begin(&journal.db);
        for (i, row) in rows.iter_mut().enumerate() {
            row.record.task_id = task.into();
            writer.append(i as u64, &row.record, None).unwrap();
            if let Some(note) = preceding.filter(|note| note.after == i as u64 + 1) {
                writer.stop(note).unwrap();
            }
        }
        // Keep the boundary stop inside the selected prefix.
        writer.append(2, &timer(2).record, None).unwrap();
        let mut saved = setup();
        saved.as_object_mut().unwrap().remove("sources");
        saved["models"] = json!(writer.id());
        saved["cancel"] = json!({
            "after":2, "checks_done":checks, "at":"before_step",
            "wake":{"kind":"send","released_after":1,"check":1,"texts":["pending"]}
        });
        writer.set_metadata(&saved).unwrap();
        writer
            .end_archive("canceled", "canceled", None, &[], None)
            .unwrap();
        let run = RunId::from_raw(writer.id());
        drop(writer);
        let result = journal.fork(run, ForkPoint::PauseOrEnd, None);
        assert!(
            matches!(&result, Err(JournalError::Corrupt(reason)) if reason.contains("invalid cancellation wake")),
            "{task} {checks} {preceding:?}: {result:?}"
        );
    }
}

#[test]
fn cancel_file_wake_must_name_the_first_selected_turn() {
    let journal = Journal::from_db(Db::memory());
    let records = [
        timer(1),
        effect(2, json!({"ToolCall":{}})),
        answer(1, json!("Timer")),
        effect(
            3,
            json!({"Vfs":{"call":2,"op":{"Read":{"path":"/note","start":null,"end":null}}}}),
        ),
        answer(3, json!("Dropped")),
        answer(2, json!("Dropped")),
    ];
    let cancel = json!({
        "after":3, "checks_done":1, "at":"before_step",
        "wake":{"kind":"file", "parent":2, "child":3}
    });
    let run = canceled(&journal.db, &records, cancel.clone());
    let fork = journal.fork(run, ForkPoint::PauseOrEnd, None).unwrap();
    let options = fork.setup(Arc::new(OfflineBroker), Arc::new(NoTimer));
    assert!(matches!(
        &options.controls[..],
        [(
            _,
            Control::CancelWithWake(CancelWake::File {
                parent: 2,
                child: 3
            })
        )]
    ));
    for (field, value) in [
        ("/after", 2), // the timer answer would be skipped
        ("/checks_done", 0),
        ("/wake/parent", 1),
        ("/wake/child", 4),
    ] {
        let mut bad = cancel.clone();
        *bad.pointer_mut(field).unwrap() = json!(value);
        let run = canceled(&journal.db, &records, bad);
        assert!(
            matches!(
                journal.fork(run, ForkPoint::PauseOrEnd, None),
                Err(JournalError::Corrupt(reason)) if reason.contains("invalid cancellation wake")
            ),
            "accepted {field}"
        );
    }
}

#[test]
fn a_fork_inherits_ordered_stops_strictly_before_its_cut() {
    let journal = Journal::from_db(Db::memory());
    let first = StopAt {
        after: 0,
        check: 1,
        at: StopCheck::BeforeStep,
        reached: 0,
    };
    let second = StopAt { check: 2, ..first };
    let terminal = StopAt { after: 1, ..first };
    let run = {
        let mut writer = begin(&journal.db);
        writer.stop(first).unwrap();
        writer.stop(second).unwrap();
        append(&mut writer, &[timer(1)]);
        writer.stop(terminal).unwrap();
        RunId::from_raw(writer.id())
    };
    let restart = journal.fork(run, ForkPoint::Record(0), None).unwrap();
    let options = restart.setup(Arc::new(OfflineBroker), Arc::new(NoTimer));
    assert!(options.controls.is_empty());
    for point in [ForkPoint::Record(1), ForkPoint::PauseOrEnd] {
        let fork = journal.fork(run, point, None).unwrap();
        assert_eq!(fork.replayed_prefix_len(), 1);
        let options = fork.setup(Arc::new(OfflineBroker), Arc::new(NoTimer));
        assert_eq!(options.controls.len(), 2);
        for ((point, control), stop) in options.controls.iter().zip([first, second]) {
            assert_eq!(
                (point.after, point.check, point.at),
                (stop.after, stop.check, stop.at)
            );
            assert!(
                matches!(control,runvil_harness::harness::Control::Stop(n) if *n==stop.reached)
            );
        }
    }
    assert_eq!(
        journal.db.stops(run.get()).unwrap(),
        [first, second, terminal]
    );
}

#[test]
fn replaying_a_stop_and_its_following_record_requires_prepared_packs() {
    let mut broken = setup();
    broken["packs"]["roster"] = Value::Null;
    let mut unready = setup();
    unready["ready"] = json!(false);
    for mut saved in [broken, unready] {
        let journal = Journal::from_db(Db::memory());
        let run = {
            let mut writer = begin(&journal.db);
            saved.as_object_mut().unwrap().remove("sources");
            writer.set_metadata(&saved).unwrap();
            writer
                .stop(StopAt {
                    after: 0,
                    check: 1,
                    at: StopCheck::BeforeStep,
                    reached: 0,
                })
                .unwrap();
            append(&mut writer, &[timer(1)]);
            RunId::from_raw(writer.id())
        };
        assert!(matches!(
            journal.fork(run, ForkPoint::PauseOrEnd, None),
            Err(JournalError::Corrupt(_))
        ));
        let restart = journal.fork(run, ForkPoint::Record(0), None).unwrap();
        assert!(!restart.replay_ready().unwrap());
    }
}

#[test]
fn a_fork_can_change_or_clear_the_display_label_at_any_cut() {
    let journal = Journal::from_db(Db::memory());
    let mut parent = launch();
    parent.model = Some("original".to_owned());
    let run = {
        let mut writer = journal
            .db
            .begin_archive(
                &parent,
                RunSeed::from_bytes([1; 32]),
                Timestamp::UNIX_EPOCH,
                Origin::Root,
                &setup(),
            )
            .unwrap();
        append(&mut writer, &[timer(1)]);
        RunId::from_raw(writer.id())
    };
    for count in [0, 1] {
        let point = ForkPoint::Record(count);
        let inherited = journal.fork(run, point.clone(), None).unwrap();
        assert_eq!(inherited.launch(), &parent);
        for model in [Some("new".to_owned()), None] {
            let edited = Launch {
                prompt: "edited.md".to_owned(),
                args: r#"{"edited":true}"#.to_owned(),
                model,
            };
            let fork = journal
                .fork(run, point.clone(), Some(edited.clone()))
                .unwrap();
            assert_eq!(fork.launch(), &edited);
            assert_eq!(fork.replay_ready().unwrap(), count != 0);
            let options = fork.setup(Arc::new(OfflineBroker), Arc::new(NoTimer));
            assert_eq!(options.args, edited.args);
        }
    }
}

#[test]
fn fork_records_the_request_and_rechecks_even_a_same_size_change() {
    let journal = Journal::from_db(Db::memory());
    let mut writer = begin(&journal.db);
    let run = RunId::from_raw(writer.id());
    let point = ForkPoint::BeforeSection {
        section: "Review".into(),
        task_id: Some("0.1".into()),
        occurrence: 2,
    };
    let manifest = journal.manifest(run).unwrap();
    let select = || {
        journal
            .prepare_fork(run, ForkPoint::Record(0))
            .unwrap()
            .selection
            .prefix
    };
    let before_setup_change = select();
    let child = lineage::for_fork(manifest, point, 0);
    assert_eq!(child["actual_cutoff"], 0);
    assert_eq!(
        child["requested_cutoff"],
        json!({"kind":"before_section","section":"Review","task_id":"0.1","occurrence":2})
    );
    let mut changed = setup();
    changed["agent"] = json!({"updated": true});
    changed.as_object_mut().unwrap().remove("sources");
    writer.set_metadata(&changed).unwrap();
    let before_stop = select();
    assert_ne!(before_setup_change.revision, before_stop.revision);
    writer
        .stop(StopAt {
            after: 0,
            check: 1,
            at: StopCheck::BeforeStep,
            reached: 0,
        })
        .unwrap();
    drop(writer);
    for prefix in [before_setup_change, before_stop] {
        assert!(matches!(
            journal.db.begin_archive(
                &launch(),
                RunSeed::from_bytes([1; 32]),
                Timestamp::UNIX_EPOCH,
                Origin::Fork(prefix),
                &child,
            ),
            Err(JournalError::Changed(id)) if id == run.get()
        ));
    }
    assert_eq!(journal.runs().unwrap().len(), 1);
}

#[test]
fn a_historical_pause_inside_a_tool_or_its_cancellation_tail_is_unsafe() {
    let journal = Journal::from_db(Db::memory());
    let run = finished(&journal.db, &calls(), "paused", Some(5));
    for (point, reason) in [
        (
            ForkPoint::PauseOrEnd,
            "unanswered tool call or file operation",
        ),
        (ForkPoint::Record(7), "breakpoint cancellation tail"),
        (ForkPoint::Record(8), "cutoff beyond recorded history"),
    ] {
        let error = journal.fork(run, point, None).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert!(error.to_string().contains("nearest safe position: 1"));
    }
    assert_eq!(journal.records(run).unwrap().len(), 7);
    assert!(journal.checkpoint().unwrap());
}

#[test]
fn interrupted_step_respects_open_tools_and_zero_tail_crashes() {
    let journal = Journal::from_db(Db::memory());
    let mut saved = setup();
    saved.as_object_mut().unwrap().remove("sources");
    saved["interrupted_at"] = json!(5);
    let in_tool = {
        let mut writer = begin(&journal.db);
        append(&mut writer, &calls());
        writer.set_metadata(&saved).unwrap();
        writer
            .end_archive("canceled", "canceled", None, &[], None)
            .unwrap();
        RunId::from_raw(writer.id())
    };
    for (point, reason) in [
        (ForkPoint::PauseOrEnd, "interrupted step"),
        (ForkPoint::Record(6), "interrupted step"),
        (
            ForkPoint::Record(5),
            "unanswered tool call or file operation",
        ),
    ] {
        let error = journal.fork(in_tool, point, None).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert!(
            error.to_string().contains("nearest safe position: 1"),
            "{error}"
        );
    }
    assert_eq!(
        journal
            .fork(in_tool, ForkPoint::Record(1), None)
            .unwrap()
            .replayed_prefix_len(),
        1
    );

    // Crash right after persisting `interrupted_at` before appending step events.
    let journal = Journal::from_db(Db::memory());
    saved["interrupted_at"] = json!(1);
    let zero_tail = {
        let mut writer = begin(&journal.db);
        append(&mut writer, &calls()[..1]);
        writer.set_metadata(&saved).unwrap();
        RunId::from_raw(writer.id())
    };
    let error = journal
        .fork(zero_tail, ForkPoint::PauseOrEnd, None)
        .unwrap_err();
    assert!(error.to_string().contains("interrupted step"), "{error}");
    assert!(
        error.to_string().contains("nearest safe position: 1"),
        "{error}"
    );
    let prepared = journal
        .prepare_fork(zero_tail, ForkPoint::Record(1))
        .unwrap();
    assert!(
        prepared
            .selection
            .manifest
            .unwrap()
            .get("interrupted_at")
            .is_none()
    );
}

#[test]
fn an_inconsistent_pause_never_defaults_to_replaying_the_cancellation_tail() {
    let journal = Journal::from_db(Db::memory());
    for (status, marker) in [("paused", None), ("completed", Some(1))] {
        let run = finished(
            &journal.db,
            &[timer(1), answer(1, json!("Dropped"))],
            status,
            marker,
        );
        for point in [ForkPoint::PauseOrEnd, ForkPoint::Record(2)] {
            let error = journal.fork(run, point, None).unwrap_err();
            assert!(error.to_string().contains("invalid pause cutoff"));
        }
        let restart = journal.fork(run, ForkPoint::Record(0), None).unwrap();
        assert_eq!(restart.replayed_prefix_len(), 0);
        assert_eq!(journal.records(run).unwrap().len(), 2);
    }
}

#[test]
fn invalid_file_operations_fail_materialization_and_replay() {
    let journal = Journal::from_db(Db::memory());
    let run = interrupted(
        &journal.db,
        &[effect(1, json!({"Vfs":{"store":"0","op":{"Unknown":{}}}}))],
    );
    assert!(journal.materialize(run, Some(0)).is_ok());
    assert!(journal.materialize(run, None).is_err());
    assert!(journal.fork(run, ForkPoint::PauseOrEnd, None).is_err());
}

struct NoTimer;

impl Timer for NoTimer {
    fn sleep(&self, _: Duration) -> BoxFuture<'static, ()> {
        unreachable!()
    }
}

fn temp_dir() -> std::path::PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = env::temp_dir().join(format!(
        "runvil-harness-journal-standalone-{}-{}",
        process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn abandonment_checkpoints_and_the_standalone_reader_cannot_create_sidecars() {
    let dir = temp_dir();
    let standalone = dir.join("standalone");
    fs::create_dir_all(&standalone).unwrap();
    let path = dir.join("journal.db");
    let copy = standalone.join("archive.db");
    assert!(Journal::open_read_only(&copy).unwrap().is_none());
    assert!(!copy.exists());
    let writer = Journal::open(&path).unwrap();
    let run = interrupted(
        &writer.db,
        &[
            effect(
                1,
                json!({"Vfs":{"store":"0","op":{"Write":{"path":"CONIN$.txt","contents":"ok"}}}}),
            ),
            answer(1, json!({"Vfs":{"Ok":"Unit"}})),
        ],
    );
    writer.abandon(run, "interrupted").unwrap();
    fs::copy(&path, &copy).unwrap();
    assert!(writer.checkpoint().unwrap());
    drop(writer);
    let before = fs::read(&copy).unwrap();
    {
        let reader = Journal::open_read_only(&copy).unwrap().unwrap();
        assert_eq!(reader.run_info(run).unwrap().status, RunStatus::Failed);
        let saved = reader.manifest(run).unwrap().unwrap();
        assert_eq!(saved["sources"], setup()["sources"]);
        let (entry, sources) = reader.prompt_sources(run).unwrap().unwrap();
        assert_eq!(entry, "entry.md");
        assert_eq!(sources.find(&entry).unwrap(), ARCHIVED);
        let files = reader.outputs(run).unwrap().unwrap();
        assert_eq!(files.stores["0"]["CONIN$.txt"], b"ok");
        assert!(reader.abandon(run, "again").is_err());
        assert!(reader.checkpoint().is_err());
        assert!(reader.fork(run, ForkPoint::PauseOrEnd, None).is_err());
        assert!(reader.fork(run, ForkPoint::Record(0), None).is_err());
        let session = reader.start(launch());
        let meta = RunMeta {
            seed: RunSeed::from_bytes([0; 32]),
            started_at: Timestamp::from_unix_millis(50),
        };
        assert!(session.test_recorder().begin_run(meta).is_err());
        assert_eq!(reader.runs().unwrap().len(), 1);
        assert_eq!(fs::read_dir(&standalone).unwrap().count(), 1);
    }
    assert_eq!(fs::read(&copy).unwrap(), before);
    assert_eq!(fs::read_dir(&standalone).unwrap().count(), 1);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn unfinished_queries_skip_completed_summaries_and_preserve_lease_rechecks() {
    use runvil_journal::{ArchiveBatch, Batch, ForkJournal, MemoryJournal, SqliteJournal};

    let dir = temp_dir();
    let path = dir.join("unfinished.db");
    let sqlite = Arc::new(SqliteJournal::open_or_create(&path).unwrap());
    let memory = Arc::new(MemoryJournal::new());
    let backends: [(Arc<dyn ForkJournal>, bool); 2] = [(sqlite, true), (memory, false)];

    for (backend, durable) in backends {
        let journal = Journal::from_backend(backend.clone());
        let large_result = "x".repeat(8192);
        for index in 0..50 {
            if index == 24 {
                let mut poisoned = backend
                    .begin_archive(Origin::Root, "poisoned-completed-summary")
                    .unwrap();
                poisoned
                    .commit(&ArchiveBatch {
                        changes: Batch {
                            terminal: Some("done".into()),
                            ..Batch::default()
                        },
                        summary: Some("not-valid-json".into()),
                        ..ArchiveBatch::default()
                    })
                    .unwrap();
            } else {
                let mut writer = begin(&journal.db);
                append(&mut writer, &[timer(1)]);
                writer
                    .end_archive("completed", &large_result, None, &[], None)
                    .unwrap();
            }
        }

        assert!(matches!(journal.runs(), Err(JournalError::Payload { .. })));
        assert!(journal.unfinished_runs().unwrap().is_empty());
        assert_eq!(journal.unfinished().unwrap(), None);

        let first = Launch {
            prompt: "first.md".into(),
            args: r#"{"n":1}"#.into(),
            model: None,
        };
        let second = Launch {
            prompt: "second.md".into(),
            args: r#"{"n":2}"#.into(),
            model: Some("fast".into()),
        };
        let parent = {
            let mut writer = journal
                .db
                .begin_archive(
                    &first,
                    RunSeed::from_bytes([2; 32]),
                    Timestamp::from_unix_millis(10),
                    Origin::Root,
                    &setup(),
                )
                .unwrap();
            append(&mut writer, &[timer(1)]);
            RunId::from_raw(writer.id())
        };
        let child = {
            let manifest = lineage::for_fork(Some(setup()), ForkPoint::Record(1), 1);
            let mut writer = journal
                .db
                .begin_archive(
                    &second,
                    RunSeed::from_bytes([3; 32]),
                    Timestamp::from_unix_millis(20),
                    fork_origin(&journal.db, parent.get(), 1),
                    &manifest,
                )
                .unwrap();
            writer.publish_verified(vec![timer(1)], &[]).unwrap();
            RunId::from_raw(writer.id())
        };
        assert!(parent.get() < child.get());

        let expected = vec![(parent, first.clone()), (child, second.clone())];
        assert_eq!(journal.unfinished_runs().unwrap(), expected);
        if durable {
            let reader = Journal::open_read_only(&path).unwrap().unwrap();
            assert_eq!(reader.unfinished_runs().unwrap(), expected);
            assert!(matches!(
                reader.unfinished(),
                Err(JournalError::Ambiguous(ref ids)) if ids == &[parent.get(), child.get()]
            ));
        }
        assert!(matches!(
            journal.unfinished(),
            Err(JournalError::Ambiguous(ref ids)) if ids == &[parent.get(), child.get()]
        ));
        assert!(matches!(
            journal.abandon_if_only(parent, "ambiguous"),
            Err(JournalError::Ambiguous(ref ids)) if ids == &[parent.get(), child.get()]
        ));

        journal.abandon(child, "settled").unwrap();
        assert_eq!(journal.unfinished().unwrap(), Some((parent, first)));
        journal.abandon_if_only(parent, "settled").unwrap();
        assert!(matches!(
            journal.abandon_if_only(parent, "again"),
            Err(JournalError::Changed(id)) if id == parent.get()
        ));
        assert_eq!(journal.unfinished().unwrap(), None);
        assert!(journal.unfinished_runs().unwrap().is_empty());
    }

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn unfinished_queries_call_unfinished_runs_without_enumerating_all_runs() {
    use std::sync::atomic::AtomicUsize;

    use runvil_journal::{
        AbandonGuard, ArchiveBatch, ArchiveInfo, ArchiveReader, ArchiveView, ArchiveWriter,
        ForkJournal, Head, Journal as Backend, Result as BackendResult, RunId as StorageId,
        RunView, RunWriter, SqliteJournal,
    };

    struct NoFullRuns {
        inner: SqliteJournal,
        unfinished_calls: AtomicUsize,
    }

    impl Backend for NoFullRuns {
        fn start(&self, input: &str) -> BackendResult<Box<dyn RunWriter>> {
            self.inner.start(input)
        }

        fn snapshot(&self, run: StorageId) -> BackendResult<Box<dyn RunView + '_>> {
            self.inner.snapshot(run)
        }
    }

    impl ArchiveReader for NoFullRuns {
        fn runs(&self) -> BackendResult<Vec<ArchiveInfo>> {
            unreachable!("unfinished queries must not call ArchiveReader::runs")
        }

        fn unfinished_runs(&self) -> BackendResult<Vec<ArchiveInfo>> {
            self.unfinished_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.unfinished_runs()
        }

        fn archive(&self, run: StorageId) -> BackendResult<Box<dyn ArchiveView + '_>> {
            let view = self.inner.archive(run)?;
            let _: &Head = view.head();
            Ok(view)
        }
    }

    impl ForkJournal for NoFullRuns {
        fn begin_archive(
            &self,
            origin: Origin,
            input: &str,
        ) -> BackendResult<Box<dyn ArchiveWriter>> {
            self.inner.begin_archive(origin, input)
        }

        fn abandon(&self, run: StorageId, guard: AbandonGuard, outcome: &str) -> BackendResult<()> {
            self.inner.abandon(run, guard, outcome)
        }
    }

    let instrumented = Arc::new(NoFullRuns {
        inner: SqliteJournal::memory().unwrap(),
        unfinished_calls: AtomicUsize::new(0),
    });
    let journal = Journal::from_backend(instrumented.clone());
    let _completed = finished(&journal.db, &[timer(1)], "completed", None);
    assert_eq!(journal.unfinished().unwrap(), None);
    assert_eq!(instrumented.unfinished_calls.load(Ordering::Relaxed), 1);

    let parent = interrupted(&journal.db, &[timer(1)]);
    let child = {
        let manifest = lineage::for_fork(Some(setup()), ForkPoint::Record(1), 1);
        let mut writer = journal
            .db
            .begin_archive(
                &launch(),
                RunSeed::from_bytes([9; 32]),
                Timestamp::UNIX_EPOCH,
                fork_origin(&journal.db, parent.get(), 1),
                &manifest,
            )
            .unwrap();
        writer.publish_verified(vec![timer(1)], &[]).unwrap();
        let _ = ArchiveBatch::default();
        RunId::from_raw(writer.id())
    };

    assert_eq!(journal.unfinished_runs().unwrap().len(), 2);
    assert!(matches!(
        journal.abandon_if_only(parent, "ambiguous"),
        Err(JournalError::Ambiguous(ref ids)) if ids == &[parent.get(), child.get()]
    ));
    assert_eq!(instrumented.unfinished_calls.load(Ordering::Relaxed), 3);
    journal.abandon(child, "settled").unwrap();
    journal.abandon_if_only(parent, "settled").unwrap();
    assert_eq!(journal.unfinished().unwrap(), None);
    assert_eq!(instrumented.unfinished_calls.load(Ordering::Relaxed), 4);
}
