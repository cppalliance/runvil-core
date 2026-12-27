//! Run-local archives. The manifest never embeds the indexed source bodies.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use runvil_harness::RunSeed;
use runvil_types::Timestamp;
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension as _, TransactionBehavior, params,
};
use serde_json::{Map, Value};

use super::{
    BUSY_TIMEOUT, Db, DbTarget, HAS_WALL_START, SELECT_TABLES, TABLES, UPDATE_RUN_ENDED,
    history_counts, now_ms, record_row, utf8,
};
use crate::error::JournalError;
use crate::inspect::{MaterializedFiles, Materializer};
use crate::journal::Launch;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS run_manifests (
    run_id INTEGER PRIMARY KEY REFERENCES runs (run_id),
    metadata TEXT NOT NULL,
    source_count INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS run_sources (
    run_id INTEGER NOT NULL REFERENCES run_manifests (run_id),
    name TEXT NOT NULL,
    source TEXT NOT NULL,
    PRIMARY KEY (run_id, name)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS run_snapshots (
    run_id INTEGER PRIMARY KEY REFERENCES runs (run_id),
    unread TEXT NOT NULL,
    failure TEXT,
    vfs_unavailable TEXT NOT NULL,
    file_count INTEGER NOT NULL,
    record_count INTEGER NOT NULL,
    stop_count INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS run_outputs (
    run_id INTEGER NOT NULL REFERENCES run_snapshots (run_id),
    chain TEXT NOT NULL,
    path TEXT NOT NULL,
    contents BLOB NOT NULL,
    PRIMARY KEY (run_id, chain, path)
) WITHOUT ROWID;
";

fn has_schema(conn: &Connection) -> Result<bool, JournalError> {
    let tables: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name IN \
         ('run_manifests', 'run_sources', 'run_snapshots', 'run_outputs')",
        [],
        |row| row.get(0),
    )?;
    match tables {
        0 => Ok(false),
        4 => Ok(true),
        _ => Err(JournalError::Corrupt(
            "incomplete archive schema".to_owned(),
        )),
    }
}

pub(super) fn ensure_schema(conn: &mut Connection) -> Result<(), JournalError> {
    if !has_schema(conn)? {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA)?;
        tx.commit()?;
    }
    Ok(())
}

impl Db {
    pub(crate) fn open_read_only(path: &Path) -> Result<Option<Db>, JournalError> {
        if path == Path::new(":memory:") {
            return Ok(None);
        }
        match fs::metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(meta) if !meta.is_file() => {
                return Err(JournalError::Io {
                    context: "open read-only journal".to_owned(),
                    source: io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file"),
                });
            }
            Ok(meta) if meta.len() == 0 => return Ok(None),
            Ok(_) => {}
        }
        let path = fs::canonicalize(path).map_err(|source| JournalError::Io {
            context: format!("resolve journal path {}", path.display()),
            source,
        })?;
        let name = utf8(&path)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        // Immutable SQLite connections skip locking and ignore WAL frames.
        // Only use one under a lifetime guard, and recheck the sidecars after
        // acquiring it: a writer could have opened since the first check.
        let (conn, standalone) = if live_wal(name)? {
            (Connection::open_with_flags(name, flags)?, None)
        } else {
            let guard = guard_standalone(name)?;
            if live_wal(name)? {
                return Err(JournalError::InUse);
            }
            let conn = Connection::open_with_flags(
                immutable_uri(name),
                flags | OpenFlags::SQLITE_OPEN_URI,
            )?;
            (conn, Some(Arc::new(guard)))
        };
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;
        if conn.query_row(SELECT_TABLES, [], |row| row.get::<_, i64>(0))? != TABLES {
            return Ok(None);
        }
        let wall_start = conn.query_row(HAS_WALL_START, [], |row| row.get(0))?;
        Ok(Some(Db {
            target: DbTarget::ReadOnly {
                wall_start,
                _standalone: standalone,
            },
            conn: Arc::new(Mutex::new(conn)),
        }))
    }

    pub(crate) fn begin_archive(
        &mut self,
        launch: &Launch,
        seed: RunSeed,
        started_at: Timestamp,
        parent_run_id: Option<i64>,
        replayed_records: u64,
        manifest: &Value,
    ) -> Result<i64, JournalError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = Self::insert_run(
            &tx,
            launch,
            seed,
            started_at,
            parent_run_id,
            replayed_records,
        )?;
        write_manifest(&tx, run, manifest)?;
        tx.commit()?;
        Ok(run)
    }

    pub(crate) fn set_manifest(&mut self, run: i64, manifest: &Value) -> Result<(), JournalError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if ended(&tx, run)? {
            return Err(JournalError::RunEnded(run));
        }
        write_manifest(&tx, run, manifest)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn manifest(&self, run: i64) -> Result<Option<Value>, JournalError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let finished = ended(&tx, run)?;
        if !has_schema(&tx)? {
            return Ok(None);
        }
        let Some((metadata, count)) = tx
            .query_row(
                "SELECT metadata, source_count FROM run_manifests WHERE run_id = ?1",
                [run],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let mut fields: Map<String, Value> = serde_json::from_str(&metadata)?;
        let mut sources = Map::new();
        {
            let mut stmt =
                tx.prepare("SELECT name, source FROM run_sources WHERE run_id = ?1 ORDER BY name")?;
            let mut rows = stmt.query([run])?;
            while let Some(row) = rows.next()? {
                sources.insert(row.get(0)?, Value::String(row.get(1)?));
            }
        }
        if sql_size(sources.len())? != count || fields.contains_key("sources") {
            return Err(JournalError::Corrupt(format!(
                "inconsistent sources for run {run}"
            )));
        }
        fields.insert("sources".to_owned(), Value::Object(sources));
        validate_manifest(&fields)?;
        if finished {
            let (unread, failure, unavailable, expected_records, expected_stops) = tx
                .query_row(
                    "SELECT unread, failure, vfs_unavailable, record_count, stop_count \
                     FROM run_snapshots WHERE run_id = ?1",
                    [run],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                        ))
                    },
                )
                .optional()?
                .ok_or_else(|| missing_snapshot(run))?;
            // Removing whole effect/answer pairs can leave a gap-free, balanced
            // prefix. Reject that prefix before it can select live execution.
            let (records, stops) = history_counts(&tx, run)?;
            if (records, stops) != (expected_records, expected_stops) {
                return Err(JournalError::Corrupt(format!(
                    "run {run} history differs from its snapshot: expected records={expected_records}, stops={expected_stops}; found records={records}, stops={stops}"
                )));
            }
            fields.insert(
                "unread".to_owned(),
                Value::from(serde_json::from_str::<Vec<String>>(&unread)?),
            );
            fields.insert(
                "failure".to_owned(),
                failure
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?
                    .unwrap_or(Value::Null),
            );
            fields.insert(
                "vfs_unavailable".to_owned(),
                Value::from(serde_json::from_str::<Vec<String>>(&unavailable)?),
            );
        }
        Ok(Some(Value::Object(fields)))
    }

    pub(crate) fn end_archive(
        &mut self,
        run: i64,
        status: &str,
        result: &str,
        paused_at_seq: Option<usize>,
        unread: &[String],
        failure: Option<&Value>,
    ) -> Result<(), JournalError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cutoff = paused_at_seq.map(sql_size).transpose()?;
        if tx.execute(
            UPDATE_RUN_ENDED,
            params![run, now_ms(), status, result, cutoff],
        )? == 0
        {
            return Err(JournalError::RunEnded(run));
        }
        let mut materializer = Materializer::default();
        {
            // Stream compact records. Large request/answer details are irrelevant
            // to store reconstruction and need not be loaded at shutdown.
            let mut stmt = tx.prepare(
                "SELECT task_id, task_seq, kind, effect_id, payload, NULL, seq \
                 FROM records WHERE run_id = ?1 ORDER BY seq LIMIT ?2",
            )?;
            let mut rows = stmt.query(params![run, cutoff.unwrap_or(-1)])?;
            let mut index = 0;
            while let Some(row) = rows.next()? {
                materializer.push(&record_row(row, index)?)?;
                index += 1;
            }
            if paused_at_seq.is_some_and(|cut| index != cut) {
                return Err(JournalError::Corrupt(format!(
                    "pause beyond the end of run {run}"
                )));
            }
        }
        let (files, unavailable) = materializer.finish()?;
        let count = files.vfs.len() + files.stores.values().map(BTreeMap::len).sum::<usize>();
        // The clean pause cutoff limits only the exported files. The snapshot
        // accounts for the whole committed history, including the stop tail.
        let (records, stops) = history_counts(&tx, run)?;
        tx.execute(
            "INSERT INTO run_snapshots \
             (run_id, unread, failure, vfs_unavailable, file_count, record_count, stop_count) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                run,
                serde_json::to_string(unread)?,
                failure.map(serde_json::to_string).transpose()?,
                serde_json::to_string(&unavailable)?,
                sql_size(count)?,
                records,
                stops,
            ],
        )?;
        {
            // A chain identifier is always nonempty. The empty key is reserved
            // for evidence of tool writes, separate from all private stores.
            let mut stmt = tx.prepare(
                "INSERT INTO run_outputs (run_id, chain, path, contents) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (chain, entries) in files
                .stores
                .iter()
                .map(|(chain, entries)| (chain.as_str(), entries))
                .chain([("", &files.vfs)])
            {
                for (path, bytes) in entries {
                    stmt.execute(params![run, chain, path, bytes])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn outputs(&self, run: i64) -> Result<Option<MaterializedFiles>, JournalError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        if !ended(&tx, run)? || !has_schema(&tx)? {
            return Ok(None);
        }
        let Some(expected) = tx
            .query_row(
                "SELECT file_count FROM run_snapshots WHERE run_id = ?1",
                [run],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        else {
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM run_manifests WHERE run_id = ?1)",
                [run],
                |row| row.get::<_, bool>(0),
            )? {
                return Err(missing_snapshot(run));
            }
            return Ok(None);
        };
        let mut files = MaterializedFiles::default();
        let mut stmt =
            tx.prepare("SELECT chain, path, contents FROM run_outputs WHERE run_id = ?1")?;
        let mut rows = stmt.query([run])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let chain: String = row.get(0)?;
            let target = if chain.is_empty() {
                &mut files.vfs
            } else {
                files.stores.entry(chain).or_default()
            };
            target.insert(row.get(1)?, row.get(2)?);
            count += 1;
        }
        if count != expected {
            return Err(JournalError::Corrupt(format!(
                "inconsistent output count for run {run}"
            )));
        }
        Ok(Some(files))
    }

    /// Call on the blocking writer while still holding journal ownership.
    /// The connection's busy timeout bounds a pinned reader's wait.
    pub(crate) fn checkpoint(&self) -> Result<bool, JournalError> {
        if matches!(self.target, DbTarget::Memory) {
            return Ok(true);
        }
        let conn = self.lock_conn();
        let result = conn.query_row("PRAGMA main.wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        });
        match result {
            Ok((0, 0, 0)) => Ok(true),
            Ok((1, _, _)) => Ok(false),
            Ok(row) => Err(JournalError::Corrupt(format!(
                "unexpected checkpoint result {row:?}"
            ))),
            Err(error)
                if matches!(
                    error.sqlite_error_code(),
                    Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }
}

fn sidecar_exists(name: &str, suffix: &str) -> Result<bool, JournalError> {
    let path = format!("{name}-{suffix}");
    Path::new(&path)
        .try_exists()
        .map_err(|source| JournalError::Io {
            context: format!("check journal side file {path}"),
            source,
        })
}

fn live_wal(name: &str) -> Result<bool, JournalError> {
    let wal = sidecar_exists(name, "wal")?;
    let index = sidecar_exists(name, "shm")?;
    if wal != index || sidecar_exists(name, "journal")? {
        return Err(JournalError::Io {
            context: "open journal for recovery before inspection".to_owned(),
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete WAL or rollback journal",
            ),
        });
    }
    Ok(wal)
}

#[cfg(windows)]
fn guard_standalone(name: &str) -> Result<fs::File, JournalError> {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_SHARE_READ: u32 = 1;
    fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(name)
        .map_err(|source| JournalError::Io {
            context: format!("open standalone journal {name} for reading"),
            source,
        })
}

#[cfg(not(windows))]
fn guard_standalone(name: &str) -> Result<fs::File, JournalError> {
    let file = fs::File::open(name).map_err(|source| JournalError::Io {
        context: format!("open standalone journal {name} for reading"),
        source,
    })?;
    file.try_lock_shared().map_err(lock_error)?;
    // A writer may have handed off from the database lock to the writer
    // lock, but not yet created the WAL. Probe it without creating a file.
    let gate = format!("{name}-lck");
    match fs::File::open(&gate) {
        Ok(opening) => opening.try_lock_shared().map_err(lock_error)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(JournalError::Io {
                context: format!("check journal writer lock {gate}"),
                source,
            });
        }
    }
    Ok(file)
}

#[cfg(not(windows))]
pub(super) fn guard_writer_open(
    name: &str,
    memory: bool,
) -> Result<Option<fs::File>, JournalError> {
    // Already-live databases use SQLite's own synchronization, including
    // when recovering a pending WAL.
    if memory || sidecar_exists(name, "wal")? {
        return Ok(None);
    }
    let file = fs::File::options()
        .read(true)
        .write(true)
        .open(name)
        .map_err(|source| JournalError::Io {
            context: format!("open journal {name} for writing"),
            source,
        })?;
    file.try_lock().map_err(lock_error)?;
    // macOS coordinates flock and fcntl on the same inode. Keeping this
    // exclusive lock during SQLite's first query would block SQLite itself.
    // Take the writer lock before releasing the database to close the gap.
    let opening = crate::session::locked(Path::new(&format!("{name}-lck")))?;
    Ok(Some(opening))
}

#[cfg(not(windows))]
fn lock_error(error: fs::TryLockError) -> JournalError {
    match error {
        fs::TryLockError::WouldBlock => JournalError::InUse,
        fs::TryLockError::Error(source) => source.into(),
    }
}

fn immutable_uri(name: &str) -> String {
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
    format!("file:{escaped}?immutable=1")
}

fn ended(conn: &Connection, run: i64) -> Result<bool, JournalError> {
    conn.query_row(
        "SELECT ended_at IS NOT NULL FROM runs WHERE run_id = ?1",
        [run],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(JournalError::UnknownRun(run))
}

fn sql_size(value: usize) -> Result<i64, JournalError> {
    i64::try_from(value)
        .map_err(|_| JournalError::Corrupt("archive size exceeds SQLite integer range".to_owned()))
}

fn missing_snapshot(run: i64) -> JournalError {
    JournalError::Corrupt(format!("missing final snapshot for run {run}"))
}

fn validate_manifest(fields: &Map<String, Value>) -> Result<&Map<String, Value>, JournalError> {
    let invalid = || JournalError::Corrupt("invalid version 1 archive manifest".to_owned());
    let entry = fields
        .get("entry")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let sources = fields
        .get("sources")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    if fields.get("version").and_then(Value::as_u64) != Some(1)
        || !fields.get("ready").is_some_and(Value::is_boolean)
        || !fields.get("copy_pending").is_some_and(Value::is_boolean)
        || !sources.contains_key(entry)
        || !sources.values().all(Value::is_string)
    {
        return Err(invalid());
    }
    Ok(sources)
}

fn write_manifest(conn: &Connection, run: i64, manifest: &Value) -> Result<(), JournalError> {
    let fields = manifest
        .as_object()
        .ok_or_else(|| JournalError::Corrupt("expected a manifest object".to_owned()))?;
    let sources = validate_manifest(fields)?;
    let metadata: BTreeMap<_, _> = fields
        .iter()
        .filter(|(key, _)| key.as_str() != "sources")
        .collect();
    let metadata = serde_json::to_string(&metadata)?;
    let inserted = conn.execute(
        "INSERT INTO run_manifests (run_id, metadata, source_count) VALUES (?1, ?2, ?3) \
         ON CONFLICT(run_id) DO NOTHING",
        params![run, metadata, sql_size(sources.len())?],
    )?;
    if inserted == 0 {
        // Setup and copy completion only change metadata. Preserve the exact
        // graph captured with the launch, including unused links.
        let mut stmt = conn.prepare("SELECT name, source FROM run_sources WHERE run_id = ?1")?;
        let mut rows = stmt.query([run])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            if sources.get(&name).and_then(Value::as_str) != Some(row.get::<_, String>(1)?.as_str())
            {
                return Err(JournalError::Changed(run));
            }
            count += 1;
        }
        if count != sources.len() {
            return Err(JournalError::Changed(run));
        }
        conn.execute(
            "UPDATE run_manifests SET metadata = ?2 WHERE run_id = ?1",
            params![run, metadata],
        )?;
    } else {
        let mut stmt =
            conn.prepare("INSERT INTO run_sources (run_id, name, source) VALUES (?1, ?2, ?3)")?;
        for (name, source) in sources {
            stmt.execute(params![run, name, source.as_str()])?;
        }
    }
    Ok(())
}
