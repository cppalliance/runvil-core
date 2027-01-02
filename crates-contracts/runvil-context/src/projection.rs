//! Validate local correlation before exposing a repeatable sequence of items.

use std::collections::HashMap;
use std::sync::Arc;

use runvil_types::{BlockContent, Error, ErrorCode, MessageBlock, MessageRole};

use crate::{InferenceRef, Projection, Record, SharedItem};

/// Validates local ids and composes adjacent authored fragments. A cached
/// prefix always ends on a complete exchange, but its last authored fragment
/// can still merge with a later append.
pub(crate) fn project_records(
    records: &[Record],
    prefix: Option<&(usize, Projection)>,
) -> Result<Vec<SharedItem>, Error> {
    let mut offset = 0;
    let mut items = Vec::with_capacity(records.len());
    if let Some((count, cached)) = prefix {
        offset = *count;
        let mut keep = cached.len();
        if let Some(next) = records.get(offset)
            && offset > 0
            && compose(&records[offset - 1], next)
        {
            keep -= 1;
            while offset > 0 && compose(&records[offset - 1], next) {
                offset -= 1;
            }
        }
        items.extend_from_slice(&cached[..keep]);
    }
    visit_records(records, offset, |group| items.push(group.into_item()))?;
    Ok(items)
}

/// Planning can count a composed text prefix before it becomes a string.
/// Each separator and part boundary is chosen by the same traversal as dispatch.
pub(crate) enum Group<'a> {
    Item(&'a SharedItem),
    Composed {
        role: MessageRole,
        prefix: Vec<&'a str>,
        blocks: Vec<Arc<MessageBlock>>,
    },
}

impl Group<'_> {
    fn into_item(self) -> SharedItem {
        match self {
            Self::Item(item) => item.clone(),
            Self::Composed {
                role,
                prefix,
                mut blocks,
            } => {
                if blocks.is_empty() || !prefix.is_empty() {
                    blocks.insert(0, MessageBlock::text(prefix.concat()).into());
                }
                SharedItem::from_blocks(role, blocks)
            }
        }
    }
}

pub(crate) fn visit_records(
    records: &[Record],
    mut offset: usize,
    mut emit: impl FnMut(Group<'_>),
) -> Result<(), Error> {
    validate(records)?;
    while let Some(first) = records.get(offset) {
        let start = offset;
        offset += 1;
        while records.get(offset).is_some_and(|next| compose(first, next)) {
            offset += 1;
        }
        if offset == start + 1 {
            for item in first.items() {
                emit(Group::Item(item));
            }
        } else {
            emit(join(&records[start..offset], start)?);
        }
    }
    Ok(())
}

fn compose(first: &Record, next: &Record) -> bool {
    first.role() == next.role()
        && matches!(first.inference(), InferenceRef::Authored(_))
        && matches!(next.inference(), InferenceRef::Authored(_))
}

fn join(records: &[Record], offset: usize) -> Result<Group<'_>, Error> {
    let role = records[0].role();
    let separator = if role == MessageRole::Assistant {
        ""
    } else {
        "\n\n"
    };
    let mut prefix = Vec::new();
    let mut blocks = Vec::new();
    for (position, record) in records.iter().enumerate() {
        let InferenceRef::Authored(fragment) = record.inference() else {
            unreachable!("only authored fragments compose");
        };
        let item = fragment.item();
        if role == MessageRole::System && fragment.is_multipart() {
            return Err(invalid(format!(
                "messages[{}] is a system message with content parts; only plain text system messages can be composed",
                offset + position + 1
            )));
        }
        if blocks.is_empty() && !fragment.is_multipart() {
            let next = item.content();
            if (role == MessageRole::System && position != 0)
                || (!prefix.is_empty() && !next.is_empty() && !separator.is_empty())
            {
                prefix.push(separator);
            }
            if !next.is_empty() {
                prefix.push(next);
            }
            continue;
        }
        // After the first parts array separators are blocks, even when the
        // fragment on either side is empty.
        if position != 0 && !separator.is_empty() {
            blocks.push(MessageBlock::text(separator).into());
        }
        if fragment.is_multipart() || !item.content().is_empty() {
            blocks.extend_from_slice(&item.blocks);
        }
    }
    Ok(Group::Composed {
        role,
        prefix,
        blocks,
    })
}

fn invalid(message: String) -> Error {
    Error::from_text(ErrorCode::InvalidValue, message)
}

fn validate(records: &[Record]) -> Result<(), Error> {
    let mut leading = true;
    let mut calls = HashMap::new();
    let mut pending = Vec::new();
    let mut results_started = false;
    for (position, record) in records.iter().enumerate() {
        let index = position + 1;
        if record.role() == MessageRole::System && !leading {
            return Err(invalid(format!(
                "messages[{index}] is a system message outside the leading system block"
            )));
        }
        leading &= record.role() == MessageRole::System;
        if record.role() == MessageRole::Tool {
            results_started = true;
            for block in &record.items()[0].blocks {
                let BlockContent::ToolReply(result) = &block.kind else {
                    unreachable!("validated tool role");
                };
                let id = record.local_reply_id().unwrap_or(&result.call_id);
                if !calls.get_mut(id).is_some_and(std::mem::take) {
                    return Err(invalid(format!(
                        "messages[{index}] is an orphan tool record: no pending assistant tool call with id {id:?}"
                    )));
                }
            }
            continue;
        }
        if results_started || record.role() != MessageRole::Assistant {
            finish_batch(&pending, &calls)?;
            pending.clear();
            results_started = false;
        }
        for (id, _) in record.local_calls() {
            if calls.insert(id, true).is_some() {
                return Err(invalid(format!(
                    "messages[{index}] tool call id {id:?} duplicates an earlier tool call"
                )));
            }
            pending.push((index, id));
        }
    }
    finish_batch(&pending, &calls)
}

fn finish_batch(pending: &[(usize, &str)], calls: &HashMap<&str, bool>) -> Result<(), Error> {
    for &(index, id) in pending {
        if calls[id] {
            return Err(invalid(format!(
                "messages[{index}] tool call {id:?} has no tool result"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "projection-tests.rs"]
mod tests;
