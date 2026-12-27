//! Fork metadata and the lease-to-lease check of the parent snapshot.

use std::hash::{DefaultHasher, Hash, Hasher};

use runvil_harness::harness::StopAt;
use serde_json::{Value, json};

use super::ForkPoint;
use crate::db::{Db, RunRow, Stored};
use crate::error::JournalError;

pub(super) fn for_fork(
    row: &RunRow,
    records: &[Stored],
    stops: &[StopAt],
    manifest: Option<Value>,
    point: &ForkPoint,
    cut: usize,
) -> Result<Value, JournalError> {
    let stamp = stamp(row, records, stops, manifest.as_ref())?;
    let mut child = manifest.unwrap_or_else(|| json!({}));
    child["parent_stamp"] = Value::from(stamp);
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
    Ok(child)
}

/// Recheck after acquiring the writer lease, before inserting the child.
pub(crate) fn validate_parent(
    db: &mut Db,
    parent: i64,
    manifest: &Value,
) -> Result<(), JournalError> {
    let row = db.run(parent)?;
    let current = stamp(
        &row,
        &db.records(parent)?,
        &db.stops(parent)?,
        db.manifest(parent)?.as_ref(),
    )?;
    if manifest.get("parent_stamp").and_then(Value::as_u64) != Some(current) {
        return Err(JournalError::Changed(parent));
    }
    Ok(())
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
