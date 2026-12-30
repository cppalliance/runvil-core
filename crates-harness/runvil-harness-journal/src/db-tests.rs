//! SQLite archive, recovery, timing and connection tests.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use runvil_context::InferenceResponse;
use runvil_harness::harness::{Record, RecordKind, StopAt, StopCheck};
use runvil_types::Timestamp;
use rusqlite::{Connection, MAIN_DB, backup::NO_PROGRESS};
use serde_json::{Value, json};

use super::{Db, JournalError, Launch, RunSeed};
use crate::inspect::{MaterializedFiles, RunStatus};

#[path = "db/fork_tests.rs"]
mod forks;

#[test]
fn inspection_times_a_fork_separately_from_its_replay_clock() {
    let mut db = Db::open(std::path::Path::new(":memory:")).unwrap();
    let launch = super::Launch {
        prompt: "clock.md".to_owned(),
        args: "{}".to_owned(),
        model: None,
    };
    let seed = super::RunSeed::from_bytes([0; 32]);
    let logical = Timestamp::from_unix_millis(1_000);
    let parent = db.begin(&launch, seed, logical, None).unwrap();
    let before = super::now_ms();
    let child = db.begin(&launch, seed, logical, Some(parent)).unwrap();
    let after = super::now_ms();
    let wall = db.run_info(child).unwrap().started_at;
    assert!((before..=after).contains(&wall.unix_millis()), "{wall:?}");
    assert_eq!(db.list_runs().unwrap().last().unwrap().started_at, wall);
    assert_eq!(db.run(child).unwrap().started_at, logical);
    assert_eq!(db.latest().unwrap().unwrap().started_at, logical);
}

struct TempDir(PathBuf);

#[test]
fn only_creation_initializes_an_empty_unmarked_schema() {
    let dir = TempDir::new("format");
    let path = dir.db_path();
    Connection::open(&path)
        .unwrap()
        .execute_batch("VACUUM")
        .unwrap();
    let before = fs::read(&path).unwrap();
    assert!(!before.is_empty());
    assert!(Db::open_read_only(&path).unwrap().is_none());
    assert!(Db::open_existing(&path).unwrap().is_none());
    assert_eq!(fs::read(&path).unwrap(), before);
    drop(Db::open(&path).unwrap());
    let reader = Db::open_read_only(&path).unwrap().unwrap();
    let conn = reader.lock_conn();
    let app: i32 = conn
        .query_row("PRAGMA application_id", [], |r| r.get(0))
        .unwrap();
    let version: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!((app, version), (0x5256_484A, 2));
}

#[test]
fn marked_or_nonempty_databases_are_never_initialized() {
    for sql in [
        "PRAGMA application_id = 0x5256484A",
        "PRAGMA user_version = 2",
        "PRAGMA application_id = 0x5256484A; PRAGMA user_version = 2",
        "CREATE VIEW other AS SELECT 1",
    ] {
        let dir = TempDir::new("marked");
        let path = dir.db_path();
        Connection::open(&path).unwrap().execute_batch(sql).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(Db::open_read_only(&path).is_err(), "{sql}");
        assert!(Db::open_existing(&path).is_err(), "{sql}");
        assert!(Db::open(&path).is_err(), "{sql}");
        assert_eq!(fs::read(&path).unwrap(), before, "{sql}");
    }
}

#[test]
fn secondary_writer_rechecks_the_file_format() {
    let dir = TempDir::new("secondary");
    let db = Db::open(&dir.db_path()).unwrap();
    for sql in [
        "PRAGMA application_id = 0",
        "PRAGMA application_id = 0x5256484A; PRAGMA user_version = 0",
        "PRAGMA user_version = 1",
        "PRAGMA user_version = 3",
        "PRAGMA user_version = 2; ALTER TABLE runs DROP COLUMN wall_started_at",
    ] {
        db.lock_conn().execute_batch(sql).unwrap();
        assert!(
            matches!(db.connect(), Err(JournalError::Corrupt(_))),
            "{sql}"
        );
    }
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = env::temp_dir().join(format!(
            "runvil-harness-journal-db-{label}-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).expect("temp dir creates");
        Self(dir)
    }

    fn db_path(&self) -> PathBuf {
        self.0.join("journal.db")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn connection_pragmas(db: &Db) -> (i64, String, i64) {
    let conn = db.lock_conn();
    let synchronous: i64 = conn
        .query_row("PRAGMA synchronous", [], |row| row.get(0))
        .expect("PRAGMA synchronous returns a row");
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("PRAGMA journal_mode returns a row");
    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("PRAGMA foreign_keys returns a row");
    (synchronous, journal_mode, foreign_keys)
}

#[test]
fn file_connections_use_wal_mode_and_full_synchronous() {
    let dir = TempDir::new("pragmas");
    let path = dir.db_path();

    {
        let reader = Db::open(&path).expect("file-backed db opens");
        let writer = reader.connect().expect("writer connection opens");

        assert_eq!(connection_pragmas(&reader), (2, String::from("wal"), 1));
        assert_eq!(connection_pragmas(&writer), (2, String::from("wal"), 1));
    }

    {
        let reader = Db::open_existing(&path)
            .expect("existing file-backed db opens")
            .expect("journal schema exists");
        let writer = reader
            .connect()
            .expect("writer connection opens on existing db");

        assert_eq!(connection_pragmas(&reader), (2, String::from("wal"), 1));
        assert_eq!(connection_pragmas(&writer), (2, String::from("wal"), 1));
    }
}

fn manifest() -> Value {
    json!({
        "version": 1, "entry": "entry.md", "ready": false,
        "sources": {
            "entry.md": "\u{feff}---\r\nname: main\n---\r\nbody \t \n",
            "lib/child.md": "ÃŸ\r\n\n",
            "unused.md": ""
        },
        "catalog": [{"server": "provider", "id": "model", "unknown": null}],
        "extra": {"limits": [0, u64::MAX], "custom": false}
    })
}

fn start(db: &mut Db, archive: &Value, parent: Option<i64>) -> Result<i64, JournalError> {
    db.begin_archive(
        &Launch {
            prompt: "display-only.md".to_owned(),
            args: r#"{"arg":42}"#.to_owned(),
            model: Some("model".to_owned()),
        },
        RunSeed::from_bytes([7; 32]),
        Timestamp::from_unix_millis(123),
        parent,
        archive,
    )
}

fn chat_record(reply: InferenceResponse) -> (Record, Value) {
    use runvil_harness::effect::EffectAnswer;

    let model = Box::new(runvil_types::ModelDescriptor::new(
        runvil_types::ModelId::new("test", "test").unwrap(),
        "test",
        None,
        None,
    ));
    let result = EffectAnswer::Chat(Ok((Box::new(reply), model)));
    let mut detail = crate::history_codec::answer(&result, None)
        .unwrap()
        .unwrap();
    detail["attribution"] = json!({"provider":"test","reported_model":"deployment"});
    let record = Record {
        task_id: "0".to_owned(),
        task_seq: 1,
        kind: RecordKind::Answer,
        effect_id: Some(1),
        payload: result.record(),
    };
    (record, detail)
}

#[test]
fn reopening_derives_chat_summaries_from_one_ordered_answer() {
    use runvil_types::{InferenceMetrics, TokenUsage, ToolCall};

    let text = InferenceResponse::text("test", "$500, then another $500").unwrap();
    let calls = InferenceResponse::tool_calls(
        "test",
        vec![
            ToolCall::from_parts("second", "read", json!({"path":"a"})).unwrap(),
            ToolCall::from_parts("first", "read", json!({"path":"b"})).unwrap(),
        ],
    )
    .unwrap();
    let signed = serde_json::from_str::<InferenceResponse>(include_str!(
        "../../../crates/runvil-types/tests/fixtures/signed-turn.json"
    ))
    .unwrap()
    .with_metrics(InferenceMetrics::new().with_usage(Some(TokenUsage::new(7, 3, 10))))
    .with_metadata_diagnostics(vec!["notice".into()]);
    for (reply, unique) in [
        (text, "$500, then another $500"),
        (calls, "second"),
        (signed, "sig-A"),
    ] {
        let dir = TempDir::new("chat");
        let path = dir.db_path();
        let mut db = Db::open(&path).unwrap();
        let run = start(&mut db, &manifest(), None).unwrap();
        let (record, detail) = chat_record(reply);
        db.append(run, 0, &record, Some(&detail)).unwrap();
        drop(db);

        let db = Db::open_read_only(&path).unwrap().unwrap();
        let (payload, answer): (String, String) = db
            .lock_conn()
            .query_row("SELECT payload, answer FROM records", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(payload, r#"{"Chat":{"Ok":null}}"#);
        assert_eq!(answer.matches(unique).count(), 1);
        let restored = db.records(run).unwrap().remove(0);
        assert_eq!(restored.record.payload, record.payload);
        assert_eq!(restored.answer, Some(detail));
        assert_eq!(
            crate::history_codec::restore(&restored).unwrap().record(),
            record.payload
        );
    }
}

#[test]
fn a_valid_changed_reply_and_label_determine_the_read_summary() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let run = start(&mut db, &manifest(), None).unwrap();
    let (record, detail) = chat_record(InferenceResponse::text("test", "$500").unwrap());
    db.append(run, 0, &record, Some(&detail)).unwrap();
    db.lock_conn()
        .execute(
            "UPDATE records SET answer = json_replace(answer,
             '$.Ok.output[0].blocks[0].text', '$501', '$.Ok.model', 'renamed')",
            [],
        )
        .unwrap();
    let (expected, detail) = chat_record(InferenceResponse::text("renamed", "$501").unwrap());
    let restored = db.records(run).unwrap().remove(0);
    assert_eq!(restored.record.payload, expected.payload);
    assert_eq!(restored.answer, Some(detail));
}

#[test]
fn chat_success_requires_the_exact_marker_and_a_typed_success() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let run = start(&mut db, &manifest(), None).unwrap();
    let (record, detail) = chat_record(InferenceResponse::text("test", "ok").unwrap());
    db.append(run, 0, &record, Some(&detail)).unwrap();
    let marker = json!({"Chat":{"Ok":null}});
    let mut malformed = detail.clone();
    malformed["Ok"]["output"] = json!([]);
    let failure = crate::answer::of_chat(&Err(runvil_types::Error::new(
        runvil_types::ErrorCode::Unavailable,
        "busy",
        "busy",
    )))
    .unwrap();
    for (payload, answer) in [
        (&record.payload, Some(&detail)),
        (&json!({"Chat":{"Ok":null,"Err":null}}), Some(&detail)),
        (&marker, None),
        (&marker, Some(&malformed)),
        (&marker, Some(&json!({"Ok":"Unit"}))),
        (&marker, Some(&failure)),
    ] {
        db.lock_conn()
            .execute(
                "UPDATE records SET payload = ?1, answer = ?2",
                [Some(payload.to_string()), answer.map(Value::to_string)],
            )
            .unwrap();
        assert!(matches!(db.records(run), Err(JournalError::Corrupt(_))));
    }
}

fn file_pair(db: &mut Db, run: i64, store: Option<&str>, op: &Value) {
    let seq = u64::try_from(db.count(run).unwrap().0).unwrap();
    let mut record = Record {
        task_id: "0".to_owned(),
        task_seq: u32::try_from(seq).unwrap(),
        kind: RecordKind::Effect,
        effect_id: Some(seq + 1),
        payload: if let Some(chain) = store {
            json!({"Vfs":{"store":chain, "op":op}})
        } else {
            json!({"Vfs":{"call":91, "op":op}})
        },
    };
    db.append(run, seq, &record, Some(&json!({"request":seq})))
        .unwrap();
    record.kind = RecordKind::Answer;
    record.payload = if store.is_some() {
        json!({"Vfs":{"Ok":"Unit"}})
    } else {
        json!({"VfsReceipt":{"Ok":"Done"}})
    };
    let detail = if store.is_some() {
        json!({"answer":seq})
    } else {
        json!({"Ok":"Unit"})
    };
    db.append(run, seq + 1, &record, Some(&detail)).unwrap();
}

fn write(db: &mut Db, run: i64, chain: &str, path: &str, contents: &str) {
    file_pair(
        db,
        run,
        Some(chain),
        &json!({"Write":{ "path":path, "contents":contents }}),
    );
}

#[test]
fn launch_and_indexed_graph_commit_together_and_setup_preserves_sources() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let mut initial = manifest();
    for (field, bad) in [
        ("version", json!(2)),
        ("ready", json!("true")),
        ("entry", json!("missing.md")),
        ("sources", json!({"entry.md":1})),
    ] {
        let mut invalid = initial.clone();
        invalid[field] = bad;
        assert!(matches!(
            start(&mut db, &invalid, None),
            Err(JournalError::Corrupt(_))
        ));
    }
    db.lock_conn()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_link BEFORE INSERT ON run_sources WHEN NEW.name = 'unused.md'
         BEGIN SELECT RAISE(ABORT, 'simulated failed source insert'); END;",
        )
        .unwrap();
    assert!(start(&mut db, &initial, None).is_err());
    assert!(db.list_runs().unwrap().is_empty());
    db.lock_conn()
        .execute_batch("DROP TRIGGER fail_link")
        .unwrap();
    let run = start(&mut db, &initial, None).unwrap();
    assert_eq!(db.manifest(run).unwrap().unwrap(), initial);
    assert!(db.outputs(run).unwrap().is_none());
    let metadata: String = db
        .lock_conn()
        .query_row(
            "SELECT metadata FROM run_manifests WHERE run_id = ?1",
            [run],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        serde_json::from_str::<Value>(&metadata)
            .unwrap()
            .get("sources")
            .is_none()
    );
    initial["ready"] = json!(true);
    initial["packs"] = json!({"plugins": [], "roster": [], "preludes": [], "tools": []});
    db.set_manifest(run, &initial).unwrap();
    assert_eq!(db.manifest(run).unwrap().unwrap(), initial);
    let mut replacement = initial.clone();
    replacement["sources"]["entry.md"] = json!("replacement");
    assert!(matches!(
        db.set_manifest(run, &replacement),
        Err(JournalError::Changed(_))
    ));
    let child = start(&mut db, &replacement, Some(run)).unwrap();
    assert_eq!(db.manifest(child).unwrap().unwrap(), replacement);
    assert_eq!(db.manifest(run).unwrap().unwrap(), initial);
    assert!(db.checkpoint().unwrap());
}

#[test]
fn read_only_handles_missing_empty_invalid_and_current_files_without_writes() {
    let dir = TempDir::new("readonly");
    let path = dir.0.join("journal #1 %20.db");
    assert!(Db::open_read_only(&path).unwrap().is_none());
    assert!(!path.exists());
    assert!(Db::open_read_only(Path::new(":memory:")).unwrap().is_none());
    fs::write(&path, []).unwrap();
    assert!(Db::open_read_only(&path).unwrap().is_none());
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    let bad = dir.0.join("invalid.db");
    fs::write(&bad, b"invalid sqlite").unwrap();
    assert!(Db::open_read_only(&bad).is_err());
    {
        let mut db = Db::open(&path).unwrap();
        let run = start(&mut db, &manifest(), None).unwrap();
        write(&mut db, run, "0", "note", "saved");
        db.end(run, "completed", "ok", None).unwrap();
    }
    let before = fs::read(&path).unwrap();
    let files = fs::read_dir(&dir.0).unwrap().count();
    {
        let mut db = Db::open_read_only(&path).unwrap().unwrap();
        assert!(db.lock_conn().is_readonly(MAIN_DB).unwrap());
        assert!(
            db.connect()
                .unwrap()
                .lock_conn()
                .is_readonly(MAIN_DB)
                .unwrap()
        );
        assert_eq!(db.list_runs().unwrap()[0].record_count, 2);
        assert_eq!(db.records(1).unwrap().len(), 2);
        assert_eq!(db.manifest(1).unwrap().unwrap()["entry"], "entry.md");
        assert_eq!(
            db.outputs(1).unwrap().unwrap().stores["0"]["note"],
            b"saved"
        );
        assert!(matches!(db.manifest(99), Err(JournalError::UnknownRun(99))));
        assert!(matches!(db.outputs(99), Err(JournalError::UnknownRun(99))));
        assert!(
            db.lock_conn()
                .execute_batch("CREATE TABLE bad (id INTEGER)")
                .is_err()
        );
    }
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), files);
}

#[test]
fn finalized_pause_keeps_only_clean_outputs_but_retains_the_cancellation_tail() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let run = start(&mut db, &manifest(), None).unwrap();
    write(&mut db, run, "0", "out/empty", "");
    write(&mut db, run, "0.0", "same", "child one");
    write(&mut db, run, "0.1", "same", "child two");
    write(&mut db, run, "0", "gone", "deleted");
    file_pair(&mut db, run, Some("0"), &json!({"Delete":{"path":"gone"}}));
    file_pair(
        &mut db,
        run,
        Some("0.1"),
        &json!({"Append":{"path":"same","contents_hex":"ff00"}}),
    );
    write(&mut db, run, "0", "tail", "canceled");
    db.stop(
        run,
        StopAt {
            after: 13,
            check: 1,
            at: StopCheck::Waiting,
            reached: 0,
        },
    )
    .unwrap();
    db.end_archive(
        run,
        "paused",
        "breakpoint",
        Some(12),
        &["unread".to_owned()],
        None,
    )
    .unwrap();
    let info = db.run_info(run).unwrap();
    assert_eq!(info.status, RunStatus::Paused);
    assert_eq!(info.record_count, 14);
    assert_eq!(info.paused_at_seq, Some(12));
    let outputs = db.outputs(run).unwrap().unwrap();
    assert!(outputs.stores["0"]["out/empty"].is_empty());
    assert_eq!(outputs.stores["0.0"]["same"], b"child one");
    assert_eq!(outputs.stores["0.1"]["same"], b"child two\xff\0");
    assert_eq!(outputs.stores["0"].len(), 1);
    let records: Vec<_> = db
        .records(run)
        .unwrap()
        .into_iter()
        .map(|stored| stored.record)
        .collect();
    assert_eq!(
        outputs,
        MaterializedFiles::from_records(&records, Some(12)).unwrap()
    );
    assert_eq!(
        MaterializedFiles::from_records(&records, Some(8))
            .unwrap()
            .stores["0"]["gone"],
        b"deleted"
    );
    assert_eq!(
        db.manifest(run).unwrap().unwrap()["unread"],
        json!(["unread"])
    );
    assert!(matches!(
        db.end(run, "failed", "late", None),
        Err(JournalError::RunEnded(_))
    ));
    assert!(matches!(
        db.set_manifest(run, &manifest()),
        Err(JournalError::RunEnded(_))
    ));
    let mut late_writer = db.connect().unwrap();
    assert!(matches!(
        late_writer.append(run, 14, &records[0], None),
        Err(JournalError::RunEnded(_))
    ));
    let stop = StopAt {
        after: 14,
        check: 1,
        at: StopCheck::AfterStep,
        reached: 0,
    };
    assert!(matches!(
        late_writer.stop(run, stop),
        Err(JournalError::RunEnded(_))
    ));
    assert_eq!(db.count(run).unwrap(), (14, 1));
    assert_eq!(db.outputs(run).unwrap().unwrap(), outputs);
    db.lock_conn()
        .execute("DELETE FROM stops WHERE run_id = ?1", [run])
        .unwrap();
    // The missing stop at 13 is outside the clean pause at 12.
    let selected = db.replay_history(run).unwrap();
    assert_eq!(selected.records.len(), 12);
    assert!(selected.stops.is_empty());
}

#[test]
fn full_selection_checks_terminal_stops_before_the_fork_excludes_them() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let run = start(&mut db, &manifest(), None).unwrap();
    write(&mut db, run, "0", "saved", "bytes");
    for check in 1..=2 {
        db.stop(
            run,
            StopAt {
                after: 2,
                check,
                at: StopCheck::Waiting,
                reached: 0,
            },
        )
        .unwrap();
    }
    db.end(run, "completed", "ok", None).unwrap();
    assert_eq!(db.replay_history(run).unwrap().stops.len(), 2);
    db.lock_conn()
        .execute("DELETE FROM stops WHERE run_id=?1 AND ordinal=2", [run])
        .unwrap();
    assert!(
        matches!(db.replay_history(run), Err(JournalError::Corrupt(message))
        if message.contains("expected 2 stops, found 1"))
    );
}

#[tokio::test]
async fn a_balanced_prefix_cannot_hide_a_completed_external_append_from_fork() {
    use runvil_harness::effect::EffectAnswer;
    use runvil_harness::harness::RunId;
    use runvil_types::ToolOutput;

    use crate::{ForkPoint, Journal, history_codec};

    let dir = TempDir::new("truncated_parent");
    let path = dir.db_path();
    let mut db = Db::open(&path).unwrap();
    let mut setup = manifest();
    setup["sources"] = json!({
        "entry.md": "---\nname: entry\ndescription: Append\nrunvil: 0\n---\n\n## Run\n\n```lua\nstore.write('private', 'saved')\nreturn 'ok'\n```\n"
    });
    setup["ready"] = json!(true);
    setup["agent"] = Value::Null;
    setup["config"] = json!({
        "journal_version": "test", "has_user": false,
        "resource_override": false, "max_tool_calls_in_flight": 4,
        "vfs": "memory",
        "limits": {"max_tool_iterations": 10, "tool_iterations_ceiling": 1000,
            "max_concurrency": 10, "max_idle_tasks": 20, "lua_memory_bytes": 1024}
    });
    setup["packs"] = json!({"plugins": [], "roster": [], "preludes": [], "tools": []});
    let run = start(&mut db, &setup, None).unwrap();
    write(&mut db, run, "0", "private", "saved");
    let mut call = Record {
        task_id: "0".to_owned(),
        task_seq: 2,
        kind: RecordKind::Effect,
        effect_id: Some(91),
        payload: json!({"ToolCall":{"tool":"append","args":{}}}),
    };
    db.append(run, 2, &call, None).unwrap();
    file_pair(
        &mut db,
        run,
        None,
        &json!({"Append":{"path":"external.log","contents":"!"}}),
    );
    let result = EffectAnswer::ToolCall(Ok(ToolOutput::trusted("appended")));
    call.kind = RecordKind::Answer;
    call.payload = result.record();
    db.append(
        run,
        5,
        &call,
        history_codec::answer(&result, None).unwrap().as_ref(),
    )
    .unwrap();
    db.end(run, "completed", "ok", None).unwrap();

    let parent = RunId::from_raw(run);
    let journal = Journal::open_existing(&path).await.unwrap().unwrap();
    let intact = journal
        .fork(parent, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    assert_eq!(intact.replayed_prefix_len(), 6);
    drop(intact);
    let archive = db.manifest(run).unwrap().unwrap();
    assert!(archive.get("record_count").is_none());
    assert!(archive.get("stop_count").is_none());

    // A full replay must not treat a truncated parent as a shorter run.
    // An explicit restart intentionally excludes every saved answer.
    for keep in [2_usize, 0] {
        db.lock_conn()
            .execute(
                "DELETE FROM records WHERE run_id = ?1 AND seq >= ?2",
                [run, i64::try_from(keep).unwrap()],
            )
            .unwrap();
        assert_eq!(db.count(run).unwrap().0, keep);
        let error = journal
            .fork(parent, ForkPoint::PauseOrEnd, None)
            .await
            .unwrap_err();
        assert!(
            matches!(error, JournalError::Corrupt(ref message)
            if message.contains(&format!("expected 6 records, found {keep}"))),
            "{error:?}"
        );
        let restart = journal
            .fork(parent, ForkPoint::Record(0), None)
            .await
            .unwrap();
        assert_eq!(restart.replayed_prefix_len(), 0);
        assert_eq!(journal.runs().await.unwrap().len(), 1);
    }
    assert!(db.checkpoint().unwrap());
    let copy = dir.0.join("standalone.db");
    fs::copy(&path, &copy).unwrap();
    let reader = Db::open_read_only(&copy).unwrap().unwrap();
    assert!(matches!(
        reader.replay_history(run),
        Err(JournalError::Corrupt(_))
    ));
    assert_eq!(
        reader.outputs(run).unwrap().unwrap().stores["0"]["private"],
        b"saved"
    );
}

#[test]
fn tool_evidence_never_invents_a_baseline_or_leaks_into_stores() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let run = start(&mut db, &manifest(), None).unwrap();
    write(&mut db, run, "0", "base", "private");
    for op in [
        json!({"Append":{"path":"/base","contents":"suffix"}}),
        json!({"StrReplace":{"path":"alien","old":"x","new":"y"}}),
        json!({"Write":{"path":"known","contents":"a"}}),
        json!({"Append":{"path":"/known","contents_hex":"fe00"}}),
        json!({"Copy":{"from":"known","to":"changed"}}),
        json!({"Copy":{"from":"outside","to":"changed"}}),
        json!({"Delete":{"path":"removed"}}),
        json!({"Append":{"path":"removed","contents":"new"}}),
        json!({"Append":{"path":"overwritten","contents":"unknown"}}),
        json!({"Write":{"path":"./overwritten","contents":"exact"}}),
    ] {
        file_pair(&mut db, run, None, &op);
    }
    db.end(run, "canceled", "cancel", None).unwrap();
    let files = db.outputs(run).unwrap().unwrap();
    assert_eq!(files.stores["0"]["base"], b"private");
    assert_eq!(files.vfs.len(), 3);
    assert_eq!(files.vfs["known"], b"a\xfe\0");
    assert_eq!(files.vfs["removed"], b"new");
    assert_eq!(files.vfs["overwritten"], b"exact");
    assert_eq!(
        db.manifest(run).unwrap().unwrap()["vfs_unavailable"],
        json!(["alien", "base", "changed"])
    );
}

#[test]
fn unknown_tool_files_and_changed_workdir_contents_do_not_block_finalization() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let run = start(&mut db, &manifest(), None).unwrap();
    write(&mut db, run, "0", "saved", "private");
    for op in [
        json!({"Delete":{"path":"preexisting"}}),
        json!({"Remove":{"path":"preexisting-dir","recursive":true}}),
        json!({"Write":{"path":"target","contents":"stale"}}),
        json!({"Rename":{"from":"preexisting-source","to":"target"}}),
        json!({"StrReplace":{"path":"preexisting-text","old":"x","new":"y"}}),
        json!({"Write":{"path":"changed","contents":"local evidence"}}),
        json!({"StrReplace":{"path":"changed","old":"external edit","new":"updated"}}),
        json!({"Write":{"path":"dir/note","contents":"one two"}}),
        json!({"StrReplace":{"path":"dir/note","old":"two","new":"three"}}),
        json!({"Append":{"path":"dir/log","contents":"unknown prefix"}}),
        json!({"Rename":{"from":"dir","to":"moved"}}),
        json!({"Write":{"path":"other","contents":"original file"}}),
        json!({"Write":{"path":"other/note","contents":"now a directory"}}),
        json!({"Remove":{"path":"other","recursive":true}}),
    ] {
        file_pair(&mut db, run, None, &op);
    }
    db.end(run, "completed", "returned", None).unwrap();
    assert_eq!(db.run_info(run).unwrap().status, RunStatus::Completed);
    let files = db.outputs(run).unwrap().unwrap();
    assert_eq!(files.stores["0"]["saved"], b"private");
    assert_eq!(files.vfs.len(), 1);
    assert_eq!(files.vfs["moved/note"], b"one three");
    assert_eq!(
        db.manifest(run).unwrap().unwrap()["vfs_unavailable"],
        json!(["changed", "moved/log", "preexisting-text", "target"])
    );
}

#[test]
fn invalid_success_or_cutoff_rolls_back_status_and_snapshot() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    for op in [
        json!({"Write":{"path":"out","contents_hex":"ff0"}}),
        json!({"StrReplace":{"path":"absent","old":"x","new":"y"}}),
        json!({"Append":{"path":"../escape","contents":"bad"}}),
        json!({"Write":{"path":"x".repeat(1025),"contents":"bad"}}),
    ] {
        let run = start(&mut db, &manifest(), None).unwrap();
        file_pair(&mut db, run, Some("0"), &op);
        assert!(matches!(
            db.end(run, "completed", "bad", None),
            Err(JournalError::Corrupt(_))
        ));
        assert_eq!(db.run_info(run).unwrap().status, RunStatus::Running);
        assert_eq!(db.manifest(run).unwrap().unwrap(), manifest());
        assert!(db.outputs(run).unwrap().is_none());
    }
    let run = start(&mut db, &manifest(), None).unwrap();
    assert!(matches!(
        db.end(run, "paused", "", Some(1)),
        Err(JournalError::Corrupt(_))
    ));
    assert!(db.run_info(run).unwrap().ended_at.is_none());
    db.end(run, "paused", "before step", Some(0)).unwrap();
    assert_eq!(db.outputs(run).unwrap(), Some(MaterializedFiles::default()));
}

#[test]
fn disk_full_during_output_insert_leaves_run_retriable() {
    let dir = TempDir::new("disk_full");
    let mut db = Db::open(&dir.db_path()).unwrap();
    let run = start(&mut db, &manifest(), None).unwrap();
    write(&mut db, run, "0", "large", &"a".repeat(128 * 1024));
    {
        let conn = db.lock_conn();
        let pages: i64 = conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        conn.execute_batch(&format!("PRAGMA max_page_count = {pages}"))
            .unwrap();
    }
    let error = db.end(run, "completed", "result", None).unwrap_err();
    assert!(
        matches!(error, JournalError::Database { ref source }
        if source.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull)),
        "{error:?}"
    );
    assert_eq!(db.run_info(run).unwrap().status, RunStatus::Running);
    assert!(db.outputs(run).unwrap().is_none());
    db.lock_conn()
        .execute_batch("PRAGMA max_page_count = 100000")
        .unwrap();
    db.end(run, "completed", "result", None).unwrap();
    assert_eq!(
        db.outputs(run).unwrap().unwrap().stores["0"]["large"].len(),
        128 * 1024
    );
}

#[test]
fn corrupt_or_missing_archive_data_is_distinct_from_a_legacy_row() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    let run = start(&mut db, &manifest(), None).unwrap();
    write(&mut db, run, "0", "file", "saved");
    db.end(run, "completed", "result", None).unwrap();
    db.lock_conn()
        .execute_batch("DELETE FROM run_sources WHERE name = 'unused.md'")
        .unwrap();
    assert!(matches!(db.manifest(run), Err(JournalError::Corrupt(_))));
    db.lock_conn()
        .execute_batch("DELETE FROM run_outputs")
        .unwrap();
    assert!(matches!(db.outputs(run), Err(JournalError::Corrupt(_))));
    let second = start(&mut db, &manifest(), None).unwrap();
    db.end(second, "completed", "result", None).unwrap();
    db.lock_conn()
        .execute("DELETE FROM run_snapshots WHERE run_id = ?1", [second])
        .unwrap();
    assert!(matches!(db.manifest(second), Err(JournalError::Corrupt(_))));
    assert!(matches!(db.outputs(second), Err(JournalError::Corrupt(_))));
    db.lock_conn()
        .execute(
            "UPDATE run_manifests SET metadata = 'not-json' WHERE run_id = ?1",
            [second],
        )
        .unwrap();
    assert!(matches!(
        db.manifest(second),
        Err(JournalError::Payload { .. })
    ));
    db.lock_conn()
        .execute_batch("DROP TABLE run_outputs")
        .unwrap();
    assert!(matches!(db.manifest(run), Err(JournalError::Corrupt(_))));
    assert_eq!(db.records(run).unwrap().len(), 2);
}

#[test]
fn interrupted_fork_retains_its_own_graph_but_exposes_no_unmatched_rows() {
    let dir = TempDir::new("interrupted_fork");
    let path = dir.db_path();
    let mut copy = manifest();
    copy["actual_cutoff"] = json!(2);
    copy["sources"]["entry.md"] = json!("fork");
    copy["requested_cutoff"] = json!({"kind":"record","count":2});
    let child = {
        let mut db = Db::open(&path).unwrap();
        let run = start(&mut db, &manifest(), None).unwrap();
        write(&mut db, run, "0", "from_parent", "saved");
        db.end(run, "completed", "parent", None).unwrap();
        start(&mut db, &copy, Some(run)).unwrap()
    };
    let mut db = Db::open_existing(&path).unwrap().unwrap();
    assert_eq!(db.manifest(child).unwrap().unwrap(), copy);
    assert_eq!(db.count(child).unwrap(), (0, 0));
    assert!(db.records(child).unwrap().is_empty());
    assert!(db.outputs(child).unwrap().is_none());
    db.end(child, "failed", "interrupted", None).unwrap();
    assert_eq!(db.manifest(child).unwrap().unwrap()["actual_cutoff"], 2);
    assert!(db.publish_fork(child, 2).is_err());
    assert!(db.outputs(child).unwrap().unwrap().stores.is_empty());
    assert_eq!(
        db.outputs(1).unwrap().unwrap().stores["0"]["from_parent"],
        b"saved"
    );
}

fn verify_copy(path: &Path, child: i64, stop: StopAt) {
    let mut db = Db::open_read_only(path).unwrap().unwrap();
    let integrity: String = db
        .lock_conn()
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let info = db.run_info(child).unwrap();
    assert_eq!(info.parent_run_id.unwrap().get(), 1);
    assert_eq!(info.replayed_records, 2);
    assert_eq!(info.status, RunStatus::Failed);
    assert_eq!(info.result.as_deref(), Some("failure"));
    assert_eq!(db.run(child).unwrap().started_at.unix_millis(), 123);
    let archive = db.manifest(child).unwrap().unwrap();
    assert_eq!(archive["sources"], manifest()["sources"]);
    assert_eq!(archive["catalog"], manifest()["catalog"]);
    assert_eq!(archive["failure"], json!({"tag":"failed","data":[1,2,3]}));
    assert_eq!(archive["unread"], json!(["one", "two"]));
    let stored = db.records(child).unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].answer, Some(json!({"request":0})));
    assert_eq!(stored[1].answer, Some(json!({"answer":0})));
    assert_eq!(db.stops(child).unwrap(), vec![stop]);
    assert_eq!(
        db.outputs(child).unwrap().unwrap().stores["0"]["saved"],
        b"bytes"
    );
    assert!(db.lock_conn().is_readonly(MAIN_DB).unwrap());
}

#[test]
fn publication_between_report_queries_cannot_bill_inherited_work_as_live() {
    let dir = TempDir::new("publish_snapshot");
    let path = dir.db_path();
    let mut db = Db::open(&path).unwrap();
    let parent = start(&mut db, &manifest(), None).unwrap();
    write(&mut db, parent, "0", "file", "saved");
    let mut fork = manifest();
    fork["actual_cutoff"] = json!(2);
    let child = start(&mut db, &fork, Some(parent)).unwrap();
    let reader = db.connect().unwrap();
    {
        let mut conn = reader.lock_conn();
        let tx = conn.transaction().unwrap();
        let info = super::run_info(&tx, child).unwrap();
        assert_eq!(info.replayed_records, 0);
        assert!(db.publish_fork(child, 1).is_err());
        db.publish_fork(child, 2).unwrap();
        assert!(db.publish_fork(child, 2).is_err());
        let before = Db::report_in(&tx, info, None, true, true).unwrap();
        assert!(before.records.is_empty());
        assert_eq!(before.manifest.unwrap()["actual_cutoff"], 2);
        assert!(before.outputs.is_none());
    }
    write(&mut db, parent, "0", "later", "parent only");
    drop(reader);
    drop(db);
    let mut db = Db::open_existing(&path).unwrap().unwrap();
    let after = db.read_report(child, None, true, true).unwrap();
    assert_eq!(after.info.replayed_records, 2);
    assert_eq!(after.records.len(), 2);
    assert_eq!(after.materialize().unwrap().stores["0"].len(), 1);
    assert_eq!(db.records(parent).unwrap().len(), 4);
    assert_eq!(db.count(child).unwrap(), (0, 0));
}

#[test]
fn finalization_requires_the_published_range_even_with_an_empty_suffix() {
    let mut db = Db::open(Path::new(":memory:")).unwrap();
    assert_eq!(db.first_event(42, "0", "sample").unwrap(), None);
    let root = start(&mut db, &manifest(), None).unwrap();
    write(&mut db, root, "0", "file", "saved");
    let mut fork = manifest();
    fork["actual_cutoff"] = json!(2);
    let child = start(&mut db, &fork, Some(root)).unwrap();
    db.publish_fork(child, 2).unwrap();
    db.lock_conn()
        .execute("DELETE FROM records WHERE run_id = ?1", [root])
        .unwrap();
    assert!(matches!(
        db.end(child, "completed", "", None),
        Err(JournalError::Corrupt(_))
    ));
    assert_eq!(db.run_info(child).unwrap().status, RunStatus::Running);
}

#[test]
fn history_visits_each_ancestor_and_selected_row_once() {
    use super::history::{VISITS, Visits};
    for (depth, rows, bytes, stops) in [
        (16, 32, 128, 4),
        (32, 32, 128, 4),
        (16, 64, 128, 4),
        (16, 32, 256, 4),
        (16, 32, 128, 8),
    ] {
        let mut db = Db::open(Path::new(":memory:")).unwrap();
        let root = start(&mut db, &manifest(), None).unwrap();
        let event = Record {
            task_id: "0".into(),
            task_seq: 0,
            kind: RecordKind::Event,
            effect_id: None,
            payload: json!({"kind":"sample","data":"x".repeat(bytes)}),
        };
        for seq in 0..rows {
            db.append(root, u64::try_from(seq).unwrap(), &event, None)
                .unwrap();
        }
        for pos in 0..stops {
            db.stop(
                root,
                StopAt {
                    after: u64::try_from(pos).unwrap(),
                    check: 1,
                    at: StopCheck::Waiting,
                    reached: 0,
                },
            )
            .unwrap();
        }
        let mut fork = manifest();
        fork["actual_cutoff"] = json!(rows);
        let mut parent = root;
        for _ in 1..depth {
            parent = start(&mut db, &fork, Some(parent)).unwrap();
            db.publish_fork(parent, u64::try_from(rows).unwrap())
                .unwrap();
        }
        VISITS.take();
        let history = db.replay_history(parent).unwrap();
        assert_eq!(history.records.len(), rows);
        assert_eq!(history.stops.len(), stops);
        let visits = VISITS.take();
        assert!(visits.metadata_bytes > 0);
        assert_eq!(
            visits,
            Visits {
                ancestors: depth,
                records: rows,
                stops,
                bytes: rows * event.payload.to_string().len(),
                metadata_bytes: visits.metadata_bytes,
                ..Visits::default()
            }
        );
        history.snapshot.validate(&db, false).unwrap();
        assert_eq!(
            VISITS.take(),
            Visits {
                freshness_checks: 1,
                ..Visits::default()
            }
        );
        assert_eq!(db.count(parent).unwrap(), (0, 0));
        assert_eq!(
            db.first_event(parent, "0", "sample").unwrap(),
            Some(event.payload)
        );
    }
}

#[cfg(unix)]
#[test]
fn writer_bootstrap_excludes_inspection_without_locking_sqlites_inode() {
    let dir = TempDir::new("writer_bootstrap");
    let path = dir.db_path();
    drop(Db::open(&path).unwrap());
    let opening = super::archive::guard_writer_open(path.to_str().unwrap(), false)
        .unwrap()
        .unwrap();
    let probe = fs::File::open(&path).unwrap();
    probe.try_lock_shared().unwrap();
    drop(probe);
    assert!(matches!(
        Db::open_read_only(&path),
        Err(JournalError::InUse)
    ));
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").unwrap();
    drop(conn);
    drop(opening);
    assert!(Db::open_read_only(&path).unwrap().is_some());
}

#[test]
fn standalone_guard_lasts_through_reader_clones_and_live_readers_see_new_commits() {
    let source = TempDir::new("standalone_source");
    let dir = TempDir::new("standalone_guard");
    let path = dir.db_path();
    {
        let mut db = Db::open(&source.db_path()).unwrap();
        let run = start(&mut db, &manifest(), None).unwrap();
        db.end(run, "completed", "first", None).unwrap();
        assert!(db.checkpoint().unwrap());
        fs::copy(source.db_path(), &path).unwrap();
    }
    let reader = Db::open_read_only(&path).unwrap().unwrap();
    let mut clone = reader.connect().unwrap();
    drop(reader);
    assert!(Db::open_existing(&path).is_err());
    assert_eq!(clone.list_runs().unwrap().len(), 1);
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    drop(clone);
    let mut writer = Db::open_existing(&path).unwrap().unwrap();
    let mut live = Db::open_read_only(&path).unwrap().unwrap();
    assert!(live.lock_conn().is_readonly(MAIN_DB).unwrap());
    assert_eq!(live.list_runs().unwrap().len(), 1);
    let run = start(&mut writer, &manifest(), Some(1)).unwrap();
    assert_eq!(live.run_info(run).unwrap().status, RunStatus::Running);
    writer.end(run, "completed", "second", None).unwrap();
    assert_eq!(live.run_info(run).unwrap().status, RunStatus::Completed);
    assert!(writer.checkpoint().unwrap());
    assert_eq!(live.list_runs().unwrap().len(), 2);
}

#[test]
fn orphaned_wal_is_neither_ignored_nor_recovered_by_inspection() {
    let dir = TempDir::new("orphan_wal");
    let path = dir.db_path();
    let mut db = Db::open(&path).unwrap();
    let run = start(&mut db, &manifest(), None).unwrap();
    assert!(db.checkpoint().unwrap());
    db.end(run, "completed", "in WAL", None).unwrap();
    let copy = TempDir::new("orphan_copy");
    fs::copy(&path, copy.db_path()).unwrap();
    fs::copy(dir.0.join("journal.db-wal"), copy.0.join("journal.db-wal")).unwrap();
    assert!(Db::open_read_only(&copy.db_path()).is_err());
    assert_eq!(fs::read_dir(&copy.0).unwrap().count(), 2);
    let mut recovered = Db::open_existing(&copy.db_path()).unwrap().unwrap();
    assert_eq!(
        recovered.run_info(run).unwrap().status,
        RunStatus::Completed
    );
}

#[test]
fn wal_reader_pins_committed_snapshot_backup_works_then_truncate_retries() {
    let source = TempDir::new("pinned");
    let backup = TempDir::new("backup");
    let standalone = TempDir::new("standalone");
    let path = source.db_path();
    let mut writer = Db::open(&path).unwrap();
    let parent = start(&mut writer, &manifest(), None).unwrap();
    write(&mut writer, parent, "0", "saved", "bytes");
    writer.end(parent, "completed", "ok", None).unwrap();
    assert!(writer.checkpoint().unwrap());
    let mut reader = Db::open_read_only(&path).unwrap().unwrap();
    reader.lock_conn().execute_batch("BEGIN").unwrap();
    assert_eq!(reader.list_runs().unwrap().len(), 1);
    let mut saved = manifest();
    saved["actual_cutoff"] = json!(2);
    let child = start(&mut writer, &saved, Some(parent)).unwrap();
    writer.publish_fork(child, 2).unwrap();
    assert_eq!(writer.count(child).unwrap(), (0, 0));
    let stop = StopAt {
        after: 2,
        check: 1,
        at: StopCheck::Waiting,
        reached: 0,
    };
    writer.stop(child, stop).unwrap();
    writer
        .end_archive(
            child,
            "failed",
            "failure",
            None,
            &["one".to_owned(), "two".to_owned()],
            Some(&json!({"tag":"failed","data":[1,2,3]})),
        )
        .unwrap();
    let wal = source.0.join("journal.db-wal");
    assert!(fs::metadata(&wal).unwrap().len() > 0);
    writer
        .lock_conn()
        .busy_timeout(Duration::from_millis(10))
        .unwrap();
    assert!(!writer.checkpoint().unwrap());
    assert_eq!(reader.list_runs().unwrap().len(), 1);
    verify_copy(&path, child, stop);
    writer
        .lock_conn()
        .backup(MAIN_DB, backup.db_path(), NO_PROGRESS)
        .unwrap();
    verify_copy(&backup.db_path(), child, stop);
    reader.lock_conn().execute_batch("ROLLBACK").unwrap();
    assert!(writer.checkpoint().unwrap());
    assert_eq!(fs::metadata(&wal).unwrap().len(), 0);
    fs::copy(&path, standalone.db_path()).unwrap();
    drop(reader);
    drop(writer);
    drop(source);
    let before = fs::read(standalone.db_path()).unwrap();
    verify_copy(&standalone.db_path(), child, stop);
    assert_eq!(fs::read(standalone.db_path()).unwrap(), before);
    assert_eq!(fs::read_dir(&standalone.0).unwrap().count(), 1);
}

#[test]
fn process_exit_before_checkpoint_recovers_from_wal() {
    const CHILD_PATH: &str = "RUNVIL_JOURNAL_TEST_EXIT_BEFORE_CHECKPOINT";
    if let Some(path) = env::var_os(CHILD_PATH) {
        let mut db = Db::open(Path::new(&path)).unwrap();
        let run = start(&mut db, &manifest(), None).unwrap();
        write(&mut db, run, "0", "saved", "committed");
        db.end(run, "completed", "ok", None).unwrap();
        // Leave SQLite open until the isolated test process exits, so the
        // normal last-connection close cannot checkpoint on our behalf.
        std::mem::forget(db);
        return;
    }
    let dir = TempDir::new("process_exit");
    let path = dir.db_path();
    let status = process::Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "db::tests::process_exit_before_checkpoint_recovers_from_wal",
        ])
        .env(CHILD_PATH, &path)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(fs::metadata(dir.0.join("journal.db-wal")).unwrap().len() > 0);
    let mut writer = Db::open_existing(&path).unwrap().unwrap();
    assert_eq!(writer.run_info(1).unwrap().status, RunStatus::Completed);
    assert_eq!(
        writer.outputs(1).unwrap().unwrap().stores["0"]["saved"],
        b"committed"
    );
    assert!(writer.checkpoint().unwrap());
}

#[test]
fn edited_fork_export_counts_identical_files_without_rewriting_them() {
    let dir = TempDir::new("export_fork");
    let mut files = MaterializedFiles::default();
    let store = files.stores.entry("0".to_owned()).or_default();
    store.insert("s1.md".to_owned(), b"stage-1-ok".to_vec());
    store.insert("s2.md".to_owned(), b"stage-1-ok+stage-2".to_vec());
    assert_eq!(files.export(&dir.0).unwrap().len(), 2);
    let first = dir.0.join("store/0/s1.md");
    let original = fs::File::options().write(true).open(&first).unwrap();
    original
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();
    let modified = original.metadata().unwrap().modified().unwrap();
    drop(original);
    files
        .stores
        .get_mut("0")
        .unwrap()
        .insert("s3.md".to_owned(), b"edited".to_vec());
    assert_eq!(
        files.export(&dir.0).unwrap(),
        ["store/0/s1.md", "store/0/s2.md", "store/0/s3.md"].map(PathBuf::from)
    );
    assert_eq!(fs::metadata(first).unwrap().modified().unwrap(), modified);
    assert_eq!(fs::read(dir.0.join("store/0/s3.md")).unwrap(), b"edited");
    files.vfs.insert("empty".to_owned(), Vec::new());
    files.vfs.insert("binary".to_owned(), vec![0xff; 8193]);
    let all = files.export(&dir.0).unwrap();
    assert_eq!(files.export(&dir.0).unwrap(), all);
    files.vfs.get_mut("binary").unwrap()[8192] = 0;
    assert!(files.export(&dir.0).is_err());
    assert_eq!(
        fs::read(dir.0.join("vfs/binary")).unwrap(),
        vec![0xff; 8193]
    );
}

#[test]
fn export_rejects_unsafe_names_links_and_conflicting_destinations() {
    let dir = TempDir::new("export");
    let mut files = MaterializedFiles::default();
    for bad in [
        "../escape",
        "/absolute",
        r"a\..\escape",
        "drive:stream",
        "NUL.md",
        "a/./x",
        "a//x",
        "dot.",
    ] {
        files.vfs.insert(bad.to_owned(), vec![1]);
        assert!(
            matches!(files.export(&dir.0), Err(JournalError::Corrupt(_))),
            "{bad}"
        );
        files.vfs.clear();
    }
    files.stores.entry("bad/name".to_owned()).or_default();
    assert!(files.export(&dir.0).is_err());
    files.stores.clear();
    files.vfs.insert("nested/file".to_owned(), vec![0, 255]);
    assert_eq!(
        files.export(&dir.0).unwrap(),
        [PathBuf::from("vfs/nested/file")]
    );
    files.vfs.insert("nested/file".to_owned(), vec![0]);
    assert!(files.export(&dir.0).is_err());
    assert_eq!(fs::read(dir.0.join("vfs/nested/file")).unwrap(), [0, 255]);
    files.vfs.clear();
    files.vfs.insert("nested".to_owned(), Vec::new());
    assert!(files.export(&dir.0).is_err());
    #[cfg(unix)]
    {
        let outside = TempDir::new("outside");
        std::os::unix::fs::symlink(&outside.0, dir.0.join("vfs/link")).unwrap();
        files.vfs.clear();
        files.vfs.insert("link/escape".to_owned(), vec![1]);
        assert!(files.export(&dir.0).is_err());
        assert!(!outside.0.join("escape").exists());
    }
}

#[cfg(any(windows, unix))]
#[test]
fn even_identical_bytes_do_not_authorize_export_through_a_link() {
    let dir = TempDir::new("export_link");
    let outside = TempDir::new("export_target");
    let target = outside.0.join("existing");
    fs::write(&target, b"matching").unwrap();
    fs::create_dir(dir.0.join("vfs")).unwrap();
    let link = dir.0.join("vfs").join("file");
    #[cfg(unix)]
    let relative = {
        std::os::unix::fs::symlink(&target, &link).unwrap();
        "file"
    };
    #[cfg(windows)]
    let relative = match std::os::windows::fs::symlink_file(&target, &link) {
        Ok(()) => "file",
        Err(error) => {
            // Junctions also exercise the reparse-point defense on Windows
            // machines without permission to create file symlinks.
            const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
            assert_eq!(error.raw_os_error(), Some(ERROR_PRIVILEGE_NOT_HELD));
            let status = process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&link)
                .arg(&outside.0)
                .status()
                .unwrap();
            assert!(status.success());
            "file/existing"
        }
    };
    let mut files = MaterializedFiles::default();
    files.vfs.insert(relative.to_owned(), b"matching".to_vec());
    assert!(files.export(&dir.0).is_err());
    assert_eq!(
        fs::canonicalize(dir.0.join("vfs").join(relative)).unwrap(),
        fs::canonicalize(&target).unwrap()
    );
    assert_eq!(fs::read(target).unwrap(), b"matching");
}

#[test]
fn file_receipts_require_matching_identity_and_confirmed_success() {
    let request = |id: u64| Record {
        task_id: "0".to_owned(),
        task_seq: 7,
        kind: RecordKind::Effect,
        effect_id: Some(id),
        payload: json!({"Vfs":{"store":"0","op":{"Append":{"path":"out","contents":id.to_string()}}}}),
    };
    let answer = |id: u64, payload: Value| Record {
        kind: RecordKind::Answer,
        payload,
        ..request(id)
    };
    let success = |id| answer(id, json!({"Vfs":{"Ok":"Unit"}}));
    let records = [
        request(1),
        request(2),
        success(2),
        success(1),
        request(3),
        answer(3, json!({"Vfs":{"Err":{"kind":"denied"}}})),
        request(4),
        answer(4, json!("Dropped")),
        request(5),
    ];
    let prefix = MaterializedFiles::from_records(&records, Some(3)).unwrap();
    assert_eq!(prefix.stores["0"]["out"], b"2");
    let full = MaterializedFiles::from_records(&records, None).unwrap();
    assert_eq!(full.stores["0"]["out"], b"21");
    for bad in [
        vec![success(1)],
        vec![request(1), success(2)],
        vec![request(1), success(1), success(1)],
        vec![request(1), answer(1, json!({"Vfs":{"Ok":null}}))],
        vec![request(1), answer(1, json!({"Vfs":{"Ok":"Done"}}))],
        vec![request(1), answer(1, json!({"VfsReceipt":{"Ok":"Done"}}))],
    ] {
        assert!(matches!(
            MaterializedFiles::from_records(&bad, None),
            Err(JournalError::Corrupt(_))
        ));
        assert_eq!(
            crate::inspect::materialize_records(&bad, None),
            MaterializedFiles::default()
        );
    }
}
