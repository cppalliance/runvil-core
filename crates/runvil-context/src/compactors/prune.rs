//! Deterministic conversation pruning primitives: atomic tool-call unit
//! grouping, completed tool-argument
//! elision, and old tool-output clipping.

use runvil_types::{
    BlockContent, MessageBlock, MessageRole, ToolCall, ToolExecutor, ToolReply, ToolReplyPart,
};
use serde_json::{Map, Value};

use super::{CHARS_PER_TOKEN, MESSAGE_OVERHEAD_TOKENS, record_chars};
use crate::{InferenceRef, Record, SharedItem};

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
    Single(Record),
    /// An `assistant` tool-call record followed by its `tool` result records.
    ToolBatch(Vec<Record>),
}

impl RecordUnit {
    /// Provider replay may authenticate the surrounding exchange. Keep it
    /// intact until the whole unit is summarized.
    fn can_trim(&self) -> bool {
        !self
            .records()
            .iter()
            .flat_map(Record::items)
            .any(|message| {
                message.replay.is_some()
                    || message.blocks.iter().any(|block| {
                        block.replay.is_some() || matches!(block.kind, BlockContent::Opaque(_))
                    })
            })
    }

    /// The records this unit contains, in conversation order.
    #[must_use]
    pub(crate) fn records(&self) -> &[Record] {
        match self {
            RecordUnit::Single(record) => std::slice::from_ref(record),
            RecordUnit::ToolBatch(batch) => batch,
        }
    }

    /// Whether this unit is a `MessageRole::User` record.
    #[must_use]
    pub(crate) fn is_user_turn(&self) -> bool {
        matches!(self, RecordUnit::Single(record) if record.role() == MessageRole::User)
    }

    /// Whether this unit is an atomic `assistant` + `tool` batch.
    #[must_use]
    pub(crate) fn is_tool_batch(&self) -> bool {
        matches!(self, RecordUnit::ToolBatch(_))
    }

    /// Estimated token weight of this unit under the precheck heuristic.
    #[must_use]
    pub(crate) fn estimate_tokens(&self) -> u64 {
        let chars: u64 = self.records().iter().map(record_chars).sum();
        chars / CHARS_PER_TOKEN + MESSAGE_OVERHEAD_TOKENS * self.records().len() as u64
    }
}

/// Splits `records` into the leading `MessageRole::System` prefix and the remaining
/// conversation body.
#[must_use]
pub(crate) fn split_leading_system(records: &[Record]) -> (Vec<Record>, &[Record]) {
    let system_end = records
        .iter()
        .take_while(|record| record.role() == MessageRole::System)
        .count();
    let leading_system = records[..system_end].to_vec();
    (leading_system, &records[system_end..])
}

/// Borrow a whole exchange before deciding whether any of it should be kept.
fn unit_slices(mut records: &[Record]) -> impl Iterator<Item = &[Record]> {
    std::iter::from_fn(move || {
        let first = records.first()?;
        let mut end = 1;
        // A standalone caller may import one provider turn as consecutive
        // exact assistant items. A signature on any item protects the batch.
        if first.role() == MessageRole::Assistant
            && matches!(first.inference(), InferenceRef::Exact(_))
        {
            end = records
                .iter()
                .take_while(|record| {
                    record.role() == MessageRole::Assistant
                        && matches!(record.inference(), InferenceRef::Exact(_))
                })
                .count();
        }
        if records[..end].iter().any(starts_batch) {
            while end < records.len() && records[end].role() == MessageRole::Tool {
                end += 1;
            }
        } else {
            end = 1;
        }
        let (unit, rest) = records.split_at(end);
        records = rest;
        Some(unit)
    })
}

fn starts_batch(record: &Record) -> bool {
    record.role() == MessageRole::Assistant && record.local_calls().next().is_some()
}

fn own_unit(unit: &[Record]) -> RecordUnit {
    if unit.iter().any(starts_batch) {
        RecordUnit::ToolBatch(unit.to_vec())
    } else {
        RecordUnit::Single(unit[0].clone())
    }
}

pub(crate) fn group_units(records: &[Record]) -> Vec<RecordUnit> {
    unit_slices(records).map(own_unit).collect()
}

/// Flattens `units` back into a `Vec<Record>`.
#[must_use]
pub(crate) fn flatten_units(units: impl IntoIterator<Item = RecordUnit>) -> Vec<Record> {
    let mut out = Vec::new();
    for unit in units {
        match unit {
            RecordUnit::Single(record) => out.push(record),
            RecordUnit::ToolBatch(batch) => out.extend(batch),
        }
    }
    out
}

/// Elides string argument leaves of at least [`ELIDE_ARG_MIN_BYTES`] bytes on
/// completed tool-call batches older than the newest `keep_recent_batches`
/// batches, preserving path and identifier keys.
#[must_use]
pub(crate) fn elide_completed_tool_args(
    units: &mut [RecordUnit],
    keep_recent_batches: usize,
) -> bool {
    trim_old_batches(units, keep_recent_batches, |batch| {
        let mut changed = false;
        for record in batch.iter_mut().filter(|record| starts_batch(record)) {
            let mut replacements = None;
            for (position, item) in record.items().iter().enumerate() {
                if item.tool_calls().any(needs_call_elision) {
                    let items = replacements.get_or_insert_with(|| record.items().to_vec());
                    items[position] = SharedItem::from_blocks(
                        item.role,
                        item.blocks.iter().map(elide_block).collect(),
                    );
                }
            }
            if let Some(items) = replacements {
                *record = record.replace_items(items);
                changed = true;
            }
        }
        changed
    })
}

/// Edit only the planner's slots. The source conversation keeps its own
/// references. Count protected batches too when reserving the recent tail.
fn trim_old_batches(
    units: &mut [RecordUnit],
    keep: usize,
    mut edit: impl FnMut(&mut [Record]) -> bool,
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

fn needs_call_elision(call: &ToolCall) -> bool {
    call.executor == ToolExecutor::Client
        && call
            .arguments
            .iter()
            .any(|(key, value)| !PRESERVED_ARG_KEYS.contains(&key.as_str()) && needs_elision(value))
}

fn elide_block(block: &std::sync::Arc<MessageBlock>) -> std::sync::Arc<MessageBlock> {
    if let BlockContent::ToolCall(call) = &block.kind
        && needs_call_elision(call)
    {
        return MessageBlock::tool_call(ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            executor: call.executor,
            arguments: elide_map(&call.arguments),
        })
        .into();
    }
    block.clone()
}

fn elide_map(map: &Map<String, Value>) -> Map<String, Value> {
    map.iter()
        .map(|(key, item)| {
            let next = if PRESERVED_ARG_KEYS.contains(&key.as_str()) {
                item.clone()
            } else {
                elide_json_value(item)
            };
            (key.clone(), next)
        })
        .collect()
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
        Value::Object(map) => Value::Object(elide_map(map)),
        Value::Array(items) => Value::Array(items.iter().map(elide_json_value).collect()),
        other => other.clone(),
    }
}

/// Clips `MessageRole::Tool` outputs exceeding [`CLIP_OUTPUT_MIN_BYTES`] bytes on
/// completed tool-call batches older than the newest `keep_recent_batches`
/// batches, preserving head and tail excerpts on UTF-8 boundaries and
#[must_use]
pub(crate) fn clip_old_tool_outputs(units: &mut [RecordUnit], keep_recent_batches: usize) -> bool {
    trim_old_batches(units, keep_recent_batches, clip_batch)
}

fn clip_batch(batch: &mut [Record]) -> bool {
    let mut changed = false;
    for record in batch {
        if record.role() == MessageRole::Tool
            && let Some(result) = record.result()
            && let [ToolReplyPart::Text { text }] = result.content.as_slice()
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
                    *record = record.replace_items(vec![SharedItem::tool_reply(ToolReply {
                        call_id: result.call_id.clone(),
                        content: vec![ToolReplyPart::Text { text: clipped }],
                        is_error: result.is_error,
                    })]);
                }
            }
        }
    }
    changed
}
