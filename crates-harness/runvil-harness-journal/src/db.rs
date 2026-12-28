//! SQLite persistence layer backed by `rusqlite` in WAL mode.

use std::fmt::{self, Write as _};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use runvil_harness::RunSeed;
use runvil_harness::harness::{Record, RecordKind, StopAt, StopCheck};
use runvil_types::Timestamp;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, Row, params};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::error::JournalError;
use crate::inspect::{RunInfo, RunStatus};
use crate::journal::Launch;
use crate::{answer, history_codec};

mod archive;

pub(crate) struct Db {
    conn: Arc<Mutex<Connection>>,
    // Drop the connection before its standalone-file guard.
    target: DbTarget,
}

#[derive(Clone)]
enum DbTarget {
    Memory,
    ReadOnly {
        wall_start: bool,
        _standalone: Option<Arc<std::fs::File>>,
    },
    File(String),
}

pub(crate) struct RunRow {
    pub(crate) id: i64,
    pub(crate) launch: Launch,
    pub(crate) started_at: Timestamp,
    pub(crate) ended: bool,
    pub(crate) paused_at_seq: Option<u64>,
    seed: String,
}

impl RunRow {
    pub(crate) fn seed(&self) -> Result<RunSeed, JournalError> {
        serde_json::from_value::<RunSeed>(Value::String(self.seed.clone()))
            // lint-allow(flattened-error): corrupt database value is surfaced as a Corrupt row diagnostic
            .map_err(|error| JournalError::Corrupt(format!("expected a run seed: {error}")))
    }
}

pub(crate) type Stored = crate::inspect::StoredRecord;

impl Db {
    pub(crate) fn open(path: &Path) -> Result<Db, JournalError> {
        Self::open_inner(path, true)?.ok_or_else(|| {
            JournalError::Corrupt("journal schema missing after creation".to_owned())
        })
    }

    pub(crate) fn open_existing(path: &Path) -> Result<Option<Db>, JournalError> {
        Self::open_inner(path, false)
    }

    fn open_inner(path: &Path, create_schema: bool) -> Result<Option<Db>, JournalError> {
        let name = utf8(path)?.to_owned();
        let memory = name == ":memory:";
        let Some(conn) = open_connection(&name, create_schema)? else {
            return Ok(None);
        };
        let target = if memory {
            DbTarget::Memory
        } else {
            DbTarget::File(name)
        };
        Ok(Some(Db {
            target,
            conn: Arc::new(Mutex::new(conn)),
        }))
    }

    pub(crate) fn connect(&self) -> Result<Db, JournalError> {
        match &self.target {
            DbTarget::Memory | DbTarget::ReadOnly { .. } => Ok(Db {
                target: self.target.clone(),
                conn: Arc::clone(&self.conn),
            }),
            DbTarget::File(name) => {
                let conn = open_file_connection(name, false)?;
                journal_storage::configure_writer(&conn)?;
                Ok(Db {
                    target: DbTarget::File(name.clone()),
                    conn: Arc::new(Mutex::new(conn)),
                })
            }
        }
    }

    fn lock_conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn begin(
        &mut self,
        launch: &Launch,
        seed: RunSeed,
        started_at: Timestamp,
        parent_run_id: Option<i64>,
        replayed_records: u64,
    ) -> Result<i64, JournalError> {
        Self::insert_run(
            &self.lock_conn(),
            launch,
            seed,
            started_at,
            parent_run_id,
            replayed_records,
        )
    }

    fn insert_run(
        conn: &Connection,
        launch: &Launch,
        seed: RunSeed,
        started_at: Timestamp,
        parent_run_id: Option<i64>,
        replayed_records: u64,
    ) -> Result<i64, JournalError> {
        conn.execute(
            INSERT_RUN,
            params![
                launch.prompt.as_str(),
                launch.args.as_str(),
                launch.model.as_deref(),
                seed.to_string(),
                started_at.unix_millis(),
                parent_run_id,
                signed(replayed_records),
                now_ms(),
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub(crate) fn append(
        &mut self,
        run: i64,
        seq: u64,
        record: &Record,
        answer: Option<&Value>,
    ) -> Result<(), JournalError> {
        let payload =
            if record.kind == RecordKind::Answer && record.payload.pointer("/Chat/Ok").is_some() {
                serde_json::to_string(&checked_summary(&record.payload)?)?
            } else {
                serde_json::to_string(&record.payload)?
            };
        let answer = answer.map(serde_json::to_string).transpose()?;
        let conn = self.lock_conn();
        let inserted = conn.execute(
            INSERT_RECORD,
            params![
                run,
                signed(seq),
                record.task_id.as_str(),
                i64::from(record.task_seq),
                record.kind.as_str(),
                record.effect_id.map(signed),
                payload,
                answer,
            ],
        )?;
        if inserted == 0 {
            return Err(JournalError::RunEnded(run));
        }
        Ok(())
    }

    pub(crate) fn end(
        &mut self,
        run: i64,
        status: &str,
        result: &str,
        paused_at_seq: Option<u64>,
    ) -> Result<(), JournalError> {
        let cutoff = paused_at_seq
            .map(usize::try_from)
            .transpose()
            .map_err(|_| JournalError::Corrupt(format!("invalid pause position for run {run}")))?;
        self.end_archive(run, status, result, cutoff, &[], None)
    }

    pub(crate) fn stop(&mut self, run: i64, stop: StopAt) -> Result<(), JournalError> {
        let conn = self.lock_conn();
        let inserted = conn.execute(
            INSERT_STOP,
            params![
                run,
                signed(stop.after),
                i64::from(stop.check),
                stop.at.as_str(),
                i64::from(stop.reached),
            ],
        )?;
        if inserted == 0 {
            return Err(JournalError::RunEnded(run));
        }
        Ok(())
    }

    pub(crate) fn stops(&mut self, run: i64) -> Result<Vec<StopAt>, JournalError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(SELECT_STOPS)?;
        let mut rows = stmt.query(params![run])?;
        let mut stops = Vec::new();
        while let Some(row) = rows.next()? {
            let place = row
                .get::<_, String>(2)
                .map_err(|error| corrupt_stop("place", &error))?;
            let at = StopCheck::parse(&place).ok_or_else(|| {
                JournalError::Corrupt(format!(
                    "expected a stop's check, before_step, after_step, or waiting, found {place:?}"
                ))
            })?;
            let position = row
                .get::<_, i64>(0)
                .map_err(|error| corrupt_stop("position", &error))?;
            let check = narrow(
                row.get::<_, i64>(1)
                    .map_err(|error| corrupt_stop("ordinal", &error))?,
                "check",
            )?;
            if position < 0 || check == 0 {
                return Err(JournalError::Corrupt(format!(
                    "expected a stop after record 0 or later at check 1 or later, found record {position} and check {check}"
                )));
            }
            stops.push(StopAt {
                after: unsigned(position),
                check,
                at,
                reached: narrow(
                    row.get::<_, i64>(3)
                        .map_err(|error| corrupt_stop("dropped", &error))?,
                    "dropped count",
                )?,
            });
        }
        Ok(stops)
    }

    #[cfg(test)]
    pub(crate) fn count(&mut self, run: i64) -> Result<(usize, usize), JournalError> {
        let (records, stops) = history_counts(&self.lock_conn(), run)?;
        let size = |found| {
            usize::try_from(found)
                .map_err(|_| JournalError::Corrupt(format!("expected a row count, found {found}")))
        };
        Ok((size(records)?, size(stops)?))
    }

    pub(crate) fn unfinished(&self) -> Result<Vec<RunRow>, JournalError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare("SELECT run_id, prompt, args, model, started_at, ended_at, seed, paused_at_seq FROM runs WHERE ended_at IS NULL ORDER BY run_id")?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(run_row(row)?);
        }
        Ok(out)
    }

    pub(crate) fn latest(&mut self) -> Result<Option<RunRow>, JournalError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(SELECT_LATEST_RUN)?;
        let mut rows = stmt.query([])?;
        match rows.next()? {
            Some(row) => Ok(Some(run_row(row)?)),
            None => Ok(None),
        }
    }

    pub(crate) fn run(&mut self, run: i64) -> Result<RunRow, JournalError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(SELECT_RUN)?;
        let mut rows = stmt.query(params![run])?;
        match rows.next()? {
            Some(row) => run_row(row),
            None => Err(JournalError::UnknownRun(run)),
        }
    }

    pub(crate) fn list_runs(&mut self) -> Result<Vec<RunInfo>, JournalError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(SELECT_ALL_RUNS_INFO)?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(run_info_row(row, self.has_wall_start())?);
        }
        Ok(out)
    }

    pub(crate) fn run_info(&mut self, run: i64) -> Result<RunInfo, JournalError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(SELECT_ONE_RUN_INFO)?;
        let mut rows = stmt.query(params![run])?;
        match rows.next()? {
            Some(row) => run_info_row(row, self.has_wall_start()),
            None => Err(JournalError::UnknownRun(run)),
        }
    }

    fn has_wall_start(&self) -> bool {
        !matches!(
            self.target,
            DbTarget::ReadOnly {
                wall_start: false,
                ..
            }
        )
    }

    pub(crate) fn records(&mut self, run: i64) -> Result<Vec<Stored>, JournalError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(SELECT_RECORDS)?;
        let mut rows = stmt.query(params![run])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            let mut record = record_row(row, records.len())?;
            let answer = row
                .get::<_, Option<String>>(5)?
                .map(|text| serde_json::from_str::<Value>(&text))
                .transpose()?;
            if record.kind == RecordKind::Answer && record.payload.pointer("/Chat/Ok").is_some() {
                record.payload =
                    checked_chat_payload(&record.payload, answer.as_ref(), records.len())?;
            }
            records.push(Stored { record, answer });
        }
        Ok(records)
    }

    pub(crate) fn first_event(
        &mut self,
        run: i64,
        task_id: &str,
        kind: &str,
    ) -> Result<Option<Value>, JournalError> {
        let conn = self.lock_conn();
        let text: Option<String> = conn
            .query_row(SELECT_FIRST_EVENT, params![run, task_id, kind], |row| {
                row.get(0)
            })
            .optional()?;
        text.map(|raw| serde_json::from_str::<Value>(&raw))
            .transpose()
            .map_err(JournalError::from)
    }

    pub(crate) fn find_event<T>(
        &mut self,
        run: i64,
        task_id: &str,
        kind: &str,
        mut pick: impl FnMut(&Value) -> Option<T>,
    ) -> Result<Option<T>, JournalError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(SELECT_EVENTS)?;
        let mut rows = stmt.query(params![run, task_id, kind])?;
        while let Some(row) = rows.next()? {
            let payload = serde_json::from_str::<Value>(&row.get::<_, String>(0)?)?;
            if let Some(found) = pick(&payload) {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }
}

impl fmt::Debug for Db {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Db").finish_non_exhaustive()
    }
}

pub(crate) fn utf8(path: &Path) -> Result<&str, JournalError> {
    path.to_str().ok_or_else(|| JournalError::Io {
        context: format!("open {}", path.display()),
        source: io::Error::new(io::ErrorKind::InvalidInput, "journal path must be utf-8"),
    })
}

fn open_connection(name: &str, create_schema: bool) -> Result<Option<Connection>, JournalError> {
    let memory = name == ":memory:";
    let mut conn = if memory {
        let conn = Connection::open_in_memory()?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn
    } else {
        open_file_connection(name, create_schema)?
    };
    // Guard before any SQL, including pragmas that can open the WAL.
    // On Windows the reader's sharing mode already excludes writable opens.
    #[cfg(not(windows))]
    let _opening = archive::guard_writer_open(name, memory)?;
    let present = validate_schema(&conn)?;
    if !present && !create_schema {
        return Ok(None);
    }
    if memory {
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    } else {
        journal_storage::configure_writer(&conn)?;
    }
    if !present {
        let tx = journal_storage::write(&mut conn)?;
        if !validate_schema(&tx)? {
            tx.execute_batch(SCHEMA)?;
            tx.execute_batch(archive::SCHEMA)?;
        }
        tx.commit()?;
    }
    ensure_wall_start(&mut conn)?;
    archive::ensure_schema(&mut conn)?;
    Ok(Some(conn))
}

const HAS_WALL_START: &str =
    "SELECT EXISTS (SELECT 1 FROM pragma_table_info('runs') WHERE name = 'wall_started_at')";

/// Older journals only recorded the logical start. Keep those values for
/// replay and fall back to them for inspection of pre-existing rows.
fn ensure_wall_start(conn: &mut Connection) -> Result<(), JournalError> {
    if !conn.query_row(HAS_WALL_START, [], |row| row.get::<_, bool>(0))? {
        let tx = journal_storage::write(conn)?;
        // Another opener may have added it while we waited for the write lock.
        if !tx.query_row(HAS_WALL_START, [], |row| row.get::<_, bool>(0))? {
            tx.execute_batch("ALTER TABLE runs ADD COLUMN wall_started_at INTEGER")?;
        }
        tx.commit()?;
    }
    Ok(())
}

fn open_file_connection(name: &str, create: bool) -> Result<Connection, JournalError> {
    let flags = if create {
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let conn = Connection::open_with_flags(name, flags)?;
    // SQLite may retry a refused read-write open in read-only mode.
    if conn.is_readonly(rusqlite::MAIN_DB)? {
        return Err(JournalError::Io {
            context: "open writable journal".to_owned(),
            source: io::Error::from(io::ErrorKind::PermissionDenied),
        });
    }
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS runs (
    run_id           INTEGER PRIMARY KEY,
    prompt           TEXT    NOT NULL,
    args             TEXT    NOT NULL,
    model            TEXT,
    seed             TEXT    NOT NULL,
    started_at       INTEGER NOT NULL,
    wall_started_at  INTEGER,
    ended_at         INTEGER,
    status           TEXT    CHECK (status IN ('completed', 'failed', 'canceled', 'paused')),
    result           TEXT,
    parent_run_id    INTEGER REFERENCES runs (run_id),
    replayed_records INTEGER NOT NULL DEFAULT 0,
    paused_at_seq    INTEGER
);

CREATE TABLE IF NOT EXISTS records (
    run_id    INTEGER NOT NULL REFERENCES runs (run_id),
    seq       INTEGER NOT NULL,
    task_id   TEXT    NOT NULL,
    task_seq  INTEGER NOT NULL,
    kind      TEXT    NOT NULL CHECK (kind IN ('effect', 'answer', 'event')),
    effect_id INTEGER,
    payload   TEXT    NOT NULL,
    answer    TEXT,
    PRIMARY KEY (run_id, seq)
);

CREATE TABLE IF NOT EXISTS stops (
    run_id   INTEGER NOT NULL REFERENCES runs (run_id),
    position INTEGER NOT NULL,
    ordinal  INTEGER NOT NULL,
    place    TEXT    NOT NULL,
    dropped  INTEGER NOT NULL,
    PRIMARY KEY (run_id, position, ordinal)
);
";

// A legacy archive can lack wall time or all four archive tables. Check
// the complete shape before WAL configuration or any migration writes.
fn validate_schema(conn: &Connection) -> Result<bool, JournalError> {
    let invalid = || JournalError::Corrupt("expected a complete prompt journal schema".into());
    if conn.query_row("PRAGMA application_id", [], |r| r.get::<_, i64>(0))? != 0 {
        return Err(invalid());
    }
    let tables: u16 = conn.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
        [],
        |r| r.get(0),
    )?;
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'view')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(invalid());
    }
    if tables == 0 {
        return Ok(false);
    }
    if !matches!(tables, 3 | 7) {
        return Err(invalid());
    }
    let mut columns = conn.prepare(
        "SELECT name FROM pragma_table_xinfo(?1) WHERE name != 'wall_started_at' OR ?1 != 'runs'",
    )?;
    for (table, expected) in [
        ("runs", "run_id prompt args model seed started_at ended_at status result parent_run_id replayed_records paused_at_seq"),
        ("records", "run_id seq task_id task_seq kind effect_id payload answer"),
        ("stops", "run_id position ordinal place dropped"),
        ("run_manifests", "run_id metadata source_count"),
        ("run_sources", "run_id name source"),
        ("run_snapshots", "run_id unread failure vfs_unavailable file_count record_count stop_count"),
        ("run_outputs", "run_id chain path contents"),
    ].into_iter().take(usize::from(tables)) {
        let found = columns.query_map([table], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        if found.len() != expected.split_whitespace().count() ||
            expected.split_whitespace().any(|name| !found.iter().any(|field| field == name)) {
            return Err(invalid());
        }
    }
    Ok(true)
}

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const INSERT_STOP: &str = "INSERT INTO stops \
    (run_id, position, ordinal, place, dropped) \
    SELECT ?1, ?2, ?3, ?4, ?5 \
    WHERE NOT EXISTS (SELECT 1 FROM runs WHERE run_id = ?1 AND ended_at IS NOT NULL)";

const SELECT_STOPS: &str = "SELECT position, ordinal, place, dropped \
    FROM stops WHERE run_id = ?1 ORDER BY position, ordinal";

const INSERT_RUN: &str = "INSERT INTO runs \
    (prompt, args, model, seed, started_at, parent_run_id, replayed_records, wall_started_at) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

const INSERT_RECORD: &str = "INSERT INTO records \
    (run_id, seq, task_id, task_seq, kind, effect_id, payload, answer) \
    SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 \
    WHERE NOT EXISTS (SELECT 1 FROM runs WHERE run_id = ?1 AND ended_at IS NOT NULL)";

const UPDATE_RUN_ENDED: &str = "UPDATE runs SET \
    ended_at = ?2, status = ?3, result = ?4, paused_at_seq = ?5 \
    WHERE run_id = ?1 AND ended_at IS NULL";

const SELECT_LATEST_RUN: &str = "SELECT \
    run_id, prompt, args, model, started_at, ended_at, seed, paused_at_seq \
    FROM runs ORDER BY run_id DESC LIMIT 1";

const SELECT_RUN: &str = "SELECT \
    run_id, prompt, args, model, started_at, ended_at, seed, paused_at_seq \
    FROM runs WHERE run_id = ?1";

// Older journals lack wall_started_at. Select each row as stored and look
// columns up by name so a migration's column order never affects inspection.
const SELECT_ALL_RUNS_INFO: &str = "SELECT r.*, \
    (SELECT count(*) FROM records rec WHERE rec.run_id = r.run_id) AS record_count \
    FROM runs r ORDER BY r.run_id";

const SELECT_ONE_RUN_INFO: &str = "SELECT r.*, \
    (SELECT count(*) FROM records rec WHERE rec.run_id = r.run_id) AS record_count \
    FROM runs r WHERE r.run_id = ?1";

const SELECT_RECORDS: &str = "SELECT \
    task_id, task_seq, kind, effect_id, payload, answer, seq \
    FROM records WHERE run_id = ?1 ORDER BY seq";

const SELECT_FIRST_EVENT: &str = "SELECT payload FROM records \
    WHERE run_id = ?1 AND task_id = ?2 AND kind = 'event' \
    AND json_extract(payload, '$.kind') = ?3 \
    ORDER BY seq LIMIT 1";

const SELECT_EVENTS: &str = "SELECT payload FROM records \
    WHERE run_id = ?1 AND task_id = ?2 AND kind = 'event' \
    AND json_extract(payload, '$.kind') = ?3 \
    ORDER BY seq";

fn history_counts(conn: &Connection, run: i64) -> Result<(i64, i64), JournalError> {
    Ok(conn.query_row(
        "SELECT (SELECT count(*) FROM records WHERE run_id = ?1), \
                (SELECT count(*) FROM stops WHERE run_id = ?1)",
        [run],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

// The Engine produces the summary independently of the recorded detail.
// Keep that check without repeating the answer text. As in matches_payload,
// the deployment label is informational.
fn checked_summary(payload: &Value) -> Result<Value, JournalError> {
    let summary = &payload["Chat"]["Ok"];
    let fields = (
        &summary["finish_reason"],
        &summary["reply"],
        &summary["tool_calls"],
    );
    let mut check = String::with_capacity(64);
    for byte in Sha256::digest(serde_json::to_vec(&fields)?) {
        let _ = write!(check, "{byte:02x}");
    }
    Ok(json!({"Chat":{"Ok":check}}))
}

fn checked_chat_payload(
    check: &Value,
    detail: Option<&Value>,
    seq: usize,
) -> Result<Value, JournalError> {
    let corrupt = || JournalError::Corrupt(format!("inconsistent model answer at record {seq}"));
    let saved = history_codec::semantic_detail(detail.ok_or_else(corrupt)?);
    let payload = answer::chat(&saved).map_err(|_| corrupt())?.record();
    if payload.pointer("/Chat/Ok").is_none() || check != &checked_summary(&payload)? {
        return Err(corrupt());
    }
    Ok(payload)
}

fn record_row(row: &Row<'_>, index: usize) -> Result<Record, JournalError> {
    let seq = row.get::<_, i64>(6)?;
    if usize::try_from(seq).ok() != Some(index) {
        return Err(JournalError::Corrupt(format!(
            "expected the records' seq to count from 0 without a gap, found {seq} at record {index}"
        )));
    }
    let kind_str = row.get::<_, String>(2)?;
    let kind = RecordKind::parse(&kind_str).ok_or_else(|| {
        JournalError::Corrupt(format!(
            "expected kind effect, answer, or event, found {kind_str:?}"
        ))
    })?;
    let task_seq = row.get::<_, i64>(1)?;
    let task_seq = u32::try_from(task_seq).map_err(|_| {
        JournalError::Corrupt(format!("expected task_seq to fit u32, found {task_seq}"))
    })?;
    Ok(Record {
        task_id: row.get(0)?,
        task_seq,
        kind,
        effect_id: row.get::<_, Option<i64>>(3)?.map(unsigned),
        payload: serde_json::from_str::<Value>(&row.get::<_, String>(4)?)?,
    })
}

fn run_row(row: &Row<'_>) -> Result<RunRow, JournalError> {
    Ok(RunRow {
        id: row.get::<_, i64>(0)?,
        launch: Launch {
            prompt: row.get::<_, String>(1)?,
            args: row.get::<_, String>(2)?,
            model: row.get::<_, Option<String>>(3)?,
        },
        started_at: Timestamp::from_unix_millis(row.get::<_, i64>(4)?),
        ended: row.get::<_, Option<i64>>(5)?.is_some(),
        seed: row.get::<_, String>(6)?,
        paused_at_seq: row.get::<_, Option<i64>>(7)?.map(unsigned),
    })
}

fn run_info_row(row: &Row<'_>, has_wall_start: bool) -> Result<RunInfo, JournalError> {
    let record_count = row.get::<_, i64>("record_count")?;
    let record_count = usize::try_from(record_count).map_err(|_| {
        JournalError::Corrupt(format!("expected record count, found {record_count}"))
    })?;
    let status_text = row.get::<_, Option<String>>("status")?;
    let wall_start: Option<i64> = if has_wall_start {
        row.get("wall_started_at")?
    } else {
        None
    };
    Ok(RunInfo {
        id: runvil_harness::harness::RunId::from_raw(row.get("run_id")?),
        launch: Launch {
            prompt: row.get("prompt")?,
            args: row.get("args")?,
            model: row.get("model")?,
        },
        started_at: Timestamp::from_unix_millis(wall_start.unwrap_or(row.get("started_at")?)),
        ended_at: row
            .get::<_, Option<i64>>("ended_at")?
            .map(Timestamp::from_unix_millis),
        status: RunStatus::from_db(status_text.as_deref()),
        result: row.get("result")?,
        parent_run_id: row
            .get::<_, Option<i64>>("parent_run_id")?
            .map(runvil_harness::harness::RunId::from_raw),
        replayed_records: unsigned(row.get("replayed_records")?),
        paused_at_seq: row.get::<_, Option<i64>>("paused_at_seq")?.map(unsigned),
        record_count,
    })
}

fn corrupt_stop(column: &str, error: &rusqlite::Error) -> JournalError {
    JournalError::Corrupt(format!(
        "expected the {column} of a stop as stored, found a value of another type: {error}"
    ))
}

fn narrow(value: i64, what: &str) -> Result<u32, JournalError> {
    u32::try_from(value).map_err(|_| {
        JournalError::Corrupt(format!(
            "expected a stop's {what} to fit u32, found {value}"
        ))
    })
}

const fn signed(value: u64) -> i64 {
    i64::from_le_bytes(value.to_le_bytes())
}

const fn unsigned(value: i64) -> u64 {
    u64::from_le_bytes(value.to_le_bytes())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "db-tests.rs"]
mod tests;
