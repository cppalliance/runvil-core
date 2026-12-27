//! Deterministic conversation pruning primitives: atomic tool-call unit
//! grouping, `meta.compact = "discard"` removal, completed tool-argument
//! elision, and old tool-output clipping.

use std::sync::Arc;

use runvil_types::{BlockContent, Message, MessageBlock, MessageRole, ToolCall, ToolExecutor};
use serde_json::{Map, Value};

use super::{CHARS_PER_TOKEN, MESSAGE_OVERHEAD_TOKENS, record_chars};
use crate::protocol::{CompactHint, MessageContent, MessageRecord, ToolCallRecord};

/// Minimum UTF-8 byte length of a JSON string argument leaf before
/// [`elide_completed_tool_args`] replaces it on an older completed tool batch.
pub(crate) const ELIDE_ARG_MIN_BYTES: usize = 1_024;

/// Minimum UTF-8 byte length of a tool result before
/// [`clip_old_tool_outputs`] clips it on an older completed tool batch.
pub(crate) const CLIP_OUTPUT_MIN_BYTES: usize = 1_600;

/// Leading bytes kept when [`clip_old_tool_outputs`] clips an older tool
/// result, cut back to a UTF-8 character boundary.
pub(crate) const CLIP_OUTPUT_HEAD_BYTES: usize = 800;

/// Trailing bytes kept when [`clip_old_tool_outputs`] clips an older tool
/// result, rounded up to a UTF-8 character boundary.
pub(crate) const CLIP_OUTPUT_TAIL_BYTES: usize = 400;

/// Argument keys whose string values identify a file, resource, or command
/// and are never elided by [`elide_completed_tool_args`].
const PRESERVED_ARG_KEYS: &[&str] = &[
    "command",
    "file_path",
    "filename",
    "filepath",
    "id",
    "name",
    "path",
    "target_file",
    "url",
];

/// One atomic record unit in a conversation body: either a single non-batch
/// record or an `assistant` tool-call record together with all `tool`
/// result records that immediately follow it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecordUnit {
    /// A single message record without attached `tool` result records.
    Single(Arc<MessageRecord>),
    /// An `assistant` tool-call record followed by its `tool` result records.
    ToolBatch(Vec<Arc<MessageRecord>>),
}

impl RecordUnit {
    /// Provider replay may authenticate the surrounding exchange. Keep it
    /// intact until the whole unit is summarized or discarded.
    fn can_trim(&self) -> bool {
        self.compact_hint() != CompactHint::Pin
            && !self
                .records()
                .iter()
                .flat_map(|record| &record.output)
                .any(|message| {
                    message.replay.is_some()
                        || message.blocks.iter().any(|block| {
                            block.replay.is_some() || matches!(block.kind, BlockContent::Opaque(_))
                        })
                })
    }

    /// The records this unit contains, in conversation order.
    #[must_use]
    pub(crate) fn records(&self) -> &[Arc<MessageRecord>] {
        match self {
            RecordUnit::Single(record) => std::slice::from_ref(record),
            RecordUnit::ToolBatch(batch) => batch,
        }
    }

    /// The unit's effective [`CompactHint`]: [`CompactHint::Pin`] if any
    /// member is pinned, [`CompactHint::Discard`] if the unit is discardable,
    /// and [`CompactHint::Default`] otherwise.
    #[must_use]
    pub(crate) fn compact_hint(&self) -> CompactHint {
        unit_hint(self.records())
    }

    /// Whether this unit is a `MessageRole::User` record.
    #[must_use]
    pub(crate) fn is_user_turn(&self) -> bool {
        matches!(self, RecordUnit::Single(record) if record.role == MessageRole::User)
    }

    /// Whether this unit is an atomic `assistant` + `tool` batch.
    #[must_use]
    pub(crate) fn is_tool_batch(&self) -> bool {
        matches!(self, RecordUnit::ToolBatch(_))
    }

    /// Estimated token weight of this unit under the precheck heuristic.
    #[must_use]
    pub(crate) fn estimate_tokens(&self) -> u64 {
        let chars: u64 = self.records().iter().map(|r| record_chars(r)).sum();
        chars / CHARS_PER_TOKEN + MESSAGE_OVERHEAD_TOKENS * self.records().len() as u64
    }
}

/// Splits `records` into the leading `MessageRole::System` prefix and the remaining
/// conversation body.
#[must_use]
pub(crate) fn split_leading_system(
    records: &[Arc<MessageRecord>],
) -> (Vec<Arc<MessageRecord>>, &[Arc<MessageRecord>]) {
    let system_end = records
        .iter()
        .take_while(|record| record.role == MessageRole::System)
        .count();
    let leading_system = records[..system_end].iter().map(Arc::clone).collect();
    (leading_system, &records[system_end..])
}

/// Borrow a whole exchange before deciding whether any of it should be kept.
fn unit_slices(mut records: &[Arc<MessageRecord>]) -> impl Iterator<Item = &[Arc<MessageRecord>]> {
    std::iter::from_fn(move || {
        let first = records.first()?;
        let mut end = 1;
        if starts_batch(first) {
            while end < records.len() && records[end].role == MessageRole::Tool {
                end += 1;
            }
        }
        let (unit, rest) = records.split_at(end);
        records = rest;
        Some(unit)
    })
}

fn starts_batch(record: &MessageRecord) -> bool {
    record.role == MessageRole::Assistant && !record.tool_calls.is_empty()
}

fn unit_hint(unit: &[Arc<MessageRecord>]) -> CompactHint {
    let Some((first, rest)) = unit.split_first() else {
        return CompactHint::Default;
    };
    let hint = first.compact_hint();
    if rest.is_empty() {
        return hint;
    }
    if hint == CompactHint::Pin || rest.iter().any(|r| r.compact_hint() == CompactHint::Pin) {
        return CompactHint::Pin;
    }
    if hint == CompactHint::Discard
        || rest
            .iter()
            .all(|r| r.compact_hint() == CompactHint::Discard)
    {
        CompactHint::Discard
    } else {
        CompactHint::Default
    }
}

fn own_unit(unit: &[Arc<MessageRecord>]) -> RecordUnit {
    if starts_batch(&unit[0]) {
        RecordUnit::ToolBatch(unit.to_vec())
    } else {
        RecordUnit::Single(Arc::clone(&unit[0]))
    }
}

#[cfg(test)]
pub(crate) fn group_units(records: &[Arc<MessageRecord>]) -> Vec<RecordUnit> {
    unit_slices(records).map(own_unit).collect()
}

/// Retain one reference per surviving record and no discarded records.
pub(super) fn pruned_units(records: &[Arc<MessageRecord>]) -> (Vec<RecordUnit>, bool) {
    let mut units = Vec::new();
    let mut changed = false;
    for unit in unit_slices(records) {
        if unit_hint(unit) == CompactHint::Discard {
            changed = true;
            continue;
        }
        // A partial history can contain an orphan result. If a removed
        // record separated it from a batch, flattening and regrouping
        // would attach it to that batch.
        if let [record] = unit
            && record.role == MessageRole::Tool
            && let Some(RecordUnit::ToolBatch(batch)) = units.last_mut()
        {
            batch.push(Arc::clone(record));
        } else {
            units.push(own_unit(unit));
        }
    }
    (units, changed)
}

/// Flattens `units` back into a `Vec<Arc<MessageRecord>>`.
#[must_use]
pub(crate) fn flatten_units(
    units: impl IntoIterator<Item = RecordUnit>,
) -> Vec<Arc<MessageRecord>> {
    let mut out = Vec::new();
    for unit in units {
        match unit {
            RecordUnit::Single(record) => out.push(record),
            RecordUnit::ToolBatch(batch) => out.extend(batch),
        }
    }
    out
}

/// Drops any record or atomic tool-call unit marked [`CompactHint::Discard`]
/// from `records`, preserving any unit that has a [`CompactHint::Pin`] member.
#[must_use]
pub(crate) fn prune_discard(records: &[Arc<MessageRecord>]) -> Vec<Arc<MessageRecord>> {
    unit_slices(records)
        .filter(|unit| unit_hint(unit) != CompactHint::Discard)
        .flatten()
        .cloned()
        .collect()
}

/// Elides string argument leaves of at least [`ELIDE_ARG_MIN_BYTES`] bytes on
/// completed tool-call batches older than the newest `keep_recent_batches`
/// batches, preserving path and identifier keys and any pinned unit.
#[must_use]
pub(crate) fn elide_completed_tool_args(
    units: &mut [RecordUnit],
    keep_recent_batches: usize,
) -> bool {
    trim_old_batches(units, keep_recent_batches, |batch| {
        let Some(record) = batch.first_mut() else {
            return false;
        };
        let Some(calls) = elided_calls(&record.tool_calls) else {
            return false;
        };
        *record = Arc::new(with_elided_calls(record, calls));
        true
    })
}

/// Edit only the planner's slots. The source conversation keeps its own
/// references. Count protected batches too when reserving the recent tail.
fn trim_old_batches(
    units: &mut [RecordUnit],
    keep: usize,
    mut edit: impl FnMut(&mut [Arc<MessageRecord>]) -> bool,
) -> bool {
    let mut older = units
        .iter()
        .filter(|unit| unit.is_tool_batch())
        .count()
        .saturating_sub(keep);
    let mut changed = false;
    for unit in units {
        if older == 0 {
            break;
        }
        if unit.is_tool_batch() {
            older -= 1;
            if unit.can_trim()
                && let RecordUnit::ToolBatch(batch) = unit
            {
                changed |= edit(batch);
            }
        }
    }
    changed
}

/// The client calls in the original messages and the Lua view must agree.
/// Build both from the shortened arguments without copying the discarded ones.
fn with_elided_calls(record: &MessageRecord, calls: Vec<ToolCallRecord>) -> MessageRecord {
    let mut views = calls.iter();
    let mut output = Vec::with_capacity(record.output.len());
    for message in &record.output {
        let mut blocks = Vec::with_capacity(message.blocks.len());
        for block in &message.blocks {
            if let BlockContent::ToolCall(call) = &block.kind
                && call.executor == ToolExecutor::Client
                && let Some(view) = views.next()
                && let Value::Object(args) = &view.arguments
            {
                blocks.push(MessageBlock {
                    kind: BlockContent::ToolCall(ToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: args.clone(),
                        executor: call.executor,
                    }),
                    replay: block.replay.clone(),
                });
            } else {
                blocks.push(block.clone());
            }
        }
        output.push(Message {
            role: message.role,
            blocks,
            replay: message.replay.clone(),
        });
    }
    MessageRecord {
        role: record.role,
        content: record.content.clone(),
        tool_calls: calls,
        tool_call_id: record.tool_call_id.clone(),
        meta: record.meta.clone(),
        output,
        is_error: record.is_error,
    }
}

/// Borrow the whole batch until one call actually needs a replacement.
fn elided_calls(calls: &[ToolCallRecord]) -> Option<Vec<ToolCallRecord>> {
    if !calls.iter().any(|call| needs_elision(&call.arguments)) {
        return None;
    }
    Some(
        calls
            .iter()
            .map(|call| ToolCallRecord {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: elide_json_value(&call.arguments),
            })
            .collect(),
    )
}

fn needs_elision(value: &Value) -> bool {
    match value {
        Value::String(text) => text.len() >= ELIDE_ARG_MIN_BYTES,
        Value::Object(map) => map
            .iter()
            .any(|(key, item)| !PRESERVED_ARG_KEYS.contains(&key.as_str()) && needs_elision(item)),
        Value::Array(items) => items.iter().any(needs_elision),
        _ => false,
    }
}

/// Recursively replaces long strings except under preserved keys.
fn elide_json_value(value: &Value) -> Value {
    match value {
        Value::String(text) if text.len() >= ELIDE_ARG_MIN_BYTES => {
            Value::String(format!("[elided {} bytes]", text.len()))
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, item) in map {
                let next = if PRESERVED_ARG_KEYS.contains(&key.as_str()) {
                    item.clone()
                } else {
                    elide_json_value(item)
                };
                out.insert(key.clone(), next);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(elide_json_value).collect()),
        other => other.clone(),
    }
}

/// Clips `MessageRole::Tool` outputs exceeding [`CLIP_OUTPUT_MIN_BYTES`] bytes on
/// completed tool-call batches older than the newest `keep_recent_batches`
/// batches, preserving head and tail excerpts on UTF-8 boundaries and
/// leaving pinned units untouched.
#[must_use]
pub(crate) fn clip_old_tool_outputs(units: &mut [RecordUnit], keep_recent_batches: usize) -> bool {
    trim_old_batches(units, keep_recent_batches, clip_batch)
}

fn clip_batch(batch: &mut [Arc<MessageRecord>]) -> bool {
    let mut changed = false;
    for record in batch {
        if record.role == MessageRole::Tool
            && let MessageContent::Text(text) = &record.content
            && text.len() > CLIP_OUTPUT_MIN_BYTES
        {
            let head_end = text.floor_char_boundary(CLIP_OUTPUT_HEAD_BYTES);
            let tail_target = text.len().saturating_sub(CLIP_OUTPUT_TAIL_BYTES);
            let tail_start = text.ceil_char_boundary(tail_target);
            if tail_start > head_end {
                let omitted = tail_start - head_end;
                let clipped = format!(
                    "{}\n...[truncated {omitted} bytes]...\n{}",
                    &text[..head_end],
                    &text[tail_start..]
                );
                if clipped.len() < text.len() {
                    changed = true;
                    // Cloning the whole record would copy the discarded text too.
                    *record = Arc::new(MessageRecord {
                        role: record.role,
                        content: MessageContent::Text(clipped),
                        tool_calls: record.tool_calls.clone(),
                        tool_call_id: record.tool_call_id.clone(),
                        meta: record.meta.clone(),
                        output: record.output.clone(),
                        is_error: record.is_error,
                    });
                }
            }
        }
    }
    changed
}
