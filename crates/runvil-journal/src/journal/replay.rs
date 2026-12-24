//! Validate the saved startup and the exact boundary before constructing a session.

use std::collections::{HashMap, HashSet};

use runvil::harness::{Record, RecordKind, StopAt};
use runvil::{Error, ErrorCode, Prompt};
use serde_json::Value;

use super::Launch;
use crate::db::{RunRow, Stored};
use crate::debug::SafePause;
use crate::error::JournalError;
use crate::history_codec;
use crate::inspect::RunStatus;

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

pub(super) fn validate_setup(
    run: i64,
    manifest: Option<&Value>,
    replaying: bool,
) -> Result<(), JournalError> {
    // Db::manifest checks the version, source rows and the two state flags.
    // A crash before even the first copied record is not a fresh session.
    if manifest.is_some_and(|saved| saved["copy_pending"] == true) {
        return Err(JournalError::Corrupt(format!(
            "run {run} has an incomplete fork copy"
        )));
    }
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
    if !valid_config(saved)
        || saved.get("agent").is_none()
        || ["plugins", "roster", "preludes", "tools"]
            .into_iter()
            .any(|key| {
                !saved["packs"][key]
                    .as_array()
                    .is_some_and(|entries| entries.iter().all(Value::is_object))
            })
    {
        return Err(JournalError::Corrupt(format!(
            "run {run} has incomplete configuration or Pack metadata"
        )));
    }
    history_codec::decode_models(&saved["models"])
        // lint-allow(flattened-error): an unreadable snapshot is a corrupt journal row
        .map_err(|error| JournalError::Corrupt(format!("invalid models for run {run}: {error}")))?;
    source_graph(run, saved)?;
    Ok(())
}

// Check the persisted shape before returning a session. Applying these
// values and checking a Host's actual overrides belongs to Harness startup.
fn valid_config(saved: &Value) -> bool {
    let config = &saved["config"];
    let limits = &config["limits"];
    let Some(selected) = config.get("selected_model") else {
        return false;
    };
    let Some(mut roles) = config["role_models"].as_object().cloned() else {
        return false;
    };
    let default = if selected.is_null() {
        &saved["models"]["catalog"][0]["id"]
    } else if selected["server"].is_string() && selected["name"].is_string() {
        selected
    } else {
        return false;
    };
    if !default.is_null() {
        roles.entry("default").or_insert_with(|| default.clone());
    }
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
        && saved["models"]["roles"] == Value::Object(roles)
        && config["journal_version"].is_string()
        && ["has_user", "streaming", "resource_override"]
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

pub(super) fn fork_launch(
    parent: Launch,
    replacement: Option<Launch>,
    cut: usize,
) -> Result<Launch, JournalError> {
    let Some(mut launch) = replacement else {
        return Ok(parent);
    };
    if cut != 0 {
        if launch.model.is_some() && launch.model != parent.model {
            return Err(JournalError::Corrupt(
                "a fork with replayed records must use the parent's model".to_owned(),
            ));
        }
        launch.model = parent.model;
    }
    Ok(launch)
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
        "Chat" | "Render" | "Timer" | "ToolCall" => Some(tag),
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
        Some(tag) => answer
            .payload
            .as_object()
            .is_some_and(|fields| fields.len() == 1 && fields.contains_key(tag)),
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
