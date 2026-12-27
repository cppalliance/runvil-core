//! The per-dispatch context projection: cross-record validation and
//! projection of local records into shared conversation items.
//!
//! The section's `messages` list validates each record's own fields once,
//! as it adds the record, and the protocol parse ([`crate::protocol`])
//! checks only that a round names a list. Everything that is a property of
//! the list rather than of one record sits here and runs immediately before
//! dispatch, on every model call, over whichever records the section's list
//! holds at that moment:
//!
//! - A system message is legal only in the leading block. A record's role
//!   rules sit with the record: it holds a `tool_call_id` only as a tool
//!   result, by its type, and the record parse refuses `tool_calls` on
//!   every role but assistant.
//! - Tool-call IDs are unique across the whole list, and every assistant
//!   tool-call batch is answered atomically: the records immediately
//!   following the batch are its results, one per call, each exactly once.
//! - Author fragments compose locally: multiple leading
//!   system messages compose into one (without mutating the source array),
//!   consecutive same-role user records coalesce into one message, and
//!   consecutive text-only assistant records - streaming fragments an author
//!   appended as they arrived - coalesce into one assistant result.
//! - Model output is replayed item for item. Local ids and `meta` stay
//!   in the list. The provider translator owns its wire format.

use std::collections::BTreeMap;

use runvil_types::{
    BlockContent, ImageSource, Message, MessageBlock, MessageRole, ToolCall, ToolExecutor,
    ToolReply, ToolReplyPart,
};

use crate::error::{Result, make_lua_runtime_error};
use crate::protocol::{ContentPart, MessageContent, MessageRecord, ToolCallRecord};

/// Validates and projects one author-built message list into the wire
/// messages for one model dispatch.
///
/// # Errors
/// Returns a `LuaRuntime` failure naming the offending 1-based index when the list
/// violates a cross-record rule.
pub fn project_messages<R: AsRef<MessageRecord>>(messages: &[R]) -> Result<Vec<Message>> {
    let mut history = Vec::new();
    let mut original_ids = BTreeMap::new();
    for turn in turns(messages)? {
        match turn {
            Turn::System(system) => {
                let mut composed = String::new();
                for (position, record) in system.iter().map(AsRef::as_ref).enumerate() {
                    if position > 0 {
                        composed.push_str("\n\n");
                    }
                    if let MessageContent::Text(text) = &record.content {
                        composed.push_str(text);
                    }
                }
                history.push(Message::text(MessageRole::System, composed));
            }
            Turn::Output(record) => {
                let calls = record
                    .output
                    .iter()
                    .flat_map(Message::tool_calls)
                    .filter(|call| call.executor == ToolExecutor::Client);
                for (local, original) in record.tool_calls.iter().zip(calls) {
                    if local.id != original.id {
                        original_ids.insert(local.id.as_str(), original.id.as_str());
                    }
                }
                history.extend_from_slice(&record.output);
            }
            Turn::Reply(record, id) => {
                let content = match &record.content {
                    MessageContent::Text(text) => vec![ToolReplyPart::Text { text: text.clone() }],
                    MessageContent::Parts(parts) => parts
                        .iter()
                        .map(|part| match part {
                            ContentPart::Text(text) => ToolReplyPart::Text { text: text.clone() },
                            ContentPart::ImageUrl(url) => {
                                ToolReplyPart::Image(ImageSource { url: url.clone() })
                            }
                        })
                        .collect(),
                };
                history.push(Message::tool_reply(ToolReply {
                    call_id: original_ids.remove(id).unwrap_or(id).to_owned(),
                    content,
                    is_error: record.is_error,
                }));
            }
            Turn::Authored {
                first,
                rest,
                separator,
                calls,
            } => {
                let mut fragments = Fragments::default();
                fragments.append(&first.content, "");
                for record in rest {
                    fragments.append(&record.as_ref().content, separator);
                }
                let mut blocks = fragments.finish(!calls.is_empty());
                for call in calls {
                    let call = ToolCall::from_parts(&call.id, &call.name, call.arguments.clone())
                        .map_err(|error| make_lua_runtime_error(error.message))?;
                    blocks.push(MessageBlock::tool_call(call));
                }
                history.push(Message::new(first.role, blocks));
            }
        }
    }
    Ok(history)
}

/// One projection decision. Both dispatch and estimation consume the same
/// borrowed groups, so tool pairing and message overhead agree.
pub(crate) enum Turn<'a, R> {
    System(&'a [R]),
    Output(&'a MessageRecord),
    Reply(&'a MessageRecord, &'a str),
    Authored {
        first: &'a MessageRecord,
        rest: &'a [R],
        separator: &'static str,
        calls: &'a [ToolCallRecord],
    },
}

pub(crate) fn turns<R: AsRef<MessageRecord>>(
    messages: &[R],
) -> Result<impl Iterator<Item = Turn<'_, R>>> {
    validate(messages)?;
    let system_len = leading_system_len(messages);
    let mut remaining = messages;
    let mut compose = system_len > 1;
    Ok(std::iter::from_fn(move || {
        if std::mem::take(&mut compose) {
            let (system, tail) = remaining.split_at(system_len);
            remaining = tail;
            return Some(Turn::System(system));
        }
        let (first, tail) = remaining.split_first()?;
        remaining = tail;
        let first = first.as_ref();
        if !first.output.is_empty() {
            return Some(Turn::Output(first));
        }
        if let Some(id) = &first.tool_call_id {
            return Some(Turn::Reply(first, id));
        }
        let role = first.role;
        let mut calls = first.tool_calls.as_slice();
        let mut len = 0;
        if matches!(role, MessageRole::User | MessageRole::Assistant) {
            for item in tail {
                if !calls.is_empty() {
                    break;
                }
                let item = item.as_ref();
                if item.role != role
                    || !item.output.is_empty()
                    || (role != MessageRole::Assistant && !item.tool_calls.is_empty())
                {
                    break;
                }
                calls = &item.tool_calls;
                len += 1;
            }
        }
        let (rest, after) = tail.split_at(len);
        remaining = after;
        let separator = if role == MessageRole::User {
            "\n\n"
        } else {
            ""
        };
        Some(Turn::Authored {
            first,
            rest,
            separator,
            calls,
        })
    }))
}

/// One authored turn. Keep only its outgoing text until the first nonempty
/// parts list. From that point on, append directly to the outgoing blocks.
#[derive(Default)]
struct Fragments {
    text: String,
    blocks: Vec<MessageBlock>,
}

impl Fragments {
    fn append(&mut self, content: &MessageContent, separator: &str) {
        if self.blocks.is_empty() {
            if let MessageContent::Text(text) = content {
                if !self.text.is_empty() && !text.is_empty() {
                    self.text.push_str(separator);
                }
                self.text.push_str(text);
                return;
            }
            if !self.text.is_empty() {
                self.blocks
                    .push(MessageBlock::text(std::mem::take(&mut self.text)));
            }
        }
        if !separator.is_empty() {
            self.blocks.push(MessageBlock::text(separator));
        }
        match content {
            MessageContent::Text(text) if !text.is_empty() => {
                self.blocks.push(MessageBlock::text(text));
            }
            MessageContent::Text(_) => {}
            MessageContent::Parts(parts) => {
                for part in parts {
                    self.blocks.push(match part {
                        ContentPart::Text(text) => MessageBlock::text(text),
                        ContentPart::ImageUrl(url) => {
                            MessageBlock::new(BlockContent::Image(ImageSource { url: url.clone() }))
                        }
                    });
                }
            }
        }
    }

    fn finish(mut self, has_calls: bool) -> Vec<MessageBlock> {
        if self.blocks.is_empty() && (!has_calls || !self.text.is_empty()) {
            self.blocks.push(MessageBlock::text(self.text));
        }
        self.blocks
    }
}

/// The cross-record validation pass: every rule that rejects a list, each
/// error naming the offending 1-based index (the list is Lua-authored).
pub(crate) fn validate<R: AsRef<MessageRecord>>(messages: &[R]) -> Result<()> {
    let system_len = leading_system_len(messages);
    if system_len > 1 {
        for (position, item) in messages[..system_len].iter().enumerate() {
            if matches!(item.as_ref().content, MessageContent::Parts(_)) {
                return Err(make_lua_runtime_error(format!(
                    "messages[{}] is a system message with content parts; only plain \
                     text system messages can be composed",
                    position + 1
                )));
            }
        }
    }
    // Keep answered ids for global uniqueness. Borrow the original batch
    // for diagnostics so the first missing id stays in declaration order.
    let mut unanswered = BTreeMap::<&str, bool>::new();
    let mut pending = None;
    for (position, item) in messages.iter().enumerate() {
        let record = item.as_ref();
        let index = position + 1;
        match record.role {
            MessageRole::System if position >= system_len => {
                return Err(make_lua_runtime_error(format!(
                    "messages[{index}] is a system message outside the leading system block"
                )));
            }
            MessageRole::Assistant if !record.tool_calls.is_empty() => {
                reject_unanswered(pending.take(), &unanswered)?;
                for call in &record.tool_calls {
                    if unanswered.insert(&call.id, true).is_some() {
                        return Err(make_lua_runtime_error(format!(
                            "messages[{index}] tool call id {:?} duplicates an earlier \
                             tool call",
                            call.id
                        )));
                    }
                }
                pending = Some((index, record.tool_calls.as_slice()));
            }
            MessageRole::Tool => {
                let id = record.tool_call_id.as_deref().unwrap_or_default();
                if !unanswered.get_mut(id).is_some_and(std::mem::take) {
                    return Err(make_lua_runtime_error(format!(
                        "messages[{index}] is an orphan tool record: no pending \
                         assistant tool call with id {id:?}"
                    )));
                }
            }
            _ => {
                reject_unanswered(pending.take(), &unanswered)?;
            }
        }
    }
    reject_unanswered(pending, &unanswered)
}

/// The incomplete-pairing failure for the open batch, if one is open.
fn reject_unanswered(
    pending: Option<(usize, &[ToolCallRecord])>,
    unanswered: &BTreeMap<&str, bool>,
) -> Result<()> {
    if let Some((index, batch)) = pending
        && let Some(call) = batch
            .iter()
            .find(|call| unanswered.get(call.id.as_str()) == Some(&true))
    {
        let id = &call.id;
        return Err(make_lua_runtime_error(format!(
            "messages[{index}] tool call {id:?} has no tool result"
        )));
    }
    Ok(())
}

/// How many records open the list with the system role.
fn leading_system_len<R: AsRef<MessageRecord>>(messages: &[R]) -> usize {
    messages
        .iter()
        .take_while(|item| item.as_ref().role == MessageRole::System)
        .count()
}

#[cfg(test)]
#[path = "projection-tests.rs"]
mod tests;
