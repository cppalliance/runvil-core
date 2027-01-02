//! The manifest records the wake separately from the cancellation checkpoint.

use std::collections::HashMap;

use runvil_harness::harness::{CancelWake, Control, ControlPoint, RecordKind, StopCheck};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Inputs, Key, Stored, dropped, key};

#[derive(Serialize, Deserialize)]
#[serde(
    remote = "CancelWake",
    tag = "kind",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Wake {
    File {
        parent: u64,
        child: u64,
    },
    Send {
        released_after: u64,
        check: u32,
        texts: Vec<String>,
    },
}

pub(crate) fn encode(
    point: ControlPoint,
    wake: Option<&CancelWake>,
) -> Result<Value, serde_json::Error> {
    let mut saved = json!({
        "after": point.after, "checks_done": point.check, "at": point.at.as_str()
    });
    if let Some(wake) = wake {
        saved["wake"] = Wake::serialize(wake, serde_json::value::Serializer)?;
    }
    Ok(saved)
}

pub(super) fn cancellation(
    (point, control): &(ControlPoint, Control),
) -> Option<(ControlPoint, Option<&CancelWake>)> {
    let wake = match control {
        Control::Cancel => None,
        Control::CancelWithWake(wake) => Some(wake),
        _ => return None,
    };
    Some((*point, wake))
}

pub(super) fn decode(
    raw: &Value,
    point: ControlPoint,
    old: &[Stored],
    parents: &HashMap<u64, (usize, Key)>,
    inputs: &Inputs,
    stopped: bool,
) -> Result<CancelWake, String> {
    // A serde error can quote a message. Report only the failing boundary.
    let invalid = || format!("invalid cancellation wake at record {}", point.after);
    let wake = Wake::deserialize(raw).map_err(|_| invalid())?;
    let after = usize::try_from(point.after).map_err(|_| invalid())?;
    match &wake {
        CancelWake::File { parent, child } => {
            let (issued, tool) = parents.get(parent).ok_or_else(invalid)?;
            let files = inputs.files.get(tool).ok_or_else(invalid)?;
            let next = files.partition_point(|&at| at < after);
            let &turn = files.get(next).ok_or_else(invalid)?;
            let request = &old[turn].record;
            let &answer = inputs.answers.get(&key(request)).ok_or_else(invalid)?;
            let &end = inputs.answers.get(tool).ok_or_else(invalid)?;
            // Teardown can emit events before exposing the accepted request.
            // No other turn may be skipped to reach this file.
            if point.at != StopCheck::BeforeStep
                || point.check == 0
                || *issued >= after
                || request.effect_id != Some(*child)
                || old[after..turn]
                    .iter()
                    .any(|row| row.record.kind != RecordKind::Event)
                || !(turn < answer && answer < end)
                || !dropped(&old[answer])
                || !dropped(&old[end])
            {
                return Err(invalid());
            }
        }
        CancelWake::Send {
            released_after,
            check,
            texts,
        } => {
            let release = usize::try_from(*released_after).map_err(|_| invalid())?;
            let drain = old.get(release..after).ok_or_else(invalid)?;
            // Only a main-chain Render can hold the batch across a step.
            // Otherwise the driver checks for cancellation immediately
            // after taking the send and again after draining ready answers.
            let at_wait = drain.is_empty() && point.check == *check;
            let deferred = || {
                drain
                    .iter()
                    .take_while(|row| row.record.kind == RecordKind::Answer)
                    .any(|row| {
                        row.record.task_id == "0" && row.record.payload.get("Render").is_some()
                    })
            };
            let reachable = match point.at {
                StopCheck::Waiting => at_wait,
                StopCheck::BeforeStep => {
                    // Answers reset the count. A deferred batch can survive
                    // the first stop check, which runs before its observer.
                    at_wait
                        || (!drain.is_empty()
                            && (point.check == 0 || (point.check == 1 && stopped && deferred()))
                            && drain
                                .iter()
                                .all(|row| row.record.kind == RecordKind::Answer))
                }
                StopCheck::AfterStep => deferred(),
            };
            if *check == 0
                || texts.is_empty()
                || !reachable
                || inputs.releases.last().is_some_and(|&(at, _)| at >= release)
            {
                return Err(invalid());
            }
        }
    }
    Ok(wake)
}
