use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};

use runvil_journal::{
    Attachment, Head, Prefix, Result as BackendResult, RunId as ArchiveId, RunView,
};

use super::*;
use crate::ForkPoint;

// Fail on the request itself: decoding only the prefix of an unbounded read
// would otherwise pass the same assertions about the selected records.
struct Limited<T> {
    source: T,
    end: Position,
    reads: Arc<AtomicUsize>,
}

fn bounded(db: &Db, end: u64) -> Db {
    Db::from_reader(Arc::new(Limited {
        source: db.clone(),
        end: Position(end),
        reads: Arc::default(),
    }))
}

impl ArchiveReader for Limited<Db> {
    fn runs(&self) -> BackendResult<Vec<ArchiveInfo>> {
        unreachable!("selecting a run must not enumerate all runs")
    }

    fn archive(&self, run: ArchiveId) -> BackendResult<Box<dyn ArchiveView + '_>> {
        Ok(Box::new(Limited {
            source: self.source.reader().archive(run)?,
            end: self.end,
            reads: self.reads.clone(),
        }))
    }
}

impl RunView for Limited<Box<dyn ArchiveView + '_>> {
    fn head(&self) -> &Head {
        self.source.head()
    }

    fn entries(&self, range: Range<Position>) -> BackendResult<Vec<Entry>> {
        assert!(range.end <= self.end, "read beyond cutoff: {range:?}");
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.source.entries(range)
    }
}

impl ArchiveView for Limited<Box<dyn ArchiveView + '_>> {
    fn info(&self) -> &ArchiveInfo {
        self.source.info()
    }

    fn notes(&self, range: Range<Position>) -> BackendResult<Vec<Note>> {
        assert!(range.end <= self.end, "read beyond cutoff: {range:?}");
        self.source.notes(range)
    }

    fn attachments(&self, group: &str) -> BackendResult<Vec<Attachment>> {
        self.source.attachments(group)
    }
}

fn begin(db: &Db, origin: Origin) -> DbWriter {
    let launch = Launch {
        prompt: "entry.md".into(),
        args: "{}".into(),
        model: None,
    };
    let mut manifest = json!({
        "version": 1, "entry": "entry.md", "ready": true,
        "sources": {"entry.md": "## Save"}
    });
    if let Origin::Fork(prefix) = &origin {
        manifest["actual_cutoff"] = json!(prefix.end.0);
    }
    db.begin_archive(
        &launch,
        RunSeed::from_bytes([4; 32]),
        Timestamp::from_unix_millis(10),
        origin,
        &manifest,
    )
    .unwrap()
}

fn child(db: &Db, parent: i64, count: usize) -> DbWriter {
    let selected = db.select_replay(parent, &ForkPoint::Record(count)).unwrap();
    let prefix = Prefix {
        parent: parent.try_into().unwrap(),
        revision: selected.snapshot.revision,
        end: Position(selected.records.len() as u64),
    };
    begin(db, Origin::Fork(prefix))
}

fn event(task: &str, kind: &str) -> Record {
    Record {
        task_id: task.into(),
        task_seq: 0,
        kind: RecordKind::Event,
        effect_id: None,
        payload: json!({"kind": kind, "section": "Save"}),
    }
}

fn record(kind: RecordKind, id: u32, payload: Value) -> Record {
    Record {
        task_id: "0".into(),
        task_seq: id,
        kind,
        effect_id: Some(u64::from(id)),
        payload,
    }
}

fn stop(after: u64, check: u32, reached: u32) -> StopAt {
    StopAt {
        after,
        check,
        at: StopCheck::Waiting,
        reached,
    }
}

fn rejected(db: &Db, run: i64, cut: usize) -> String {
    match db.select_replay(run, &ForkPoint::Record(cut)) {
        Err(JournalError::ForkPointNotFound { detail, .. }) => detail,
        Err(error) => panic!("unexpected error for cut {cut}: {error}"),
        Ok(_) => panic!("accepted unsafe cut {cut}"),
    }
}

#[test]
fn named_and_numeric_cuts_read_only_the_relevant_prefix() {
    let db = Db::memory();
    let mut root = begin(&db, Origin::Root);
    let finish = event("0", "section_finished");
    root.append(0, &finish, None).unwrap();
    root.stop(stop(1, 1, 0)).unwrap();
    root.end_archive("completed", "done", None, &[], None)
        .unwrap();
    let mut writer = child(&db, root.id(), 1);
    writer.publish_fork(1).unwrap();
    let id = writer.id();
    writer
        .append(1, &event("0.1", "section_finished"), None)
        .unwrap();
    writer
        .append(2, &event("0", "section_started"), None)
        .unwrap();
    writer.append(3, &finish, None).unwrap();
    writer.stop(stop(4, 1, 0)).unwrap();
    for seq in 4..131 {
        writer.append(seq, &event("0", "sample"), None).unwrap();
    }

    // A named cut may fetch the rest of its last search page. A numeric
    // cut below must never fetch an entry at or beyond its exact end.
    for (occurrence, end, page_end) in [(0, 1, 1), (2, 4, 7)] {
        let point = ForkPoint::AfterSection {
            section: "Save".into(),
            task_id: Some("0".into()),
            occurrence,
        };
        let selected = bounded(&db, page_end).select_replay(id, &point).unwrap();
        assert_eq!(selected.records.len() as u64, end);
        assert!(selected.stops.is_empty());
    }
    let before = ForkPoint::BeforeSection {
        section: "Save".into(),
        task_id: None,
        occurrence: 1,
    };
    let selected = bounded(&db, 3).select_replay(id, &before).unwrap();
    assert_eq!(selected.records.len(), 2);
    let missing = ForkPoint::BeforeSection {
        section: "unknown".into(),
        task_id: None,
        occurrence: 1,
    };
    assert!(matches!(
        db.select_replay(id, &missing),
        Err(JournalError::ForkPointNotFound { .. })
    ));

    for finished in [false, true] {
        if finished {
            writer
                .end_archive("completed", "done", None, &["mail".into()], None)
                .unwrap();
        }
        for cut in [0, 1, 130] {
            let selected = bounded(&db, cut as u64)
                .select_replay(id, &ForkPoint::Record(cut))
                .unwrap();
            assert_eq!(selected.records.len(), cut);
            assert_eq!(selected.snapshot.info.record_count, 131);
            assert_eq!(selected.snapshot.info.replayed_records, 1);
            assert_eq!(selected.stops.len(), usize::from(cut > 4));
            let setup = selected.manifest.unwrap();
            assert_eq!(setup["sources"]["entry.md"], "## Save");
            assert!(setup.get("unread").is_none());
        }
    }
}

#[test]
fn section_selection_reuses_pages_and_early_event_search_releases_the_snapshot() {
    let db = Db::memory();
    let mut writer = begin(&db, Origin::Root);
    let id = writer.id();
    for seq in 0..256 {
        let kind = if seq == 166 {
            "section_started"
        } else {
            "sample"
        };
        writer.append(seq, &event("0", kind), None).unwrap();
    }
    let reads = Arc::new(AtomicUsize::new(0));
    let paged = Db::from_reader(Arc::new(Limited {
        source: db.clone(),
        end: Position(191),
        reads: reads.clone(),
    }));
    let point = ForkPoint::BeforeSection {
        section: "Save".into(),
        task_id: None,
        occurrence: 1,
    };
    let selected = paged.select_replay(id, &point).unwrap();
    assert_eq!(selected.records.len(), 166);
    assert_eq!(reads.load(Ordering::Relaxed), 8);
    let first = bounded(&db, 1)
        .find_event(id, "0", "sample", |_| {
            writer.append(256, &event("0", "later"), None).unwrap();
            Some(42)
        })
        .unwrap();
    assert_eq!(first, Some(42));
    assert_eq!(db.run_info(id).unwrap().record_count, 257);
}

#[test]
fn unsafe_write_diagnostics_end_at_the_answer_and_reports_keep_details() {
    let db = Db::memory();
    let mut writer = begin(&db, Origin::Root);
    let id = writer.id();
    let write = record(
        RecordKind::Effect,
        1,
        json!({"Vfs":{"store":"0","op":{"Write":{"path":"note.md","contents":"memo"}}}}),
    );
    let detail = json!({"Vfs":"lua"});
    let done = record(RecordKind::Answer, 1, json!({"Vfs":{"Ok":"Unit"}}));
    writer.append(0, &write, Some(&detail)).unwrap();
    writer.append(1, &done, None).unwrap();
    writer.stop(stop(2, 1, 0)).unwrap();
    writer.append(2, &event("0", "cleanup"), None).unwrap();
    writer
        .end_archive("paused", "break", Some(2), &["mail".into()], None)
        .unwrap();

    let prefix = bounded(&db, 2);
    assert!(rejected(&prefix, id, 1).ends_with("nearest safe positions: 0 and 2"));
    assert!(rejected(&prefix, id, 3).contains("breakpoint cancellation tail"));
    assert!(rejected(&prefix, id, 4).contains("cutoff beyond recorded history"));
    let selected = prefix.select_replay(id, &ForkPoint::PauseOrEnd).unwrap();
    assert_eq!(selected.records.len(), 2);
    assert_eq!(selected.records[0].answer.as_ref(), Some(&detail));
    assert!(selected.stops.is_empty());

    let report = bounded(&db, 1)
        .read_report(id, Some(1), true, true)
        .unwrap();
    assert_eq!(report.info, selected.snapshot.info);
    assert_eq!(report.records, selected.records[..1]);
    assert_eq!(report.manifest.unwrap()["unread"], json!(["mail"]));
    assert_eq!(report.outputs.unwrap().stores["0"]["note.md"], b"memo");
    let all = db.read_report(id, Some(usize::MAX), false, false).unwrap();
    assert_eq!(all.records.len(), 3);
    assert!(all.manifest.is_none() && all.outputs.is_none());
}

#[test]
fn diagnostics_stop_at_permanent_errors() {
    let db = Db::memory();
    let mut writer = begin(&db, Origin::Root);
    let call = record(RecordKind::Effect, 1, json!({"ToolCall":{}}));
    let write = record(
        RecordKind::Effect,
        2,
        json!({"Vfs":{"call":1,"op":{"Append":{"path":"x","contents":"!"}}}}),
    );
    let dropped = record(RecordKind::Answer, 2, json!("Dropped"));
    writer.append(0, &call, None).unwrap();
    writer.append(1, &write, None).unwrap();
    writer.append(2, &dropped, None).unwrap();
    writer.stop(stop(3, 1, 0)).unwrap();
    writer.append(3, &event("0", "sample"), None).unwrap();
    let prefix = bounded(&db, 3);
    for cut in 1..=3 {
        let reason = rejected(&prefix, writer.id(), cut);
        assert!(reason.ends_with("nearest safe position: 0"), "{reason}");
        if cut == 3 {
            assert!(reason.contains("uncertain file mutation"), "{reason}");
        }
    }
}

#[test]
fn drop_groups_cross_ancestry_unless_a_stop_separates_them() {
    let db = Db::memory();
    let mut root = begin(&db, Origin::Root);
    for id in 1..=2 {
        let timer = record(RecordKind::Effect, id, json!({"Timer":{"seconds":1.0}}));
        root.append(u64::from(id - 1), &timer, None).unwrap();
    }
    let dropped = |id| record(RecordKind::Answer, id, json!("Dropped"));
    root.append(2, &dropped(1), None).unwrap();
    root.end_archive("canceled", "stop", None, &[], None)
        .unwrap();

    for separated in [false, true] {
        let mut writer = child(&db, root.id(), 3);
        writer.publish_fork(3).unwrap();
        if separated {
            writer.stop(stop(3, 1, 1)).unwrap();
        }
        writer.append(3, &dropped(2), None).unwrap();
        // The probe at position 4 must stop before checking this receipt.
        let receipt = record(RecordKind::Answer, 3, json!({"VfsReceipt":{"Ok":"Done"}}));
        writer.append(4, &receipt, Some(&json!("invalid"))).unwrap();
        if separated {
            let selected = bounded(&db, 4)
                .select_replay(writer.id(), &ForkPoint::Record(3))
                .unwrap();
            assert!(selected.stops.is_empty());
        } else {
            assert!(rejected(&db, writer.id(), 3).ends_with("nearest safe positions: 2 and 4"));
        }
    }
}

#[test]
fn a_drop_probe_does_not_restore_the_next_model_answer() {
    let db = Db::memory();
    let mut writer = begin(&db, Origin::Root);
    let timer = record(RecordKind::Effect, 1, json!({"Timer":{"seconds":1.0}}));
    let chat = record(RecordKind::Effect, 2, json!({"Chat":{}}));
    let dropped = record(RecordKind::Answer, 1, json!("Dropped"));
    let incomplete = record(RecordKind::Answer, 2, json!({"Chat":{"Ok":null}}));
    writer.append(0, &timer, None).unwrap();
    writer.append(1, &chat, None).unwrap();
    writer.append(2, &dropped, None).unwrap();
    writer.append(3, &incomplete, None).unwrap();
    let selected = db
        .select_replay(writer.id(), &ForkPoint::Record(3))
        .unwrap();
    assert_eq!(selected.records.len(), 3);
    assert!(matches!(
        db.select_replay(writer.id(), &ForkPoint::PauseOrEnd),
        Err(JournalError::Corrupt(reason)) if reason.contains("model answer at record 3")
    ));
}

#[test]
fn ordered_stops_change_the_revision_without_moving_the_cut() {
    let db = Db::memory();
    let mut writer = begin(&db, Origin::Root);
    let id = writer.id();
    let first = stop(0, 1, 0);
    let second = stop(0, 3, 0);
    writer.stop(first).unwrap();
    writer.stop(second).unwrap();
    writer.append(0, &event("0", "sample"), None).unwrap();
    let before = db.select_replay(id, &ForkPoint::PauseOrEnd).unwrap();
    writer.stop(stop(1, 1, 0)).unwrap();
    let after = bounded(&db, 1)
        .select_replay(id, &ForkPoint::Record(1))
        .unwrap();
    assert_eq!(after.records, before.records);
    assert_eq!(after.stops, [first, second]);
    assert_eq!(db.stops(id).unwrap(), [first, second, stop(1, 1, 0)]);
    assert_ne!(after.snapshot.revision, before.snapshot.revision);
}

#[test]
fn even_an_empty_fork_requires_publication_before_replay() {
    let db = Db::memory();
    let mut root = begin(&db, Origin::Root);
    root.end_archive("completed", "done", None, &[], None)
        .unwrap();
    let mut writer = child(&db, root.id(), 0);
    let id = writer.id();
    assert!(matches!(
        db.select_replay(id, &ForkPoint::Record(0)),
        Err(JournalError::Corrupt(reason)) if reason.contains("incomplete fork")
    ));
    assert!(
        db.read_report(id, None, false, false)
            .unwrap()
            .records
            .is_empty()
    );
    writer.publish_fork(0).unwrap();
    let selected = db.select_replay(id, &ForkPoint::Record(0)).unwrap();
    assert!(selected.records.is_empty());
    assert_eq!(
        selected.snapshot.info.parent_run_id.unwrap().get(),
        root.id()
    );
}
