//! Prompt archive codecs, replay boundaries, finalization and export.

use std::env;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use runvil_context::InferenceResponse;
use runvil_harness::harness::{Record, RecordKind, RunId, StopAt, StopCheck};
use runvil_journal::{
    AbandonGuard, ArchiveBatch, ArchiveInfo, ArchiveReader, ArchiveView, ArchiveWriter, Attachment,
    Batch, Entry, ForkJournal, Head, Journal as Backend, Note, Origin, Position, Prefix,
    Result as BackendResult, RunId as StorageId, RunView, RunWriter, SqliteJournal,
};
use runvil_types::Timestamp;
use serde_json::{Value, json};

use super::{Db, DbWriter, JournalError, Launch, RunSeed};
use crate::inspect::{MaterializedFiles, RunStatus};
use crate::{ForkPoint, Journal};

struct TempDir(PathBuf);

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

fn manifest() -> Value {
    json!({
        "version": 3, "entry": "entry.md", "ready": false,
        "sources": {
            "entry.md": "\u{feff}---\r\nname: main\n---\r\nbody \t \n",
            "lib/child.md": "ÃŸ\r\n\n",
            "unused.md": ""
        },
        "catalog": [{"server": "provider", "id": "model", "unknown": null}],
        "extra": {"limits": [0, u64::MAX], "custom": false}
    })
}

fn start(db: &Db, archive: &Value, origin: Origin) -> Result<DbWriter, JournalError> {
    db.begin_archive(
        &Launch {
            prompt: "display-only.md".to_owned(),
            args: r#"{"arg":42}"#.to_owned(),
            model: Some("model".to_owned()),
        },
        RunSeed::from_bytes([7; 32]),
        Timestamp::from_unix_millis(123),
        origin,
        archive,
    )
}

fn fork(db: &Db, run: i64, count: u64) -> Origin {
    Origin::Fork(Prefix {
        parent: run.try_into().unwrap(),
        end: Position(count),
        revision: db.view(run).unwrap().info().revision.clone(),
    })
}

#[test]
fn inspection_times_a_fork_separately_from_its_replay_clock() {
    let db = Db::memory();
    let parent = start(&db, &manifest(), Origin::Root).unwrap().id();
    let mut saved = manifest();
    saved["actual_cutoff"] = json!(0);
    let before = super::now_ms();
    let mut writer = start(&db, &saved, fork(&db, parent, 0)).unwrap();
    let after = super::now_ms();
    writer.publish_fork(0).unwrap();
    let child = writer.id();
    let wall = db.run_info(child).unwrap().started_at;
    assert!((before..=after).contains(&wall.unix_millis()), "{wall:?}");
    let selected = db.select_replay(child, &ForkPoint::PauseOrEnd).unwrap();
    assert_eq!(selected.row.started_at, Timestamp::from_unix_millis(123));
    assert_eq!(db.list_runs().unwrap().last().unwrap().started_at, wall);
}

#[test]
fn invalid_harness_run_ids_are_rejected_before_archive_access() {
    let db = Db::memory();
    let run = start(&db, &manifest(), Origin::Root).unwrap().id();
    for invalid in [i64::MIN, -1, 0] {
        assert!(matches!(db.view(invalid), Err(JournalError::UnknownRun(id)) if id == invalid));
        assert!(matches!(db.run_info(invalid), Err(JournalError::UnknownRun(id)) if id == invalid));
    }
    assert_eq!(db.run_info(run).unwrap().id.get(), run);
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
        let (record, detail) = chat_record(reply);
        let run = {
            let db = Db::open(&path).unwrap();
            let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
            writer.append(0, &record, Some(&detail)).unwrap();
            writer.id()
        };

        let db = Db::open_read_only(&path).unwrap().unwrap();
        let entries = db
            .view(run)
            .unwrap()
            .entries(Position(0)..Position(1))
            .unwrap();
        assert_eq!(entries, [super::encode(&record, Some(&detail)).unwrap()]);
        let body: Value = serde_json::from_str(&entries[0].body).unwrap();
        assert_eq!(body["payload"], json!({"Chat":{"Ok":null}}));
        assert_eq!(body["answer"], detail);
        assert_eq!(entries[0].body.matches(unique).count(), 1);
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
    let (record, detail) = chat_record(InferenceResponse::text("test", "$500").unwrap());
    let mut entry = super::encode(&record, Some(&detail)).unwrap();
    let (expected, changed) = chat_record(InferenceResponse::text("renamed", "$501").unwrap());
    let mut body: Value = serde_json::from_str(&entry.body).unwrap();
    body["answer"]["Ok"]["output"][0]["blocks"][0]["text"] = json!("$501");
    body["answer"]["Ok"]["model"] = json!("renamed");
    entry.body = body.to_string();
    let restored = super::decode(&entry, 0).unwrap();
    assert_eq!(restored.record.payload, expected.payload);
    assert_eq!(restored.answer, Some(changed));
}

#[test]
fn chat_success_requires_the_exact_marker_and_a_typed_success() {
    let (record, detail) = chat_record(InferenceResponse::text("test", "ok").unwrap());
    let entry = super::encode(&record, Some(&detail)).unwrap();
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
        (&record.payload, &detail),
        (&json!({"Chat":{"Ok":null,"Err":null}}), &detail),
        (&marker, &Value::Null),
        (&marker, &malformed),
        (&marker, &json!({"Ok":"Unit"})),
        (&marker, &failure),
    ] {
        let mut bad = entry.clone();
        let mut body: Value = serde_json::from_str(&entry.body).unwrap();
        body["payload"] = payload.clone();
        body["answer"] = answer.clone();
        bad.body = body.to_string();
        assert!(matches!(
            super::decode(&bad, 0),
            Err(JournalError::Corrupt(_))
        ));
    }
}

fn file_records(seq: u64, store: Option<&str>, op: &Value) -> [(Record, Value); 2] {
    let request = Record {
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
    let answer = Record {
        kind: RecordKind::Answer,
        payload: if store.is_some() {
            json!({"Vfs":{"Ok":"Unit"}})
        } else {
            json!({"VfsReceipt":{"Ok":"Done"}})
        },
        ..request.clone()
    };
    let detail = if store.is_some() {
        json!({"answer":seq})
    } else {
        json!({"Ok":"Unit"})
    };
    [(request, json!({"request":seq})), (answer, detail)]
}

fn file_pair(writer: &mut DbWriter, seq: u64, store: Option<&str>, op: &Value) {
    for (index, (record, detail)) in (seq..).zip(file_records(seq, store, op)) {
        writer.append(index, &record, Some(&detail)).unwrap();
    }
}

fn write(writer: &mut DbWriter, seq: u64, chain: &str, path: &str, contents: &str) {
    file_pair(
        writer,
        seq,
        Some(chain),
        &json!({"Write":{ "path":path, "contents":contents }}),
    );
}

#[test]
fn invalid_graph_rejects_admission_and_setup_preserves_original_sources() {
    let db = Db::memory();
    let mut initial = manifest();
    for (field, bad) in [
        ("version", json!(1)),
        ("version", json!(2)),
        ("ready", json!("true")),
        ("entry", json!("missing.md")),
        ("sources", json!({"entry.md":1})),
    ] {
        let mut invalid = initial.clone();
        invalid[field] = bad;
        assert!(matches!(
            start(&db, &invalid, Origin::Root),
            Err(JournalError::Corrupt(_))
        ));
    }
    assert!(db.list_runs().unwrap().is_empty());
    let mut writer = start(&db, &initial, Origin::Root).unwrap();
    let run = writer.id();
    assert_eq!(db.run_info(run).unwrap().launch.prompt, "display-only.md");
    assert_eq!(db.manifest(run).unwrap().unwrap(), initial);
    assert!(db.outputs(run).unwrap().is_none());
    let sources = {
        let view = db.view(run).unwrap();
        let metadata: Value = serde_json::from_str(view.head().state.as_ref().unwrap()).unwrap();
        assert!(metadata["fields"].get("sources").is_none());
        view.attachments("sources").unwrap()
    };
    assert_eq!(sources.len(), 3);
    initial["models"] = json!(1);
    initial["ready"] = json!(true);
    initial["packs"] = json!({"plugins": [], "roster": [], "preludes": [], "tools": []});
    let mut fields = initial.clone();
    fields.as_object_mut().unwrap().remove("sources");
    writer.set_metadata(&fields).unwrap();
    assert_eq!(db.manifest(run).unwrap().unwrap(), initial);
    assert_eq!(
        db.view(run).unwrap().attachments("sources").unwrap(),
        sources
    );
    let mut replacement = initial.clone();
    replacement["sources"]["entry.md"] = json!("replacement");
    assert!(matches!(
        writer.set_metadata(&replacement),
        Err(JournalError::Corrupt(_))
    ));
    drop(writer);
    replacement["actual_cutoff"] = json!(0);
    let child = start(&db, &replacement, fork(&db, run, 0)).unwrap().id();
    replacement["models"] = json!(child);
    assert_eq!(db.manifest(child).unwrap().unwrap(), replacement);
    assert_eq!(db.manifest(run).unwrap().unwrap(), initial);
    assert_eq!(db.list_runs().unwrap().len(), 2);
}

#[test]
fn read_only_handles_missing_empty_invalid_and_current_files_without_writes() {
    let dir = TempDir::new("readonly");
    let path = dir.0.join("journal #1 %20.db");
    assert!(Db::open_read_only(&path).unwrap().is_none());
    assert!(Db::open_existing(&path).unwrap().is_none());
    assert!(!path.exists());
    assert!(Db::open_read_only(Path::new(":memory:")).unwrap().is_none());
    fs::write(&path, []).unwrap();
    assert!(Db::open_read_only(&path).unwrap().is_none());
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    let bad = dir.0.join("invalid.db");
    fs::write(&bad, b"invalid sqlite").unwrap();
    assert!(Db::open_read_only(&bad).is_err());
    assert!(Db::open_existing(&bad).is_err());
    assert!(Db::open(&bad).is_err());
    assert_eq!(fs::read(&bad).unwrap(), b"invalid sqlite");
    let run = {
        let db = Db::open(&path).unwrap();
        let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
        write(&mut writer, 0, "0", "note", "saved");
        writer
            .end_archive("completed", "ok", None, &[], None)
            .unwrap();
        writer.id()
    };
    let before = fs::read(&path).unwrap();
    let files = fs::read_dir(&dir.0).unwrap().count();
    {
        let db = Db::open_read_only(&path).unwrap().unwrap();
        assert!(start(&db, &manifest(), Origin::Root).is_err());
        assert_eq!(db.run_info(run).unwrap().record_count, 2);
        assert_eq!(db.records(run).unwrap().len(), 2);
        assert_eq!(db.manifest(run).unwrap().unwrap()["entry"], "entry.md");
        assert_eq!(
            db.outputs(run).unwrap().unwrap().stores["0"]["note"],
            b"saved"
        );
        assert!(matches!(db.manifest(99), Err(JournalError::UnknownRun(99))));
        assert!(matches!(db.outputs(99), Err(JournalError::UnknownRun(99))));
    }
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), files);
}

#[test]
fn finalized_pause_keeps_only_clean_outputs_but_retains_the_cancellation_tail() {
    let db = Db::memory();
    let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
    let run = writer.id();
    write(&mut writer, 0, "0", "out/empty", "");
    write(&mut writer, 2, "0.0", "same", "child one");
    write(&mut writer, 4, "0.1", "same", "child two");
    write(&mut writer, 6, "0", "gone", "deleted");
    file_pair(
        &mut writer,
        8,
        Some("0"),
        &json!({"Delete":{"path":"gone"}}),
    );
    file_pair(
        &mut writer,
        10,
        Some("0.1"),
        &json!({"Append":{"path":"same","contents_hex":"ff00"}}),
    );
    let [(request, input), (answer, output)] = file_records(
        12,
        Some("0"),
        &json!({"Write":{"path":"tail","contents":"canceled"}}),
    );
    writer.append(12, &request, Some(&input)).unwrap();
    let stop = StopAt {
        after: 13,
        check: 1,
        at: StopCheck::Waiting,
        reached: 0,
    };
    writer.stop(stop).unwrap();
    writer.append(13, &answer, Some(&output)).unwrap();
    writer
        .end_archive(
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
        writer.end_archive("failed", "late", None, &[], None),
        Err(JournalError::RunEnded(_))
    ));
    let mut fields = manifest();
    fields.as_object_mut().unwrap().remove("sources");
    assert!(matches!(
        writer.set_metadata(&fields),
        Err(JournalError::RunEnded(_))
    ));
    assert!(matches!(
        writer.append(14, &records[0], None),
        Err(JournalError::RunEnded(_))
    ));
    let late_stop = StopAt {
        after: 14,
        check: 1,
        at: StopCheck::AfterStep,
        reached: 0,
    };
    assert!(matches!(
        writer.stop(late_stop),
        Err(JournalError::RunEnded(_))
    ));
    assert_eq!(db.records(run).unwrap().len(), 14);
    assert_eq!(db.stops(run).unwrap(), [stop]);
    assert_eq!(db.outputs(run).unwrap().unwrap(), outputs);
    let selected = db.select_replay(run, &ForkPoint::PauseOrEnd).unwrap();
    assert_eq!(selected.records.len(), 12);
    assert!(selected.stops.is_empty());
}

#[test]
fn terminal_stops_are_ordered_notes_and_excluded_from_the_published_prefix() {
    let db = Db::memory();
    let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
    let run = writer.id();
    write(&mut writer, 0, "0", "saved", "bytes");
    let stops = [1, 2].map(|check| StopAt {
        after: 2,
        check,
        at: StopCheck::Waiting,
        reached: 0,
    });
    for stop in stops {
        writer.stop(stop).unwrap();
    }
    writer
        .end_archive("completed", "ok", None, &[], None)
        .unwrap();
    drop(writer);
    assert_eq!(db.stops(run).unwrap(), stops);
    let notes = db
        .view(run)
        .unwrap()
        .notes(Position(2)..Position(3))
        .unwrap();
    assert_eq!(notes.len(), 2);
    for (ordinal, note) in notes.iter().enumerate() {
        assert_eq!(note.at, Position(2));
        assert_eq!(note.ordinal, u64::try_from(ordinal).unwrap());
        assert_eq!(super::decode_stop(note).unwrap(), stops[ordinal]);
    }
    let mut bad = notes[0].clone();
    bad.body = "not-json".into();
    assert!(super::decode_stop(&bad).is_err());
    for (field, value) in [
        ("check", json!(0)),
        ("at", json!("unknown")),
        ("reached", json!(-1)),
    ] {
        let mut body: Value = serde_json::from_str(&notes[0].body).unwrap();
        body[field] = value;
        bad.body = body.to_string();
        assert!(matches!(
            super::decode_stop(&bad),
            Err(JournalError::Corrupt(_))
        ));
    }
    assert!(
        db.select_replay(run, &ForkPoint::PauseOrEnd)
            .unwrap()
            .stops
            .is_empty()
    );
    let mut saved = manifest();
    saved["actual_cutoff"] = json!(2);
    let mut child = start(&db, &saved, fork(&db, run, 2)).unwrap();
    child.publish_fork(2).unwrap();
    assert_eq!(db.records(child.id()).unwrap().len(), 2);
    assert!(db.stops(child.id()).unwrap().is_empty());
}

#[test]
fn refusal_accepts_only_fail_and_refusal_controls() {
    use runvil_harness::harness::{Control, ControlPoint};
    use runvil_types::{Error, ErrorCode, ModelCatalog, ModelDescriptor, ModelId, ModelSelection};

    let db = Db::memory();
    let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
    let run = writer.id();
    let point = ControlPoint {
        after: 0,
        check: 1,
        at: StopCheck::Waiting,
    };
    let catalog = ModelCatalog::new([ModelDescriptor::new(
        ModelId::new("test", "alt").unwrap(),
        "alt",
        None,
        None,
    )])
    .unwrap();
    for rejected in [
        Control::Stop(0),
        Control::Catalog(catalog, ModelSelection::default()),
        Control::Cancel,
    ] {
        assert!(matches!(
            writer.refusal(point, &rejected),
            Err(JournalError::Corrupt(_))
        ));
    }
    let view = db.view(run).unwrap();
    assert!(view.notes(Position(0)..Position(1)).unwrap().is_empty());
    assert!(view.attachments("models").unwrap().is_empty());
    drop(view);

    let err = Error::new(ErrorCode::Unavailable, "busy", "busy");
    writer.refusal(point, &Control::Refusal(None)).unwrap();
    writer
        .refusal(point, &Control::Refusal(Some(err.clone())))
        .unwrap();
    writer.refusal(point, &Control::Fail(err.clone())).unwrap();

    let view = db.view(run).unwrap();
    let controls = db.controls(view.as_ref(), 1).unwrap();
    assert_eq!(controls.len(), 3);
    assert_eq!(controls[0].0, point);
    assert!(matches!(controls[0].1, Control::Refusal(None)));
    assert_eq!(controls[1].0, point);
    assert!(matches!(
        &controls[1].1,
        Control::Refusal(Some(stored)) if stored.code == err.code && stored.message == err.message
    ));
    assert_eq!(controls[2].0, point);
    assert!(matches!(
        &controls[2].1,
        Control::Fail(stored) if stored.code == err.code && stored.message == err.message
    ));
}

// Preserve the published length while simulating a backend that returns only
// a prefix. The adapter must reject this before replay or finalization.
struct ShortRead<T> {
    inner: T,
    keep: u64,
}

impl Backend for ShortRead<SqliteJournal> {
    fn start(&self, input: &str) -> BackendResult<Box<dyn RunWriter>> {
        self.inner.start(input)
    }

    fn snapshot(&self, run: StorageId) -> BackendResult<Box<dyn RunView + '_>> {
        self.inner.snapshot(run)
    }
}

impl ForkJournal for ShortRead<SqliteJournal> {
    fn begin_archive(&self, origin: Origin, input: &str) -> BackendResult<Box<dyn ArchiveWriter>> {
        self.inner.begin_archive(origin, input)
    }

    fn abandon(&self, run: StorageId, guard: AbandonGuard, outcome: &str) -> BackendResult<()> {
        self.inner.abandon(run, guard, outcome)
    }
}

impl<T: ArchiveReader> ArchiveReader for ShortRead<T> {
    fn runs(&self) -> BackendResult<Vec<ArchiveInfo>> {
        self.inner.runs()
    }

    fn unfinished_runs(&self) -> BackendResult<Vec<ArchiveInfo>> {
        self.inner.unfinished_runs()
    }

    fn archive(&self, run: StorageId) -> BackendResult<Box<dyn ArchiveView + '_>> {
        Ok(Box::new(ShortRead {
            inner: self.inner.archive(run)?,
            keep: self.keep,
        }))
    }
}

impl RunView for ShortRead<Box<dyn ArchiveView + '_>> {
    fn head(&self) -> &Head {
        self.inner.head()
    }

    fn entries(&self, range: Range<Position>) -> BackendResult<Vec<Entry>> {
        let available = self.keep.saturating_sub(range.start.0);
        let mut entries = self.inner.entries(range)?;
        entries.truncate(usize::try_from(available).unwrap());
        Ok(entries)
    }
}

impl ArchiveView for ShortRead<Box<dyn ArchiveView + '_>> {
    fn info(&self) -> &ArchiveInfo {
        self.inner.info()
    }

    fn notes(&self, range: Range<Position>) -> BackendResult<Vec<Note>> {
        self.inner.notes(range)
    }

    fn attachments(&self, group: &str) -> BackendResult<Vec<Attachment>> {
        self.inner.attachments(group)
    }
}

#[test]
fn a_balanced_prefix_cannot_hide_a_completed_external_append_from_fork() {
    use runvil_harness::effect::EffectAnswer;
    use runvil_types::ToolOutput;

    use crate::history_codec;

    let dir = TempDir::new("truncated_parent");
    let path = dir.db_path();
    let db = Db::open(&path).unwrap();
    let mut setup = manifest();
    setup["sources"] = json!({
        "entry.md": "---\nname: entry\ndescription: Append\nrunvil: 0\n---\n\n## Run\n\n```lua\nstore.write('private', 'saved')\nreturn 'ok'\n```\n"
    });
    setup["models"] = json!(1);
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
    let mut writer = start(&db, &setup, Origin::Root).unwrap();
    let run = writer.id();
    write(&mut writer, 0, "0", "private", "saved");
    let mut call = Record {
        task_id: "0".to_owned(),
        task_seq: 2,
        kind: RecordKind::Effect,
        effect_id: Some(91),
        payload: json!({"ToolCall":{"tool":"append","args":{}}}),
    };
    writer.append(2, &call, None).unwrap();
    file_pair(
        &mut writer,
        3,
        None,
        &json!({"Append":{"path":"external.log","contents":"!"}}),
    );
    let result = EffectAnswer::ToolCall(Ok(ToolOutput::trusted("appended")));
    call.kind = RecordKind::Answer;
    call.payload = result.record();
    writer
        .append(
            5,
            &call,
            history_codec::answer(&result, None).unwrap().as_ref(),
        )
        .unwrap();
    writer
        .end_archive("completed", "ok", None, &[], None)
        .unwrap();
    drop(writer);

    let parent = RunId::from_raw(run);
    let journal = Journal::open_existing(&path).unwrap().unwrap();
    let (entry, _) = journal.prompt_sources(parent).unwrap().unwrap();
    assert_eq!(entry, "entry.md");
    let intact = journal.fork(parent, ForkPoint::PauseOrEnd, None).unwrap();
    assert_eq!(intact.replayed_prefix_len(), 6);
    drop(intact);
    let archive = db.manifest(run).unwrap().unwrap();
    assert_eq!(archive["sources"], setup["sources"]);
    assert!(archive.get("record_count").is_none());
    assert!(archive.get("stop_count").is_none());

    // A full replay must not treat a truncated parent as a shorter run.
    // An explicit restart intentionally excludes every saved answer.
    for keep in [2, 0] {
        let damaged = Journal::from_backend(Arc::new(ShortRead {
            inner: SqliteJournal::open_existing(&path).unwrap(),
            keep,
        }));
        assert_eq!(damaged.run_info(parent).unwrap().record_count, 6);
        assert!(matches!(
            damaged.fork(parent, ForkPoint::PauseOrEnd, None),
            Err(JournalError::Corrupt(_))
        ));
        let restart = damaged.fork(parent, ForkPoint::Record(0), None).unwrap();
        assert_eq!(restart.replayed_prefix_len(), 0);
        assert_eq!(damaged.runs().unwrap().len(), 1);
    }
    assert!(db.checkpoint().unwrap());
    let copy = dir.0.join("standalone.db");
    fs::copy(&path, &copy).unwrap();
    let reader = Journal::from_reader(Arc::new(ShortRead {
        inner: SqliteJournal::open_read_only(&copy).unwrap(),
        keep: 0,
    }));
    assert!(matches!(
        reader.records(parent),
        Err(JournalError::Corrupt(_))
    ));
    assert_eq!(
        reader.outputs(parent).unwrap().unwrap().stores["0"]["private"],
        b"saved"
    );
}

#[test]
fn tool_evidence_never_invents_a_baseline_or_leaks_into_stores() {
    let db = Db::memory();
    let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
    let run = writer.id();
    write(&mut writer, 0, "0", "base", "private");
    for (seq, op) in (2..).step_by(2).zip([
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
    ]) {
        file_pair(&mut writer, seq, None, &op);
    }
    writer
        .end_archive("canceled", "cancel", None, &[], None)
        .unwrap();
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
    let db = Db::memory();
    let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
    let run = writer.id();
    write(&mut writer, 0, "0", "saved", "private");
    for (seq, op) in (2..).step_by(2).zip([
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
    ]) {
        file_pair(&mut writer, seq, None, &op);
    }
    writer
        .end_archive("completed", "returned", None, &[], None)
        .unwrap();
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
    let db = Db::memory();
    for op in [
        json!({"Write":{"path":"out","contents_hex":"ff0"}}),
        json!({"StrReplace":{"path":"absent","old":"x","new":"y"}}),
        json!({"Append":{"path":"../escape","contents":"bad"}}),
        json!({"Write":{"path":"x".repeat(1025),"contents":"bad"}}),
    ] {
        let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
        let run = writer.id();
        file_pair(&mut writer, 0, Some("0"), &op);
        let before = db.view(run).unwrap().info().revision.clone();
        assert!(matches!(
            writer.end_archive("completed", "bad", None, &["unread".into()], None),
            Err(JournalError::Corrupt(_))
        ));
        assert_eq!(db.view(run).unwrap().info().revision, before);
        assert_eq!(db.run_info(run).unwrap().status, RunStatus::Running);
        assert_eq!(db.manifest(run).unwrap().unwrap(), manifest());
        assert!(db.outputs(run).unwrap().is_none());
        drop(writer);
        db.abandon(run, AbandonGuard::Selected, "invalid mutation")
            .unwrap();
    }
    let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
    let run = writer.id();
    assert!(matches!(
        writer.end_archive("paused", "", Some(1), &[], None),
        Err(JournalError::Corrupt(_))
    ));
    assert!(db.run_info(run).unwrap().ended_at.is_none());
    writer
        .end_archive("paused", "before step", Some(0), &[], None)
        .unwrap();
    assert_eq!(db.outputs(run).unwrap(), Some(MaterializedFiles::default()));
}

struct RejectFirstFinish {
    inner: Box<dyn ArchiveWriter>,
    rejected: bool,
}

impl RunWriter<ArchiveBatch> for RejectFirstFinish {
    fn id(&self) -> StorageId {
        self.inner.id()
    }

    fn commit(&mut self, batch: &ArchiveBatch) -> BackendResult<Position> {
        if !self.rejected {
            assert!(batch.changes.terminal.is_some());
            assert!(batch.summary.is_some());
            assert!(batch.attachments.iter().any(|file| file.group == "outputs"));
            assert!(batch.attachments.iter().any(|file| file.group == "final"));
            self.rejected = true;
            return Err(runvil_journal::Error::Storage {
                run: Some(self.id()),
                source: Box::new(std::io::Error::from(std::io::ErrorKind::StorageFull)),
            });
        }
        self.inner.commit(batch)
    }
}

impl ArchiveWriter for RejectFirstFinish {
    fn publish_prefix_with(&mut self, batch: &ArchiveBatch) -> BackendResult<Position> {
        self.inner.publish_prefix_with(batch)
    }
}

#[test]
fn rejected_terminal_batch_leaves_the_whole_finish_retriable() {
    let db = Db::memory();
    let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
    let run = writer.id();
    write(&mut writer, 0, "0", "large", &"a".repeat(128 * 1024));
    let mut writer = DbWriter {
        writer: Box::new(RejectFirstFinish {
            inner: writer.writer,
            rejected: false,
        }),
        ..writer
    };
    let finish = |writer: &mut DbWriter| {
        writer.end_archive(
            "failed",
            "result",
            None,
            &["later".into()],
            Some(&json!({"tag":"failed"})),
        )
    };
    assert!(matches!(
        finish(&mut writer),
        Err(JournalError::Database {
            source: runvil_journal::Error::Storage { .. }
        })
    ));
    assert_eq!(db.run_info(run).unwrap().status, RunStatus::Running);
    assert_eq!(db.manifest(run).unwrap().unwrap(), manifest());
    assert!(db.outputs(run).unwrap().is_none());
    finish(&mut writer).unwrap();
    let report = db.read_report(run, None, true, true).unwrap();
    assert_eq!(report.info.status, RunStatus::Failed);
    let saved = report.manifest.unwrap();
    assert_eq!(saved["unread"], json!(["later"]));
    assert_eq!(saved["failure"], json!({"tag":"failed"}));
    assert_eq!(
        report.outputs.unwrap().stores["0"]["large"].len(),
        128 * 1024
    );
}

#[test]
fn corrupt_attachments_are_distinct_from_an_interrupted_setup() {
    let db = Db::memory();
    let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
    write(&mut writer, 0, "0", "file", "saved");
    writer
        .end_archive("completed", "result", None, &[], None)
        .unwrap();
    let view = db.view(writer.id()).unwrap();
    let saved = ArchiveBatch {
        changes: Batch {
            entries: view.entries(Position(0)..view.head().end).unwrap(),
            state: view.head().state.clone(),
            terminal: view.head().terminal.clone(),
        },
        summary: Some(view.info().summary.clone()),
        attachments: ["sources", "outputs", "final"]
            .into_iter()
            .flat_map(|group| view.attachments(group).unwrap())
            .collect(),
        ..ArchiveBatch::default()
    };
    let input = view.head().input.clone();
    drop(view);
    let backend = Arc::new(SqliteJournal::memory().unwrap());
    let reader = Journal::from_reader(backend.clone());
    let restore = |batch: &ArchiveBatch| {
        let mut raw = backend.begin_archive(Origin::Root, &input).unwrap();
        raw.commit(batch).unwrap();
        RunId::from_raw(raw.id().get())
    };
    let interrupted = backend.begin_archive(Origin::Root, &input).unwrap().id();
    let interrupted = RunId::from_raw(interrupted.get());
    assert!(reader.manifest(interrupted).unwrap().is_none());
    assert!(reader.outputs(interrupted).unwrap().is_none());
    assert!(reader.abandon(interrupted, "read-only").is_err());
    Journal::from_backend(backend.clone())
        .abandon(interrupted, "interrupted")
        .unwrap();
    let intact = restore(&saved);
    assert_eq!(
        reader.outputs(intact).unwrap().unwrap().stores["0"]["file"],
        b"saved"
    );
    assert_eq!(
        reader.manifest(intact).unwrap().unwrap()["sources"],
        manifest()["sources"]
    );

    let mut broken = saved.clone();
    broken.attachments.retain(|file| file.name != "unused.md");
    let missing_source = restore(&broken);
    assert!(matches!(
        reader.manifest(missing_source),
        Err(JournalError::Corrupt(_))
    ));
    let mut broken = saved.clone();
    broken.attachments.retain(|file| file.group != "outputs");
    assert!(matches!(
        reader.outputs(restore(&broken)),
        Err(JournalError::Corrupt(_))
    ));
    let mut broken = saved.clone();
    broken.attachments.retain(|file| file.group != "final");
    let missing_final = restore(&broken);
    assert!(matches!(
        reader.manifest(missing_final),
        Err(JournalError::Corrupt(_))
    ));
    assert!(matches!(
        reader.outputs(missing_final),
        Err(JournalError::Corrupt(_))
    ));
    let mut broken = saved;
    broken.changes.state = Some("not-json".into());
    let malformed = restore(&broken);
    assert!(matches!(
        reader.manifest(malformed),
        Err(JournalError::Payload { .. })
    ));
    assert_eq!(reader.records(malformed).unwrap().len(), 2);
}

#[test]
fn interrupted_fork_retains_its_own_graph_but_exposes_no_unmatched_rows() {
    let dir = TempDir::new("interrupted_fork");
    let path = dir.db_path();
    let mut copy = manifest();
    copy["actual_cutoff"] = json!(2);
    copy["sources"]["entry.md"] = json!("fork");
    copy["requested_cutoff"] = json!({"kind":"record","count":2});
    let (run, child) = {
        let db = Db::open(&path).unwrap();
        let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
        let run = writer.id();
        write(&mut writer, 0, "0", "from_parent", "saved");
        writer
            .end_archive("completed", "parent", None, &[], None)
            .unwrap();
        drop(writer);
        let child = start(&db, &copy, fork(&db, run, 2)).unwrap();
        (run, child.id())
    };
    let db = Db::open_existing(&path).unwrap().unwrap();
    assert_eq!(db.manifest(child).unwrap().unwrap(), copy);
    assert_eq!(db.run_info(child).unwrap().replayed_records, 0);
    assert!(db.records(child).unwrap().is_empty());
    assert!(db.stops(child).unwrap().is_empty());
    assert!(db.outputs(child).unwrap().is_none());
    db.abandon(child, AbandonGuard::OnlyUnfinished, "interrupted")
        .unwrap();
    assert_eq!(db.manifest(child).unwrap().unwrap()["actual_cutoff"], 2);
    assert_eq!(db.run_info(child).unwrap().status, RunStatus::Failed);
    assert!(matches!(
        db.select_replay(child, &ForkPoint::Record(0)),
        Err(JournalError::Corrupt(_))
    ));
    assert!(db.outputs(child).unwrap().unwrap().stores.is_empty());
    assert_eq!(
        db.outputs(run).unwrap().unwrap().stores["0"]["from_parent"],
        b"saved"
    );
}

fn verify_copy(path: &Path, parent: i64, child: i64, stop: StopAt) {
    let db = Db::open_read_only(path).unwrap().unwrap();
    let info = db.run_info(child).unwrap();
    assert_eq!(info.parent_run_id.unwrap().get(), parent);
    assert_eq!(info.replayed_records, 2);
    assert_eq!(info.status, RunStatus::Failed);
    assert_eq!(info.result.as_deref(), Some("failure"));
    let selected = db.select_replay(child, &ForkPoint::PauseOrEnd).unwrap();
    assert_eq!(selected.row.started_at.unix_millis(), 123);
    assert_eq!(selected.records.len(), 2);
    assert!(selected.stops.is_empty());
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
    assert!(db.require_writer().is_err());
}

struct PublishOnRead {
    reader: runvil_journal::SqliteReader,
    writer: std::sync::Mutex<Option<DbWriter>>,
}

impl ArchiveReader for PublishOnRead {
    fn runs(&self) -> BackendResult<Vec<ArchiveInfo>> {
        self.reader.runs()
    }

    fn unfinished_runs(&self) -> BackendResult<Vec<ArchiveInfo>> {
        self.reader.unfinished_runs()
    }

    fn archive(&self, run: StorageId) -> BackendResult<Box<dyn ArchiveView + '_>> {
        let pinned = self.reader.archive(run)?;
        if let Some(mut writer) = self.writer.lock().unwrap().take() {
            assert_eq!(writer.id(), run.get());
            writer.publish_fork(2).unwrap();
            assert!(writer.publish_fork(2).is_err());
        }
        Ok(pinned)
    }
}

#[test]
fn publication_between_report_queries_cannot_bill_inherited_work_as_live() {
    let dir = TempDir::new("publish_snapshot");
    let path = dir.db_path();
    let db = Db::open(&path).unwrap();
    let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
    let parent = writer.id();
    write(&mut writer, 0, "0", "file", "saved");
    write(&mut writer, 2, "0", "later", "parent only");
    drop(writer);
    let mut saved = manifest();
    saved["actual_cutoff"] = json!(2);
    let writer = start(&db, &saved, fork(&db, parent, 2)).unwrap();
    let child = writer.id();
    let reader = Db::from_reader(Arc::new(PublishOnRead {
        reader: SqliteJournal::open_read_only(&path).unwrap(),
        writer: std::sync::Mutex::new(Some(writer)),
    }));
    let before = reader.read_report(child, None, true, true).unwrap();
    assert_eq!(before.info.replayed_records, 0);
    assert!(before.records.is_empty());
    assert_eq!(before.manifest.unwrap()["actual_cutoff"], 2);
    assert!(before.outputs.is_none());
    let after = reader.read_report(child, None, true, true).unwrap();
    assert_eq!(after.info.replayed_records, 2);
    assert_eq!(after.records.len(), 2);
    assert_eq!(after.materialize().unwrap().stores["0"].len(), 1);
    assert_eq!(db.records(parent).unwrap().len(), 4);
    assert_eq!(after.records, db.records(parent).unwrap()[..2]);
}

#[test]
fn mismatched_replay_count_must_not_publish_the_selected_prefix() {
    let db = Db::memory();
    let mut root = start(&db, &manifest(), Origin::Root).unwrap();
    write(&mut root, 0, "0", "file", "saved");
    let origin = fork(&db, root.id(), 2);
    drop(root);
    let mut saved = manifest();
    saved["actual_cutoff"] = json!(2);
    let mut child = start(&db, &saved, origin).unwrap();
    assert!(child.publish_fork(1).is_err());
    assert!(db.records(child.id()).unwrap().is_empty());
    child.publish_fork(2).unwrap();
    assert_eq!(db.run_info(child.id()).unwrap().replayed_records, 2);
}

#[test]
fn finalization_uses_the_verified_file_projection_without_rereading_history() {
    let storage = SqliteJournal::memory().unwrap();
    let db = Db::from_backend(Arc::new(storage.clone()));
    let mut root = start(&db, &manifest(), Origin::Root).unwrap();
    write(&mut root, 0, "0", "file", "saved");
    let origin = fork(&db, root.id(), 2);
    let verified = db.records(root.id()).unwrap();
    drop(root);
    let mut saved = manifest();
    saved["actual_cutoff"] = json!(2);
    let damaged = Db::from_backend(Arc::new(ShortRead {
        inner: storage,
        keep: 0,
    }));
    let mut child = start(&damaged, &saved, origin).unwrap();
    assert!(matches!(
        child.publish_fork(2),
        Err(JournalError::Corrupt(_))
    ));
    assert_eq!(db.run_info(child.id()).unwrap().replayed_records, 0);
    assert_eq!(db.run_info(child.id()).unwrap().status, RunStatus::Running);
    assert!(db.outputs(child.id()).unwrap().is_none());
    child.publish_verified(verified, &[]).unwrap();
    write(&mut child, 2, "0", "local", "suffix");
    child
        .end_archive("completed", "ok", None, &[], None)
        .unwrap();
    let info = db.read_report(child.id(), None, false, true).unwrap();
    assert_eq!(info.materialize().unwrap(), info.outputs.unwrap());
}

#[test]
fn deep_forks_keep_absolute_record_and_stop_positions_across_pages() {
    let db = Db::memory();
    assert_eq!(
        db.find_event(42, "0", "sample", |v| Some(v.clone()))
            .unwrap(),
        None
    );
    let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
    let root = writer.id();
    let boundaries = [0, 63, 127, 128, 129];
    for seq in 0..130 {
        if boundaries.contains(&seq) {
            writer
                .stop(StopAt {
                    after: seq,
                    check: 1,
                    at: StopCheck::Waiting,
                    reached: 0,
                })
                .unwrap();
        }
        let event = Record {
            task_id: "0".into(),
            task_seq: u32::try_from(seq).unwrap(),
            kind: RecordKind::Event,
            effect_id: None,
            payload: json!({"kind":"sample","data":seq}),
        };
        writer.append(seq, &event, None).unwrap();
    }
    drop(writer);
    let mut saved = manifest();
    saved["actual_cutoff"] = json!(130);
    let mut parent = root;
    for _ in 1..16 {
        let mut child = start(&db, &saved, fork(&db, parent, 130)).unwrap();
        child.publish_fork(130).unwrap();
        parent = child.id();
    }
    let selected = db.select_replay(parent, &ForkPoint::PauseOrEnd).unwrap();
    assert_eq!(selected.records, db.records(root).unwrap());
    assert_eq!(
        selected.stops.iter().map(|s| s.after).collect::<Vec<_>>(),
        boundaries
    );
    let early = db.select_replay(parent, &ForkPoint::Record(128)).unwrap();
    assert_eq!(early.records, selected.records[..128]);
    assert_eq!(early.stops, selected.stops[..3]);
    assert_eq!(
        db.find_event(parent, "0", "sample", |v| v["data"].as_u64())
            .unwrap(),
        Some(0)
    );
}

#[test]
fn pinned_reader_delays_checkpoint_but_preserves_the_committed_archive() {
    let source = TempDir::new("pinned");
    let standalone = TempDir::new("standalone");
    let path = source.db_path();
    let db = Db::open(&path).unwrap();
    let mut root = start(&db, &manifest(), Origin::Root).unwrap();
    let parent = root.id();
    write(&mut root, 0, "0", "saved", "bytes");
    root.end_archive("completed", "ok", None, &[], None)
        .unwrap();
    drop(root);
    assert!(db.checkpoint().unwrap());
    let mut saved = manifest();
    saved["actual_cutoff"] = json!(2);
    let mut writer = start(&db, &saved, fork(&db, parent, 2)).unwrap();
    let child = writer.id();
    writer.publish_fork(2).unwrap();
    let reader = Db::open_read_only(&path).unwrap().unwrap();
    let before = reader.view(child).unwrap();
    assert_eq!(before.head().end, Position(2));
    let stop = StopAt {
        after: 2,
        check: 1,
        at: StopCheck::Waiting,
        reached: 0,
    };
    writer.stop(stop).unwrap();
    writer
        .end_archive(
            "failed",
            "failure",
            None,
            &["one".to_owned(), "two".to_owned()],
            Some(&json!({"tag":"failed","data":[1,2,3]})),
        )
        .unwrap();
    drop(writer);
    assert!(!db.checkpoint().unwrap());
    assert!(!before.info().finished);
    assert!(before.notes(Position(0)..Position(3)).unwrap().is_empty());
    assert!(before.attachments("outputs").unwrap().is_empty());
    assert!(before.attachments("final").unwrap().is_empty());
    verify_copy(&path, parent, child, stop);
    drop(before);
    assert!(db.checkpoint().unwrap());
    fs::copy(&path, standalone.db_path()).unwrap();
    drop(reader);
    drop(db);
    drop(source);
    let before = fs::read(standalone.db_path()).unwrap();
    verify_copy(&standalone.db_path(), parent, child, stop);
    assert_eq!(fs::read(standalone.db_path()).unwrap(), before);
    assert_eq!(fs::read_dir(&standalone.0).unwrap().count(), 1);
}

#[test]
fn process_exit_before_checkpoint_recovers_from_wal() {
    const CHILD_PATH: &str = "RUNVIL_JOURNAL_TEST_EXIT_BEFORE_CHECKPOINT";
    if let Some(path) = env::var_os(CHILD_PATH) {
        let db = Db::open(Path::new(&path)).unwrap();
        let mut writer = start(&db, &manifest(), Origin::Root).unwrap();
        write(&mut writer, 0, "0", "saved", "committed");
        writer
            .end_archive("completed", "ok", None, &[], None)
            .unwrap();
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
    let db = Db::open_existing(&path).unwrap().unwrap();
    let runs = db.list_runs().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Completed);
    assert_eq!(
        db.outputs(runs[0].id.get()).unwrap().unwrap().stores["0"]["saved"],
        b"committed"
    );
    assert!(db.checkpoint().unwrap());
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
