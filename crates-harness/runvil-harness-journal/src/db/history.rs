//! One ordered view of a run's inherited ranges and its own suffix.

use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::Value;

use super::{
    Db, RunRow, SELECT_RUN, Stored, checked_chat_payload, corrupt_stop, record_row, run_info,
    run_row, stop_row,
};
use crate::error::JournalError;
use crate::inspect::{Materializer, RunInfo, RunRecording};
use crate::journal::replay::CutSearch;
use crate::journal::{self, ForkPoint};
use runvil_harness::harness::{RecordKind, StopAt};

#[cfg(test)]
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Visits {
    pub ancestors: usize,
    pub records: usize,
    pub bytes: usize,
    pub stops: usize,
    pub metadata_bytes: usize,
    pub final_bytes: usize,
    pub section_events: usize,
    pub boundary_probes: usize,
    pub diagnostic_rows: usize,
    pub freshness_checks: usize,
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

pub(crate) struct History<'a> {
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

    fn before(&self, cut: usize) -> Self {
        let cut = i64::try_from(cut).unwrap_or(i64::MAX);
        let segments = self
            .segments
            .iter()
            .take_while(|part| part.start < cut)
            .map(|part| Segment {
                owner: part.owner,
                start: part.start,
                end: part.end.min(cut),
            })
            .collect();
        Self {
            conn: self.conn,
            segments,
        }
    }

    pub(crate) fn section(
        &self,
        kind: &str,
        section: &str,
        task: Option<&str>,
        occurrence: usize,
    ) -> Result<Option<usize>, JournalError> {
        let mut stmt = self.conn.prepare_cached(SECTION_EVENTS)?;
        let mut remaining = occurrence.max(1);
        for part in &self.segments {
            let mut rows = stmt.query(params![part.owner, part.start, part.end, task])?;
            while let Some(row) = rows.next()? {
                #[cfg(test)]
                VISITS.with_borrow_mut(|v| v.section_events += 1);
                if row.get_ref(1)? == rusqlite::types::ValueRef::Text(kind.as_bytes())
                    && row.get_ref(2)? == rusqlite::types::ValueRef::Text(section.as_bytes())
                {
                    remaining -= 1;
                    if remaining == 0 {
                        return usize::try_from(row.get::<_, i64>(0)?)
                            .map(Some)
                            .map_err(|_| JournalError::Corrupt("invalid section position".into()));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Only a dropped answer immediately before the cut needs lookahead.
    pub(crate) fn splits_drops(&self, cut: usize) -> Result<bool, JournalError> {
        let seq = i64::try_from(cut).unwrap_or(i64::MAX);
        let part = self
            .segments
            .iter()
            .find(|part| part.end > seq)
            .ok_or_else(|| JournalError::Corrupt("missing cutoff position".into()))?;
        #[cfg(test)]
        VISITS.with_borrow_mut(|v| v.boundary_probes += 1);
        Ok(self.conn.query_row(
            "SELECT kind = 'answer' AND json_extract(payload, '$') IS 'Dropped' AND NOT EXISTS
                (SELECT 1 FROM stops WHERE run_id = ?1 AND position = ?2)
             FROM records WHERE run_id = ?1 AND seq = ?2",
            [part.owner, seq],
            |r| r.get(0),
        )?)
    }

    /// Feed the same search from compact rows. Let it inspect a position
    /// before decoding the stops and file receipt that follow that position.
    pub(crate) fn visit_tail(
        &self,
        cut: usize,
        end: usize,
        search: &mut CutSearch,
    ) -> Result<bool, JournalError> {
        let mut records = self.conn.prepare_cached(DIAGNOSTIC_RECORDS)?;
        let mut stops = self.conn.prepare_cached(RANGE_STOPS)?;
        let mut pos = cut;
        for part in &self.segments {
            let start = part.start.max(i64::try_from(cut).unwrap_or(i64::MAX));
            let limit = part.end.min(i64::try_from(end).unwrap_or(i64::MAX));
            if start >= limit {
                continue;
            }
            let bounds = [part.owner, start, limit];
            let mut rows = records.query(bounds)?;
            let mut notes = stops.query(bounds)?;
            let mut next = notes.next()?;
            while let Some(row) = rows.next()? {
                #[cfg(test)]
                VISITS.with_borrow_mut(|v| v.diagnostic_rows += 1);
                let record = record_row(row, pos)?;
                if search.before(pos, &record, stop_at(next, pos)?) {
                    return Ok(true);
                }
                while let Some(note) = next
                    && stop_at(next, pos)?
                {
                    search.stop(stop_row(note)?);
                    next = notes.next()?;
                }
                if search.observe(
                    pos,
                    &Stored {
                        record,
                        answer: answer_detail(row)?,
                    },
                ) {
                    return Ok(true);
                }
                pos += 1;
            }
        }
        if pos != end {
            return Err(JournalError::Corrupt(format!(
                "expected records through {end}, found {pos}"
            )));
        }
        Ok(false)
    }

    fn records(&self, expected: usize) -> Result<Vec<Stored>, JournalError> {
        let mut stmt = self.conn.prepare_cached(RECORDS)?;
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
                let mut item = Stored {
                    record: record_row(row, records.len())?,
                    answer: answer_detail(row)?,
                };
                if item.record.kind == RecordKind::Answer
                    && item.record.payload.pointer("/Chat/Ok").is_some()
                {
                    item.record.payload = checked_chat_payload(
                        &item.record.payload,
                        item.answer.as_ref(),
                        records.len(),
                    )?;
                }
                records.push(item);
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
        let mut inherited = self.conn.prepare_cached(RANGE_STOPS)?;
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

fn stop_at(note: Option<&rusqlite::Row<'_>>, pos: usize) -> Result<bool, JournalError> {
    let Some(note) = note else { return Ok(false) };
    let at = note
        .get::<_, i64>(0)
        .map_err(|err| corrupt_stop("position", &err))?;
    Ok(usize::try_from(at) == Ok(pos))
}

fn answer_detail(row: &rusqlite::Row<'_>) -> Result<Option<Value>, JournalError> {
    Ok(row
        .get::<_, Option<String>>(5)?
        .map(|s| serde_json::from_str(&s))
        .transpose()?)
}

pub(crate) struct Snapshot {
    pub(crate) info: RunInfo,
    open: Option<OpenRun>,
}

// Stops and startup changes can commit without appending an execution record.
// The record tail itself is already part of RunInfo.
struct OpenRun {
    metadata: Option<String>,
    stop: Option<(i64, i64)>,
}

pub(super) const RECORDS: &str = "SELECT task_id, task_seq, kind, effect_id, payload, answer, seq
    FROM records WHERE run_id = ?1 AND seq >= ?2 AND seq < ?3 ORDER BY seq";

pub(super) const DIAGNOSTIC_RECORDS: &str = "SELECT task_id, task_seq, kind, effect_id, payload,
    CASE WHEN kind = 'answer' AND json_type(payload, '$.VfsReceipt') IS NOT NULL THEN answer END, seq
    FROM records WHERE run_id = ?1 AND seq >= ?2 AND seq < ?3 ORDER BY seq";

pub(super) const RANGE_STOPS: &str = "SELECT position, ordinal, place, dropped FROM stops
    WHERE run_id = ?1 AND position >= ?2 AND position < ?3 ORDER BY position, ordinal";

pub(super) const SECTION_EVENTS: &str =
    "SELECT seq, json_extract(payload, '$.kind'), json_extract(payload, '$.section')
    FROM records WHERE run_id = ?1 AND seq >= ?2 AND seq < ?3
    AND kind = 'event' AND (?4 IS NULL OR task_id = ?4) ORDER BY seq";

pub(super) const LAST_STOP: &str = "SELECT position, ordinal FROM stops WHERE run_id = ?1
    ORDER BY position DESC, ordinal DESC LIMIT 1";

fn last_stop(conn: &Connection, run: i64) -> Result<Option<(i64, i64)>, JournalError> {
    let mut stmt = conn.prepare_cached(LAST_STOP)?;
    let mut rows = stmt.query([run])?;
    rows.next()?
        .map(|row| {
            Ok((
                row.get(0).map_err(|err| corrupt_stop("position", &err))?,
                row.get(1).map_err(|err| corrupt_stop("ordinal", &err))?,
            ))
        })
        .transpose()
}

impl Snapshot {
    pub(crate) fn validate(&self, db: &Db, resume: bool) -> Result<(), JournalError> {
        // Even a finished fork needs its parent identity, but an ended
        // parent cannot change between selection and writer acquisition.
        let Some(open) = &self.open else {
            return Ok(());
        };
        let run = self.info.id.get();
        let mut conn = db.lock_conn();
        let tx = conn.transaction()?;
        #[cfg(test)]
        VISITS.with_borrow_mut(|v| v.freshness_checks += 1);
        let info = run_info(&tx, run)?;
        if resume && info.ended_at.is_some() {
            return Err(JournalError::RunEnded(run));
        }
        if self.info != info
            || open.stop != last_stop(&tx, run)?
            || open.metadata != Db::metadata(&tx, run)?.map(|(text, _)| text)
        {
            return Err(JournalError::Changed(run));
        }
        Ok(())
    }
}

pub(crate) struct ReplayHistory {
    pub(crate) row: RunRow,
    pub(crate) snapshot: Snapshot,
    pub(crate) records: Vec<Stored>,
    pub(crate) stops: Vec<StopAt>,
    pub(crate) manifest: Option<Value>,
}

impl Db {
    #[cfg(test)]
    pub(crate) fn replay_history(&self, run: i64) -> Result<ReplayHistory, JournalError> {
        self.select_replay(run, Some(&ForkPoint::PauseOrEnd))
    }

    pub(crate) fn select_replay(
        &self,
        run: i64,
        point: Option<&ForkPoint>,
    ) -> Result<ReplayHistory, JournalError> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let mut stmt = tx.prepare_cached(SELECT_RUN)?;
        let row = run_row(
            stmt.query([run])?
                .next()?
                .ok_or(JournalError::UnknownRun(run))?,
        )?;
        if point.is_none() && row.ended {
            return Err(JournalError::RunEnded(run));
        }
        let info = run_info(&tx, run)?;
        let (manifest, metadata) = Self::read_setup(&tx, run)?.unzip();
        journal::replay::validate_inheritance(&info, manifest.as_ref())?;
        let open = if row.ended {
            None
        } else {
            Some(OpenRun {
                metadata,
                stop: last_stop(&tx, run)?,
            })
        };
        let restart = matches!(point, Some(ForkPoint::Record(0)));
        let history = History::new(&tx, run, restart.then_some(0))?;
        let total = info.record_count;
        let cut = point
            .map(|p| journal::resolve_fork_point(&info, &history, p))
            .transpose()?;
        let clean = info
            .paused_at_seq
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(total)
            .min(total);
        let limit = cut.map_or(total, |n| n.min(clean));
        let full = limit == total && !restart;
        let prefix;
        let selected = if full {
            &history
        } else {
            prefix = history.before(limit);
            &prefix
        };
        let records = selected.records(limit)?;
        let stop_count = tx
            .query_row(
                "SELECT stop_count FROM run_snapshots WHERE run_id = ?1",
                [run],
                |r| r.get(0),
            )
            .optional()?;
        if row.ended && manifest.is_some() && stop_count.is_none() {
            return Err(JournalError::Corrupt(format!(
                "missing final snapshot for run {run}"
            )));
        }
        let stops = selected.stops(stop_count.filter(|&n| full || n == 0))?;
        journal::replay::check_cut(&row, &records, &stops, cut, Some((&history, total)))?;
        Ok(ReplayHistory {
            row,
            snapshot: Snapshot { info, open },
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
