//! Select a logical prefix and its boundary notes from one pinned archive.

use runvil_harness::harness::RecordKind;
#[cfg(test)]
use runvil_harness::harness::StopAt;
use runvil_journal::{ArchiveView, Entry, Note, Position, Revision};
use serde_json::Value;

use super::{Body, Db, RunRow, Stored, decode, decode_row, decode_stop, run_info, run_metadata};
use crate::error::JournalError;
use crate::history_codec::{self, Answers};
use crate::inspect::{RunInfo, RunRecording};
use crate::journal::replay::CutSearch;
use crate::journal::{self, ForkPoint};

pub(crate) struct History<'a> {
    view: &'a dyn ArchiveView,
    selected: Vec<Stored>,
    answers: Answers,
}

const PAGE: u64 = 64;

// Exact known ranges use larger pages without search lookahead. Check each
// response before treating its entries as the complete selected prefix.
pub(super) fn visit_entries(
    view: &dyn ArchiveView,
    mut start: usize,
    limit: usize,
    mut visit: impl FnMut(usize, &Entry) -> Result<(), JournalError>,
) -> Result<(), JournalError> {
    while start < limit {
        let end = limit.min(start.saturating_add(128));
        let entries = view.entries(Position(start as u64)..Position(end as u64))?;
        if entries.len() != end - start {
            return Err(JournalError::Corrupt(format!(
                "expected {} records starting at {start}, found {}",
                end - start,
                entries.len()
            )));
        }
        for (index, entry) in (start..end).zip(&entries) {
            visit(index, entry)?;
        }
        start = end;
    }
    Ok(())
}

// Begin with a small probe. Long searches grow to a fixed page size while
// an early hit never requires loading the archive's whole suffix.
pub(super) fn search_page(
    view: &dyn ArchiveView,
    start: u64,
    end: u64,
) -> Result<Vec<Entry>, JournalError> {
    let mut size = (start + 1).min(PAGE).min(end - start);
    loop {
        match view.entries(Position(start)..Position(start + size)) {
            Ok(entries) if entries.len() as u64 == size => return Ok(entries),
            // A bad later entry must not invalidate a hit earlier in the page.
            Ok(_) | Err(runvil_journal::Error::Corrupt(_)) if size > 1 => size /= 2,
            Ok(_) => {
                return Err(JournalError::Corrupt(format!(
                    "missing entry at record {start}"
                )));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

impl<'a> History<'a> {
    pub(crate) fn new(view: &'a dyn ArchiveView) -> Self {
        Self {
            view,
            selected: Vec::new(),
            answers: Answers::new(),
        }
    }

    pub(crate) fn records(&self, count: usize) -> Result<Vec<Stored>, JournalError> {
        let mut records = Vec::new();
        visit_entries(self.view, 0, count, |index, entry| {
            records.push(decode(entry, index)?);
            Ok(())
        })?;
        Ok(records)
    }

    #[cfg(test)]
    pub(crate) fn stops(&self, end: u64) -> Result<Vec<StopAt>, JournalError> {
        if end == 0 {
            return Ok(Vec::new());
        }
        self.view
            .notes(Position(0)..Position(end))?
            .iter()
            .filter(|n| !super::models::is_switch(n))
            .map(decode_stop)
            .collect()
    }

    fn select(&mut self, entry: &Entry) -> Result<(), JournalError> {
        let pos = self.selected.len();
        let (mut stored, chat) = decode_row(entry, pos)?;
        if let Some(answer) = chat {
            // The marker has no independent summary. The decoder derived it
            // from this answer, so only the typed detail needs comparison.
            let invalid =
                || JournalError::Corrupt(format!("inconsistent model answer at record {pos}"));
            let canonical = history_codec::answer(&answer, None).map_err(|_| invalid())?;
            if !history_codec::matches_detail(
                RecordKind::Answer,
                canonical.as_ref(),
                stored.answer.as_ref(),
            ) {
                return Err(invalid());
            }
            stored.answer = None;
            self.answers.insert(pos, answer);
        }
        self.selected.push(stored);
        Ok(())
    }

    fn through(&mut self, limit: usize) -> Result<(), JournalError> {
        self.selected.truncate(limit);
        self.answers.retain(|&pos, _| pos < limit);
        visit_entries(self.view, self.selected.len(), limit, |_, entry| {
            self.select(entry)
        })
    }

    // Cutoff diagnostics can stop immediately before a damaged record.
    fn entry_at(&self, pos: usize) -> Result<Entry, JournalError> {
        let start = pos as u64;
        let entries = self.view.entries(Position(start)..Position(start + 1))?;
        let [entry]: [_; 1] = entries
            .try_into()
            .map_err(|_| JournalError::Corrupt(format!("expected one record at position {pos}")))?;
        Ok(entry)
    }

    fn notes_at(&self, pos: usize) -> Result<Vec<Note>, JournalError> {
        let start = pos as u64;
        Ok(self.view.notes(Position(start)..Position(start + 1))?)
    }

    pub(crate) fn section(
        &mut self,
        kind: &str,
        section: &str,
        task: Option<&str>,
        occurrence: usize,
    ) -> Result<Option<usize>, JournalError> {
        let end = self.view.info().end.0;
        let mut remaining = occurrence.max(1);
        while (self.selected.len() as u64) < end {
            for entry in search_page(self.view, self.selected.len() as u64, end)? {
                let pos = self.selected.len();
                self.select(&entry)?;
                let record = &self.selected[pos].record;
                if record.kind == RecordKind::Event
                    && task.is_none_or(|id| id == record.task_id)
                    && record.payload["kind"] == kind
                    && record.payload["section"] == section
                {
                    remaining -= 1;
                    if remaining == 0 {
                        return Ok(Some(pos));
                    }
                }
            }
        }
        Ok(None)
    }

    /// A stop at the cut separates adjacent groups, but belongs to the suffix.
    pub(crate) fn splits_drops(&self, cut: usize) -> Result<bool, JournalError> {
        let next = self.entry_at(cut)?;
        // An unselected model answer need not have a restorable detail.
        Ok(next.kind == RecordKind::Answer.as_str()
            && serde_json::from_str::<Body>(&next.body)?.payload == "Dropped"
            && self.notes_at(cut)?.iter().all(super::models::is_switch))
    }

    pub(crate) fn visit_tail(
        &self,
        cut: usize,
        end: usize,
        search: &mut CutSearch,
    ) -> Result<bool, JournalError> {
        for pos in cut..end {
            let item = decode(&self.entry_at(pos)?, pos)?;
            let notes: Vec<_> = self
                .notes_at(pos)?
                .into_iter()
                .filter(|n| !super::models::is_switch(n))
                .collect();
            // The boundary precedes the stops and any file receipt at pos.
            if search.before(pos, &item.record, !notes.is_empty()) {
                return Ok(true);
            }
            for note in notes {
                search.stop(decode_stop(&note)?);
            }
            if search.observe(pos, &item) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub(crate) struct Snapshot {
    pub(crate) info: RunInfo,
    pub(crate) revision: Revision,
}

pub(crate) struct ReplayHistory {
    pub(crate) row: RunRow,
    pub(crate) snapshot: Snapshot,
    pub(crate) records: Vec<Stored>,
    pub(crate) answers: Answers,
    #[cfg(test)]
    pub(crate) stops: Vec<StopAt>,
    pub(crate) controls: super::models::Controls,
    pub(crate) models: Option<super::models::Models>,
    pub(crate) manifest: Option<Value>,
}

impl Db {
    pub(crate) fn select_replay(
        &self,
        run: i64,
        point: &ForkPoint,
    ) -> Result<ReplayHistory, JournalError> {
        let view = self.view(run)?;
        let archive = view.info();
        let (info, row) = run_metadata(archive)?;
        // Even a requested cut of zero needs explicit publication. Its
        // recorded length alone cannot distinguish success from interruption.
        if archive.parent.is_none() && info.parent_run_id.is_some() {
            return Err(JournalError::Corrupt(format!(
                "run {run} has an incomplete fork; inspect it or fork the parent instead"
            )));
        }
        let manifest = Self::read_setup(view.as_ref())?;
        journal::replay::validate_inheritance(&info, manifest.as_ref())?;

        let mut history = History::new(view.as_ref());
        let cut = journal::resolve_fork_point(&info, &mut history, point)?;
        let total = info.record_count;
        let interrupted = match manifest.as_ref().and_then(|m| m.get("interrupted_at")) {
            None => None,
            Some(value) => {
                let at = value
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|&at| {
                        at <= total && manifest.as_ref().is_none_or(|m| m.get("cancel").is_none())
                    })
                    .ok_or_else(|| {
                        JournalError::Corrupt(format!(
                            "run {run} has an invalid interrupted step marker"
                        ))
                    })?;
                Some(at)
            }
        };
        let clean = journal::replay::clean_limit(info.paused_at_seq, interrupted, total);
        // Keep the requested cut for diagnostics, but never read cleanup
        // records to explain an out-of-range cut.
        let limit = cut.min(clean);
        history.through(limit)?;
        let terminal_cancel = matches!(point, ForkPoint::PauseOrEnd)
            && limit == total
            && info.status != crate::inspect::RunStatus::Paused
            && manifest
                .as_ref()
                .and_then(|m| m["cancel"]["after"].as_u64())
                == Some(limit as u64);
        let controls = if terminal_cancel {
            self.controls(view.as_ref(), limit as u64 + 1)?
        } else if matches!(point, ForkPoint::PauseOrEnd)
            && limit == total
            && info.status == crate::inspect::RunStatus::Failed
        {
            let mut with_tail = self.controls(view.as_ref(), limit as u64 + 1)?;
            let has_fail = with_tail.iter().any(|(p, c)| {
                p.after == limit as u64 && matches!(c, runvil_harness::harness::Control::Fail(_))
            });
            if !has_fail {
                with_tail.retain(|(p, _)| p.after < limit as u64);
            }
            with_tail
        } else {
            self.controls(view.as_ref(), limit as u64)?
        };
        let models = manifest
            .as_ref()
            .filter(|m| m["ready"] == true)
            .map(|m| {
                self.initial(
                    view.as_ref(),
                    m["models"]
                        .as_i64()
                        .ok_or_else(|| JournalError::Corrupt("missing models".into()))?,
                )
            })
            .transpose()?;
        let stops: Vec<_> = super::models::stops(&controls)
            .into_iter()
            .filter(|stop| stop.after < limit as u64)
            .collect();
        let receipts = journal::replay::check_cut(
            &row,
            &history.selected,
            &stops,
            cut,
            interrupted,
            matches!(point, ForkPoint::PauseOrEnd),
            Some((&history, total)),
        )?;
        history.answers.extend(receipts);
        Ok(ReplayHistory {
            #[cfg(test)]
            stops,
            row,
            snapshot: Snapshot {
                info,
                revision: archive.revision.clone(),
            },
            records: history.selected,
            answers: history.answers,
            controls,
            models,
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
        let view = self.view(run)?;
        let info = run_info(view.info())?;
        let count = end.unwrap_or(info.record_count).min(info.record_count);
        let records = History::new(view.as_ref()).records(count)?;
        Ok(RunRecording {
            info,
            records,
            manifest: if manifest {
                Self::read_manifest(view.as_ref())?
            } else {
                None
            },
            outputs: if outputs {
                Self::read_outputs(view.as_ref())?
            } else {
                None
            },
        })
    }
}
