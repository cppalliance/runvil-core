//! One ordered view of a run's inherited ranges and its own suffix.

use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::Value;

use super::{Db, Stored, checked_chat_payload, record_row, run_info, stop_row};
use crate::error::JournalError;
use crate::inspect::{Materializer, RunInfo, RunRecording};
use runvil_harness::harness::{RecordKind, StopAt};

#[cfg(test)]
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Visits {
    pub ancestors: usize,
    pub records: usize,
    pub bytes: usize,
    pub stops: usize,
}

#[cfg(test)]
thread_local! {
    pub(super) static VISITS: std::cell::RefCell<Visits> = std::cell::RefCell::default();
}

struct Segment {
    owner: i64,
    start: i64,
    end: i64,
}

impl Segment {
    fn bounds(&self) -> [i64; 3] {
        [self.owner, self.start, self.end]
    }
}

pub(super) struct History<'a> {
    conn: &'a Connection,
    segments: Vec<Segment>,
}

impl<'a> History<'a> {
    pub(super) fn new(
        conn: &'a Connection,
        mut run: i64,
        end: Option<usize>,
    ) -> Result<Self, JournalError> {
        let mut end = end.and_then(|n| i64::try_from(n).ok()).unwrap_or(i64::MAX);
        let mut segments = Vec::new();
        let mut stmt = conn
            .prepare_cached("SELECT parent_run_id, replayed_records FROM runs WHERE run_id = ?1")?;
        while end > 0 {
            #[cfg(test)]
            VISITS.with_borrow_mut(|v| v.ancestors += 1);
            let (parent, start): (Option<i64>, i64) = stmt
                .query_row([run], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?
                .ok_or(JournalError::UnknownRun(run))?;
            if start < end {
                segments.push(Segment {
                    owner: run,
                    start,
                    end,
                });
            }
            // A grandchild can cut earlier than its parent's first local row.
            // Only the run ID has to decrease on every hop.
            if start == 0 {
                break;
            }
            end = end.min(start);
            run = parent.filter(|&p| p < run && start > 0).ok_or_else(|| {
                JournalError::Corrupt(format!("invalid parent or cutoff for run {run}"))
            })?;
        }
        segments.reverse();
        Ok(Self { conn, segments })
    }

    fn records(&self, expected: usize) -> Result<Vec<Stored>, JournalError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT task_id, task_seq, kind, effect_id, payload, answer, seq
             FROM records WHERE run_id = ?1 AND seq >= ?2 AND seq < ?3 ORDER BY seq",
        )?;
        let mut records = Vec::new();
        for part in &self.segments {
            let mut rows = stmt.query(part.bounds())?;
            while let Some(row) = rows.next()? {
                #[cfg(test)]
                {
                    let bytes = [row.get_ref(4)?, row.get_ref(5)?]
                        .iter()
                        .map(|value| match value {
                            rusqlite::types::ValueRef::Text(text) => text.len(),
                            _ => 0,
                        })
                        .sum::<usize>();
                    VISITS.with_borrow_mut(|v| {
                        v.records += 1;
                        v.bytes += bytes;
                    });
                }
                let mut record = record_row(row, records.len())?;
                let answer = row
                    .get::<_, Option<String>>(5)?
                    .map(|s| serde_json::from_str::<Value>(&s))
                    .transpose()?;
                if record.kind == RecordKind::Answer && record.payload.pointer("/Chat/Ok").is_some()
                {
                    record.payload =
                        checked_chat_payload(&record.payload, answer.as_ref(), records.len())?;
                }
                records.push(Stored { record, answer });
            }
        }
        if records.len() != expected {
            return Err(JournalError::Corrupt(format!(
                "expected {expected} records, found {}",
                records.len()
            )));
        }
        Ok(records)
    }

    fn stops(&self, expected: Option<i64>) -> Result<Vec<StopAt>, JournalError> {
        if expected == Some(0) {
            return Ok(Vec::new());
        }
        let mut inherited = self.conn.prepare_cached(
            "SELECT position, ordinal, place, dropped FROM stops
             WHERE run_id = ?1 AND position >= ?2 AND position < ?3 ORDER BY position, ordinal",
        )?;
        // Read the child's own stream through its actual end. A numeric
        // upper bound would silently filter out non-integer SQLite values.
        let mut local = self.conn.prepare_cached(
            "SELECT position, ordinal, place, dropped FROM stops
             WHERE run_id = ?1 ORDER BY position, ordinal",
        )?;
        let mut stops = Vec::new();
        for part in &self.segments {
            let mut rows = if part.end == i64::MAX {
                local.query([part.owner])?
            } else {
                inherited.query(part.bounds())?
            };
            while let Some(row) = rows.next()? {
                #[cfg(test)]
                VISITS.with_borrow_mut(|v| v.stops += 1);
                stops.push(stop_row(row)?);
            }
        }
        if let Some(count) = expected
            && usize::try_from(count) != Ok(stops.len())
        {
            return Err(JournalError::Corrupt(format!(
                "expected {count} stops, found {}",
                stops.len()
            )));
        }
        Ok(stops)
    }

    pub(super) fn find_event<T>(
        &self,
        task: &str,
        kind: &str,
        mut pick: impl FnMut(&Value) -> Option<T>,
    ) -> Result<Option<T>, JournalError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT payload FROM records WHERE run_id = ?1 AND seq >= ?2 AND seq < ?3
             AND task_id = ?4 AND kind = 'event' AND json_extract(payload, '$.kind') = ?5
             ORDER BY seq",
        )?;
        for part in &self.segments {
            let mut rows = stmt.query(params![part.owner, part.start, part.end, task, kind])?;
            while let Some(row) = rows.next()? {
                let payload = serde_json::from_str(&row.get::<_, String>(0)?)?;
                if let Some(found) = pick(&payload) {
                    return Ok(Some(found));
                }
            }
        }
        Ok(None)
    }

    /// Read only compact records for output reconstruction. The pause cutoff
    /// limits files, while the run length includes the entire cleanup tail.
    pub(super) fn materialize(
        &self,
        files: &mut Materializer,
        cutoff: Option<usize>,
    ) -> Result<(usize, i64), JournalError> {
        let mut records = self.conn.prepare_cached(
            "SELECT task_id, task_seq, kind, effect_id, payload, NULL, seq FROM records
             WHERE run_id = ?1 AND seq >= ?2 AND seq < ?3 ORDER BY seq",
        )?;
        let mut stops = self.conn.prepare_cached(
            "SELECT count(*) FROM stops WHERE run_id = ?1 AND position >= ?2 AND position < ?3",
        )?;
        let mut index = 0;
        let mut stop_count = 0;
        for part in &self.segments {
            let mut rows = records.query(part.bounds())?;
            while let Some(row) = rows.next()? {
                if cutoff.is_none_or(|cut| index < cut) {
                    files.push(&record_row(row, index)?)?;
                }
                index += 1;
            }
            if part.end != i64::MAX && usize::try_from(part.end) != Ok(index) {
                return Err(JournalError::Corrupt(format!(
                    "expected inherited records through position {}, found {index}",
                    part.end
                )));
            }
            stop_count += stops.query_row(part.bounds(), |row| row.get::<_, i64>(0))?;
        }
        if cutoff.is_some_and(|cut| cut > index) {
            return Err(JournalError::Corrupt(
                "pause beyond the end of the run".into(),
            ));
        }
        Ok((index, stop_count))
    }
}

pub(crate) struct ReplayHistory {
    pub(crate) info: RunInfo,
    pub(crate) records: Vec<Stored>,
    pub(crate) stops: Vec<StopAt>,
    pub(crate) manifest: Option<Value>,
}

impl Db {
    pub(crate) fn replay_history(&self, run: i64) -> Result<ReplayHistory, JournalError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let info = run_info(&tx, run)?;
        let manifest = Self::read_manifest(&tx, run)?;
        let history = History::new(&tx, run, None)?;
        let records = history.records(info.record_count)?;
        let stop_count = tx
            .query_row(
                "SELECT stop_count FROM run_snapshots WHERE run_id = ?1",
                [run],
                |r| r.get(0),
            )
            .optional()?;
        let stops = history.stops(stop_count)?;
        Ok(ReplayHistory {
            info,
            records,
            stops,
            manifest,
        })
    }

    pub(crate) fn read_report(
        &self,
        run: i64,
        end: Option<usize>,
        manifest: bool,
        outputs: bool,
    ) -> Result<RunRecording, JournalError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let info = run_info(&tx, run)?;
        Self::report_in(&tx, info, end, manifest, outputs)
    }

    pub(super) fn report_in(
        tx: &rusqlite::Transaction<'_>,
        info: RunInfo,
        end: Option<usize>,
        manifest: bool,
        outputs: bool,
    ) -> Result<RunRecording, JournalError> {
        let run = info.id.get();
        let count = end.unwrap_or(info.record_count).min(info.record_count);
        let records = History::new(tx, run, end)?.records(count)?;
        Ok(RunRecording {
            info,
            records,
            manifest: if manifest {
                Self::read_manifest(tx, run)?
            } else {
                None
            },
            outputs: if outputs {
                Self::read_outputs(tx, run)?
            } else {
                None
            },
        })
    }
}
