//! Connection-local fault injection at the transaction commit boundary.

use crate::{Batch, Begin, Error, Journal, Result, Writer};
use rusqlite::ffi;
use std::{fs, path::PathBuf};

fn path(test: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "{test}-{}-{}.db",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

async fn setup(test: &str) -> Result<(Journal, Writer, PathBuf)> {
    let file = path(test);
    let journal = Journal::open_or_create(&file).await?;
    let Begin::New(writer) = journal
        .begin("chat".parse()?, "turn".parse()?, "input")
        .await?
    else {
        panic!("expected fresh file")
    };
    Ok((journal, writer, file))
}

fn sync_error() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_IOERR_FSYNC), None)
}

fn remove(file: &std::path::Path) -> Result<()> {
    fs::remove_file(file).map_err(|err| crate::database::io_context("remove", file, &err).into())
}

#[tokio::test]
async fn full_sync_failure_never_acknowledges_terminal_commit() -> Result<()> {
    let (journal, mut writer, file) = setup("journal-sync").await?;
    journal
        .call(|db| {
            let mode: String = db.db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            let sync: i64 = db.db.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
            assert_eq!((mode.as_str(), sync), ("wal", 2));
            db.commit_fault = Some(|tx| {
                tx.rollback()?;
                Err(sync_error())
            });
            Ok(())
        })
        .await?;
    let mut batch = Batch::new("final".parse()?, "done");
    batch.terminal = Some("finished".into());
    batch.private = Some("private".into());
    let run = writer.run();
    let Err(Error::Database(rusqlite::Error::SqliteFailure(error, _))) = writer.commit(batch).await
    else {
        panic!("expected failed sync")
    };
    assert_eq!(error.extended_code.get(), ffi::SQLITE_IOERR_FSYNC);
    drop((writer, journal));
    let reopened = Journal::open_existing(&file).await?;
    let committed = reopened.receipt(run, "final".parse()?).await?.is_some();
    assert!(!committed);
    let recovery = reopened.recover(run).await?;
    assert_eq!(committed, recovery.status.terminal.is_some());
    assert_eq!(committed, recovery.private.is_some());
    drop(reopened);
    remove(&file)?;
    Ok(())
}

#[tokio::test]
async fn ambiguous_sync_retry_recovers_position_without_rewinding() -> Result<()> {
    let (journal, mut writer, file) = setup("journal-ambiguous").await?;
    let prior = Batch::new("first".parse()?, "first");
    let receipt = writer.commit(prior.clone()).await?;
    journal
        .call(|db| {
            db.commit_fault = Some(|tx| {
                tx.commit()?;
                Err(sync_error())
            });
            Ok(())
        })
        .await?;
    let lost = Batch::new("second".parse()?, "second");
    assert!(matches!(
        writer.commit(lost.clone()).await,
        Err(Error::Database(_))
    ));
    assert!(matches!(
        writer
            .commit(Batch::new("second".parse()?, "changed"))
            .await,
        Err(Error::Conflict(_))
    ));
    let recovered = writer.commit(lost).await?;
    assert_eq!(
        journal.receipt(writer.run(), "second".parse()?).await?,
        Some(recovered)
    );
    assert_eq!(writer.commit(prior).await?, receipt);
    writer.commit(Batch::new("third".parse()?, "third")).await?;
    let page = journal
        .read("chat".parse()?, None, std::num::NonZeroU32::MAX)
        .await?;
    assert_eq!(page.facts.len(), 3);
    drop((writer, journal));
    remove(&file)?;
    Ok(())
}

#[tokio::test]
async fn disk_full_rolls_back_and_permits_identical_retry() -> Result<()> {
    let (journal, mut writer, file) = setup("journal-full").await?;
    journal
        .call(|db| {
            let pages: i64 = db.db.query_row("PRAGMA page_count", [], |r| r.get(0))?;
            db.db.pragma_update(None, "max_page_count", pages)?;
            Ok(())
        })
        .await?;
    let batch = Batch::new("intent".parse()?, "x".repeat(128 * 1024));
    let Err(Error::Database(rusqlite::Error::SqliteFailure(error, _))) =
        writer.commit(batch.clone()).await
    else {
        panic!("expected disk full")
    };
    assert_eq!(error.extended_code.get(), ffi::SQLITE_FULL);
    assert!(
        journal
            .receipt(writer.run(), "intent".parse()?)
            .await?
            .is_none()
    );
    journal
        .call(|db| {
            db.db.pragma_update(None, "max_page_count", 1024)?;
            Ok(())
        })
        .await?;
    writer.commit(batch).await?;
    drop((writer, journal));
    remove(&file)?;
    Ok(())
}

#[tokio::test]
async fn cancelled_commit_retains_lease_and_orders_lookup() -> Result<()> {
    use std::task::{Context, Poll, Waker};
    let (journal, mut writer, file) = setup("journal-cancel").await?;
    let reader = Journal::open_read_only(&file).await?;
    let run = writer.run();
    let blocker = rusqlite::Connection::open(&file)?;
    blocker.execute_batch("BEGIN IMMEDIATE")?;
    let mut pending = Box::pin(writer.commit(Batch::new("one".parse()?, "intent")));
    assert!(matches!(
        pending
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop())),
        Poll::Pending
    ));
    drop(pending);
    drop(writer);
    let mut lock = file
        .canonicalize()
        .map_err(|err| crate::database::io_context("canonicalize", &file, &err))?
        .into_os_string();
    lock.push("-1.lck");
    assert!(matches!(
        journal_storage::claim(std::path::Path::new(&lock)),
        Err(fs::TryLockError::WouldBlock)
    ));
    let mut lookup = Box::pin(reader.receipt(run, "one".parse()?));
    assert!(
        lookup
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), &mut lookup)
            .await
            .is_err()
    );
    blocker.execute_batch("ROLLBACK")?;
    assert!(lookup.await?.is_some());
    drop(journal.resume(run).await?);
    drop((journal, reader, blocker));
    remove(&file)?;
    Ok(())
}

#[tokio::test]
async fn reject_invalid_page_bounds_and_deleted_cursor_anchor() -> Result<()> {
    use std::num::NonZeroU32;
    let (journal, mut writer, file) = setup("journal-boundary").await?;
    let stream: crate::Stream = "chat".parse()?;
    let mut batch = Batch::new("batch".parse()?, "a");
    batch.push("b");
    batch.push("c");
    let receipt = writer.commit(batch).await?;
    for bound in [1, 2, 4] {
        let mut invalid = receipt.first.clone();
        invalid.until = Some(bound);
        assert!(matches!(
            journal
                .read(stream.clone(), Some(invalid), NonZeroU32::MIN)
                .await,
            Err(Error::Gap)
        ));
    }
    journal
        .call(|db| {
            db.db.execute("DELETE FROM facts WHERE pos=1", [])?;
            Ok(())
        })
        .await?;
    assert!(matches!(
        journal
            .read(stream, Some(receipt.first), NonZeroU32::MIN)
            .await,
        Err(Error::Gap)
    ));
    assert!(matches!(
        journal.receipt(writer.run(), "batch".parse()?).await,
        Err(Error::Corrupt(_))
    ));
    drop((writer, journal));
    remove(&file)?;
    Ok(())
}
