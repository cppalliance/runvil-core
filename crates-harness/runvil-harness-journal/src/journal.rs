use std::fmt;
use std::iter;
use std::path::Path;
use std::sync::Arc;

use runvil_harness::harness::{PromptSet, Record, RunId};
use runvil_journal::{AbandonGuard, ArchiveReader, ForkJournal, Position, Prefix};
use serde_json::Value;

use crate::db::{Db, History, ReplayHistory};
use crate::error::JournalError;
use crate::inspect::{
    MaterializedFiles, RecordingOptions, RunInfo, RunRecording, RunStatus, RunUsageReport,
    StoredRecord,
};
use crate::session::{Selection, Session, inputs};

mod lineage;
pub(crate) mod replay;
#[cfg(test)]
mod tests;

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
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Launch {
    /// Entry prompt reference.
    pub prompt: String,
    /// Prompt arguments string.
    pub args: String,
    /// Optional display label. The current setup selects models for live work.
    pub model: Option<String>,
}

/// Prompt recording and inspection over a trusted archive.
#[derive(Debug, Clone)]
pub struct Journal {
    db: Db,
}

/// A fixed replay prefix and its parent metadata. Starting rechecks the
/// selection under the writer lease, even for an empty prefix.
pub struct PreparedFork {
    journal: Journal,
    selection: Selection,
    parent: RunInfo,
}

impl fmt::Debug for PreparedFork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedFork")
            .field("parent", &self.parent().id)
            .field("prefix", &self.selection.records.len())
            .finish_non_exhaustive()
    }
}

impl PreparedFork {
    /// Parent metadata at selection time.
    #[must_use]
    pub fn parent(&self) -> &RunInfo {
        &self.parent
    }

    /// Host-defined startup metadata for a prepared parent.
    #[must_use]
    pub fn metadata(&self) -> Option<&Value> {
        self.selection
            .manifest
            .as_ref()
            .filter(|m| m["ready"] == true)?
            .get("agent")
    }

    /// Entry and complete archived source map, keyed by exact finder name.
    #[must_use]
    pub fn sources(&self) -> Option<(String, std::collections::BTreeMap<String, String>)> {
        let saved = self.selection.manifest.as_ref()?;
        Some((
            saved["entry"].as_str()?.to_owned(),
            serde_json::from_value(saved["sources"].clone()).ok()?,
        ))
    }

    /// Returns whether the selected prefix contains an issued effect without a
    /// matching recorded answer (for example, after an interrupted run was
    /// abandoned mid-inference).
    #[must_use]
    pub fn has_unanswered_effects(&self) -> bool {
        let mut open = std::collections::HashSet::new();
        for stored in &self.selection.records {
            let Some(id) = stored.record.effect_id else {
                continue;
            };
            match stored.record.kind {
                runvil_harness::harness::RecordKind::Effect => {
                    open.insert(id);
                }
                runvil_harness::harness::RecordKind::Answer => {
                    open.remove(&id);
                }
                runvil_harness::harness::RecordKind::Event => {}
            }
        }
        !open.is_empty()
    }

    /// Use this selection with the parent's launch or an edited launch.
    #[must_use]
    pub fn session(self, launch: Option<Launch>) -> Session {
        let launch = launch.unwrap_or(self.parent.launch);
        Session::new(self.journal.db, launch, Some(self.selection))
    }
}

impl Journal {
    /// Use a Host-supplied fork backend. The Host owns backend maintenance.
    #[must_use]
    pub fn from_backend(backend: Arc<dyn ForkJournal>) -> Self {
        Self::from_db(Db::from_backend(backend))
    }

    /// Restrict this handle to inspection, even for a writable backend.
    #[must_use]
    pub fn from_reader(reader: Arc<dyn ArchiveReader>) -> Self {
        Self::from_db(Db::from_reader(reader))
    }

    fn from_db(db: Db) -> Self {
        Self { db }
    }

    /// Open or create a writable SQLite journal. Use `:memory:` for a private run.
    ///
    /// # Errors
    /// Reports file, schema or storage failures.
    pub fn open(path: &Path) -> Result<Self, JournalError> {
        Db::open(path).map(Self::from_db)
    }

    /// Open for writing, returning `None` for a missing or empty file.
    ///
    /// # Errors
    /// Reports file, schema or storage failures.
    pub fn open_existing(path: &Path) -> Result<Option<Self>, JournalError> {
        Ok(Db::open_existing(path)?.map(Self::from_db))
    }

    /// Inspect a journal without modifying it. Missing or empty files yield `None`.
    ///
    /// # Errors
    /// Reports incompatible files or an unsafe standalone read.
    pub fn open_read_only(path: &Path) -> Result<Option<Self>, JournalError> {
        Ok(Db::open_read_only(path)?.map(Self::from_db))
    }

    /// Lists every interrupted or active run in ascending id order.
    ///
    /// # Errors
    /// Returns an error if the archive cannot be read.
    pub fn unfinished_runs(&self) -> Result<Vec<(RunId, Launch)>, JournalError> {
        Ok(self
            .db
            .unfinished_runs()?
            .into_iter()
            .filter(|row| row.status == RunStatus::Running)
            .map(|row| (row.id, row.launch))
            .collect())
    }

    /// Returns the sole unfinished run, if any.
    ///
    /// # Errors
    ///
    /// Refuses ambiguous selection. Use [`Self::unfinished_runs`] to choose an id.
    pub fn unfinished(&self) -> Result<Option<(RunId, Launch)>, JournalError> {
        let mut runs = self.unfinished_runs()?;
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
    pub fn has_runs(&self) -> Result<bool, JournalError> {
        Ok(!self.db.list_runs()?.is_empty())
    }

    /// Lists summary metadata for every run stored in the journal, ordered by
    /// ascending run id.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if querying the database fails.
    pub fn runs(&self) -> Result<Vec<RunInfo>, JournalError> {
        self.db.list_runs()
    }

    /// Returns summary metadata for one run.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if `run` is unknown or querying fails.
    pub fn run_info(&self, run: RunId) -> Result<RunInfo, JournalError> {
        self.db.run_info(run.get())
    }

    /// Reads a run's archived setup and exact prompt sources, if captured.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] for an unknown run or an unreadable archive.
    pub fn manifest(&self, run: RunId) -> Result<Option<Value>, JournalError> {
        self.db.manifest(run.get())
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
    pub fn prompt_sources(&self, run: RunId) -> Result<Option<(String, PromptSet)>, JournalError> {
        let Some(saved) = self.manifest(run)? else {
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
    pub fn outputs(&self, run: RunId) -> Result<Option<MaterializedFiles>, JournalError> {
        self.db.outputs(run.get())
    }

    /// Reconstructs every prompt store and virtual tool filesystem from `run`'s
    /// recorded `Vfs` effects up to `up_to_seq` (exclusive record count, or the
    /// entire run when `None`).
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if `run` is unknown or reading records fails.
    pub fn materialize(
        &self,
        run: RunId,
        up_to_seq: Option<usize>,
    ) -> Result<MaterializedFiles, JournalError> {
        let options = RecordingOptions {
            end: up_to_seq,
            ..RecordingOptions::default()
        };
        self.recording(run, options)?.materialize()
    }

    /// Reads run metadata, a prefix of the logical history and the requested
    /// archives together. The read transaction ends before this returns.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] for an unknown run or unreadable data.
    pub fn recording(
        &self,
        run: RunId,
        options: RecordingOptions,
    ) -> Result<RunRecording, JournalError> {
        self.db
            .read_report(run.get(), options.end, options.manifest, options.outputs)
    }

    /// Returns all records visible in `run`, including its inherited prefix.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if `run` is unknown or reading records fails.
    pub fn records(&self, run: RunId) -> Result<Vec<Record>, JournalError> {
        Ok(self
            .stored_records(run)?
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
    pub fn stored_records(&self, run: RunId) -> Result<Vec<StoredRecord>, JournalError> {
        Ok(self.recording(run, RecordingOptions::default())?.records)
    }

    /// Computes a token, tool-call, and latency usage summary for `run`, optionally
    /// truncated to `0..up_to_seq` and filtered to `task_filter`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if `run` is unknown or reading records fails.
    pub fn usage_report(
        &self,
        run: RunId,
        up_to_seq: Option<usize>,
        task_filter: Option<&str>,
    ) -> Result<RunUsageReport, JournalError> {
        let options = RecordingOptions {
            end: up_to_seq,
            ..RecordingOptions::default()
        };
        Ok(self.recording(run, options)?.usage_report(task_filter))
    }

    /// Returns the payload of the first matching event for `run`, `task_id`, and `kind`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if querying or decoding the event fails.
    pub fn first_event(
        &self,
        run: RunId,
        task_id: &str,
        kind: &str,
    ) -> Result<Option<Value>, JournalError> {
        self.find_event(run, task_id, kind, |event| Some(event.clone()))
    }

    /// Scans matching events for `run`, `task_id`, and `kind` in order until `pick` returns `Some`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if querying or decoding an event fails.
    pub fn find_event<T>(
        &self,
        run: RunId,
        task_id: &str,
        kind: &str,
        pick: impl FnMut(&Value) -> Option<T>,
    ) -> Result<Option<T>, JournalError> {
        self.db.find_event(run.get(), task_id, kind, pick)
    }

    /// Marks `run` as failed with `reason` and attempts a checkpoint.
    /// A pinned reader leaves the failure committed. Call [`Journal::checkpoint`]
    /// before copying just the database file.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the lock cannot be acquired, `run` is unknown, or updating fails.
    pub fn abandon(&self, run: RunId, reason: &str) -> Result<(), JournalError> {
        self.db.abandon(run.get(), AbandonGuard::Selected, reason)
    }

    /// Close the identified run only if it remains the sole candidate
    /// after acquiring the writer lease.
    ///
    /// # Errors
    /// Refuses multiple candidates and reports ownership or storage failures.
    pub fn abandon_if_only(&self, run: RunId, reason: &str) -> Result<(), JournalError> {
        self.db
            .abandon(run.get(), AbandonGuard::OnlyUnfinished, reason)
    }

    /// Retries truncation of the journal's write-ahead log. Returns `false`
    /// when SQLite is busy, for example while an older reader pins the log.
    /// A standalone copy also requires writers to stay idle during the copy.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if ownership or the checkpoint fails.
    pub fn checkpoint(&self) -> Result<bool, JournalError> {
        self.db.checkpoint()
    }

    /// Creates a new recording session for `launch`.
    /// On a read-only journal the recorder refuses to begin the run.
    #[must_use]
    pub fn start(&self, launch: Launch) -> Session {
        Session::new(self.db.clone(), launch, None)
    }

    /// Opens a new session that replays a prefix of `parent` up to `point` and
    /// then switches to live execution under a fresh run id.
    ///
    /// `fork` works on completed, paused, failed,
    /// canceled, or unfinished runs and leaves `parent` untouched. A child
    /// shares the validated prefix and stores only its own new records.
    /// A child interrupted during comparison cannot serve as a parent.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the lock cannot be acquired, `parent` is
    /// unknown, `point` is not present in `parent`, or stored rows are corrupt.
    pub fn fork(
        &self,
        parent: RunId,
        point: ForkPoint,
        launch_override: Option<Launch>,
    ) -> Result<Session, JournalError> {
        Ok(self.prepare_fork(parent, point)?.session(launch_override))
    }

    /// Select once before resolving a replacement prompt or Host policy.
    ///
    /// # Errors
    /// Returns the same selection errors as [`Self::fork`].
    pub fn prepare_fork(
        &self,
        parent: RunId,
        point: ForkPoint,
    ) -> Result<PreparedFork, JournalError> {
        self.db.require_writer()?;
        let ReplayHistory {
            #[cfg(test)]
                stops: _,
            row,
            snapshot,
            mut records,
            mut answers,
            controls,
            models,
            manifest,
        } = self.db.select_replay(parent.get(), &point)?;
        let seed = row.seed;
        let status = snapshot.info.status;

        let prefix_len = records.len();
        let at_end = prefix_len == snapshot.info.record_count;
        replay::validate_setup(
            row.id,
            manifest.as_ref(),
            prefix_len != 0 || !controls.is_empty(),
        )?;
        let through_end = matches!(point, ForkPoint::PauseOrEnd);
        let mut manifest = lineage::for_fork(manifest, point, prefix_len);
        // A marker at the cutoff belongs to the suffix, except when replaying
        // through the end (including cancellation with no subsequent record).
        if let Some(after) = manifest["cancel"]["after"].as_u64()
            && (after > prefix_len as u64
                || (after == prefix_len as u64
                    && (!at_end || status == RunStatus::Paused || !through_end)))
            && let Some(fields) = manifest.as_object_mut()
        {
            fields.remove("cancel");
        }
        if let Some(fields) = manifest.as_object_mut() {
            fields.remove("interrupted_at");
        }
        // Index only selected inputs, before pair validation clears the
        // answer payloads that identify a render deferring a send.
        let inputs = inputs(&records, &manifest, &controls).map_err(JournalError::Corrupt)?;
        replay::validate_pairs(
            row.id,
            &mut records,
            &mut answers,
            at_end && status == RunStatus::Completed,
        )?;
        let prefix_limit = u64::try_from(prefix_len).unwrap_or(u64::MAX);
        Ok(PreparedFork {
            journal: self.clone(),
            parent: snapshot.info,
            selection: Selection {
                inputs,
                prefix: Prefix {
                    parent: row.id.try_into()?,
                    revision: snapshot.revision,
                    end: Position(prefix_limit),
                },
                started_at: row.started_at,
                seed,
                records,
                answers,
                controls,
                models,
                manifest: Some(manifest),
            },
        })
    }
}

pub(crate) fn resolve_fork_point(
    info: &RunInfo,
    history: &mut History<'_>,
    point: &ForkPoint,
) -> Result<usize, JournalError> {
    let run_id = info.id.get();
    // Only an explicit restart can ignore a lost pause boundary. Treating
    // a missing marker as the end could replay the cancellation tail.
    if matches!(point, ForkPoint::Record(0)) {
        return Ok(0);
    }
    let clean = match (info.status, info.paused_at_seq) {
        (RunStatus::Paused, Some(seq)) => usize::try_from(seq)
            .ok()
            .filter(|&cut| cut <= info.record_count),
        (RunStatus::Paused, None) | (_, Some(_)) => None,
        (_, None) => Some(info.record_count),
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
            let found = history.section("section_started", section, task_id.as_deref(), target)?;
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
            let found = history.section("section_finished", section, task_id.as_deref(), target)?;
            found
                .map(|index| index + 1)
                .ok_or_else(|| JournalError::ForkPointNotFound {
                    run: run_id,
                    detail: format_missing_section("after", section, task_id.as_deref(), target),
                })
        }
    }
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
