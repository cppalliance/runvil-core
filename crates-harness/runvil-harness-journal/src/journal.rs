use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::iter;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use runvil_harness::harness::{PromptSet, Record, RecordKind, RunId};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::Mutex;

use crate::db::{Db, ReplayHistory, Stored, utf8};
use crate::error::JournalError;
use crate::inspect::{
    MaterializedFiles, RecordingOptions, RunInfo, RunRecording, RunStatus, RunUsageReport,
    StoredRecord,
};
use crate::session::{DbLock, Holder, LockFile, Resumed, Session, own};

mod lineage;
mod replay;
#[cfg(test)]
mod tests;

pub(crate) use lineage::Snapshot;
pub(crate) use replay::valid_prepared_setup;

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
    /// Optional display label. The current setup selects models for live work.
    pub model: Option<String>,
}

/// Persistent SQLite journal of runs and their recorded effects.
#[derive(Debug, Clone)]
pub struct Journal {
    db: Arc<Mutex<Db>>,
    writer: Arc<DbLock>,
    lock: LockFile,
}

/// A fixed replay prefix and its parent metadata. Starting rechecks the
/// parent under the writer lease, even when the prefix is empty.
pub struct PreparedFork {
    journal: Journal,
    resumed: Resumed,
    snapshot: Snapshot,
}

impl fmt::Debug for PreparedFork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedFork")
            .field("parent", &self.parent().id)
            .field("prefix", &self.resumed.records.len())
            .finish_non_exhaustive()
    }
}

impl PreparedFork {
    /// Parent metadata at selection time.
    #[must_use]
    pub fn parent(&self) -> &RunInfo {
        &self.snapshot.info
    }

    /// Host-defined startup metadata for a prepared parent.
    #[must_use]
    pub fn metadata(&self) -> Option<&Value> {
        self.resumed
            .manifest
            .as_ref()
            .filter(|m| m["ready"] == true)?
            .get("agent")
    }

    /// Entry and complete archived source map, keyed by exact finder name.
    #[must_use]
    pub fn sources(&self) -> Option<(String, std::collections::BTreeMap<String, String>)> {
        let saved = self.resumed.manifest.as_ref()?;
        Some((
            saved["entry"].as_str()?.to_owned(),
            serde_json::from_value(saved["sources"].clone()).ok()?,
        ))
    }

    /// Use this selection with the parent's launch or an edited launch.
    #[must_use]
    pub fn session(mut self, launch: Option<Launch>) -> Session {
        let launch = launch.unwrap_or_else(|| self.parent().launch.clone());
        self.resumed.snapshot = Some(self.snapshot);
        Session::new(
            self.journal.writer,
            self.journal.lock,
            launch,
            Some(self.resumed),
        )
    }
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
        spawn_blocking("open journal".to_owned(), move || {
            Self::from_db(Db::open(&opened)?, lock)
        })
        .await
    }

    /// Opens an existing journal at `path` for writing. Its format must match.
    /// Use [`Journal::open_read_only`] for inspection.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the path is invalid or the database cannot be opened.
    pub async fn open_existing(path: &Path) -> Result<Option<Journal>, JournalError> {
        let Some((opened, lock)) = Self::prepare_async(path, false).await? else {
            return Ok(None);
        };
        spawn_blocking("open existing journal".to_owned(), move || {
            Db::open_existing(&opened)?
                .map(|db| Self::from_db(db, lock))
                .transpose()
        })
        .await
    }

    /// Opens an existing journal for inspection without migrating its schema
    /// or creating a writer lock. Returns `None` for a missing or empty file
    /// or an empty schema. Partial and foreign schemas are errors.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the file cannot be inspected safely.
    pub async fn open_read_only(path: &Path) -> Result<Option<Journal>, JournalError> {
        let path = path.to_path_buf();
        spawn_blocking("open read-only journal".to_owned(), move || {
            Db::open_read_only(&path)?
                .map(|db| {
                    Self::from_db(
                        db,
                        LockFile {
                            path: None,
                            id: None,
                        },
                    )
                })
                .transpose()
        })
        .await
    }

    fn from_db(db: Db, lock: LockFile) -> Result<Journal, JournalError> {
        // For inspection, connect shares the query-only connection. Even
        // start(), which builds a Session infallibly, cannot insert a run.
        let writer = db.connect()?;
        Ok(Journal {
            db: Arc::new(Mutex::new(db)),
            writer: Arc::new(DbLock::new(writer)),
            lock,
        })
    }

    fn require_writer(&self) -> Result<(), JournalError> {
        // Writable files have a lock path; memory journals have a unique id.
        if self.lock.path.is_none() && self.lock.id.is_none() {
            return Err(JournalError::Io {
                context: "journal opened read-only".to_owned(),
                source: io::Error::from(io::ErrorKind::PermissionDenied),
            });
        }
        Ok(())
    }

    async fn reader(&self) -> tokio::sync::MutexGuard<'_, Db> {
        self.writer.settled().await;
        self.db.lock().await
    }

    /// Lists every interrupted or active run in ascending id order.
    ///
    /// # Errors
    /// Returns an error if the archive cannot be read.
    pub async fn unfinished_runs(&self) -> Result<Vec<(RunId, Launch)>, JournalError> {
        Ok(self
            .reader()
            .await
            .unfinished()?
            .into_iter()
            .map(|row| (RunId::from_raw(row.id), row.launch))
            .collect())
    }

    /// Returns the sole unfinished run, if any.
    ///
    /// # Errors
    ///
    /// Refuses ambiguous selection. Use [`Self::unfinished_runs`] to choose an id.
    pub async fn unfinished(&self) -> Result<Option<(RunId, Launch)>, JournalError> {
        let mut runs = self.unfinished_runs().await?;
        if runs.len() > 1 {
            return Err(JournalError::Ambiguous(
                runs.into_iter().map(|(id, _)| id.get()).collect(),
            ));
        }
        Ok(runs.pop())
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

    /// Reads a run's archived setup and exact prompt sources, if captured.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] for an unknown run or an unreadable archive.
    pub async fn manifest(&self, run: RunId) -> Result<Option<Value>, JournalError> {
        self.reader().await.manifest(run.get())
    }

    /// Returns the saved entry name and a text-only finder for this run.
    /// Pass them to [`host.parse_with(&sources, &entry)`](runvil_harness::Host::parse_with).
    /// Names are exact keys, including names that look like paths. The finder
    /// never falls back to the Host's finder or reads the original files.
    ///
    /// Checks the entire `prompts:` graph without running Lua or loading
    /// Plugins. Use [`Self::manifest`] to inspect the raw text without parsing.
    /// Returns `None` if the run has no archived setup.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] for an unknown run, an unreadable archive,
    /// a parse error, a missing link or an unreachable source.
    pub async fn prompt_sources(
        &self,
        run: RunId,
    ) -> Result<Option<(String, PromptSet)>, JournalError> {
        let Some(saved) = self.manifest(run).await? else {
            return Ok(None);
        };
        let prompt = replay::source_graph(run.get(), &saved)?;
        drop(saved);
        let mut sources = PromptSet::new();
        for file in iter::once(&prompt).chain(prompt.linked().map(AsRef::as_ref)) {
            sources.insert(file.file(), file.source());
        }
        Ok(Some((prompt.file().to_owned(), sources)))
    }

    /// Reads files saved at finalization, using the clean cutoff for a pause.
    /// Returns `None` when the run has not saved a final snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] for an unknown run or an unreadable snapshot.
    pub async fn outputs(&self, run: RunId) -> Result<Option<MaterializedFiles>, JournalError> {
        self.reader().await.outputs(run.get())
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
        let options = RecordingOptions {
            end: up_to_seq,
            ..RecordingOptions::default()
        };
        self.recording(run, options).await?.materialize()
    }

    /// Reads run metadata, a prefix of the logical history and the requested
    /// archives together. The read transaction ends before this returns.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] for an unknown run or unreadable data.
    pub async fn recording(
        &self,
        run: RunId,
        options: RecordingOptions,
    ) -> Result<RunRecording, JournalError> {
        self.reader()
            .await
            .read_report(run.get(), options.end, options.manifest, options.outputs)
    }

    /// Returns all records visible in `run`, including its inherited prefix.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if `run` is unknown or reading records fails.
    pub async fn records(&self, run: RunId) -> Result<Vec<Record>, JournalError> {
        Ok(self
            .stored_records(run)
            .await?
            .into_iter()
            .map(|stored| stored.record)
            .collect())
    }

    /// Returns records with their details, including ordered model output and
    /// metrics. Each successful model answer supplies its compact summary.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if `run` is unknown or reading records fails.
    pub async fn stored_records(&self, run: RunId) -> Result<Vec<StoredRecord>, JournalError> {
        Ok(self
            .recording(run, RecordingOptions::default())
            .await?
            .records)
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
        let options = RecordingOptions {
            end: up_to_seq,
            ..RecordingOptions::default()
        };
        Ok(self
            .recording(run, options)
            .await?
            .usage_report(task_filter))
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

    /// Marks `run` as failed with `reason` and attempts a checkpoint.
    /// A pinned reader leaves the failure committed. Call [`Journal::checkpoint`]
    /// before copying just the database file.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the lock cannot be acquired, `run` is unknown, or updating fails.
    pub async fn abandon(&self, run: RunId, reason: &str) -> Result<(), JournalError> {
        let reason = reason.to_owned();
        self.write_and_checkpoint(move |db| {
            db.run(run.get())?;
            db.end(run.get(), "failed", &reason, None)
        })
        .await
        .map(|_| ())
    }

    /// Close the identified run only if it remains the sole candidate
    /// after acquiring the writer lease.
    ///
    /// # Errors
    /// Refuses multiple candidates and reports ownership or storage failures.
    pub async fn abandon_if_only(&self, run: RunId, reason: &str) -> Result<(), JournalError> {
        let reason = reason.to_owned();
        self.write_and_checkpoint(move |db| {
            let runs = db.unfinished()?;
            if runs.len() > 1 {
                return Err(JournalError::Ambiguous(
                    runs.into_iter().map(|r| r.id).collect(),
                ));
            }
            if runs.first().is_none_or(|row| row.id != run.get()) {
                return Err(JournalError::Changed(run.get()));
            }
            db.end(run.get(), "failed", &reason, None)
        })
        .await
        .map(|_| ())
    }

    /// Retries truncation of the journal's write-ahead log. Returns `false`
    /// when SQLite is busy, for example while an older reader pins the log.
    /// A standalone copy also requires writers to stay idle during the copy.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if ownership or the checkpoint fails.
    pub async fn checkpoint(&self) -> Result<bool, JournalError> {
        self.write_and_checkpoint(|_| Ok(())).await
    }

    async fn write_and_checkpoint(
        &self,
        write: impl FnOnce(&mut Db) -> Result<(), JournalError> + Send + 'static,
    ) -> Result<bool, JournalError> {
        self.require_writer()?;
        self.writer.settled().await;
        let owned = own(self.lock.clone()).await?;
        let writer = Arc::clone(&self.writer);
        spawn_blocking("checkpoint journal".to_owned(), move || {
            // Dropping the async caller cannot release the lease early.
            let _owned = owned;
            let mut db = writer.blocking_lock();
            write(&mut db)?;
            db.checkpoint()
        })
        .await
    }

    /// Creates a new recording session for `launch`.
    /// On a read-only journal the recorder refuses to begin the run.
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
        self.require_writer()?;
        self.writer.settled().await;
        let _reading = own(self.lock.clone()).await?;
        let mut db = self.db.lock().await;
        let row = db.run(run.get())?;
        if row.ended {
            return Err(JournalError::RunEnded(row.id));
        }
        let seed = row.seed()?;
        let ReplayHistory {
            info,
            records,
            stops,
            manifest,
        } = db.replay_history(row.id)?;
        replay::validate_inheritance(&info, manifest.as_ref())?;
        let snapshot = Snapshot::new(info, &row, &records, &stops, manifest.as_ref())?;
        drop(db);
        replay::validate_setup(
            row.id,
            manifest.as_ref(),
            !records.is_empty() || !stops.is_empty(),
        )?;
        replay::validate_cut(&row, &records, &stops, None)?;
        replay::validate_pairs(row.id, &records, records.len(), RunStatus::Running)?;
        Ok(Session::new(
            Arc::clone(&self.writer),
            self.lock.clone(),
            row.launch,
            Some(Resumed {
                snapshot: Some(snapshot),
                run: Some(row.id),
                fork_parent: None,
                started_at: row.started_at,
                seed,
                records,
                stops,
                manifest,
            }),
        ))
    }

    /// Opens a new session that replays a prefix of `parent` up to `point` and
    /// then switches to live execution under a fresh run id.
    ///
    /// Unlike [`Journal::resume`], `fork` works on completed, paused, failed,
    /// canceled, or unfinished runs and leaves `parent` untouched. A child
    /// shares the validated prefix and stores only its own new records.
    /// A child interrupted during comparison cannot serve as a parent.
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
        Ok(self
            .prepare_fork(parent, point)
            .await?
            .session(launch_override))
    }

    /// Select once before resolving a replacement prompt or Host policy.
    ///
    /// # Errors
    /// Returns the same selection errors as [`Self::fork`].
    pub async fn prepare_fork(
        &self,
        parent: RunId,
        point: ForkPoint,
    ) -> Result<PreparedFork, JournalError> {
        self.require_writer()?;
        self.writer.settled().await;
        let _reading = own(self.lock.clone()).await?;
        let mut db = self.db.lock().await;
        let row = db.run(parent.get())?;
        let seed = row.seed()?;
        let ReplayHistory {
            info,
            mut records,
            stops,
            manifest,
        } = db.replay_history(row.id)?;
        replay::validate_inheritance(&info, manifest.as_ref())?;
        let status = info.status;
        drop(db);

        let prefix_len = resolve_fork_point(row.id, &records, status, row.paused_at_seq, &point)?;
        replay::validate_setup(row.id, manifest.as_ref(), prefix_len != 0)?;
        replay::validate_cut(&row, &records, &stops, Some(prefix_len))?;
        replay::validate_pairs(row.id, &records, prefix_len, status)?;
        let snapshot = Snapshot::new(info, &row, &records, &stops, manifest.as_ref())?;
        let mut manifest = lineage::for_fork(manifest, &point, prefix_len);
        // A marker at the cutoff belongs to the suffix, except when replaying
        // through the end (including cancellation with no subsequent record).
        if let Some(after) = manifest["cancel"]["after"].as_u64()
            && (after > prefix_len as u64
                || (after == prefix_len as u64
                    && (prefix_len != records.len()
                        || status == RunStatus::Paused
                        || !matches!(point, ForkPoint::PauseOrEnd))))
            && let Some(fields) = manifest.as_object_mut()
        {
            fields.remove("cancel");
        }
        records.truncate(prefix_len);
        let prefix_limit = u64::try_from(prefix_len).unwrap_or(u64::MAX);
        let prefix_stops = stops
            .into_iter()
            .filter(|stop| stop.after < prefix_limit)
            .collect::<Vec<_>>();
        Ok(PreparedFork {
            journal: self.clone(),
            snapshot,
            resumed: Resumed {
                snapshot: None,
                run: None,
                fork_parent: Some(row.id),
                started_at: row.started_at,
                seed,
                records,
                stops: prefix_stops,
                manifest: Some(manifest),
            },
        })
    }

    async fn prepare_async(
        path: &Path,
        create: bool,
    ) -> Result<Option<(PathBuf, LockFile)>, JournalError> {
        let owned = path.to_path_buf();
        spawn_blocking(format!("prepare {}", path.display()), move || {
            Self::prepare(&owned, create)
        })
        .await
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

async fn spawn_blocking<T: Send + 'static>(
    context: String,
    work: impl FnOnce() -> Result<T, JournalError> + Send + 'static,
) -> Result<T, JournalError> {
    if let Ok(runtime) = Handle::try_current() {
        return runtime
            .spawn_blocking(work)
            .await
            .map_err(|source| JournalError::Io {
                context,
                source: io::Error::other(source),
            })?;
    }
    // A Host can also drive the journal on a non-Tokio executor.
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .spawn(move || {
            // Only a canceled caller can close this receiver.
            let _ = send.send(work());
        })
        .map_err(|source| JournalError::Io {
            context: context.clone(),
            source,
        })?;
    receive.await.map_err(|source| JournalError::Io {
        context,
        source: io::Error::other(source),
    })?
}

#[cfg(unix)]
fn file_id(path: &Path) -> Option<Holder> {
    fs::metadata(path)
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
    status: RunStatus,
    paused_at_seq: Option<u64>,
    point: &ForkPoint,
) -> Result<usize, JournalError> {
    // Only an explicit restart can ignore a lost pause boundary. Treating
    // a missing marker as the end could replay the cancellation tail.
    if matches!(point, ForkPoint::Record(0)) {
        return Ok(0);
    }
    let clean = match (status, paused_at_seq) {
        (RunStatus::Paused, Some(seq)) => usize::try_from(seq)
            .ok()
            .filter(|&cut| cut <= records.len()),
        (RunStatus::Paused, None) | (_, Some(_)) => None,
        (_, None) => Some(records.len()),
    }
    .ok_or_else(|| {
        JournalError::Corrupt(format!(
            "run {run_id} has an invalid pause cutoff; nearest safe position: 0"
        ))
    })?;
    match point {
        ForkPoint::PauseOrEnd => Ok(clean),
        ForkPoint::Record(count) => Ok(*count),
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
