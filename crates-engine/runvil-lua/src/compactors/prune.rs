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
        match self {
            RecordUnit::Single(record) => record.compact_hint(),
            RecordUnit::ToolBatch(batch) => {
                if batch
                    .iter()
                    .any(|record| record.compact_hint() == CompactHint::Pin)
                {
                    return CompactHint::Pin;
                }
                let Some((assistant, tools)) = batch.split_first() else {
                    return CompactHint::Default;
                };
                let discard_all = assistant.compact_hint() == CompactHint::Discard
                    || (!tools.is_empty()
                        && tools
                            .iter()
                            .all(|tool| tool.compact_hint() == CompactHint::Discard));
                if discard_all {
                    CompactHint::Discard
                } else {
                    CompactHint::Default
                }
            }
        }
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

/// Groups a non-system slice of `records` into atomic [`RecordUnit`]s so no
/// compaction pass can separate an `assistant` tool-call record from its
/// `tool` result records.
#[must_use]
pub(crate) fn group_units(records: &[Arc<MessageRecord>]) -> Vec<RecordUnit> {
    let mut units = Vec::with_capacity(records.len());
    let mut index = 0;
    while index < records.len() {
        let record = &records[index];
        if record.role == MessageRole::Assistant && !record.tool_calls.is_empty() {
            let mut end = index + 1;
            while end < records.len() && records[end].role == MessageRole::Tool {
                end += 1;
            }
            let batch = records[index..end].iter().map(Arc::clone).collect();
            units.push(RecordUnit::ToolBatch(batch));
            index = end;
        } else {
            units.push(RecordUnit::Single(Arc::clone(record)));
            index += 1;
        }
    }
    units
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
    flatten_units(
        group_units(records)
            .into_iter()
            .filter(|unit| unit.compact_hint() != CompactHint::Discard),
    )
}

/// Elides string argument leaves of at least [`ELIDE_ARG_MIN_BYTES`] bytes on
/// completed tool-call batches older than the newest `keep_recent_batches`
/// batches, preserving path and identifier keys and any pinned unit.
#[must_use]
pub(crate) fn elide_completed_tool_args(
    units: &[RecordUnit],
    keep_recent_batches: usize,
) -> (Vec<RecordUnit>, bool) {
    let total_batches = units
        .iter()
        .filter(|unit| matches!(unit, RecordUnit::ToolBatch(_)))
        .count();
    let elide_limit = total_batches.saturating_sub(keep_recent_batches);
    if elide_limit == 0 {
        return (units.to_vec(), false);
    }
    let mut changed = false;
    let mut seen_batches = 0;
    let mut out = Vec::with_capacity(units.len());
    for unit in units {
        match unit {
            RecordUnit::ToolBatch(batch) => {
                let older = seen_batches < elide_limit;
                seen_batches += 1;
                if !older || !unit.can_trim() {
                    out.push(RecordUnit::ToolBatch(batch.clone()));
                    continue;
                }
                let mut new_batch = Vec::with_capacity(batch.len());
                for (position, record) in batch.iter().enumerate() {
                    if position == 0
                        && let Some(calls) = elided_calls(&record.tool_calls)
                    {
                        changed = true;
                        new_batch.push(Arc::new(with_elided_calls(record, calls)));
                    } else {
                        new_batch.push(Arc::clone(record));
                    }
                }
                out.push(RecordUnit::ToolBatch(new_batch));
            }
            RecordUnit::Single(record) => out.push(RecordUnit::Single(Arc::clone(record))),
        }
    }
    (out, changed)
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
pub(crate) fn clip_old_tool_outputs(
    units: &[RecordUnit],
    keep_recent_batches: usize,
) -> (Vec<RecordUnit>, bool) {
    let total_batches = units
        .iter()
        .filter(|unit| matches!(unit, RecordUnit::ToolBatch(_)))
        .count();
    let clip_limit = total_batches.saturating_sub(keep_recent_batches);
    if clip_limit == 0 {
        return (units.to_vec(), false);
    }
    let mut changed = false;
    let mut seen_batches = 0;
    let mut out = Vec::with_capacity(units.len());
    for unit in units {
        match unit {
            RecordUnit::ToolBatch(batch) => {
                let older = seen_batches < clip_limit;
                seen_batches += 1;
                if !older || !unit.can_trim() {
                    out.push(RecordUnit::ToolBatch(batch.clone()));
                    continue;
                }
                let mut new_batch = Vec::with_capacity(batch.len());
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
                                new_batch.push(Arc::new(MessageRecord {
                                    role: record.role,
                                    content: MessageContent::Text(clipped),
                                    tool_calls: record.tool_calls.clone(),
                                    tool_call_id: record.tool_call_id.clone(),
                                    meta: record.meta.clone(),
                                    output: record.output.clone(),
                                    is_error: record.is_error,
                                }));
                                continue;
                            }
                        }
                    }
                    new_batch.push(Arc::clone(record));
                }
                out.push(RecordUnit::ToolBatch(new_batch));
            }
            RecordUnit::Single(record) => out.push(RecordUnit::Single(Arc::clone(record))),
        }
    }
    (out, changed)
}
