//! SQLite persistence layer backed by `rusqlite` in WAL mode.

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use runvil::harness::{Record, RecordKind, StopAt, StopCheck};
use runvil::{RunSeed, Timestamp};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, Row, params};
use serde_json::Value;

use crate::error::JournalError;
use crate::inspect::{RunInfo, RunStatus};
use crate::journal::Launch;

pub(crate) struct Db {
    target: DbTarget,
    conn: Arc<Mutex<Connection>>,
}

#[derive(Clone)]
enum DbTarget {
    Memory,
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
            DbTarget::Memory => Ok(Db {
                target: DbTarget::Memory,
                conn: Arc::clone(&self.conn),
            }),
            DbTarget::File(name) => {
                let conn = open_file_connection(name, false)?;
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

    pub(crate) fn begin(
        &mut self,
        launch: &Launch,
        seed: RunSeed,
        started_at: Timestamp,
        parent_run_id: Option<i64>,
        replayed_records: u64,
    ) -> Result<i64, JournalError> {
        let conn = self.lock_conn();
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
        let payload = serde_json::to_string(&record.payload)?;
        let answer = answer.map(serde_json::to_string).transpose()?;
        let conn = self.lock_conn();
        conn.execute(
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
        Ok(())
    }

    pub(crate) fn end(
        &mut self,
        run: i64,
        status: &str,
        result: &str,
        paused_at_seq: Option<u64>,
    ) -> Result<(), JournalError> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            UPDATE_RUN_ENDED,
            params![run, now_ms(), status, result, paused_at_seq.map(signed)],
        )?;
        if changed == 0 {
            return Err(JournalError::RunEnded(run));
        }
        Ok(())
    }

    pub(crate) fn bind(&mut self, run: i64, model: &str) -> Result<(), JournalError> {
        let conn = self.lock_conn();
        conn.execute(UPDATE_RUN_MODEL, params![run, model])?;
        Ok(())
    }

    pub(crate) fn stop(&mut self, run: i64, stop: StopAt) -> Result<(), JournalError> {
        let conn = self.lock_conn();
        conn.execute(
            INSERT_STOP,
            params![
                run,
                signed(stop.after),
                i64::from(stop.check),
                stop.at.as_str(),
                i64::from(stop.reached),
            ],
        )?;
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

    pub(crate) fn count(&mut self, run: i64) -> Result<(usize, usize), JournalError> {
        let conn = self.lock_conn();
        let mut counts = [0; 2];
        for (count, query) in counts.iter_mut().zip([COUNT_RECORDS, COUNT_STOPS]) {
            let found: i64 = conn.query_row(query, params![run], |row| row.get(0))?;
            *count = usize::try_from(found).map_err(|_| {
                JournalError::Corrupt(format!("expected a row count, found {found}"))
            })?;
        }
        Ok((counts[0], counts[1]))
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
            out.push(run_info_row(row)?);
        }
        Ok(out)
    }

    pub(crate) fn run_info(&mut self, run: i64) -> Result<RunInfo, JournalError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(SELECT_ONE_RUN_INFO)?;
        let mut rows = stmt.query(params![run])?;
        match rows.next()? {
            Some(row) => run_info_row(row),
            None => Err(JournalError::UnknownRun(run)),
        }
    }

    pub(crate) fn records(&mut self, run: i64) -> Result<Vec<Stored>, JournalError> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(SELECT_RECORDS)?;
        let mut rows = stmt.query(params![run])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            let seq = row.get::<_, i64>(6)?;
            let index = records.len();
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
            let answer = row
                .get::<_, Option<String>>(5)?
                .map(|text| serde_json::from_str::<Value>(&text))
                .transpose()?;
            records.push(Stored {
                record: Record {
                    task_id: row.get::<_, String>(0)?,
                    task_seq,
                    kind,
                    effect_id: row.get::<_, Option<i64>>(3)?.map(unsigned),
                    payload: serde_json::from_str::<Value>(&row.get::<_, String>(4)?)?,
                },
                answer,
            });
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
    let present: i64 = conn.query_row(SELECT_TABLES, [], |row| row.get(0))?;
    if present < TABLES && !create_schema {
        return Ok(None);
    }
    if memory {
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    } else {
        conn.execute_batch("PRAGMA journal_mode = WAL;")?;
    }
    if present < TABLES {
        conn.execute_batch(SCHEMA)?;
    }
    ensure_wall_start(&mut conn)?;
    Ok(Some(conn))
}

/// Older journals only recorded the logical start. Keep those values for
/// replay and fall back to them for inspection of pre-existing rows.
fn ensure_wall_start(conn: &mut Connection) -> Result<(), JournalError> {
    const HAS_COLUMN: &str =
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('runs') WHERE name = 'wall_started_at')";
    if !conn.query_row(HAS_COLUMN, [], |row| row.get::<_, bool>(0))? {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Another opener may have added it while we waited for the write lock.
        if !tx.query_row(HAS_COLUMN, [], |row| row.get::<_, bool>(0))? {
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
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")?;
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

const TABLES: i64 = 3;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SELECT_TABLES: &str = "SELECT count(*) FROM sqlite_schema \
    WHERE type = 'table' AND name IN ('runs', 'records', 'stops')";

const INSERT_STOP: &str = "INSERT INTO stops \
    (run_id, position, ordinal, place, dropped) \
    VALUES (?1, ?2, ?3, ?4, ?5)";

const SELECT_STOPS: &str = "SELECT position, ordinal, place, dropped \
    FROM stops WHERE run_id = ?1 ORDER BY position, ordinal";

const COUNT_RECORDS: &str = "SELECT count(*) FROM records WHERE run_id = ?1";

const COUNT_STOPS: &str = "SELECT count(*) FROM stops WHERE run_id = ?1";

const INSERT_RUN: &str = "INSERT INTO runs \
    (prompt, args, model, seed, started_at, parent_run_id, replayed_records, wall_started_at) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

const INSERT_RECORD: &str = "INSERT INTO records \
    (run_id, seq, task_id, task_seq, kind, effect_id, payload, answer) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

const UPDATE_RUN_ENDED: &str = "UPDATE runs SET \
    ended_at = ?2, status = ?3, result = ?4, paused_at_seq = ?5 \
    WHERE run_id = ?1 AND ended_at IS NULL";

const UPDATE_RUN_MODEL: &str = "UPDATE runs SET model = ?2 \
    WHERE run_id = ?1 AND model IS NULL";

const SELECT_LATEST_RUN: &str = "SELECT \
    run_id, prompt, args, model, started_at, ended_at, seed, paused_at_seq \
    FROM runs ORDER BY run_id DESC LIMIT 1";

const SELECT_RUN: &str = "SELECT \
    run_id, prompt, args, model, started_at, ended_at, seed, paused_at_seq \
    FROM runs WHERE run_id = ?1";

const SELECT_ALL_RUNS_INFO: &str = "SELECT \
    r.run_id, r.prompt, r.args, r.model, COALESCE(r.wall_started_at, r.started_at), r.ended_at, \
    r.status, r.result, r.parent_run_id, r.replayed_records, r.paused_at_seq, \
    (SELECT count(*) FROM records rec WHERE rec.run_id = r.run_id) \
    FROM runs r ORDER BY r.run_id ASC";

const SELECT_ONE_RUN_INFO: &str = "SELECT \
    r.run_id, r.prompt, r.args, r.model, COALESCE(r.wall_started_at, r.started_at), r.ended_at, \
    r.status, r.result, r.parent_run_id, r.replayed_records, r.paused_at_seq, \
    (SELECT count(*) FROM records rec WHERE rec.run_id = r.run_id) \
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

fn run_info_row(row: &Row<'_>) -> Result<RunInfo, JournalError> {
    let record_count = row.get::<_, i64>(11)?;
    let record_count = usize::try_from(record_count).map_err(|_| {
        JournalError::Corrupt(format!("expected record count, found {record_count}"))
    })?;
    let status_text = row.get::<_, Option<String>>(6)?;
    Ok(RunInfo {
        id: runvil::harness::RunId::from_raw(row.get::<_, i64>(0)?),
        launch: Launch {
            prompt: row.get::<_, String>(1)?,
            args: row.get::<_, String>(2)?,
            model: row.get::<_, Option<String>>(3)?,
        },
        started_at: Timestamp::from_unix_millis(row.get::<_, i64>(4)?),
        ended_at: row
            .get::<_, Option<i64>>(5)?
            .map(Timestamp::from_unix_millis),
        status: RunStatus::from_db(status_text.as_deref()),
        result: row.get::<_, Option<String>>(7)?,
        parent_run_id: row
            .get::<_, Option<i64>>(8)?
            .map(runvil::harness::RunId::from_raw),
        replayed_records: unsigned(row.get::<_, i64>(9)?),
        paused_at_seq: row.get::<_, Option<i64>>(10)?.map(unsigned),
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
