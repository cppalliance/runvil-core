//! Validate the saved startup and the exact boundary before constructing a session.

use std::collections::{HashMap, HashSet};

use runvil_harness::Prompt;
use runvil_harness::harness::{Record, RecordKind, StopAt};
use runvil_types::{Error, ErrorCode};
use serde_json::Value;

use crate::db::{RunRow, Stored};
use crate::debug::SafePause;
use crate::error::JournalError;
use crate::history_codec;
use crate::inspect::{RunInfo, RunStatus};

/// Use the Engine's own traversal, including its handling of aliases, cycles
/// and unused links. A Host would also check installed Packs, which would
/// prevent inspecting a program on a machine without those Packs.
pub(super) fn source_graph(run: i64, saved: &Value) -> Result<Prompt, JournalError> {
    let (Some(entry), Some(sources)) = (saved["entry"].as_str(), saved["sources"].as_object())
    else {
        return Err(JournalError::Corrupt(format!(
            "missing prompt graph for run {run}"
        )));
    };
    let find = |name: &str| {
        sources
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::NotFound,
                    format!("missing archived prompt source {name:?}"),
                    "The archived prompt graph is incomplete.",
                )
            })
    };
    let prompt = Prompt::parse(&find, entry).map_err(|error| {
        JournalError::Corrupt(format!(
            "invalid prompt graph for run {run}: {}",
            error.located_message()
        ))
    })?;
    // Each parsed file was found under its exact key, once. Only build the
    // reverse lookup if some archived names were never reached.
    if prompt.linked().count() + 1 != sources.len() {
        let linked: HashSet<_> = prompt.linked().map(|file| file.file()).collect();
        let extra: Vec<_> = sources
            .keys()
            .filter(|name| name.as_str() != entry && !linked.contains(name.as_str()))
            .collect();
        return Err(JournalError::Corrupt(format!(
            "run {run} has archived prompt sources unreachable from {entry:?}: {extra:?}"
        )));
    }
    Ok(prompt)
}

/// Check the run we are about to read, even if the caller asks for a fresh
/// cut at zero. A failed comparison must never look like a successful empty fork.
pub(super) fn validate_inheritance(
    info: &RunInfo,
    manifest: Option<&Value>,
) -> Result<(), JournalError> {
    if info.parent_run_id.is_some()
        && manifest.and_then(|saved| saved["actual_cutoff"].as_u64()) != Some(info.replayed_records)
    {
        return Err(JournalError::Corrupt(format!(
            "run {} has an incomplete fork; inspect it or fork the parent instead",
            info.id.get()
        )));
    }
    Ok(())
}

pub(super) fn validate_setup(
    run: i64,
    manifest: Option<&Value>,
    replaying: bool,
) -> Result<(), JournalError> {
    if !replaying {
        return Ok(());
    }
    let saved = manifest.ok_or_else(|| {
        JournalError::Corrupt(format!("missing archive manifest for replay of run {run}"))
    })?;
    if saved["ready"] != true {
        return Err(JournalError::Corrupt(format!(
            "run {run} did not finish setup"
        )));
    }
    if !valid_prepared_setup(saved) {
        return Err(JournalError::Corrupt(format!(
            "run {run} has incomplete configuration or Pack metadata"
        )));
    }
    source_graph(run, saved)?;
    Ok(())
}

// A resume can also have a prepared setup before its first record or stop.
pub(crate) fn valid_prepared_setup(saved: &Value) -> bool {
    valid_config(&saved["config"])
        && saved.get("agent").is_some()
        && ["plugins", "roster", "preludes", "tools"]
            .into_iter()
            .all(|key| {
                saved["packs"][key]
                    .as_array()
                    .is_some_and(|entries| entries.iter().all(Value::is_object))
            })
}

fn valid_config(config: &Value) -> bool {
    let limits = &config["limits"];
    let positive = |value: &Value| {
        value
            .as_u64()
            .is_some_and(|n| n > 0 && usize::try_from(n).is_ok())
    };
    let valid_files = match config["vfs"].as_str() {
        Some("memory") => config.get("vfs_from").is_none_or(positive),
        Some("external") => config.get("vfs_from").is_none(),
        _ => false,
    };
    valid_files
        && config["journal_version"].is_string()
        && ["has_user", "resource_override"]
            .into_iter()
            .all(|key| config[key].is_boolean())
        && positive(&config["max_tool_calls_in_flight"])
        && ["max_concurrency", "max_idle_tasks", "lua_memory_bytes"]
            .into_iter()
            .all(|key| positive(&limits[key]))
        && ["max_tool_iterations", "tool_iterations_ceiling"]
            .into_iter()
            .all(|key| {
                limits[key]
                    .as_u64()
                    .is_some_and(|n| n > 0 && u32::try_from(n).is_ok())
            })
}

/// Session indexes answers by task provenance and child files by effect id.
/// A missing or overwritten entry in either index could turn replay into a
/// live dispatch, so check both identities before constructing the indexes.
pub(super) fn validate_pairs(
    run: i64,
    records: &[Stored],
    cut: usize,
    status: RunStatus,
) -> Result<(), JournalError> {
    let (prefix, suffix) = records.split_at(cut);
    let mut provenance = HashSet::new();
    // Keep settled ids as None to detect reuse, including after a drop.
    let mut issued = HashMap::<u64, Option<usize>>::new();
    for (position, stored) in prefix.iter().enumerate() {
        let record = &stored.record;
        let invalid = |reason: &str| {
            JournalError::Corrupt(format!("run {run} at record {position}: {reason}"))
        };
        if record.kind == RecordKind::Event {
            if record.effect_id.is_some() {
                return Err(invalid("event with an effect id"));
            }
            continue;
        }
        let id = record
            .effect_id
            .ok_or_else(|| invalid("missing effect id"))?;
        if record.kind == RecordKind::Effect {
            if expected_answer(&record.payload).is_none() {
                return Err(invalid("invalid effect request"));
            }
            if issued.insert(id, Some(position)).is_some() {
                return Err(invalid("duplicate effect id"));
            }
            if !provenance.insert((&record.task_id, record.task_seq)) {
                return Err(invalid("duplicate effect task provenance"));
            }
            continue;
        }
        let request = issued
            .get_mut(&id)
            .and_then(Option::take)
            .ok_or_else(|| invalid("answer without an outstanding effect"))?;
        if !matches_request(&prefix[request].record, record) {
            return Err(invalid("answer differs from its issued effect"));
        }
        // The cut check verifies receipts. Lua files are recomputed, and the
        // recorder compares drops (including stop-induced drops) in sequence.
        if record.payload != "Dropped"
            && record.payload.get("Vfs").is_none()
            && record.payload.get("VfsReceipt").is_none()
            && history_codec::restore(stored).is_err()
        {
            return Err(invalid("missing or inconsistent answer detail"));
        }
    }
    if status != RunStatus::Completed || issued.values().all(Option::is_none) {
        return Ok(());
    }
    // An intentional cut can leave a model round in flight. Its later
    // answer proves the completed parent is intact but isn't replayed.
    for item in suffix {
        let record = &item.record;
        if record.kind == RecordKind::Answer
            && let Some(id) = record.effect_id
            && let Some(slot @ Some(_)) = issued.get_mut(&id)
            && slot.is_some_and(|index| matches_request(&prefix[index].record, record))
        {
            *slot = None;
        }
    }
    if let Some(position) = issued.into_values().flatten().min() {
        return Err(JournalError::Corrupt(format!(
            "completed run {run} is missing an answer for the effect at record {position}"
        )));
    }
    Ok(())
}

fn expected_answer(payload: &Value) -> Option<&str> {
    let fields = payload.as_object().filter(|fields| fields.len() == 1)?;
    let (tag, request) = fields.iter().next()?;
    let request = request.as_object()?;
    match tag.as_str() {
        "Chat" | "Models" | "Render" | "Timer" | "ToolCall" => Some(tag),
        "Vfs" if request.contains_key("call") => Some("VfsReceipt"),
        "Vfs" if request.contains_key("store") => Some("Vfs"),
        _ => None,
    }
}

fn matches_request(request: &Record, answer: &Record) -> bool {
    if request.task_id != answer.task_id || request.task_seq != answer.task_seq {
        return false;
    }
    if answer.payload == "Dropped" {
        return true;
    }
    match expected_answer(&request.payload) {
        Some("Timer") => answer.payload == "Timer",
        Some(tag) => answer.payload.as_object().is_some_and(|fields| {
            fields.len() == 1
                && (fields.contains_key(tag)
                    || (tag == "Render" && fields.contains_key("RenderFailed")))
        }),
        None => false,
    }
}

/// A fork cuts *before* stops noted at its boundary. Resume must also
/// account for any note committed immediately before an interruption.
pub(super) fn validate_cut(
    row: &RunRow,
    records: &[Stored],
    stops: &[StopAt],
    fork: Option<usize>,
) -> Result<(), JournalError> {
    if let Some(stop) = stops.last()
        && usize::try_from(stop.after).map_or(true, |at| at > records.len())
    {
        return Err(JournalError::Corrupt(format!(
            "expected a stop after at most the run's {} records, found one after record {}",
            records.len(),
            stop.after
        )));
    }

    let cut = fork.unwrap_or(records.len());
    let clean = row
        .paused_at_seq
        .and_then(|seq| usize::try_from(seq).ok())
        .unwrap_or(records.len())
        .min(records.len());
    let mut reason = if cut > records.len() {
        "cutoff beyond recorded history"
    } else {
        "breakpoint cancellation tail"
    };
    let mut earlier = 0;
    let mut later = None;
    let mut boundary = SafePause::default();
    let mut stops = stops.iter().peekable();
    let mut previous_drop = false;
    let positions = records[..clean].iter().map(Some).chain([None]);
    for (position, stored) in positions.enumerate() {
        let before_stop = boundary.blocked();
        let mut has_stop = false;
        while let Some(stop) = stops.next_if(|stop| usize::try_from(stop.after) == Ok(position)) {
            has_stop = true;
            boundary.stop(*stop);
        }
        let dropped = stored.is_some_and(|item| {
            item.record.kind == RecordKind::Answer && item.record.payload == "Dropped"
        });
        let blocked = if fork.is_none() && position == records.len() {
            boundary.blocked()
        } else if previous_drop && dropped && !has_stop {
            // Cancellation and withdrawal can drop a batch without a stop note.
            Some("between consecutive dropped answers")
        } else {
            before_stop
        };
        previous_drop = dropped;
        if let Some(problem) = blocked {
            if position == cut {
                reason = problem;
            }
        } else if position == cut {
            return Ok(());
        } else if position < cut {
            earlier = position;
        } else {
            later = Some(position);
            break;
        }
        let Some(stored) = stored else { break };
        if stored.record.kind == RecordKind::Answer
            && stored.record.payload.get("VfsReceipt").is_some()
            && history_codec::restore(stored).is_err()
        {
            // A compact receipt alone cannot confirm the actual file result.
            if position < cut && cut <= clean {
                reason = "missing or inconsistent file receipt detail";
            }
            break;
        }
        boundary.observe(&stored.record);
    }
    let nearest = later.map_or_else(
        || format!("nearest safe position: {earlier}"),
        |next| format!("nearest safe positions: {earlier} and {next}"),
    );
    let detail = format!("unsafe replay cutoff at record {cut}: {reason}; {nearest}");
    if fork.is_some() {
        Err(JournalError::ForkPointNotFound {
            run: row.id,
            detail,
        })
    } else {
        Err(JournalError::Corrupt(format!("run {}: {detail}", row.id)))
    }
}
