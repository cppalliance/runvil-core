//! Connection-local fault injection at the transaction commit boundary.

use crate::{
    Admission, ArchiveReader, Error, ForkJournal, Journal, Origin, Position, Prefix, SqliteJournal,
    StreamBatch, StreamJournal, StreamWriter,
};
use rusqlite::ffi;
use std::num::NonZeroU32;
use tempfile::TempDir;

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn setup(dir: &TempDir) -> Test<(SqliteJournal, Box<StreamWriter>)> {
    let journal = SqliteJournal::open_or_create(&dir.path().join("journal.db"))?;
    let Admission::New(writer) = journal.admit(&"chat".parse()?, &"turn".parse()?, "input")? else {
        panic!("expected fresh file")
    };
    Ok((journal, writer))
}

fn sync_error() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_IOERR_FSYNC), None)
}

#[cfg(unix)]
#[test]
fn closing_last_wal_handle_keeps_the_next_writer_guarded() -> Test {
    let dir = tempfile::tempdir().map_err(|e| format!("create tempdir: {e}"))?;
    let path = dir.path().join("handoff.db");
    let first = SqliteJournal::open_or_create(&path)?;
    let name = first.0.name.clone().ok_or("missing database name")?;
    assert!(dir.path().join("handoff.db-wal").exists());
    // Pause a second opener between finding a live WAL and doing its first
    // query. The old connection can close and remove both sidecars here.
    let gate = super::operation(None, || super::files::guard_writer_open(&name))?;
    drop(first);
    assert!(!dir.path().join("handoff.db-wal").exists());
    assert!(matches!(
        SqliteJournal::open_read_only(&path),
        Err(Error::Busy(None))
    ));
    drop(gate);
    let reader = SqliteJournal::open_read_only(&path)?;
    assert!(matches!(
        SqliteJournal::open_existing(&path),
        Err(Error::Busy(None))
    ));
    drop(reader);
    SqliteJournal::open_existing(&path)?;
    Ok(())
}

#[test]
fn uncertain_admission_never_exposes_a_reusable_row_id() -> Test {
    let journal = SqliteJournal::memory()?;
    let fail = || -> Test {
        *journal.0.commit_fault.lock().map_err(|_| "fault lock")? = Some(|tx| {
            tx.rollback()?;
            Err(sync_error())
        });
        Ok(())
    };
    fail()?;
    assert!(matches!(
        journal.start("lost"),
        Err(Error::CommitUnknown { run: None, .. })
    ));
    fail()?;
    assert!(matches!(
        journal.begin_archive(Origin::Root, "lost"),
        Err(Error::CommitUnknown { run: None, .. })
    ));
    let stream = "chat".parse()?;
    let key = "lost".parse()?;
    fail()?;
    assert!(matches!(
        journal.admit(&stream, &key, "lost"),
        Err(Error::CommitUnknown { run: None, .. })
    ));
    let root = journal.begin_archive(Origin::Root, "unrelated")?;
    let id = root.id();
    assert_eq!(id.get(), 1);
    assert_eq!(journal.snapshot(id)?.head().input, "unrelated");
    assert!(journal.status(&stream, &key)?.is_none());
    drop(root);
    let prefix = Prefix {
        parent: id,
        revision: journal.runs()?[0].revision.clone(),
        end: Position(0),
    };
    fail()?;
    assert!(matches!(
        journal.begin_archive(Origin::Fork(prefix), "lost fork"),
        Err(Error::CommitUnknown { run: None, .. })
    ));
    assert_eq!(journal.start("other")?.id().get(), 2);
    assert_eq!(journal.runs()?.len(), 1);
    Ok(())
}

#[test]
fn full_sync_failure_never_acknowledges_terminal_commit() -> Test {
    let dir = tempfile::tempdir().map_err(|e| format!("create tempdir: {e}"))?;
    let (journal, mut writer) = setup(&dir)?;
    {
        let db = journal.connection();
        let mode: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        let sync: i64 = db.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
        assert_eq!((mode.as_str(), sync), ("wal", 2));
    }
    *journal.0.commit_fault.lock().map_err(|_| "fault lock")? = Some(|tx| {
        tx.rollback()?;
        Err(sync_error())
    });
    let mut batch = StreamBatch::new("final".parse()?, "done");
    batch.terminal = Some("finished".into());
    batch.private = Some("private".into());
    let run = writer.id();
    let Err(Error::CommitUnknown {
        run: Some(id),
        source,
    }) = writer.commit(&batch)
    else {
        panic!("expected failed sync")
    };
    assert_eq!(run, id);
    assert!(matches!(source.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(e,_)) if e.extended_code.get() == ffi::SQLITE_IOERR_FSYNC));
    drop((writer, journal));
    let reopened = SqliteJournal::open_existing(&dir.path().join("journal.db"))?;
    let _owner = reopened.resume(run)?;
    assert!(reopened.receipt(run, &batch.id)?.is_none());
    let recovery = reopened.snapshot(run)?;
    assert!(recovery.head().terminal.is_none());
    assert!(recovery.head().state.is_none());
    Ok(())
}

#[test]
fn ambiguous_sync_retry_recovers_position_without_rewinding() -> Test {
    let dir = tempfile::tempdir().map_err(|e| format!("create tempdir: {e}"))?;
    let (journal, mut writer) = setup(&dir)?;
    let run = writer.id();
    let prior = StreamBatch::new("first".parse()?, "first");
    let receipt = writer.commit(&prior)?;
    *journal.0.commit_fault.lock().map_err(|_| "fault lock")? = Some(|tx| {
        tx.commit()?;
        Err(sync_error())
    });
    let lost = StreamBatch::new("second".parse()?, "second");
    assert!(matches!(writer.commit(&lost),Err(Error::CommitUnknown {run:Some(id),..}) if id==run));
    drop(writer);
    let mut writer = journal.resume(run)?;
    assert!(matches!(
        writer.commit(&StreamBatch::new("second".parse()?, "changed")),
        Err(Error::Conflict(_))
    ));
    let recovered = writer.commit(&lost)?;
    assert_eq!(journal.receipt(run, &lost.id)?, Some(recovered));
    assert_eq!(writer.commit(&prior)?, receipt);
    writer.commit(&StreamBatch::new("third".parse()?, "third"))?;
    let page = journal
        .reader(&"chat".parse()?)?
        .read(None, NonZeroU32::MAX)?;
    assert_eq!(page.facts.len(), 3);
    Ok(())
}

#[test]
fn disk_full_rolls_back_and_permits_identical_retry() -> Test {
    let dir = tempfile::tempdir().map_err(|e| format!("create tempdir: {e}"))?;
    let (journal, mut writer) = setup(&dir)?;
    let pages: i64 = journal
        .connection()
        .query_row("PRAGMA page_count", [], |r| r.get(0))?;
    journal
        .connection()
        .pragma_update(None, "max_page_count", pages)?;
    let batch = StreamBatch::new("intent".parse()?, "x".repeat(128 * 1024));
    let Err(Error::Storage {
        run: Some(id),
        source,
    }) = writer.commit(&batch)
    else {
        panic!("expected disk full")
    };
    assert_eq!(id, writer.id());
    assert!(matches!(source.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(e,_)) if e.extended_code.get() == ffi::SQLITE_FULL));
    assert!(journal.receipt(writer.id(), &batch.id)?.is_none());
    journal
        .connection()
        .pragma_update(None, "max_page_count", 1024)?;
    writer.commit(&batch)?;
    Ok(())
}

#[test]
fn pending_commit_retains_lease_while_reader_observes_committed_state() -> Test {
    let dir = tempfile::tempdir().map_err(|e| format!("create tempdir: {e}"))?;
    let (journal, mut writer) = setup(&dir)?;
    let run = writer.id();
    let blocker = rusqlite::Connection::open(dir.path().join("journal.db"))?;
    blocker.execute_batch("BEGIN IMMEDIATE")?;
    let batch = StreamBatch::new("one".parse()?, "intent");
    let pending = std::thread::spawn(move || writer.commit(&batch));
    let name = journal.0.name.as_ref().ok_or("missing database name")?;
    assert!(matches!(
        super::claim(&format!("{name}-{}.lck", run.get())),
        Err(super::Failure(Error::Busy(_)))
    ));
    assert!(journal.receipt(run, &"one".parse()?)?.is_none());
    blocker.execute_batch("ROLLBACK")?;
    let receipt = pending.join().map_err(|_| "commit panicked")??;
    let _owner = journal.resume(run)?;
    assert_eq!(journal.receipt(run, &"one".parse()?)?, Some(receipt));
    Ok(())
}

#[test]
fn reject_invalid_page_bounds_and_deleted_cursor_anchor() -> Test {
    let dir = tempfile::tempdir().map_err(|e| format!("create tempdir: {e}"))?;
    let (journal, mut writer) = setup(&dir)?;
    let reader = journal.reader(&"chat".parse()?)?;
    let mut batch = StreamBatch::new("batch".parse()?, "a");
    batch.push("b");
    batch.push("c");
    let receipt = writer.commit(&batch)?;
    for bound in [1_i64, 2, 4] {
        let mut bytes = receipt.first.as_ref().to_vec();
        bytes[24..32].copy_from_slice(&bound.to_be_bytes());
        let invalid = crate::Cursor::try_from(bytes)?;
        assert!(matches!(
            reader.read(Some(&invalid), NonZeroU32::MIN),
            Err(Error::Gap)
        ));
    }
    journal
        .connection()
        .execute("DELETE FROM facts WHERE pos=1", [])?;
    assert!(matches!(
        reader.read(Some(&receipt.first), NonZeroU32::MIN),
        Err(Error::Gap)
    ));
    assert!(matches!(
        journal.receipt(writer.id(), &batch.id),
        Err(Error::Corrupt(_))
    ));
    Ok(())
}

#[test]
fn initialize_rejects_readonly_shm_mapping_before_returning_journal() -> Test {
    let source = tempfile::tempdir().map_err(|e| format!("create source tempdir: {e}"))?;
    let (origin_journal, mut origin_writer) = setup(&source)?;
    origin_writer.commit(&StreamBatch::new("one".parse()?, "live wal frame"))?;
    let dir = tempfile::tempdir().map_err(|e| format!("create target tempdir: {e}"))?;
    let path = dir.path().join("journal.db");
    for suffix in ["", "-wal", "-shm"] {
        std::fs::copy(
            source.path().join(format!("journal.db{suffix}")),
            dir.path().join(format!("journal.db{suffix}")),
        )
        .map_err(|e| format!("copy journal{suffix}: {e}"))?;
    }
    drop((origin_writer, origin_journal));
    let inspector = SqliteJournal::open_read_only(&path)?;
    assert!(inspector.runs()?.is_empty());
    // Canonicalize and strip the Windows verbatim prefix so `winOpenSharedMemory`
    // matches `reader_uri` even when `%TEMP%` contains 8.3 segments, matching
    // inode-keyed sharing on Unix.
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("canonicalize journal: {e}"))?;
    let name = canonical.to_str().ok_or("utf-8 path")?;
    #[cfg(windows)]
    let plain = name.strip_prefix(r"\\?\").unwrap_or(name);
    #[cfg(not(windows))]
    let plain = name;
    let db = rusqlite::Connection::open_with_flags(
        plain,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let result = super::operation(None, || {
        SqliteJournal::initialize(db, Some(name.to_owned()), false)
    });
    assert!(
        matches!(result, Err(Error::Busy(None))),
        "expected Busy(None) on shared readonly_shm mapping, got {result:?}"
    );
    drop(inspector);
    let writable = SqliteJournal::open_existing(&path)?;
    let mut writer = writable.start("after inspector dropped")?;
    writer.commit(&crate::Batch {
        state: Some("ok".into()),
        ..crate::Batch::default()
    })?;
    let blocker = rusqlite::Connection::open(&path)?;
    blocker.execute_batch("BEGIN IMMEDIATE")?;
    let started = std::time::Instant::now();
    let concurrent = SqliteJournal::open_existing(&path)?;
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    blocker.execute_batch("ROLLBACK")?;
    let mut writer = concurrent.start("after external writer")?;
    writer.commit(&crate::Batch {
        state: Some("ready".into()),
        ..crate::Batch::default()
    })?;
    Ok(())
}
