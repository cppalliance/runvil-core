//! Shared SQLite mechanics. Archive identity and migration belong to the caller.

use rusqlite::{Connection, Result, Transaction, TransactionBehavior};

/// Keep the returned sidecar handle alive through the final database operation.
///
/// # Errors
/// Distinguishes another owner from a filesystem failure.
pub fn claim(path: &std::path::Path) -> std::result::Result<std::fs::File, std::fs::TryLockError> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(std::fs::TryLockError::Error)?;
    file.try_lock()?;
    Ok(file)
}

/// Configure each file writer, including secondary connections.
///
/// # Errors
/// Returns an error if SQLite refuses the requested durability policy.
pub fn configure_writer(db: &Connection) -> Result<()> {
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON")?;
    let sync: i64 = db.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
    if mode != "wal" || sync != 2 || db.is_readonly(rusqlite::MAIN_DB)? {
        return Err(rusqlite::Error::InvalidParameterName(format!(
            "expected writable WAL with synchronous=2, got mode={mode}, synchronous={sync}"
        )));
    }
    Ok(())
}

/// Acquire SQLite write ownership before reading a precondition.
///
/// # Errors
/// Returns SQLite lock and transaction errors.
pub fn write(db: &mut Connection) -> Result<Transaction<'_>> {
    db.transaction_with_behavior(TransactionBehavior::Immediate)
}
