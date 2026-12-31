//! Archive leases, bounded lineage, publication and durable file inspection.
#![cfg(feature = "sqlite")]

use runvil_journal::{
    AbandonGuard, ArchiveBatch, ArchiveInfo, ArchiveReader, Attachment, Batch, Entry, Error,
    ForkJournal, Journal, Origin, Position, Prefix, SqliteJournal, StreamJournal,
};
use std::fs;

type Test = Result<(), Box<dyn std::error::Error>>;

fn history(values: &[&str], notes: &[&str]) -> ArchiveBatch {
    ArchiveBatch {
        changes: Batch {
            entries: values
                .iter()
                .map(|s| Entry {
                    kind: "event".into(),
                    body: (*s).into(),
                })
                .collect(),
            ..Batch::default()
        },
        notes: notes.iter().map(|s| (*s).into()).collect(),
        ..ArchiveBatch::default()
    }
}

fn prefix(parent: &ArchiveInfo, end: u64) -> Prefix {
    Prefix {
        parent: parent.id,
        revision: parent.revision.clone(),
        end: Position(end),
    }
}

fn attachment(name: &str) -> Attachment {
    Attachment {
        group: "files".into(),
        name: name.into(),
        bytes: name.as_bytes().to_vec(),
    }
}

#[test]
fn only_published_history_is_visible_and_terminal_notes_are_local() -> Test {
    let dir = tempfile::tempdir().expect("create tempdir");
    let path = dir.path().join("archive.db");
    let journal = SqliteJournal::open_or_create(&path)?;
    let another = SqliteJournal::open_existing(&path)?;
    let store: &dyn ForkJournal = &journal;
    let mut root = store.begin_archive(Origin::Root, "root")?;
    let id = root.id();
    assert_eq!(store.runs()?[0].summary, "root");
    assert!(matches!(root.publish_prefix(), Err(Error::Invalid(_))));
    assert!(matches!(
        another.begin_archive(Origin::Root, "busy"),
        Err(Error::Busy(_))
    ));
    assert!(matches!(
        another.abandon(id, AbandonGuard::Selected, "interrupted"),
        Err(Error::Busy(_))
    ));
    assert!(matches!(journal.resume(id), Err(Error::Unknown(_))));
    let mut batch = history(&["a", "b"], &["before"]);
    batch.attachments = vec![attachment("z"), attachment("a")];
    batch.summary = Some("two".into());
    assert_eq!(root.commit(&batch)?, Position(2));
    let old = another.archive(id)?;
    root.commit(&history(&[], &["stop1"]))?;
    let mut seal = history(&[], &["stop2", "stop3"]);
    seal.changes.terminal = Some("done".into());
    assert_eq!(root.commit(&seal)?, Position(2));
    assert!(matches!(root.commit(&batch), Err(Error::Ended(_))));
    assert!(!old.info().finished);
    assert_eq!(old.notes(Position(0)..Position(3))?.len(), 1);
    let view = journal.archive(id)?;
    assert_eq!(view.info().summary, "two");
    assert!(view.info().finished);
    assert_eq!(view.head().terminal.as_deref(), Some("done"));
    assert_ne!(old.info().revision, view.info().revision);
    assert_eq!(
        view.attachments("files")?,
        [attachment("a"), attachment("z")]
    );
    let notes = view.notes(Position(0)..Position(3))?;
    assert_eq!(
        notes
            .iter()
            .map(|n| (n.at.0, n.ordinal, n.body.as_str()))
            .collect::<Vec<_>>(),
        [
            (0, 0, "before"),
            (2, 0, "stop1"),
            (2, 1, "stop2"),
            (2, 2, "stop3")
        ]
    );
    assert_eq!(view.notes(Position(0)..Position(2))?, notes[..1]);
    assert!(view.notes(Position(0)..Position(4)).is_err());
    let selected = prefix(view.info(), 2);
    drop((view, old));
    let mut child = store.begin_archive(Origin::Fork(selected.clone()), "child")?;
    let setup = ArchiveBatch {
        changes: Batch {
            state: Some("setup".into()),
            ..Batch::default()
        },
        attachments: vec![attachment("local")],
        summary: Some("preparing".into()),
        ..ArchiveBatch::default()
    };
    assert_eq!(child.commit(&setup)?, Position(0));
    assert!(child.commit(&history(&["early"], &[])).is_err());
    assert!(child.commit(&history(&[], &["early"])).is_err());
    let before = another.archive(child.id())?;
    assert_eq!(before.info().parent, None);
    assert_eq!(before.head().end, Position(0));
    assert_eq!(before.head().state.as_deref(), Some("setup"));
    assert_eq!(child.publish_prefix()?, Position(2));
    assert!(child.publish_prefix().is_err());
    assert_eq!(child.commit(&history(&["c"], &["local"]))?, Position(3));
    assert!(before.entries(Position(0)..Position(1)).is_err());
    let after = another.archive(child.id())?;
    assert_eq!(after.info().parent, Some(selected));
    assert_eq!(after.attachments("files")?, [attachment("local")]);
    assert_eq!(
        after.entries(Position(0)..Position(3))?,
        history(&["a", "b", "c"], &[]).changes.entries
    );
    let notes = after.notes(Position(0)..Position(4))?;
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[1].body, "local");
    assert_eq!(notes[1].ordinal, 0);
    let earlier = prefix(after.info(), 1);
    drop((before, after, child));
    let mut grandchild = another.begin_archive(Origin::Fork(earlier), "earlier")?;
    grandchild.publish_prefix()?;
    grandchild.commit(&history(&["new"], &[]))?;
    assert_eq!(
        journal
            .snapshot(grandchild.id())?
            .entries(Position(0)..Position(2))?,
        history(&["a", "new"], &[]).changes.entries
    );
    let db = rusqlite::Connection::open(path)?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM facts", [], |r| r.get::<_, i64>(0))?,
        4
    );
    Ok(())
}

#[test]
fn root_admission_rechecks_after_an_independent_writer_interrupts() -> Test {
    let dir = tempfile::tempdir().expect("create tempdir");
    let path = dir.path().join("admission.db");
    let host = SqliteJournal::open_or_create(&path)?;
    assert!(host.runs()?.is_empty());
    let peer = SqliteJournal::open_existing(&path)?;
    let interrupted = peer.begin_archive(Origin::Root, "first")?;
    let id = interrupted.id();
    let inspector = SqliteJournal::open_existing(&path)?;
    drop(interrupted);
    assert!(
        matches!(host.begin_archive(Origin::Root, "race"), Err(Error::Unfinished(run)) if run == id)
    );
    let runs = inspector.runs()?;
    assert_eq!(runs.len(), 1);
    let child = host.begin_archive(Origin::Fork(prefix(&runs[0], 0)), "child")?;
    drop(child);
    peer.abandon(id, AbandonGuard::Selected, "done")?;
    assert!(
        matches!(host.begin_archive(Origin::Root,"blocked by child"),Err(Error::Unfinished(run)) if run != id)
    );
    Ok(())
}

#[test]
fn revision_and_abandonment_are_checked_under_the_lease() -> Test {
    let journal = SqliteJournal::memory()?;
    let mut parent = journal.begin_archive(Origin::Root, "p")?;
    let id = parent.id();
    let initial = journal.runs()?[0].clone();
    parent.commit(&history(&[], &["stop"]))?;
    let noted = journal.runs()?[0].clone();
    assert_ne!(initial.revision, noted.revision);
    parent.commit(&ArchiveBatch {
        summary: Some("updated".into()),
        ..ArchiveBatch::default()
    })?;
    let changed = journal.runs()?[0].clone();
    drop(parent);
    assert!(
        matches!(journal.begin_archive(Origin::Fork(prefix(&noted,0)),"stale"),Err(Error::Changed(run)) if run==id)
    );
    assert!(matches!(
        journal.begin_archive(Origin::Fork(prefix(&changed, 1)), "too far"),
        Err(Error::Invalid(_))
    ));
    let mut child = journal.begin_archive(Origin::Fork(prefix(&changed, 0)), "second")?;
    let child_id = child.id();
    drop(child);
    assert!(
        matches!(journal.abandon(id,AbandonGuard::OnlyUnfinished,"cancel"),Err(Error::Unfinished(other)) if other==child_id)
    );
    journal.abandon(child_id, AbandonGuard::Selected, "cancel")?;
    journal.abandon(id, AbandonGuard::OnlyUnfinished, "abandoned")?;
    assert!(
        matches!(journal.begin_archive(Origin::Fork(prefix(&changed,0)),"stale"),Err(Error::Changed(run)) if run==id)
    );
    let settled = journal.archive(id)?;
    assert_eq!(settled.info().summary, "abandoned");
    assert_eq!(settled.head().terminal.as_deref(), Some("abandoned"));
    assert_eq!(journal.runs()?.len(), 2);
    assert!(matches!(
        journal.abandon(id, AbandonGuard::Selected, "again"),
        Err(Error::Ended(_))
    ));
    let origin = Origin::Fork(prefix(settled.info(), 0));
    drop(settled);
    child = journal.begin_archive(origin, "verify empty")?;
    assert_eq!(child.publish_prefix()?, Position(0));
    assert!(journal.archive(child.id())?.info().parent.is_some());
    Ok(())
}

#[test]
fn failed_verification_never_reveals_parent_records() -> Test {
    let journal = SqliteJournal::memory()?;
    let mut root = journal.begin_archive(Origin::Root, "root")?;
    root.commit(&history(&["not verified"], &["private"]))?;
    drop(root);
    let origin = Origin::Fork(prefix(&journal.runs()?[0], 1));
    let mut child = journal.begin_archive(origin, "failed")?;
    child.commit(&ArchiveBatch {
        changes: Batch {
            terminal: Some("failed".into()),
            state: Some("diagnostic".into()),
            ..Batch::default()
        },
        ..ArchiveBatch::default()
    })?;
    assert!(matches!(child.publish_prefix(), Err(Error::Ended(_))));
    let view = journal.archive(child.id())?;
    assert_eq!(view.info().parent, None);
    assert_eq!(view.head().end, Position(0));
    assert_eq!(view.head().terminal.as_deref(), Some("failed"));
    assert!(view.notes(Position(0)..Position(1))?.is_empty());
    Ok(())
}

#[test]
fn rollback_leaves_owner_and_version_usable() -> Test {
    let dir = tempfile::tempdir().expect("create tempdir");
    let path = dir.path().join("failure.db");
    let journal = SqliteJournal::open_or_create(&path)?;
    let mut root = journal.begin_archive(Origin::Root, "input")?;
    let original = journal.runs()?;
    let db = rusqlite::Connection::open(&path)?;
    db.execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON attachments
                      BEGIN SELECT RAISE(ABORT,'injected'); END;",
    )?;
    let mut seal = history(&["a"], &["stop"]);
    seal.changes.terminal = Some("done".into());
    seal.changes.state = Some("state".into());
    seal.summary = Some("summary".into());
    seal.attachments.push(attachment("output"));
    assert!(matches!(root.commit(&seal),Err(Error::Storage{run: Some(id),..}) if id==root.id()));
    assert_eq!(journal.runs()?, original);
    let before = journal.archive(root.id())?;
    assert!(before.head().state.is_none());
    assert!(before.notes(Position(0)..Position(1))?.is_empty());
    drop(before);
    db.execute_batch("DROP TRIGGER refuse")?;
    root.commit(&seal)?;
    let published = journal.archive(root.id())?;
    assert_eq!(published.attachments("files")?, seal.attachments);
    assert_eq!(published.head().state, seal.changes.state);
    assert_eq!(published.head().terminal, seal.changes.terminal);
    drop(published);
    let mut fork = journal.begin_archive(Origin::Fork(prefix(&journal.runs()?[0], 1)), "fork")?;
    db.execute_batch(
        "CREATE TRIGGER refuse BEFORE UPDATE OF parent ON archives
                      BEGIN SELECT RAISE(ABORT,'injected'); END;",
    )?;
    assert!(matches!(fork.publish_prefix(), Err(Error::Storage { .. })));
    assert_eq!(journal.archive(fork.id())?.head().end, Position(0));
    assert_eq!(journal.runs()?[1].parent, None);
    db.execute_batch("DROP TRIGGER refuse")?;
    assert_eq!(fork.publish_prefix()?, Position(1));
    drop(fork);

    // Multi-table rollback inside `publish_prefix_with` leaves `parent` unpublished on note abort.
    let mut with_note =
        journal.begin_archive(Origin::Fork(prefix(&journal.runs()?[0], 1)), "with-note")?;
    db.execute_batch(
        "CREATE TRIGGER refuse_note BEFORE INSERT ON notes
                      BEGIN SELECT RAISE(ABORT,'injected'); END;",
    )?;
    let cut_batch = ArchiveBatch {
        notes: vec!["boundary".into()],
        attachments: vec![attachment("cut")],
        ..ArchiveBatch::default()
    };
    assert!(matches!(
        with_note.publish_prefix_with(&cut_batch),
        Err(Error::Storage { .. })
    ));
    assert_eq!(journal.archive(with_note.id())?.head().end, Position(0));
    assert_eq!(journal.runs()?[2].parent, None);
    db.execute_batch("DROP TRIGGER refuse_note")?;
    assert_eq!(with_note.publish_prefix_with(&cut_batch)?, Position(1));
    let view = journal.archive(with_note.id())?;
    assert_eq!(view.attachments("files")?, cut_batch.attachments);
    assert_eq!(view.notes(Position(1)..Position(2))?[0].body, "boundary");
    Ok(())
}

#[test]
fn standalone_guard_outlives_clones_and_live_readers_follow_commits() -> Test {
    let source = tempfile::tempdir().expect("create source tempdir");
    let path = source.path().join("source.db");
    let journal = SqliteJournal::open_or_create(&path)?;
    let live = SqliteJournal::open_read_only(&path)?;
    assert!(live.runs()?.is_empty());
    let mut writer = journal.begin_archive(Origin::Root, "root")?;
    writer.commit(&history(&["a"], &[]))?;
    assert_eq!(live.runs()?[0].end, Position(1));
    journal.checkpoint()?;
    let dir = tempfile::tempdir().expect("create tempdir");
    let copy = dir.path().join("standalone #100%.db");
    fs::copy(&path, &copy).expect("copy db");
    let before = fs::read(&copy).expect("read copy");
    let reader = SqliteJournal::open_read_only(&copy)?;
    let clone = reader.clone();
    drop(reader);
    assert!(SqliteJournal::open_existing(&copy).is_err());
    let archive = clone.archive(writer.id())?;
    assert_eq!(archive.entries(Position(0)..Position(1))?[0].body, "a");
    drop(archive);
    drop(clone);
    assert_eq!(fs::read(&copy).expect("read copy after close"), before);
    assert_eq!(fs::read_dir(dir.path()).expect("read dir").count(), 1);
    let reopened = SqliteJournal::open_existing(&copy)?;
    assert_eq!(reopened.runs()?.len(), 1);
    Ok(())
}

#[test]
fn orphan_wal_is_recovered_only_by_writable_open() -> Test {
    let source = tempfile::tempdir().expect("create source tempdir");
    let path = source.path().join("journal.db");
    let journal = SqliteJournal::open_or_create(&path)?;
    let mut writer = journal.begin_archive(Origin::Root, "root")?;
    journal.checkpoint()?;
    writer.commit(&history(&["in WAL"], &[]))?;
    let copy = tempfile::tempdir().expect("create copy tempdir");
    let target = copy.path().join("journal.db");
    fs::copy(&path, &target).expect("copy db");
    fs::copy(
        source.path().join("journal.db-wal"),
        copy.path().join("journal.db-wal"),
    )
    .expect("copy wal");
    assert!(SqliteJournal::open_read_only(&target).is_err());
    assert_eq!(fs::read_dir(copy.path()).expect("read copy dir").count(), 2);
    assert_eq!(
        SqliteJournal::open_existing(&target)?.runs()?[0].end,
        Position(1)
    );
    Ok(())
}

#[test]
fn rejected_wal_databases_keep_uncheckpointed_changes() -> Test {
    let source = tempfile::tempdir().expect("create source tempdir");
    let foreign = rusqlite::Connection::open(source.path().join("other.db"))?;
    foreign.execute_batch(
        "PRAGMA journal_mode=WAL; CREATE TABLE foreign_data(id INTEGER);
         PRAGMA wal_checkpoint(TRUNCATE); INSERT INTO foreign_data VALUES(42);",
    )?;
    for with_index in [false, true] {
        let dir = tempfile::tempdir().expect("create tempdir");
        let path = dir.path().join("other.db");
        let wal = dir.path().join("other.db-wal");
        let shm = dir.path().join("other.db-shm");
        fs::copy(source.path().join("other.db"), &path).expect("copy foreign db");
        fs::copy(source.path().join("other.db-wal"), &wal).expect("copy foreign wal");
        if with_index {
            fs::copy(source.path().join("other.db-shm"), &shm).expect("copy foreign shm");
        }
        let database = fs::read(&path).expect("read foreign db");
        let frames = fs::read(&wal).expect("read foreign wal");
        let index = with_index.then(|| fs::read(&shm).expect("read foreign shm"));
        assert!(!frames.is_empty());
        for attempt in 0..3 {
            match attempt {
                0 => assert!(SqliteJournal::open_read_only(&path).is_err()),
                1 => assert!(matches!(
                    SqliteJournal::open_existing(&path),
                    Err(Error::Corrupt(_))
                )),
                _ => assert!(matches!(
                    SqliteJournal::open_or_create(&path),
                    Err(Error::Corrupt(_))
                )),
            }
            assert!(
                fs::read(&path).expect("read foreign db after attempt") == database,
                "foreign database checkpointed"
            );
            assert!(
                fs::read(&wal).expect("read foreign wal after attempt") == frames,
                "foreign WAL changed"
            );
            assert!(
                fs::read(&shm).ok() == index,
                "foreign WAL index changed on attempt {attempt}"
            );
            assert_eq!(
                fs::read_dir(dir.path()).expect("read foreign dir").count(),
                2 + usize::from(with_index)
            );
        }
    }
    Ok(())
}

#[test]
fn inspection_and_incompatible_opens_preserve_the_original_file() -> Test {
    let dir = tempfile::tempdir().expect("create tempdir");
    let path = dir.path().join("missing.db");
    assert!(SqliteJournal::open_read_only(&path).is_err());
    assert!(SqliteJournal::open_existing(&path).is_err());
    assert!(!path.exists());
    for (name, sql) in [
        ("foreign", "CREATE TABLE foreign_data(id INTEGER)"),
        ("version", "PRAGMA user_version=99"),
        ("previous", "PRAGMA user_version=2"),
        ("application", "PRAGMA application_id=12"),
    ] {
        let foreign = dir.path().join(name);
        if name == "previous" {
            drop(SqliteJournal::open_or_create(&foreign)?);
        }
        rusqlite::Connection::open(&foreign)?.execute_batch(sql)?;
        let original = fs::read(&foreign).expect("read foreign file");
        assert!(matches!(
            SqliteJournal::open_read_only(&foreign),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            SqliteJournal::open_or_create(&foreign),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            SqliteJournal::open_existing(&foreign),
            Err(Error::Corrupt(_))
        ));
        assert_eq!(fs::read(&foreign).expect("re-read foreign file"), original);
    }
    Ok(())
}

#[test]
fn unfinished_runs_lists_active_archives_in_order_without_reading_completed_rows() -> Test {
    use runvil_journal::MemoryJournal;

    let dir = tempfile::tempdir().expect("create tempdir");
    let path = dir.path().join("unfinished.db");
    let sqlite = SqliteJournal::open_or_create(&path)?;
    let memory = MemoryJournal::new();

    for store in [&sqlite as &dyn ForkJournal, &memory as &dyn ForkJournal] {
        let mut first_root = store.begin_archive(Origin::Root, "seed")?;
        let mut seal = history(&["a"], &[]);
        seal.changes.terminal = Some("done".into());
        seal.summary = Some("completed-0".into());
        first_root.commit(&seal)?;
        let parent_info = store.runs()?[0].clone();

        for index in 1..50 {
            let mut fork = store.begin_archive(Origin::Fork(prefix(&parent_info, 1)), "fork")?;
            fork.publish_prefix()?;
            let mut done = ArchiveBatch::default();
            done.changes.terminal = Some("done".into());
            done.summary = Some(format!("completed-{index}"));
            fork.commit(&done)?;
        }
        assert!(store.unfinished_runs()?.is_empty());

        let first = store.begin_archive(Origin::Root, "active-1")?;
        let first_id = first.id();
        drop(first);
        let active_parent = store.unfinished_runs()?[0].clone();
        assert_eq!(active_parent.id, first_id);

        let second = store.begin_archive(Origin::Fork(prefix(&active_parent, 0)), "active-2")?;
        let second_id = second.id();
        drop(second);

        let unfinished = store.unfinished_runs()?;
        assert_eq!(unfinished.len(), 2);
        assert_eq!(unfinished[0].id, first_id);
        assert_eq!(unfinished[0].summary, "active-1");
        assert!(!unfinished[0].finished);
        assert_eq!(unfinished[1].id, second_id);
        assert_eq!(unfinished[1].summary, "active-2");
        assert!(!unfinished[1].finished);
        assert!(first_id.get() < second_id.get());
    }

    // Corrupt a completed fork's selected revision blob so decoding completed rows fails.
    let db = rusqlite::Connection::open(&path)?;
    db.execute("UPDATE archives SET selected = X'' WHERE run = 2", [])?;
    drop(db);

    assert!(matches!(sqlite.runs(), Err(Error::Invalid(_))));
    let reader = SqliteJournal::open_read_only(&path)?;
    assert!(matches!(reader.runs(), Err(Error::Invalid(_))));

    let active_from_writer = sqlite.unfinished_runs()?;
    let active_from_reader = reader.unfinished_runs()?;
    assert_eq!(active_from_writer, active_from_reader);
    assert_eq!(active_from_writer.len(), 2);
    let second_id = active_from_writer[1].id;
    let first_id = active_from_writer[0].id;
    drop(reader);

    sqlite.abandon(second_id, AbandonGuard::Selected, "abandoned")?;
    let remaining = sqlite.unfinished_runs()?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, first_id);
    sqlite.abandon(first_id, AbandonGuard::OnlyUnfinished, "abandoned")?;
    assert!(sqlite.unfinished_runs()?.is_empty());
    Ok(())
}
