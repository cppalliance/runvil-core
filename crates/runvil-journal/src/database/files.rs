//! File identity, writer bootstrap and standalone read-only protection.

use super::{Error, Sql, SqliteJournal, SqliteReader, TIMEOUT, io_err, schema};
use rusqlite::{Connection, OpenFlags, config::DbConfig};
use std::{
    fs, io,
    path::Path,
    sync::{Arc, Mutex},
};

fn canonical(path: &Path, create: bool) -> Sql<String> {
    if path.as_os_str().is_empty() || path == Path::new(":memory:") {
        return Err(Error::Invalid("expected a persistent journal path".into()).into());
    }
    let path = match path.canonicalize() {
        Ok(resolved) => resolved,
        Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
            std::path::absolute(path).map_err(|err| io_err("resolve path", path, err))?
        }
        Err(e) => return Err(io_err("resolve path", path, e)),
    };
    if let Ok(info) = path.metadata() {
        if !info.is_file() {
            return Err(Error::Invalid("expected a regular journal file".into()).into());
        }
        // Aliases would give a single database different WAL and lease names.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if info.nlink() != 1 {
                return Err(Error::Invalid("journal must have a single file name".into()).into());
            }
        }
    }
    Ok(path
        .into_os_string()
        .into_string()
        .map_err(|_| Error::Invalid("journal path must be UTF-8".into()))?)
}

pub(super) fn open(path: &Path, create: bool) -> Sql<SqliteJournal> {
    let name = canonical(path, create)?;
    // Probe before creating any lock or WAL sidecars. The writer rechecks
    // the schema on its own connection after acquiring the bootstrap gate.
    if Path::new(&name)
        .try_exists()
        .map_err(|e| io_err("check journal path", &name, e))?
        && fs::metadata(&name)
            .map_err(|e| io_err("stat journal", &name, e))?
            .len()
            != 0
    {
        probe(&name, create)?;
    }
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let db = Connection::open_with_flags(&name, flags)?;
    // SQLite may retry a refused read-write open in read-only mode.
    if db.is_readonly(rusqlite::MAIN_DB)? {
        return Err(io_err(
            "open journal",
            &name,
            io::Error::from(io::ErrorKind::PermissionDenied),
        ));
    }
    let name = canonical(Path::new(&name), false)?;
    #[cfg(not(windows))]
    let _opening = guard_writer_open(&name)?;
    SqliteJournal::initialize(db, Some(name), create)
}

fn probe(name: &str, create: bool) -> Sql<()> {
    if sidecar_exists(name, "wal")? && !sidecar_exists(name, "shm")? {
        // A detached WAL can contain the schema itself. Exclusive mode lets
        // SQLite validate it using a private index, without creating a shared
        // index for a foreign database. WAL locking mode sticks to a handle,
        // so reopen normally only after the schema is accepted.
        let mut db = Connection::open_with_flags(
            name,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        db.busy_timeout(TIMEOUT)?;
        db.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA locking_mode=EXCLUSIVE",
        )?;
        schema(&*db.transaction()?, create)?;
    } else if !sidecar_exists(name, "journal")? {
        let _guard = validate_reader(name, create)?;
    }
    Ok(())
}

#[derive(Debug)]
pub(super) struct Inspection {
    // Keep a live database open across views, even after the last writer closes.
    _anchor: Mutex<Connection>,
    name: String,
    standalone: Option<fs::File>,
}

impl Inspection {
    pub(super) fn connect(&self) -> Sql<Connection> {
        reader(&self.name, self.standalone.is_some())
    }
}

pub(super) fn inspect(path: &Path) -> Sql<SqliteReader> {
    let name = canonical(path, false)?;
    if fs::metadata(&name)
        .map_err(|e| io_err("stat journal", &name, e))?
        .len()
        == 0
    {
        return Err(Error::Corrupt("empty journal file".into()).into());
    }
    let (db, standalone) = validate_reader(&name, false)?;
    Ok(SqliteReader(Arc::new(Inspection {
        _anchor: Mutex::new(db),
        name,
        standalone,
    })))
}

fn validate_reader(name: &str, create: bool) -> Sql<(Connection, Option<fs::File>)> {
    // Immutable SQLite connections skip locking and ignore WAL frames. Check
    // the sidecars again after locking to close the race with writer startup.
    let standalone = if live_wal(name)? {
        None
    } else {
        let guard = guard_standalone(name)?;
        if live_wal(name)? {
            return Err(Error::Busy(None).into());
        }
        Some(guard)
    };
    let mut db = reader(name, standalone.is_some())?;
    schema(&*db.transaction()?, create)?;
    Ok((db, standalone))
}

pub(super) fn reader(name: &str, immutable: bool) -> Sql<Connection> {
    // SQLite otherwise opens the WAL index read-write even on a read-only
    // connection and can rebuild a detached index on the first query.
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_URI;
    let option = if immutable {
        "immutable=1"
    } else {
        "readonly_shm=1"
    };
    let db = Connection::open_with_flags(reader_uri(name, option), flags)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    db.busy_timeout(TIMEOUT)?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF")?;
    Ok(db)
}

fn sidecar_exists(name: &str, suffix: &str) -> Sql<bool> {
    let path = format!("{name}-{suffix}");
    Path::new(&path)
        .try_exists()
        .map_err(|e| io_err("check sidecar", &path, e))
}

fn live_wal(name: &str) -> Sql<bool> {
    let wal = sidecar_exists(name, "wal")?;
    if wal != sidecar_exists(name, "shm")? || sidecar_exists(name, "journal")? {
        return Err(Error::Corrupt(
            "incomplete WAL or rollback journal, open for recovery before inspection".into(),
        )
        .into());
    }
    Ok(wal)
}

#[cfg(windows)]
fn guard_standalone(name: &str) -> Sql<fs::File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_SHARE_READ: u32 = 1;
    fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(name)
        .map_err(|e| io_err("open journal", name, e))
}

#[cfg(not(windows))]
fn guard_standalone(name: &str) -> Sql<fs::File> {
    let file = fs::File::open(name).map_err(|e| io_err("open journal", name, e))?;
    file.try_lock_shared()
        .map_err(|e| super::lock_error("lock journal", name, e))?;
    // Probe the writer handoff without creating a file.
    let gate = format!("{name}-open");
    match fs::File::open(&gate) {
        Ok(opening) => opening
            .try_lock_shared()
            .map_err(|e| super::lock_error("lock writer gate", &gate, e))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_err("open writer gate", &gate, error)),
    }
    Ok(file)
}

#[cfg(not(windows))]
pub(super) fn guard_writer_open(name: &str) -> Sql<fs::File> {
    // Hold the gate before relying on a live WAL: the last connection can
    // delete it before our first query. An independent gate also permits
    // opening another connection while an archive writer owns its lease.
    let gate = format!("{name}-open");
    let opening = if sidecar_exists(name, "wal")? {
        let opening = super::claim(&gate)?;
        if sidecar_exists(name, "wal")? {
            return Ok(opening);
        }
        Some(opening)
    } else {
        None
    };
    // A standalone reader might already own the database. Check before
    // creating any sidecar. macOS requires releasing this inode lock before
    // SQLite's first query, so hand off to the gate while still holding it.
    let file = fs::File::options()
        .read(true)
        .write(true)
        .open(name)
        .map_err(|e| io_err("open journal for lock", name, e))?;
    file.try_lock()
        .map_err(|e| super::lock_error("lock journal", name, e))?;
    match opening {
        Some(opening) => Ok(opening),
        None => super::claim(&gate),
    }
}

fn reader_uri(name: &str, option: &str) -> String {
    #[cfg(windows)]
    let name = if let Some(unc) = name.strip_prefix(r"\\?\UNC\") {
        format!("////{}", unc.replace('\\', "/"))
    } else {
        format!(
            "/{}",
            name.strip_prefix(r"\\?\")
                .unwrap_or(name)
                .replace('\\', "/")
        )
    };
    let escaped = name
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23");
    format!("file:{escaped}?{option}")
}
