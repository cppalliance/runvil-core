//! SQLite ownership, durability and transaction boundaries.
use crate::{Error, Result, RunId};
use rusqlite::{Connection, Transaction, TransactionBehavior, config::DbConfig};
use std::{
    collections::HashMap,
    fs::{File, TryLockError},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};

mod archive;
#[cfg(test)]
#[path = "durability.rs"]
mod durability;
mod files;
#[path = "read.rs"]
mod read;
mod view;
#[path = "write.rs"]
mod write;

const TIMEOUT: Duration = Duration::from_secs(5);
const APPLICATION: i64 = 0x5256_4a4c;
const VERSION: i64 = 3;
const SCHEMA: &str = "
CREATE TABLE streams(
 name TEXT PRIMARY KEY, generation BLOB UNIQUE NOT NULL CHECK(length(generation)=16),
 head INTEGER NOT NULL DEFAULT 0 CHECK(head>=0)
) STRICT;
CREATE TABLE runs(
 id INTEGER PRIMARY KEY, input TEXT NOT NULL, state TEXT, terminal TEXT,
 size INTEGER NOT NULL DEFAULT 0 CHECK(size>=0), epoch INTEGER NOT NULL DEFAULT 1,
 stream TEXT REFERENCES streams(name), submission TEXT, UNIQUE(stream,submission),
 CHECK((stream IS NULL)=(submission IS NULL))
) STRICT;
CREATE UNIQUE INDEX active ON runs(stream) WHERE terminal IS NULL AND stream IS NOT NULL;
CREATE TABLE batches(
 run INTEGER NOT NULL REFERENCES runs(id), token TEXT NOT NULL,
 first INTEGER NOT NULL CHECK(first>0), last INTEGER NOT NULL CHECK(last>=first),
 private TEXT, snapshot TEXT, terminal TEXT, PRIMARY KEY(run,token)
) STRICT;
CREATE UNIQUE INDEX batch_ends ON batches(run,last);
CREATE TABLE facts(
 run INTEGER NOT NULL REFERENCES runs(id), seq INTEGER NOT NULL CHECK(seq>=0),
 kind TEXT NOT NULL, value TEXT NOT NULL, stream TEXT REFERENCES streams(name), pos INTEGER,
 PRIMARY KEY(run,seq), CHECK((stream IS NULL)=(pos IS NULL)), CHECK(pos>0)
) STRICT;
CREATE UNIQUE INDEX stream_positions ON facts(stream,pos) WHERE stream IS NOT NULL;
CREATE TABLE archives(
 run INTEGER PRIMARY KEY REFERENCES runs(id), summary TEXT NOT NULL,
 revision BLOB NOT NULL DEFAULT (randomblob(16)) CHECK(length(revision)=16),
 parent INTEGER REFERENCES archives(run), selected BLOB,
 inherited INTEGER NOT NULL DEFAULT 0 CHECK(inherited>=0),
 CHECK((parent IS NULL)=(selected IS NULL)), CHECK(parent<run)
) STRICT;
CREATE TABLE notes(
 run INTEGER NOT NULL REFERENCES archives(run), at INTEGER NOT NULL CHECK(at>=0),
 ordinal INTEGER NOT NULL CHECK(ordinal>=0), body TEXT NOT NULL,
 PRIMARY KEY(run,at,ordinal)
) STRICT;
CREATE TABLE attachments(
 run INTEGER NOT NULL REFERENCES archives(run), collection TEXT NOT NULL,
 name TEXT NOT NULL, bytes BLOB NOT NULL, PRIMARY KEY(run,collection,name)
) STRICT;";

/// Durable SQLite storage. The Host chooses which thread performs blocking I/O.
#[derive(Clone, Debug)]
pub struct SqliteJournal(Arc<Store>);

/// Trusted archive inspection. Clones share the standalone guard or live WAL handle.
#[derive(Clone, Debug)]
pub struct SqliteReader(Arc<files::Inspection>);

type Lease = Arc<Option<File>>;

#[cfg(test)]
type CommitFault = fn(Transaction<'_>) -> rusqlite::Result<()>;

#[derive(Debug)]
struct Store {
    db: Mutex<Connection>,
    name: Option<String>,
    leases: Mutex<HashMap<Option<RunId>, Weak<Option<File>>>>,
    #[cfg(test)]
    commit_fault: Mutex<Option<CommitFault>>,
}

// Keep backend error conversions private. Attach the run ID at the operation
// boundary, including for SQLite failures deep inside a read or write.
type Sql<T> = std::result::Result<T, Failure>;

struct Failure(Error);

fn number(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

fn sql_number(value: u64) -> Sql<i64> {
    Ok(i64::try_from(value).map_err(|_| Error::Invalid("SQLite position overflow".into()))?)
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self(error)
    }
}

#[derive(Debug)]
struct IoContext {
    context: String,
    source: std::io::Error,
}

impl std::fmt::Display for IoContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.context, self.source)
    }
}

impl std::error::Error for IoContext {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn io_err(op: &str, path: impl AsRef<Path>, source: std::io::Error) -> Failure {
    Failure(Error::Storage {
        run: None,
        source: Box::new(IoContext {
            context: format!("{op} {}", path.as_ref().display()),
            source,
        }),
    })
}

impl From<rusqlite::Error> for Failure {
    fn from(source: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode;
        Self(match source.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Error::Busy(None),
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
                Error::Corrupt(source.to_string())
            }
            _ => Error::Storage {
                run: None,
                source: Box::new(source),
            },
        })
    }
}

fn operation<T>(run: Option<RunId>, work: impl FnOnce() -> Sql<T>) -> Result<T> {
    work().map_err(|Failure(error)| match error {
        Error::Storage { run: None, source } => Error::Storage { run, source },
        Error::Busy(None) => Error::Busy(run),
        other => other,
    })
}

fn schema(db: &Connection, create: bool) -> Sql<bool> {
    let application: i64 = db.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let mut stmt = db.prepare("SELECT sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'")?;
    let existing = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if create
        && existing.is_empty()
        && application == 0
        && version == 0
        && db.query_row("SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
            r.get::<_, bool>(0)
        })?
    {
        return Ok(false);
    }
    let expected = SCHEMA.split_terminator(';').map(str::trim);
    if application != APPLICATION
        || version != VERSION
        || existing.len() != expected.clone().count()
        || !expected
            .into_iter()
            .all(|sql| existing.iter().any(|s| s == sql))
    {
        return Err(Error::Corrupt("expected complete Runvil journal schema".into()).into());
    }
    Ok(true)
}

fn lock_error(op: &str, path: impl AsRef<Path>, error: TryLockError) -> Failure {
    match error {
        TryLockError::WouldBlock => Error::Busy(None).into(),
        TryLockError::Error(source) => io_err(op, path, source),
    }
}

fn claim(name: &str) -> Sql<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(name)
        .map_err(|e| io_err("open lock file", name, e))?;
    file.try_lock()
        .map_err(|e| lock_error("lock file", name, e))?;
    Ok(file)
}

impl SqliteJournal {
    /// Create a journal or open an existing one. Protect the file and its sidecars together.
    ///
    /// # Errors
    /// Returns file, schema or SQLite durability configuration errors.
    pub fn open_or_create(path: &Path) -> Result<Self> {
        operation(None, || files::open(path, true))
    }

    /// Open a writable file without creating it.
    ///
    /// # Errors
    /// Missing files yield [`Error::Storage`]. Invalid archives fail validation.
    pub fn open_existing(path: &Path) -> Result<Self> {
        operation(None, || files::open(path, false))
    }

    /// Inspect an existing journal.
    ///
    /// # Errors
    /// Returns file or schema errors as for [`Self::open_existing`].
    pub fn open_read_only(path: &Path) -> Result<SqliteReader> {
        operation(None, || files::inspect(path))
    }

    /// Create a disposable journal.
    ///
    /// # Errors
    /// Returns SQLite initialization errors.
    pub fn memory() -> Result<Self> {
        operation(None, || {
            Self::initialize(Connection::open_in_memory()?, None, true)
        })
    }

    fn initialize(mut db: Connection, name: Option<String>, create: bool) -> Sql<Self> {
        db.busy_timeout(TIMEOUT)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON")?;
        // SQLite normally checkpoints and deletes the WAL when its last
        // writable handle closes, even after a read-only schema query.
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        let initialized = match db
            .transaction()
            .map_err(Failure::from)
            .and_then(|tx| schema(&tx, create))
        {
            Ok(initialized) => initialized,
            Err(Failure(Error::Storage { source, .. }))
                if name.is_some()
                    && source
                        .downcast_ref::<rusqlite::Error>()
                        .and_then(rusqlite::Error::sqlite_error_code)
                        == Some(rusqlite::ErrorCode::ReadOnly)
                    && !db.is_readonly(rusqlite::MAIN_DB)? =>
            {
                return Err(Error::Busy(None).into());
            }
            Err(err) => return Err(err),
        };
        if name.is_some() {
            let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
            db.execute_batch("PRAGMA synchronous=FULL")?;
            let sync: i64 = db.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
            if mode != "wal" || sync != 2 || db.is_readonly(rusqlite::MAIN_DB)? {
                return Err(Error::Corrupt(format!(
                    "expected writable WAL with synchronous=2, got mode={mode}, synchronous={sync}"
                ))
                .into());
            }
            // An earlier read-only WAL inspector in this process leaves the
            // shared index mapping read-only while `is_readonly` stays false.
            // Probe write capability with `Duration::ZERO` so read-only WAL/SHM
            // errors report `Error::Busy`, while plain `SQLITE_BUSY` means
            // `sqlite3WalBeginWriteTransaction` passed the read-only check.
            db.busy_timeout(Duration::ZERO)?;
            let probe = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .and_then(Transaction::rollback);
            db.busy_timeout(TIMEOUT)?;
            match probe {
                Ok(()) => {}
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.code == rusqlite::ErrorCode::ReadOnly =>
                {
                    return Err(Error::Busy(None).into());
                }
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.extended_code.get() == rusqlite::ffi::SQLITE_BUSY => {}
                Err(err) => return Err(err.into()),
            }
        }
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
        if !initialized {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !schema(&tx, true)? {
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "application_id", APPLICATION)?;
                tx.pragma_update(None, "user_version", VERSION)?;
            }
            tx.commit()?;
        }
        Ok(Self(Arc::new(Store {
            db: Mutex::new(db),
            name,
            leases: Mutex::default(),
            #[cfg(test)]
            commit_fault: Mutex::default(),
        })))
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        self.0
            .db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lease(&self, run: Option<RunId>) -> Sql<Lease> {
        if let Some(name) = &self.0.name {
            let lock = run.map_or_else(
                || format!("{name}-lck"),
                |id| format!("{name}-{}.lck", id.get()),
            );
            return Ok(Arc::new(Some(claim(&lock)?)));
        }
        let mut leases = self
            .0
            .leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        leases.retain(|_, lease| lease.strong_count() > 0);
        if leases.contains_key(&run) {
            return Err(Error::Busy(run).into());
        }
        let lease = Arc::new(None);
        leases.insert(run, Arc::downgrade(&lease));
        Ok(lease)
    }

    // Take write ownership before checking any precondition. Keep the lease
    // (including a newly admitted writer) alive through COMMIT. Only a run
    // known before the transaction is safe to report if COMMIT fails: SQLite
    // can reuse a rolled-back insertion's row ID on the next admission.
    fn write<T>(
        &self,
        known: Option<RunId>,
        change: impl FnOnce(&Transaction<'_>) -> Sql<T>,
    ) -> Result<T> {
        operation(known, || {
            let mut db = self.connection();
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = change(&tx)?;
            #[cfg(test)]
            let committed = match self
                .0
                .commit_fault
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                Some(fault) => fault(tx),
                None => tx.commit(),
            };
            #[cfg(not(test))]
            let committed = tx.commit();
            committed.map_err(|source| Error::CommitUnknown {
                run: known,
                source: Box::new(source),
            })?;
            Ok(value)
        })
    }

    fn read<T>(
        &self,
        known: Option<RunId>,
        query: impl FnOnce(&Connection) -> Sql<T>,
    ) -> Result<T> {
        operation(known, || {
            if let Some(name) = &self.0.name {
                let mut db = files::reader(name, false)?;
                query(&*db.transaction()?)
            } else {
                query(&self.connection())
            }
        })
    }

    /// Try to copy committed WAL pages into the main database.
    ///
    /// # Errors
    /// [`Error::Busy`] leaves committed outcomes intact. Retry the checkpoint.
    pub fn checkpoint(&self) -> Result<()> {
        if self.0.name.is_none() {
            return Ok(());
        }
        operation(None, || {
            let db = self.connection();
            let result: (i64, i64, i64) =
                db.query_row("PRAGMA main.wal_checkpoint(TRUNCATE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
            match result {
                (0, 0, 0) => Ok(()),
                (1, _, _) => Err(Error::Busy(None).into()),
                _ => Err(Error::Corrupt(format!("unexpected checkpoint result {result:?}")).into()),
            }
        })
    }
}
