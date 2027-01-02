//! Validate the saved startup and the exact boundary before constructing a session.

use std::collections::{HashMap, HashSet};

use runvil_harness::Prompt;
use runvil_harness::harness::{Record, RecordKind, StopAt};
use runvil_types::{Error, ErrorCode};
use serde_json::Value;

use crate::db::{History, RunRow, Stored};
use crate::debug::SafePause;
use crate::error::JournalError;
use crate::history_codec::{self, Answers};
use crate::inspect::RunInfo;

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
pub(crate) fn validate_inheritance(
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

pub(crate) fn valid_prepared_setup(saved: &Value) -> bool {
    saved["version"] == 3
        && saved["models"].is_i64()
        && valid_config(&saved["config"])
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
    let valid_refusal = match config.get("offline_refusal") {
        None | Some(Value::Null) => true,
        Some(value) => <crate::answer::StoredError as serde::Deserialize>::deserialize(value)
            .ok()
            .and_then(|stored| stored.rebuild().ok())
            .is_some(),
    };
    valid_files
        && valid_refusal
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
    prefix: &mut [Stored],
    answers: &mut Answers,
    completed_end: bool,
) -> Result<(), JournalError> {
    let mut provenance = HashSet::new();
    // Keep settled ids as None to detect reuse, including after a drop.
    let mut issued = HashMap::<u64, Option<(usize, &Record)>>::new();
    for (position, stored) in prefix.iter_mut().enumerate() {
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
            if issued
                .insert(id, Some((position, &stored.record)))
                .is_some()
            {
                return Err(invalid("duplicate effect id"));
            }
            if !provenance.insert((&stored.record.task_id, record.task_seq)) {
                return Err(invalid("duplicate effect task provenance"));
            }
            continue;
        }
        let (_, request) = issued
            .get_mut(&id)
            .and_then(Option::take)
            .ok_or_else(|| invalid("answer without an outstanding effect"))?;
        if !matches_request(request, record) {
            return Err(invalid("answer differs from its issued effect"));
        }
        // The cut check verifies receipts. Lua files are recomputed, and the
        // recorder compares drops (including stop-induced drops) in sequence.
        if record.payload != "Dropped" && record.payload.get("Vfs").is_none() {
            if let std::collections::hash_map::Entry::Vacant(slot) = answers.entry(position) {
                slot.insert(
                    history_codec::restore(stored)
                        .map_err(|_| invalid("missing or inconsistent answer detail"))?,
                );
            }
            // Keep file observations for the receipt check. Other projections
            // can be reconstructed from the validated answer when dispatched.
            if record.payload.get("VfsReceipt").is_none() {
                stored.record.payload = Value::Null;
                stored.answer = None;
            }
        }
    }
    // Safe partial cuts can leave work for the child. The parent's later
    // answer belongs to the discarded suffix.
    if completed_end
        && let Some(position) = issued
            .into_values()
            .flatten()
            .map(|(position, _)| position)
            .min()
    {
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
                    || (tag == "Render"
                        && (fields.contains_key("RenderFailed")
                            || fields.contains_key("RenderRefused"))))
        }),
        None => false,
    }
}

/// The same search consumes the selected prefix and, only on rejection,
/// enough of the remaining history to suggest the next legal cut.
#[derive(Default)]
pub(crate) struct CutSearch {
    cut: usize,
    receipts: Answers,
    safe: SafePause,
    previous_drop: bool,
    earlier: usize,
    later: Option<usize>,
    reason: Option<&'static str>,
}

impl CutSearch {
    /// Return true once the requested cut or its nearest alternative is known.
    fn check_position(&mut self, pos: usize, split: bool) -> bool {
        let blocked = if split {
            Some("between consecutive dropped answers")
        } else {
            self.safe.blocked()
        };
        if pos == self.cut {
            if self.reason.is_none() {
                self.reason = blocked;
                return blocked.is_none();
            }
            if blocked.is_none() {
                self.earlier = pos;
            }
            return true;
        }
        if blocked.is_some() {
            return false;
        }
        if pos < self.cut {
            self.earlier = pos;
            return false;
        }
        self.later = Some(pos);
        true
    }

    pub(crate) fn before(&mut self, pos: usize, record: &Record, has_stop: bool) -> bool {
        let drop = record.kind == RecordKind::Answer && record.payload == "Dropped";
        // A fork cuts before a stop. A new stop separates adjacent drop groups.
        let split = self.previous_drop && drop && !has_stop;
        self.previous_drop = drop;
        self.check_position(pos, split)
    }

    pub(crate) fn stop(&mut self, stop: StopAt) {
        self.safe.stop(stop);
    }

    pub(crate) fn observe(&mut self, pos: usize, stored: &Stored) -> bool {
        let record = &stored.record;
        if record.kind == RecordKind::Answer && record.payload.get("VfsReceipt").is_some() {
            let Ok(answer) = history_codec::restore(stored) else {
                self.reason
                    .get_or_insert("missing or inconsistent file receipt detail");
                return true;
            };
            self.receipts.insert(pos, answer);
        }
        let safe = self.safe.observe(record);
        if let Some(reason) = self.safe.invalid() {
            self.reason.get_or_insert(reason);
            return true;
        }
        // After a drop the next row may still be part of the same group.
        if pos >= self.cut && safe && !self.previous_drop {
            self.later = Some(pos + 1);
            return true;
        }
        false
    }

    fn scan(
        &mut self,
        records: &[Stored],
        stops: &[StopAt],
        history: Option<&History<'_>>,
        clean: usize,
    ) -> Result<(), JournalError> {
        let mut notes = stops.iter().peekable();
        for (pos, item) in records.iter().take(clean).enumerate() {
            let here = |note: &&StopAt| usize::try_from(note.after) == Ok(pos);
            if self.before(pos, &item.record, notes.peek().is_some_and(here)) {
                return Ok(());
            }
            while let Some(&stop) = notes.next_if(here) {
                self.stop(stop);
            }
            if self.observe(pos, item) {
                return Ok(());
            }
        }
        let pos = clean.min(records.len());
        if let Some(history) = history
            && pos == self.cut
            && pos < clean
        {
            if self.safe.blocked().is_none()
                && !(self.previous_drop && history.splits_drops(pos)?)
            {
                return Ok(());
            }
            if history.visit_tail(pos, clean, self)? {
                return Ok(());
            }
        }
        self.check_position(clean, false);
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn validate_cut(
    row: &RunRow,
    records: &[Stored],
    stops: &[StopAt],
    cut: usize,
) -> Result<(), JournalError> {
    check_cut(row, records, stops, cut, None, false, None).map(|_| ())
}

pub(crate) fn clean_limit(
    paused_at_seq: Option<u64>,
    interrupted: Option<usize>,
    total: usize,
) -> usize {
    let clean = paused_at_seq
        .and_then(|seq| usize::try_from(seq).ok())
        .unwrap_or(total)
        .min(total);
    interrupted.map_or(clean, |at| clean.min(at))
}

/// A fork cuts before all stops at the boundary.
pub(crate) fn check_cut(
    row: &RunRow,
    records: &[Stored],
    stops: &[StopAt],
    cut: usize,
    interrupted: Option<usize>,
    through_end: bool,
    tail: Option<(&History<'_>, usize)>,
) -> Result<Answers, JournalError> {
    if let Some(stop) = stops.last()
        && usize::try_from(stop.after).map_or(true, |at| at > records.len())
    {
        return Err(JournalError::Corrupt(format!(
            "expected a stop after at most the run's {} records, found one after record {}",
            records.len(),
            stop.after
        )));
    }

    let total = tail.map_or(records.len(), |(_, count)| count);
    let clean = clean_limit(row.paused_at_seq, interrupted, total);
    let mut search = CutSearch {
        cut,
        reason: if cut > total {
            Some("cutoff beyond recorded history")
        } else if interrupted.is_some_and(|at| cut > at || through_end) {
            Some("interrupted step")
        } else if cut > clean {
            Some("breakpoint cancellation tail")
        } else {
            None
        },
        ..CutSearch::default()
    };
    search.scan(records, stops, tail.map(|(history, _)| history), clean)?;
    let Some(reason) = search.reason else {
        return Ok(search.receipts);
    };
    let earlier = search.earlier;
    let later = search.later;
    let nearest = later.map_or_else(
        || format!("nearest safe position: {earlier}"),
        |next| format!("nearest safe positions: {earlier} and {next}"),
    );
    let detail = format!("unsafe replay cutoff at record {cut}: {reason}; {nearest}");
    Err(JournalError::ForkPointNotFound {
        run: row.id,
        detail,
    })
}
