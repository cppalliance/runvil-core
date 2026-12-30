//! Child metadata records both the requested point and its absolute position.
use serde_json::{Value, json};

use super::ForkPoint;

pub(super) fn for_fork(manifest: Option<Value>, point: ForkPoint, cut: usize) -> Value {
    let mut child = manifest.unwrap_or_else(|| json!({}));
    child["actual_cutoff"] = Value::from(cut);
    let before = matches!(point, ForkPoint::BeforeSection { .. });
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
            let kind = if before {
                "before_section"
            } else {
                "after_section"
            };
            let mut requested = json!({"kind":kind, "occurrence":occurrence});
            requested["section"] = Value::String(section);
            requested["task_id"] = Value::from(task_id);
            requested
        }
    };
    child
}
