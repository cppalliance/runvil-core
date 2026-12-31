//! Prompt codecs and the boundary between Harness and storage identities.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use runvil_harness::RunSeed;
use runvil_harness::effect::EffectAnswer;
use runvil_harness::harness::{Record, RecordKind, RunId, StopAt, StopCheck};
use runvil_journal::{
    AbandonGuard, ArchiveBatch, ArchiveInfo, ArchiveReader, ArchiveView, ArchiveWriter, Batch,
    Entry, Error as BackendError, ForkJournal, Note, Origin, Position, SqliteJournal,
};
use runvil_types::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::JournalError;
use crate::inspect::{RunInfo, RunStatus};
use crate::journal::Launch;
use crate::{answer, history_codec};

mod archive;
mod history;
pub(crate) mod models;
pub(crate) use history::{History, ReplayHistory};

pub(crate) type Stored = crate::inspect::StoredRecord;

#[derive(Clone)]
pub(crate) enum Db {
    Sqlite(SqliteJournal),
    Backend(Arc<dyn ForkJournal>),
    Reader(Arc<dyn ArchiveReader>),
}

impl fmt::Debug for Db {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Db").finish_non_exhaustive()
    }
}

impl Db {
    pub(crate) fn from_backend(backend: Arc<dyn ForkJournal>) -> Self {
        Self::Backend(backend)
    }

    pub(crate) fn from_reader(reader: Arc<dyn ArchiveReader>) -> Self {
        Self::Reader(reader)
    }

    pub(crate) fn open(path: &Path) -> Result<Self, JournalError> {
        Ok(Self::Sqlite(if path == Path::new(":memory:") {
            SqliteJournal::memory()?
        } else {
            SqliteJournal::open_or_create(path)?
        }))
    }

    #[cfg(test)]
    pub(crate) fn memory() -> Self {
        Self::open(Path::new(":memory:")).unwrap()
    }

    pub(crate) fn open_existing(path: &Path) -> Result<Option<Self>, JournalError> {
        if !present(path)? {
            return Ok(None);
        }
        Ok(Some(Self::Sqlite(SqliteJournal::open_existing(path)?)))
    }

    pub(crate) fn open_read_only(path: &Path) -> Result<Option<Self>, JournalError> {
        if !present(path)? {
            return Ok(None);
        }
        Ok(Some(Self::Reader(Arc::new(SqliteJournal::open_read_only(
            path,
        )?))))
    }

    fn reader(&self) -> &dyn ArchiveReader {
        match self {
            Self::Sqlite(db) => db,
            Self::Backend(db) => db.as_ref(),
            Self::Reader(db) => db.as_ref(),
        }
    }

    pub(crate) fn require_writer(&self) -> Result<&dyn ForkJournal, JournalError> {
        match self {
            Self::Sqlite(db) => Ok(db),
            Self::Backend(db) => Ok(db.as_ref()),
            Self::Reader(_) => Err(JournalError::Io {
                context: "journal opened read-only".into(),
                source: io::ErrorKind::PermissionDenied.into(),
            }),
        }
    }

    pub(crate) fn checkpoint(&self) -> Result<bool, JournalError> {
        self.require_writer()?;
        let Self::Sqlite(db) = self else {
            return Ok(true);
        };
        match db.checkpoint() {
            Ok(()) => Ok(true),
            Err(BackendError::Busy(_)) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn list_runs(&self) -> Result<Vec<RunInfo>, JournalError> {
        self.reader().runs()?.iter().map(run_info).collect()
    }

    pub(crate) fn unfinished_runs(&self) -> Result<Vec<RunInfo>, JournalError> {
        self.reader()
            .unfinished_runs()?
            .iter()
            .filter(|info| !info.finished)
            .map(run_info)
            .collect()
    }

    pub(crate) fn view(&self, run: i64) -> Result<Box<dyn ArchiveView + '_>, JournalError> {
        let id = storage_id(run)?;
        let view = self.reader().archive(id)?;
        let info = view.info();
        let head = view.head();
        if info.id != id
            || head.id != id
            || head.end != info.end
            || head.terminal.is_some() != info.finished
        {
            return Err(JournalError::Corrupt(format!(
                "inconsistent snapshot for run {run}"
            )));
        }
        Ok(view)
    }

    pub(crate) fn run_info(&self, run: i64) -> Result<RunInfo, JournalError> {
        run_info(self.view(run)?.info())
    }

    pub(crate) fn find_event<T>(
        &self,
        run: i64,
        task: &str,
        kind: &str,
        mut pick: impl FnMut(&Value) -> Option<T>,
    ) -> Result<Option<T>, JournalError> {
        let mut view = match self.view(run) {
            Err(JournalError::UnknownRun(_)) => return Ok(None),
            other => other?,
        };
        // Published entries are immutable. Fix the end once, then release
        // the read snapshot before calling Host code, even on a live run.
        let end = view.head().end.0;
        let mut start = 0;
        while start < end {
            let entries = history::search_page(view.as_ref(), start, end)?;
            start += entries.len() as u64;
            let mut pinned = Some(view);
            for item in entries {
                if item.kind != RecordKind::Event.as_str() {
                    continue;
                }
                let body: Body = serde_json::from_str(&item.body)?;
                if body.task_id == task && body.payload["kind"] == kind {
                    drop(pinned.take());
                    if let Some(value) = pick(&body.payload) {
                        return Ok(Some(value));
                    }
                }
            }
            if start == end {
                break;
            }
            view = match pinned {
                Some(view) => view,
                None => self.view(run)?,
            };
        }
        Ok(None)
    }

    #[cfg(test)]
    pub(crate) fn records(&self, run: i64) -> Result<Vec<Stored>, JournalError> {
        Ok(self.read_report(run, None, false, false)?.records)
    }

    #[cfg(test)]
    pub(crate) fn stops(&self, run: i64) -> Result<Vec<StopAt>, JournalError> {
        let view = self.view(run)?;
        History::new(view.as_ref()).stops(view.head().end.0 + 1)
    }
}

fn storage_id(run: i64) -> Result<runvil_journal::RunId, JournalError> {
    run.try_into().map_err(|_| JournalError::UnknownRun(run))
}

fn present(path: &Path) -> Result<bool, JournalError> {
    if path == Path::new(":memory:") {
        return Ok(false);
    }
    match path.metadata() {
        Ok(meta) if meta.is_file() => Ok(meta.len() != 0),
        Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a journal file").into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

// The input doubles as the initial listing. Keep wall time separate from
// the seed and logical clock used to reproduce the parent's execution.
#[derive(Serialize, Deserialize)]
struct Summary {
    launch: Launch,
    seed: RunSeed,
    logical_start: i64,
    wall_start: i64,
    parent: Option<runvil_journal::RunId>,
    outcome: Option<Outcome>,
}

#[derive(Serialize, Deserialize)]
struct Outcome {
    status: String,
    result: String,
    ended_at: i64,
    paused_at_seq: Option<u64>,
    abandoned: bool,
}

pub(crate) struct RunRow {
    pub(crate) id: i64,
    pub(crate) started_at: Timestamp,
    pub(crate) paused_at_seq: Option<u64>,
    pub(crate) seed: RunSeed,
}

fn run_info(info: &ArchiveInfo) -> Result<RunInfo, JournalError> {
    Ok(run_metadata(info)?.0)
}

fn run_metadata(info: &ArchiveInfo) -> Result<(RunInfo, RunRow), JournalError> {
    let saved: Summary = serde_json::from_str(&info.summary)?;
    let outcome = saved.outcome.as_ref();
    let status = RunStatus::from_db(outcome.map(|value| value.status.as_str()));
    if info.finished != outcome.is_some()
        || info.finished == (status == RunStatus::Running)
        || info
            .parent
            .as_ref()
            .is_some_and(|p| Some(p.parent) != saved.parent || p.end > info.end)
    {
        return Err(JournalError::Corrupt(format!(
            "inconsistent summary for run {}",
            info.id.get()
        )));
    }
    let row = RunRow {
        id: info.id.get(),
        started_at: Timestamp::from_unix_millis(saved.logical_start),
        paused_at_seq: outcome.and_then(|outcome| outcome.paused_at_seq),
        seed: saved.seed,
    };
    Ok((
        RunInfo {
            id: RunId::from_raw(info.id.get()),
            launch: saved.launch,
            started_at: Timestamp::from_unix_millis(saved.wall_start),
            ended_at: outcome.map(|x| Timestamp::from_unix_millis(x.ended_at)),
            status,
            paused_at_seq: row.paused_at_seq,
            result: saved.outcome.map(|x| x.result),
            parent_run_id: saved.parent.map(|parent| RunId::from_raw(parent.get())),
            replayed_records: info.parent.as_ref().map_or(0, |parent| parent.end.0),
            record_count: usize::try_from(info.end.0)
                .map_err(|_| JournalError::Corrupt("record count exceeds address space".into()))?,
        },
        row,
    ))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

#[derive(Deserialize)]
struct Body {
    task_id: String,
    task_seq: u32,
    effect_id: Option<u64>,
    payload: Value,
    answer: Option<Value>,
}

fn encode(record: &Record, answer: Option<&Value>) -> Result<Entry, JournalError> {
    #[derive(Serialize)]
    struct Borrowed<'a> {
        task_id: &'a str,
        task_seq: u32,
        effect_id: Option<u64>,
        payload: &'a Value,
        answer: Option<&'a Value>,
    }
    // Keep ordered model output once, deriving the compact summary on read.
    let marker;
    let payload =
        if record.kind == RecordKind::Answer && record.payload.pointer("/Chat/Ok").is_some() {
            marker = json!({"Chat":{"Ok":null}});
            &marker
        } else {
            &record.payload
        };
    Ok(Entry {
        kind: record.kind.as_str().to_owned(),
        body: serde_json::to_string(&Borrowed {
            task_id: &record.task_id,
            task_seq: record.task_seq,
            effect_id: record.effect_id,
            payload,
            answer,
        })?,
    })
}

fn decode_header(entry: &Entry, index: usize) -> Result<Stored, JournalError> {
    let kind = RecordKind::parse(&entry.kind).ok_or_else(|| {
        JournalError::Corrupt(format!(
            "unexpected kind {:?} at record {index}",
            entry.kind
        ))
    })?;
    let Body {
        task_id,
        task_seq,
        effect_id,
        payload,
        answer,
    } = serde_json::from_str(&entry.body)?;
    Ok(Stored {
        record: Record {
            task_id,
            task_seq,
            effect_id,
            kind,
            payload,
        },
        answer,
    })
}

fn finish_decode(
    mut item: Stored,
    index: usize,
) -> Result<(Stored, Option<EffectAnswer>), JournalError> {
    let mut decoded = None;
    if item.record.kind == RecordKind::Answer && item.record.payload.pointer("/Chat/Ok").is_some() {
        let invalid =
            || JournalError::Corrupt(format!("inconsistent model answer at record {index}"));
        if item.record.payload != json!({"Chat":{"Ok":null}}) {
            return Err(invalid());
        }
        let detail = history_codec::semantic_detail(item.answer.as_ref().ok_or_else(invalid)?);
        let Ok(chat @ EffectAnswer::Chat(Ok(_))) = answer::chat(&detail) else {
            return Err(invalid());
        };
        item.record.payload = chat.record();
        decoded = Some(chat);
    }
    Ok((item, decoded))
}

fn decode(entry: &Entry, index: usize) -> Result<Stored, JournalError> {
    Ok(decode_row(entry, index)?.0)
}

fn decode_row(entry: &Entry, index: usize) -> Result<(Stored, Option<EffectAnswer>), JournalError> {
    finish_decode(decode_header(entry, index)?, index)
}

#[derive(Serialize, Deserialize)]
struct Stop {
    kind: String,
    check: u32,
    at: String,
    reached: u32,
}

fn decode_stop(note: &Note) -> Result<StopAt, JournalError> {
    let invalid = || {
        JournalError::Corrupt(format!(
            "invalid stop {} after record {}",
            note.ordinal, note.at.0
        ))
    };
    let stop: Stop = serde_json::from_str(&note.body).map_err(|_| invalid())?;
    if stop.kind != "stop" || stop.check == 0 {
        return Err(invalid());
    }
    Ok(StopAt {
        after: note.at.0,
        check: stop.check,
        at: StopCheck::parse(&stop.at).ok_or_else(invalid)?,
        reached: stop.reached,
    })
}

pub(crate) struct DbWriter {
    #[cfg(test)]
    db: Db,
    ordinal: u64,
    writer: Box<dyn ArchiveWriter>,
    end: Position,
    selected: Option<Position>,
    summary: Summary,
    source_count: usize,
    outputs: OutputLog,
}

// Retain the ordered file subset, not a second run history. A breakpoint
// may exclude the last committed mutation, and a failed finish can retry.
#[derive(Default)]
struct OutputLog {
    records: Vec<(u64, Record)>,
    pending: HashSet<Option<u64>>,
}

impl OutputLog {
    fn observe(&mut self, seq: u64, record: Cow<'_, Record>) {
        let file = record.payload.get("Vfs").is_some();
        match record.kind {
            RecordKind::Effect if file => {
                self.pending.insert(record.effect_id);
            }
            RecordKind::Answer
                if self.pending.remove(&record.effect_id)
                    || file
                    || record.payload.get("VfsReceipt").is_some() => {}
            _ => return,
        }
        self.records.push((seq, record.into_owned()));
    }
}

impl DbWriter {
    pub(crate) fn id(&self) -> i64 {
        self.writer.id().get()
    }

    fn commit(&mut self, batch: &ArchiveBatch) -> Result<(), JournalError> {
        let expected = self.end.0 + batch.changes.entries.len() as u64;
        let end = self.writer.commit(batch)?;
        if end.0 != expected {
            return Err(JournalError::Corrupt(format!(
                "expected record {expected}, found {}",
                end.0
            )));
        }
        self.ordinal = if self.end == end {
            self.ordinal + batch.notes.len() as u64
        } else {
            0
        };
        self.end = end;
        Ok(())
    }

    pub(crate) fn publish_verified(
        &mut self,
        records: Vec<Stored>,
        cut_controls: &[(
            runvil_harness::harness::ControlPoint,
            runvil_harness::harness::Control,
        )],
    ) -> Result<(), JournalError> {
        let count = records.len() as u64;
        if self.selected != Some(Position(count)) {
            return Err(JournalError::Changed(self.id()));
        }
        let mut batch = ArchiveBatch::default();
        for (ordinal, (point, control)) in (0_u64..).zip(cut_controls) {
            if point.after != count {
                return Err(JournalError::Corrupt("invalid cut control position".into()));
            }
            models::encode_control(&mut batch, self.id(), *point, ordinal, control)?;
        }
        let end = if batch.notes.is_empty() && batch.attachments.is_empty() {
            self.writer.publish_prefix()?
        } else {
            self.writer.publish_prefix_with(&batch)?
        };
        if end.0 != count {
            return Err(JournalError::Changed(self.id()));
        }
        self.selected = None;
        self.end = end;
        self.ordinal = batch.notes.len() as u64;
        for (seq, row) in (0..).zip(records) {
            self.outputs.observe(seq, Cow::Owned(row.record));
        }
        Ok(())
    }

    #[cfg(test)]
    fn publish_fork(&mut self, count: u64) -> Result<(), JournalError> {
        let parent = self
            .summary
            .parent
            .ok_or(JournalError::Changed(self.id()))?;
        let records = {
            let view = self.db.view(parent.get())?;
            History::new(view.as_ref()).records(usize::try_from(count).unwrap())?
        };
        self.publish_verified(records, &[])
    }

    pub(crate) fn append(
        &mut self,
        seq: u64,
        record: &Record,
        answer: Option<&Value>,
    ) -> Result<(), JournalError> {
        self.append_entries(seq, vec![encode(record, answer)?])?;
        self.outputs.observe(seq, Cow::Borrowed(record));
        Ok(())
    }

    // Only effects and answers contribute to the file projection.
    pub(crate) fn append_events<'a>(
        &mut self,
        seq: u64,
        records: impl Iterator<Item = &'a Record>,
    ) -> Result<(), JournalError> {
        let entries = records
            .map(|row| encode(row, None))
            .collect::<Result<_, _>>()?;
        self.append_entries(seq, entries)
    }

    fn append_entries(&mut self, seq: u64, entries: Vec<Entry>) -> Result<(), JournalError> {
        if seq != self.end.0 {
            return Err(JournalError::Corrupt(format!(
                "expected record {}, found {seq}",
                self.end.0
            )));
        }
        self.commit(&ArchiveBatch {
            changes: Batch {
                entries,
                ..Batch::default()
            },
            ..ArchiveBatch::default()
        })
    }

    pub(crate) fn stop(&mut self, stop: StopAt) -> Result<(), JournalError> {
        if stop.after != self.end.0 || stop.check == 0 {
            return Err(JournalError::Corrupt(format!(
                "invalid stop at record {}",
                stop.after
            )));
        }
        let mut batch = ArchiveBatch::default();
        models::encode_control(
            &mut batch,
            self.id(),
            runvil_harness::harness::ControlPoint {
                after: stop.after,
                check: stop.check,
                at: stop.at,
            },
            self.ordinal,
            &runvil_harness::harness::Control::Stop(stop.reached),
        )?;
        self.commit(&batch)
    }
}

#[cfg(test)]
#[path = "db-tests.rs"]
mod tests;

#[cfg(test)]
mod fork_tests;
