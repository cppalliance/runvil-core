use std::fs::{self, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use runvil::harness::{Record, RecordKind, RunId};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::Mutex;

use crate::db::{Db, Stored, utf8};
use crate::error::JournalError;
use crate::inspect::{
    MaterializedFiles, RunInfo, RunUsageReport, StoredRecord, materialize_records, summarize_usage,
};
use crate::session::{DbLock, Holder, LockFile, Resumed, Session, own};

/// Cutoff point in a prior run where a forked replay switches to live execution.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ForkPoint {
    /// Replay through the parent run's breakpoint pause boundary, or through
    /// all recorded entries if the run did not pause at a breakpoint.
    PauseOrEnd,
    /// Replay the exact prefix of the first `count` records (`0..count`).
    Record(usize),
    /// Replay up to right before the `occurrence`-th (1-based) `section_started`
    /// event for `section`, optionally restricted to `task_id`.
    BeforeSection {
        /// Section heading name.
        section: String,
        /// Optional task id filter (for example `"0.1"` for a fanout arm).
        task_id: Option<String>,
        /// 1-based occurrence index (values below 1 are treated as 1).
        occurrence: usize,
    },
    /// Replay up to right after the `occurrence`-th (1-based) `section_finished`
    /// event for `section`, optionally restricted to `task_id`.
    AfterSection {
        /// Section heading name.
        section: String,
        /// Optional task id filter (for example `"0.1"` for a fanout arm).
        task_id: Option<String>,
        /// 1-based occurrence index (values below 1 are treated as 1).
        occurrence: usize,
    },
}

/// Prompt launch parameters persisted with a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// Entry prompt reference.
    pub prompt: String,
    /// Prompt arguments string.
    pub args: String,
    /// Optional model identifier.
    pub model: Option<String>,
}

/// Persistent SQLite journal of runs and their recorded effects.
#[derive(Debug, Clone)]
pub struct Journal {
    db: Arc<Mutex<Db>>,
    writer: Arc<DbLock>,
    lock: LockFile,
}

impl Journal {
    /// Opens or creates a journal at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the path is invalid or the database cannot be opened.
    pub async fn open(path: &Path) -> Result<Journal, JournalError> {
        let (opened, lock) = Self::prepare_async(path, true).await?.ok_or_else(|| {
            JournalError::Corrupt("journal path missing after creation".to_owned())
        })?;
        let db = Db::open(&opened)?;
        let writer = db.connect()?;
        Ok(Journal {
            db: Arc::new(Mutex::new(db)),
            writer: Arc::new(DbLock::new(writer)),
            lock,
        })
    }

    /// Opens an existing journal at `path` without creating files or tables.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the path is invalid or the database cannot be opened.
    pub async fn open_existing(path: &Path) -> Result<Option<Journal>, JournalError> {
        let Some((opened, lock)) = Self::prepare_async(path, false).await? else {
            return Ok(None);
        };
        let Some(db) = Db::open_existing(&opened)? else {
            return Ok(None);
        };
        let writer = db.connect()?;
        Ok(Some(Journal {
            db: Arc::new(Mutex::new(db)),
            writer: Arc::new(DbLock::new(writer)),
            lock,
        }))
    }

    async fn reader(&self) -> tokio::sync::MutexGuard<'_, Db> {
        self.writer.settled().await;
        self.db.lock().await
    }

    /// Returns the latest run if it has not ended.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if querying the database fails.
    pub async fn unfinished(&self) -> Result<Option<(RunId, Launch)>, JournalError> {
        let latest = self.reader().await.latest()?;
        Ok(latest
            .filter(|run| !run.ended)
            .map(|run| (RunId::from_raw(run.id), run.launch)))
    }

    /// Returns whether the journal contains any run row.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if querying the database fails.
    pub async fn has_runs(&self) -> Result<bool, JournalError> {
        Ok(self.reader().await.latest()?.is_some())
    }

    /// Lists summary metadata for every run stored in the journal, ordered by
    /// ascending run id.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if querying the database fails.
    pub async fn runs(&self) -> Result<Vec<RunInfo>, JournalError> {
        self.reader().await.list_runs()
    }

    /// Returns summary metadata for one run.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if `run` is unknown or querying fails.
    pub async fn run_info(&self, run: RunId) -> Result<RunInfo, JournalError> {
        self.reader().await.run_info(run.get())
    }

    /// Reconstructs every prompt store and virtual tool filesystem from `run`'s
    /// recorded `Vfs` effects up to `up_to_seq` (exclusive record count, or the
    /// entire run when `None`).
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if `run` is unknown or reading records fails.
    pub async fn materialize(
        &self,
        run: RunId,
        up_to_seq: Option<usize>,
    ) -> Result<MaterializedFiles, JournalError> {
        let records = self.records(run).await?;
        Ok(materialize_records(&records, up_to_seq))
    }

    /// Returns all records stored for `run`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if `run` is unknown or reading records fails.
    pub async fn records(&self, run: RunId) -> Result<Vec<Record>, JournalError> {
        let mut db = self.reader().await;
        db.run(run.get())?;
        Ok(db
            .records(run.get())?
            .into_iter()
            .map(|stored| stored.record)
            .collect::<Vec<_>>())
    }

    /// Returns all records stored for `run` together with their persisted sidecar
    /// answer payloads (including model completion metrics and raw exchanges).
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if `run` is unknown or reading records fails.
    pub async fn stored_records(&self, run: RunId) -> Result<Vec<StoredRecord>, JournalError> {
        let mut db = self.reader().await;
        db.run(run.get())?;
        db.records(run.get())
    }

    /// Computes a token, tool-call, and latency usage summary for `run`, optionally
    /// truncated to `0..up_to_seq` and filtered to `task_filter`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if `run` is unknown or reading records fails.
    pub async fn usage_report(
        &self,
        run: RunId,
        up_to_seq: Option<usize>,
        task_filter: Option<&str>,
    ) -> Result<RunUsageReport, JournalError> {
        let mut db = self.reader().await;
        let info = db.run_info(run.get())?;
        let records = db.records(run.get())?;
        drop(db);
        Ok(summarize_usage(&records, up_to_seq, task_filter)
            .with_replayed_records(info.replayed_records))
    }

    /// Returns the payload of the first matching event for `run`, `task_id`, and `kind`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if querying or decoding the event fails.
    pub async fn first_event(
        &self,
        run: RunId,
        task_id: &str,
        kind: &str,
    ) -> Result<Option<Value>, JournalError> {
        self.reader().await.first_event(run.get(), task_id, kind)
    }

    /// Scans matching events for `run`, `task_id`, and `kind` in order until `pick` returns `Some`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if querying or decoding an event fails.
    pub async fn find_event<T>(
        &self,
        run: RunId,
        task_id: &str,
        kind: &str,
        pick: impl FnMut(&Value) -> Option<T>,
    ) -> Result<Option<T>, JournalError> {
        self.reader()
            .await
            .find_event(run.get(), task_id, kind, pick)
    }

    /// Marks `run` as failed with `reason`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the lock cannot be acquired, `run` is unknown, or updating fails.
    pub async fn abandon(&self, run: RunId, reason: &str) -> Result<(), JournalError> {
        self.writer.settled().await;
        let _owned = own(self.lock.clone()).await?;
        let mut db = self.db.lock().await;
        db.run(run.get())?;
        db.end(run.get(), "failed", reason, None)
    }

    /// Creates a new recording session for `launch`.
    #[must_use]
    pub fn start(&self, launch: Launch) -> Session {
        Session::new(Arc::clone(&self.writer), self.lock.clone(), launch, None)
    }

    /// Opens a replay session for an unfinished `run`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the lock cannot be acquired, `run` is unknown or ended, or stored rows are corrupt.
    pub async fn resume(&self, run: RunId) -> Result<Session, JournalError> {
        self.writer.settled().await;
        let _reading = own(self.lock.clone()).await?;
        let mut db = self.db.lock().await;
        let row = db.run(run.get())?;
        if row.ended {
            return Err(JournalError::RunEnded(row.id));
        }
        let seed = row.seed()?;
        let records = db.records(row.id)?;
        let stops = db.stops(row.id)?;
        drop(db);
        if let Some(stop) = stops
            .iter()
            .find(|stop| usize::try_from(stop.after).map_or(true, |after| after > records.len()))
        {
            return Err(JournalError::Corrupt(format!(
                "expected a stop after at most the run's {} records, found one after record {}",
                records.len(),
                stop.after
            )));
        }
        Ok(Session::new(
            Arc::clone(&self.writer),
            self.lock.clone(),
            row.launch,
            Some(Resumed {
                run: Some(row.id),
                fork_parent: None,
                started_at: row.started_at,
                seed,
                records,
                stops,
            }),
        ))
    }

    /// Opens a new session that replays a prefix of `parent` up to `point` and
    /// then switches to live execution under a fresh run id.
    ///
    /// Unlike [`Journal::resume`], `fork` works on completed, paused, failed,
    /// canceled, or unfinished runs and leaves `parent` untouched. Every
    /// replayed record in the prefix is persisted onto the new child run so the
    /// child run is self-contained for inspection and further forks.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the lock cannot be acquired, `parent` is
    /// unknown, `point` is not present in `parent`, or stored rows are corrupt.
    pub async fn fork(
        &self,
        parent: RunId,
        point: ForkPoint,
        launch_override: Option<Launch>,
    ) -> Result<Session, JournalError> {
        self.writer.settled().await;
        let _reading = own(self.lock.clone()).await?;
        let mut db = self.db.lock().await;
        let row = db.run(parent.get())?;
        let seed = row.seed()?;
        let mut records = db.records(row.id)?;
        let stops = db.stops(row.id)?;
        drop(db);

        let prefix_len = resolve_fork_point(row.id, &records, row.paused_at_seq, &point)?;
        records.truncate(prefix_len);
        let prefix_limit = u64::try_from(prefix_len).unwrap_or(u64::MAX);
        let prefix_stops = stops
            .into_iter()
            .filter(|stop| stop.after < prefix_limit)
            .collect::<Vec<_>>();
        let launch = launch_override.unwrap_or(row.launch);

        Ok(Session::new(
            Arc::clone(&self.writer),
            self.lock.clone(),
            launch,
            Some(Resumed {
                run: None,
                fork_parent: Some(row.id),
                started_at: row.started_at,
                seed,
                records,
                stops: prefix_stops,
            }),
        ))
    }

    async fn prepare_async(
        path: &Path,
        create: bool,
    ) -> Result<Option<(PathBuf, LockFile)>, JournalError> {
        let owned = path.to_path_buf();
        let Ok(runtime) = Handle::try_current() else {
            // lint-allow(blocking-transitive): fallback only runs when no Tokio runtime is active
            return Self::prepare(&owned, create);
        };
        runtime
            .spawn_blocking(move || Self::prepare(&owned, create))
            .await
            .map_err(|source| JournalError::Io {
                context: format!("prepare {}", path.display()),
                source: io::Error::other(source),
            })?
    }

    fn prepare(path: &Path, create: bool) -> Result<Option<(PathBuf, LockFile)>, JournalError> {
        static MEMORY: AtomicU64 = AtomicU64::new(0);
        if in_memory(path) {
            if !create {
                return Ok(None);
            }
            let lock = LockFile {
                path: None,
                id: Some(Holder::Memory(MEMORY.fetch_add(1, Ordering::Relaxed))),
            };
            return Ok(Some((path.to_path_buf(), lock)));
        }
        utf8(path)?;
        let Some(resolved) = resolve(path, create)? else {
            return Ok(None);
        };
        let mut lock = resolved.clone().into_os_string();
        lock.push("-lck");
        let id = file_id(&resolved);
        let lock = LockFile {
            path: Some(PathBuf::from(lock)),
            id,
        };
        let opened = if resolved.to_str().is_some() {
            resolved
        } else {
            path.to_path_buf()
        };
        Ok(Some((opened, lock)))
    }
}

#[cfg(unix)]
fn file_id(path: &Path) -> Option<Holder> {
    fs::metadata(path)
        // lint-allow(swallowed-error): absent file identity falls back to OS file lock alone
        .ok()
        .map(|metadata| Holder::File(metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_id(_path: &Path) -> Option<Holder> {
    None
}

fn in_memory(path: &Path) -> bool {
    path.as_os_str() == ":memory:"
}

fn resolve(path: &Path, create: bool) -> Result<Option<PathBuf>, JournalError> {
    let failed = |source| JournalError::Io {
        context: format!("resolve {}", path.display()),
        source,
    };
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            if !create && metadata.len() == 0 {
                return Ok(None);
            }
        }
        Ok(_) => {
            return Err(failed(io::Error::new(
                io::ErrorKind::InvalidInput,
                "journal path is not a regular file",
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(failed)?;
        }
        Err(error) => return Err(failed(error)),
    }
    fs::canonicalize(path).map(Some).map_err(failed)
}

fn resolve_fork_point(
    run_id: i64,
    records: &[Stored],
    paused_at_seq: Option<u64>,
    point: &ForkPoint,
) -> Result<usize, JournalError> {
    match point {
        ForkPoint::PauseOrEnd => {
            let cutoff = paused_at_seq
                .and_then(|seq| usize::try_from(seq).ok())
                .unwrap_or(records.len())
                .min(records.len());
            Ok(cutoff)
        }
        ForkPoint::Record(count) => {
            if *count > records.len() {
                return Err(JournalError::ForkPointNotFound {
                    run: run_id,
                    detail: format!(
                        "record offset {count} exceeds run length of {} records",
                        records.len()
                    ),
                });
            }
            Ok(*count)
        }
        ForkPoint::BeforeSection {
            section,
            task_id,
            occurrence,
        } => {
            let target = (*occurrence).max(1);
            let found = find_section_event(
                records,
                "section_started",
                section,
                task_id.as_deref(),
                target,
            );
            found.ok_or_else(|| JournalError::ForkPointNotFound {
                run: run_id,
                detail: format_missing_section("before", section, task_id.as_deref(), target),
            })
        }
        ForkPoint::AfterSection {
            section,
            task_id,
            occurrence,
        } => {
            let target = (*occurrence).max(1);
            let found = find_section_event(
                records,
                "section_finished",
                section,
                task_id.as_deref(),
                target,
            );
            found
                .map(|index| index + 1)
                .ok_or_else(|| JournalError::ForkPointNotFound {
                    run: run_id,
                    detail: format_missing_section("after", section, task_id.as_deref(), target),
                })
        }
    }
}

fn find_section_event(
    records: &[Stored],
    event_kind: &str,
    section: &str,
    task_id: Option<&str>,
    target_occurrence: usize,
) -> Option<usize> {
    let mut seen = 0usize;
    for (index, stored) in records.iter().enumerate() {
        let record = &stored.record;
        if record.kind != RecordKind::Event {
            continue;
        }
        if let Some(expected_task) = task_id
            && record.task_id != expected_task
        {
            continue;
        }
        if record.payload.get("kind").and_then(Value::as_str) == Some(event_kind)
            && record.payload.get("section").and_then(Value::as_str) == Some(section)
        {
            seen += 1;
            if seen == target_occurrence {
                return Some(index);
            }
        }
    }
    None
}

fn format_missing_section(
    side: &str,
    section: &str,
    task_id: Option<&str>,
    occurrence: usize,
) -> String {
    let task_note = task_id.map_or_else(String::new, |id| format!(" on task {id:?}"));
    if occurrence <= 1 {
        format!("no matching section {side} {section:?}{task_note}")
    } else {
        format!("occurrence {occurrence} {side} section {section:?}{task_note} was not reached")
    }
}
