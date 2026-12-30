use runvil_harness::harness::RunRecorder;
use std::env;
use std::fs;
use std::path::Path;
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use runvil_context::OfflineBroker;
use runvil_harness::harness::{Record, RecordKind, RunId, RunMeta, StopAt, StopCheck, Timer};
use runvil_harness::{PromptFinder, RunSeed};
use runvil_types::{BoxFuture, Timestamp};
use serde_json::{Value, json};

use super::{ForkPoint, Journal, Launch, lineage, replay};
use crate::db::{Db, Stored};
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
        "version": 1, "entry": "entry.md", "sources": {"entry.md": ARCHIVED},
        "ready": true, "agent": null,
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

fn begin(db: &mut Db) -> i64 {
    db.begin_archive(
        &launch(),
        RunSeed::from_bytes([1; 32]),
        Timestamp::from_unix_millis(10),
        None,
        &setup(),
    )
    .unwrap()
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

fn append(db: &mut Db, run: i64, records: &[Stored]) {
    for (index, stored) in records.iter().enumerate() {
        db.append(
            run,
            u64::try_from(index).unwrap(),
            &stored.record,
            stored.answer.as_ref(),
        )
        .unwrap();
    }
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
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let id = begin(&mut db);
    let row = db.run(id).unwrap();
    let records = calls();
    let mut pause = SafePause::default();
    for (index, stored) in records.iter().enumerate() {
        let cut = index + 1;
        let allowed = cut == 1 || cut == records.len();
        assert_eq!(pause.observe(&stored.record), allowed);
        let result = replay::validate_cut(&row, &records, &[], Some(cut));
        if allowed {
            result.unwrap();
        } else {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("nearest safe positions: 1 and 7"), "{error}");
            assert!(replay::validate_cut(&row, &records[..cut], &[], None).is_err());
        }
    }
}

#[test]
fn a_missing_or_uncertain_child_cannot_be_repaired_by_a_parent_answer() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let id = begin(&mut db);
    let row = db.run(id).unwrap();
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
        let error = replay::validate_cut(&row, &records, &[], None).unwrap_err();
        assert!(error.to_string().contains("nearest safe position: 1"));
    }
}

#[test]
fn a_stop_can_be_excluded_or_replayed_whole() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let id = begin(&mut db);
    let row = db.run(id).unwrap();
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
    replay::validate_cut(&row, &records, &stops, Some(2)).unwrap();
    replay::validate_cut(&row, &records, &stops, None).unwrap();
    assert!(replay::validate_cut(&row, &records, &[], Some(3)).is_err());
    let error = replay::validate_cut(&row, &records, &stops, Some(3)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("nearest safe positions: 2 and 4")
    );
    for end in [2, 3] {
        assert!(replay::validate_cut(&row, &records[..end], &stops, None).is_err());
    }
}

#[tokio::test]
async fn only_a_completed_end_requires_answers_to_every_timer() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let records = [
        timer(1),
        timer(2),
        answer(2, json!("Timer")),
        answer(1, json!("Timer")),
    ];
    let (intact, truncated) = {
        let mut db = journal.writer.lock().await;
        let mut record = |rows: &[Stored]| {
            let id = begin(&mut db);
            append(&mut db, id, rows);
            db.end(id, "completed", "ok", None).unwrap();
            RunId::from_raw(id)
        };
        (record(&records), record(&records[..3]))
    };
    for cut in 0..=records.len() {
        let fork = journal
            .fork(intact, ForkPoint::Record(cut), None)
            .await
            .unwrap();
        assert_eq!(fork.replayed_prefix_len(), cut);
    }
    let pending = journal
        .fork(truncated, ForkPoint::Record(1), None)
        .await
        .unwrap();
    assert_eq!(pending.replayed_prefix_len(), 1);
    for point in [ForkPoint::PauseOrEnd, ForkPoint::Record(3)] {
        let error = journal.fork(truncated, point, None).await.unwrap_err();
        assert!(
            matches!(error, JournalError::Corrupt(ref text) if text.contains("missing an answer"))
        );
    }
    assert_eq!(journal.runs().await.unwrap().len(), 2);
}

#[tokio::test]
async fn pauses_cancellation_and_interrupted_rounds_allow_pending_retriable_work() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let (paused, canceled, interrupted) = {
        let mut db = journal.writer.lock().await;
        let paused = begin(&mut db);
        append(&mut db, paused, &[timer(1), answer(1, json!("Dropped"))]);
        db.end(paused, "paused", "pause", Some(1)).unwrap();
        let canceled = begin(&mut db);
        append(&mut db, canceled, &[timer(1)]);
        db.end(canceled, "canceled", "cancel", None).unwrap();
        let interrupted = begin(&mut db);
        append(&mut db, interrupted, &[effect(1, json!({"Chat":{}}))]);
        (paused, canceled, interrupted)
    };
    for id in [paused, canceled] {
        let fork = journal
            .fork(RunId::from_raw(id), ForkPoint::PauseOrEnd, None)
            .await
            .unwrap();
        assert_eq!(fork.replayed_prefix_len(), 1);
    }
    let resume = journal.resume(RunId::from_raw(interrupted)).await.unwrap();
    assert_eq!(resume.replayed_prefix_len(), 1);
}

#[tokio::test]
async fn malformed_pairings_fail_before_creating_a_session() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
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
        let run = {
            let mut db = journal.writer.lock().await;
            let id = begin(&mut db);
            append(&mut db, id, &rows);
            RunId::from_raw(id)
        };
        assert!(
            matches!(journal.resume(run).await, Err(JournalError::Corrupt(_))),
            "{rows:?}"
        );
        assert!(
            matches!(
                journal.fork(run, ForkPoint::PauseOrEnd, None).await,
                Err(JournalError::Corrupt(_))
            ),
            "{rows:?}"
        );
    }
}

#[test]
fn replay_ignores_obsolete_catalogs_and_model_choices() {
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
        replay::validate_setup(1, Some(&saved), true).unwrap();
    }
}

#[test]
fn a_nonempty_prefix_requires_complete_configuration_and_packs() {
    let mut saved = setup();
    replay::validate_setup(1, Some(&saved), true).unwrap();
    assert!(replay::validate_setup(1, None, true).is_err());
    for key in ["config", "agent", "packs"] {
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

#[tokio::test]
async fn an_interrupted_comparison_cannot_become_a_fresh_run() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let child = {
        let mut db = journal.writer.lock().await;
        let parent = begin(&mut db);
        let mut manifest = setup();
        manifest["actual_cutoff"] = json!(2);
        RunId::from_raw(
            db.begin_archive(
                &launch(),
                RunSeed::from_bytes([1; 32]),
                Timestamp::UNIX_EPOCH,
                Some(parent),
                &manifest,
            )
            .unwrap(),
        )
    };
    assert!(journal.records(child).await.unwrap().is_empty());
    assert!(journal.resume(child).await.is_err());
    assert!(
        journal
            .fork(child, ForkPoint::Record(0), None)
            .await
            .is_err()
    );
    journal.abandon(child, "interrupted").await.unwrap();
    assert!(
        journal
            .fork(child, ForkPoint::PauseOrEnd, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn terminal_cancellation_and_stop_use_different_fork_boundaries() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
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
        let mut db = journal.writer.lock().await;
        let id = begin(&mut db);
        db.stop(id, stop).unwrap();
        db.set_manifest(id, &saved).unwrap();
        RunId::from_raw(id)
    };
    let end = journal
        .prepare_fork(run, ForkPoint::PauseOrEnd)
        .await
        .unwrap();
    assert!(end.resumed.stops.is_empty());
    assert_eq!(end.resumed.manifest.unwrap()["cancel"], saved["cancel"]);
    let fresh = journal
        .prepare_fork(run, ForkPoint::Record(0))
        .await
        .unwrap();
    assert!(fresh.resumed.stops.is_empty());
    assert!(fresh.resumed.manifest.unwrap().get("cancel").is_none());
    let resume = journal.resume(run).await.unwrap();
    assert_eq!(
        resume
            .setup(Arc::new(OfflineBroker), Arc::new(NoTimer))
            .stops,
        [stop]
    );
}

#[tokio::test]
async fn a_stop_before_the_first_record_requires_prepared_packs_on_resume() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let mut broken = setup();
    broken["packs"]["roster"] = Value::Null;
    let run = {
        let mut db = journal.writer.lock().await;
        let id = begin(&mut db);
        db.set_manifest(id, &broken).unwrap();
        RunId::from_raw(id)
    };
    assert!(journal.resume(run).await.unwrap().replay_ready().is_err());

    let stop = StopAt {
        after: 0,
        check: 1,
        at: StopCheck::BeforeStep,
        reached: 0,
    };
    journal.writer.lock().await.stop(run.get(), stop).unwrap();
    assert!(matches!(
        journal.resume(run).await,
        Err(JournalError::Corrupt(_))
    ));

    let mut saved = setup();
    saved["ready"] = json!(false);
    journal
        .writer
        .lock()
        .await
        .set_manifest(run.get(), &saved)
        .unwrap();
    assert!(matches!(
        journal.resume(run).await,
        Err(JournalError::Corrupt(_))
    ));

    saved["ready"] = json!(true);
    journal
        .writer
        .lock()
        .await
        .set_manifest(run.get(), &saved)
        .unwrap();
    let resume = journal.resume(run).await.unwrap();
    assert_eq!(resume.replayed_prefix_len(), 0);
    assert!(resume.replay_ready().unwrap());
    let options = resume.setup(Arc::new(OfflineBroker), Arc::new(NoTimer));
    assert_eq!(options.stops, [stop]);
    let restart = journal.fork(run, ForkPoint::Record(0), None).await.unwrap();
    assert!(!restart.replay_ready().unwrap());
}

#[tokio::test]
async fn a_fork_can_change_or_clear_the_display_label_at_any_cut() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let mut parent = launch();
    parent.model = Some("original".to_owned());
    let run = {
        let mut db = journal.writer.lock().await;
        let id = db
            .begin_archive(
                &parent,
                RunSeed::from_bytes([1; 32]),
                Timestamp::UNIX_EPOCH,
                None,
                &setup(),
            )
            .unwrap();
        append(&mut db, id, &[timer(1)]);
        RunId::from_raw(id)
    };
    for count in [0, 1] {
        let point = ForkPoint::Record(count);
        let inherited = journal.fork(run, point.clone(), None).await.unwrap();
        assert_eq!(inherited.launch(), &parent);
        for model in [Some("new".to_owned()), None] {
            let edited = Launch {
                prompt: "edited.md".to_owned(),
                args: r#"{"edited":true}"#.to_owned(),
                model,
            };
            let fork = journal
                .fork(run, point.clone(), Some(edited.clone()))
                .await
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
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let id = begin(&mut db);
    let point = ForkPoint::BeforeSection {
        section: "Review".into(),
        task_id: Some("0.1".into()),
        occurrence: 2,
    };
    let manifest = db.manifest(id).unwrap();
    let snapshot = db.select_replay(id, None).unwrap().snapshot;
    let child = lineage::for_fork(manifest, &point, 0);
    assert_eq!(child["actual_cutoff"], 0);
    assert_eq!(
        child["requested_cutoff"],
        json!({"kind":"before_section","section":"Review","task_id":"0.1","occurrence":2})
    );
    snapshot.validate(&db, false).unwrap();
    let mut changed = setup();
    changed["agent"] = json!({"updated": true});
    db.set_manifest(id, &changed).unwrap();
    assert!(matches!(
        snapshot.validate(&db, false),
        Err(JournalError::Changed(_))
    ));
}

#[tokio::test]
async fn a_historical_pause_inside_a_tool_or_its_cancellation_tail_is_unsafe() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let run = {
        let mut db = journal.writer.lock().await;
        let id = begin(&mut db);
        append(&mut db, id, &calls());
        db.end(id, "paused", "old pause", Some(5)).unwrap();
        RunId::from_raw(id)
    };
    for (point, reason) in [
        (
            ForkPoint::PauseOrEnd,
            "unanswered tool call or file operation",
        ),
        (ForkPoint::Record(7), "breakpoint cancellation tail"),
        (ForkPoint::Record(8), "cutoff beyond recorded history"),
    ] {
        let error = journal.fork(run, point, None).await.unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert!(error.to_string().contains("nearest safe position: 1"));
    }
    assert_eq!(journal.records(run).await.unwrap().len(), 7);
    assert!(journal.checkpoint().await.unwrap());
}

#[tokio::test]
async fn an_inconsistent_pause_never_defaults_to_replaying_the_cancellation_tail() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    for (status, marker) in [("paused", None), ("completed", Some(1))] {
        let run = {
            let mut db = journal.writer.lock().await;
            let id = begin(&mut db);
            append(&mut db, id, &[timer(1), answer(1, json!("Dropped"))]);
            db.end(id, status, "old pause", marker).unwrap();
            RunId::from_raw(id)
        };
        for point in [ForkPoint::PauseOrEnd, ForkPoint::Record(2)] {
            let error = journal.fork(run, point, None).await.unwrap_err();
            assert!(error.to_string().contains("invalid pause cutoff"));
        }
        let restart = journal.fork(run, ForkPoint::Record(0), None).await.unwrap();
        assert_eq!(restart.replayed_prefix_len(), 0);
        assert_eq!(journal.records(run).await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn invalid_file_operations_fail_materialization_and_resume() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    let run = {
        let mut db = journal.writer.lock().await;
        let id = begin(&mut db);
        append(
            &mut db,
            id,
            &[effect(1, json!({"Vfs":{"store":"0","op":{"Unknown":{}}}}))],
        );
        RunId::from_raw(id)
    };
    assert!(journal.materialize(run, Some(0)).await.is_ok());
    assert!(journal.materialize(run, None).await.is_err());
    assert!(journal.resume(run).await.is_err());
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

#[tokio::test]
async fn abandonment_checkpoints_and_the_standalone_reader_cannot_create_sidecars() {
    let dir = temp_dir();
    let standalone = dir.join("standalone");
    fs::create_dir_all(&standalone).unwrap();
    let path = dir.join("journal.db");
    let copy = standalone.join("archive.db");
    assert!(Journal::open_read_only(&copy).await.unwrap().is_none());
    assert!(!copy.exists());
    let writer = Journal::open(&path).await.unwrap();
    let run = {
        let mut db = writer.writer.lock().await;
        let id = begin(&mut db);
        append(
            &mut db,
            id,
            &[
                effect(
                    1,
                    json!({"Vfs":{"store":"0","op":{"Write":{"path":"CONIN$.txt","contents":"ok"}}}}),
                ),
                answer(1, json!({"Vfs":{"Ok":"Unit"}})),
            ],
        );
        RunId::from_raw(id)
    };
    writer.abandon(run, "interrupted").await.unwrap();
    fs::copy(&path, &copy).unwrap();
    assert!(writer.checkpoint().await.unwrap());
    drop(writer);
    let before = fs::read(&copy).unwrap();
    {
        let reader = Journal::open_read_only(&copy).await.unwrap().unwrap();
        assert_eq!(
            reader.run_info(run).await.unwrap().status,
            RunStatus::Failed
        );
        let saved = reader.manifest(run).await.unwrap().unwrap();
        assert_eq!(saved["sources"], setup()["sources"]);
        let (entry, sources) = reader.prompt_sources(run).await.unwrap().unwrap();
        assert_eq!(entry, "entry.md");
        assert_eq!(sources.find(&entry).unwrap(), ARCHIVED);
        let files = reader.outputs(run).await.unwrap().unwrap();
        assert_eq!(files.stores["0"]["CONIN$.txt"], b"ok");
        assert!(reader.abandon(run, "again").await.is_err());
        assert!(reader.checkpoint().await.is_err());
        assert!(reader.resume(run).await.is_err());
        assert!(reader.fork(run, ForkPoint::Record(0), None).await.is_err());
        let session = reader.start(launch());
        let meta = RunMeta {
            seed: RunSeed::from_bytes([0; 32]),
            started_at: Timestamp::from_unix_millis(50),
        };
        assert!(session.test_recorder().begin_run(meta).await.is_err());
        assert_eq!(reader.runs().await.unwrap().len(), 1);
        assert_eq!(fs::read_dir(&standalone).unwrap().count(), 1);
    }
    assert_eq!(fs::read(&copy).unwrap(), before);
    assert_eq!(fs::read_dir(&standalone).unwrap().count(), 1);
    fs::remove_dir_all(dir).unwrap();
}
