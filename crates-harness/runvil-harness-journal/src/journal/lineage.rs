//! Fork metadata and the lease-to-lease check of the parent snapshot.

use std::hash::{DefaultHasher, Hash, Hasher};

use runvil_harness::harness::StopAt;
use serde_json::{Value, json};

use super::ForkPoint;
use crate::RunInfo;
use crate::db::{Db, RunRow, Stored};
use crate::error::JournalError;

pub(super) fn for_fork(manifest: Option<Value>, point: &ForkPoint, cut: usize) -> Value {
    let mut child = manifest.unwrap_or_else(|| json!({}));
    child["actual_cutoff"] = Value::from(cut);
    child["requested_cutoff"] = match point {
        ForkPoint::PauseOrEnd => json!({"kind": "pause_or_end"}),
        ForkPoint::Record(count) => json!({"kind": "record", "count": count}),
        ForkPoint::BeforeSection {
            section,
            task_id,
            occurrence,
        }
        | ForkPoint::AfterSection {
            section,
            task_id,
            occurrence,
        } => {
            let kind = if matches!(point, ForkPoint::BeforeSection { .. }) {
                "before_section"
            } else {
                "after_section"
            };
            json!({
                "kind": kind,
                "section": section,
                "task_id": task_id,
                "occurrence": occurrence,
            })
        }
    };
    child
}

pub(crate) struct Snapshot {
    pub(crate) info: RunInfo,
    history: u64,
}

impl Snapshot {
    pub(super) fn new(
        info: RunInfo,
        row: &RunRow,
        records: &[Stored],
        stops: &[StopAt],
        manifest: Option<&Value>,
    ) -> Result<Self, JournalError> {
        Ok(Self {
            info,
            history: stamp(row, records, stops, manifest)?,
        })
    }

    pub(crate) fn validate(&self, db: &mut Db, resume: bool) -> Result<(), JournalError> {
        let id = self.info.id.get();
        let row = db.run(id)?;
        if resume && row.ended {
            return Err(JournalError::RunEnded(id));
        }
        if self.info != db.run_info(id)?
            || self.history
                != stamp(
                    &row,
                    &db.records(id)?,
                    &db.stops(id)?,
                    db.manifest(id)?.as_ref(),
                )?
        {
            return Err(JournalError::Changed(id));
        }
        Ok(())
    }
}

// The stamp only lives between preflight and begin in this process. Include
// details and the suffix: a change can invalidate even a section-based cut
// whose record count stayed the same.
fn stamp(
    row: &RunRow,
    records: &[Stored],
    stops: &[StopAt],
    manifest: Option<&Value>,
) -> Result<u64, JournalError> {
    let mut hash = DefaultHasher::new();
    (
        row.id,
        &row.launch.prompt,
        &row.launch.args,
        &row.launch.model,
        row.started_at.unix_millis(),
        row.seed()?.to_string(),
        row.ended,
        row.paused_at_seq,
        manifest,
        records.len(),
        stops.len(),
    )
        .hash(&mut hash);
    for stored in records {
        let record = &stored.record;
        (
            &record.task_id,
            record.task_seq,
            record.kind.as_str(),
            record.effect_id,
            &record.payload,
            &stored.answer,
        )
            .hash(&mut hash);
    }
    for stop in stops {
        (stop.after, stop.check, stop.at.as_str(), stop.reached).hash(&mut hash);
    }
    Ok(hash.finish())
}
