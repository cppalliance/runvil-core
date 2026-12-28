use crate::{Error, Result, RunId};
use rusqlite::{Connection, OpenFlags};
use std::{
    collections::HashMap,
    fs::{File, TryLockError},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Weak},
};
use tokio::{sync::Mutex, task::spawn_blocking};

const APPLICATION: i64 = 0x5256_4a4c;
const SCHEMA: &str = "
CREATE TABLE streams(
 name TEXT PRIMARY KEY, generation BLOB UNIQUE NOT NULL CHECK(length(generation)=16),
 head INTEGER NOT NULL DEFAULT 0 CHECK(head>=0)
) STRICT;
CREATE TABLE runs(
 id INTEGER PRIMARY KEY, stream TEXT NOT NULL REFERENCES streams(name),
 submission TEXT NOT NULL, input TEXT NOT NULL, epoch INTEGER NOT NULL DEFAULT 1,
 terminal TEXT, UNIQUE(stream,submission)
) STRICT;
CREATE UNIQUE INDEX active ON runs(stream) WHERE terminal IS NULL;
CREATE TABLE batches(
 run INTEGER NOT NULL REFERENCES runs(id), token TEXT NOT NULL,
 first INTEGER NOT NULL CHECK(first>0), last INTEGER NOT NULL CHECK(last>=first),
 private TEXT, snapshot TEXT, terminal TEXT, PRIMARY KEY(run,token)
) STRICT;
CREATE TABLE facts(
 stream TEXT NOT NULL REFERENCES streams(name), pos INTEGER NOT NULL CHECK(pos>0),
 run INTEGER NOT NULL REFERENCES runs(id), value TEXT NOT NULL,
 PRIMARY KEY(stream,pos)
) STRICT;";

/// A writable journal. Clones share an ordered connection and inspection methods.
#[derive(Clone, Debug)]
pub struct Journal(Reader);

/// Public inspection only. Read-only opens never initialize or migrate a database.
#[derive(Clone, Debug)]
pub struct Reader(Arc<Mutex<Database>>);

impl std::ops::Deref for Journal {
    type Target = Reader;
    fn deref(&self) -> &Reader {
        &self.0
    }
}

#[derive(Debug)]
pub(crate) struct Database {
    pub(crate) db: Connection,
    pub(crate) locks: Locks,
    order: Arc<Mutex<()>>,
    #[cfg(test)]
    pub(crate) commit_fault: Option<fn(rusqlite::Transaction<'_>) -> rusqlite::Result<()>>,
}

// Independently opened handles need the same cancellation barrier. SQLite alone
// cannot order a lookup behind a queued worker that has yet to start its transaction.
fn order(file: Option<&Path>) -> Arc<Mutex<()>> {
    type Orders = HashMap<PathBuf, Weak<Mutex<()>>>;
    static ORDERS: LazyLock<std::sync::Mutex<Orders>> = LazyLock::new(Default::default);
    let Some(path) = file else {
        return Arc::default();
    };
    let mut orders = ORDERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(order) = orders.get(path).and_then(Weak::upgrade) {
        return order;
    }
    orders.retain(|_, order| order.strong_count() > 0);
    let order = Arc::default();
    orders.insert(path.to_owned(), Arc::downgrade(&order));
    order
}

#[derive(Debug)]
pub(crate) struct Locks {
    file: Option<PathBuf>,
    memory: HashMap<RunId, Weak<Option<File>>>,
}

pub(crate) type Lease = Arc<Option<File>>;
impl Locks {
    pub(crate) fn claim(&mut self, id: RunId) -> Result<Lease> {
        if let Some(path) = &self.file {
            let mut lock = path.as_os_str().to_owned();
            lock.push(format!("-{}.lck", id.0));
            return match journal_storage::claim(Path::new(&lock)) {
                Ok(file) => Ok(Arc::new(Some(file))),
                Err(TryLockError::WouldBlock) => Err(Error::Busy(id)),
                Err(TryLockError::Error(e)) => Err(e.into()),
            };
        }
        self.memory.retain(|_, lease| lease.strong_count() > 0);
        if self.memory.contains_key(&id) {
            return Err(Error::Busy(id));
        }
        let lease = Arc::new(None);
        self.memory.insert(id, Arc::downgrade(&lease));
        Ok(lease)
    }
}

impl Reader {
    pub(crate) async fn call<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Database) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        // Acquire before scheduling so a lookup after cancellation queues behind this operation.
        let mut db = self.0.clone().lock_owned().await;
        let guard = db.order.clone().lock_owned().await;
        spawn_blocking(move || {
            let _order = guard;
            work(&mut db)
        })
        .await?
    }
}

fn schema(db: &Connection, create: bool) -> Result<bool> {
    let application: i64 = db.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let mut stmt = db.prepare("SELECT sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'")?;
    let existing = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if create && existing.is_empty() && application == 0 {
        return Ok(false);
    }
    let expected = SCHEMA.split_terminator(';').map(str::trim);
    if application != APPLICATION
        || existing.len() != expected.clone().count()
        || !expected
            .into_iter()
            .all(|sql| existing.iter().any(|s| s == sql))
    {
        return Err(Error::Corrupt("expected complete Host journal schema"));
    }
    Ok(true)
}

pub(crate) fn io_context(op: &str, path: &Path, error: &std::io::Error) -> Error {
    Error::File(std::io::Error::new(
        error.kind(),
        format!("{op} {}: {error}", path.display()),
    ))
}

fn open(path: Option<PathBuf>, create: bool, readonly: bool) -> Result<Reader> {
    let (mut db, file) = if let Some(path) = path {
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            return Err(Error::Corrupt("expected a persistent file path"));
        }
        let path = match path.canonicalize() {
            Ok(resolved) => resolved,
            Err(e) if create && e.kind() == std::io::ErrorKind::NotFound => {
                std::path::absolute(&path).map_err(|err| io_context("resolve", &path, &err))?
            }
            Err(e) => return Err(io_context("canonicalize", &path, &e)),
        };
        // SQLite derives WAL names from paths. Hard links would split both
        // the WAL and the ownership sidecar for the same database.
        #[cfg(unix)]
        if let Ok(info) = path.metadata() {
            use std::os::unix::fs::MetadataExt as _;
            if info.nlink() != 1 {
                return Err(Error::Corrupt("journal must have a single file name"));
            }
        }
        let mut flags = if readonly {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        };
        if create {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
        let db = Connection::open_with_flags(&path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        let canonical = path
            .canonicalize()
            .map_err(|err| io_context("canonicalize", &path, &err))?;
        (db, Some(canonical))
    } else {
        (Connection::open_in_memory()?, None)
    };
    let check = db.transaction()?;
    let initialized = schema(&check, create)?;
    check.commit()?;
    if !readonly && file.is_some() {
        journal_storage::configure_writer(&db)?;
    }
    if !initialized {
        let tx = journal_storage::write(&mut db)?;
        if !schema(&tx, true)? {
            tx.pragma_update(None, "application_id", APPLICATION)?;
            tx.execute_batch(SCHEMA)?;
        }
        tx.commit()?;
    }
    Ok(Reader(Arc::new(Mutex::new(Database {
        db,
        order: order(file.as_deref()),
        #[cfg(test)]
        commit_fault: None,
        locks: Locks {
            file,
            memory: HashMap::new(),
        },
    }))))
}

impl Journal {
    /// Create a journal or open an existing one. Protect the file and its sidecars together.
    ///
    /// # Errors
    /// Returns file, schema or SQLite durability configuration errors.
    pub async fn open_or_create(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_owned();
        spawn_blocking(move || open(Some(path), true, false).map(Self)).await?
    }
    /// Open a writable file without creating it.
    ///
    /// # Errors
    /// Missing files yield [`Error::File`]. Invalid archives fail validation.
    pub async fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_owned();
        spawn_blocking(move || open(Some(path), false, false).map(Self)).await?
    }
    /// Inspect an existing journal.
    ///
    /// # Errors
    /// Returns file or schema errors as for [`Self::open_existing`].
    pub async fn open_read_only(path: impl AsRef<Path>) -> Result<Reader> {
        let path = path.as_ref().to_owned();
        spawn_blocking(move || open(Some(path), false, true)).await?
    }
    /// Create a disposable journal.
    ///
    /// # Errors
    /// Returns SQLite initialization errors.
    pub async fn memory() -> Result<Self> {
        spawn_blocking(|| open(None, true, false).map(Self)).await?
    }
    /// Restrict a clone to public inspection.
    #[must_use]
    pub fn reader(&self) -> Reader {
        self.0.clone()
    }

    /// Try to copy committed WAL pages into the main database.
    ///
    /// # Errors
    /// A busy or failed checkpoint leaves committed outcomes intact.
    pub async fn checkpoint(&self) -> Result<()> {
        self.call(|db| {
            let (busy, total, copied): (i64, i64, i64) =
                db.db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
            if busy != 0 || copied != total {
                return Err(Error::CheckpointBusy);
            }
            Ok(())
        })
        .await
    }
}
