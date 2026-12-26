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

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use runvil_types::{
    BlockContent, ImageSource, Message, MessageBlock, MessageRole, ToolCall, ToolExecutor,
    ToolReply, ToolReplyPart,
};

use crate::error::{Result, make_lua_runtime_error};
use crate::protocol::{ContentPart, MessageContent, MessageRecord, NonEmpty};

/// Validates and projects one author-built message list into the wire
/// messages for one model dispatch.
///
/// # Errors
/// Returns a `LuaRuntime` failure naming the offending 1-based index when the list
/// violates a cross-record rule.
pub fn project_messages<R: AsRef<MessageRecord>>(messages: &[R]) -> Result<Vec<Message>> {
    validate(messages)?;
    let system_len = leading_system_len(messages);
    let mut projected: Vec<Cow<'_, MessageRecord>> = Vec::with_capacity(messages.len());
    match system_len {
        0 => {}
        1 => projected.push(Cow::Borrowed(messages[0].as_ref())),
        _ => {
            let mut composed = String::new();
            for (position, item) in messages[..system_len].iter().enumerate() {
                if position > 0 {
                    composed.push_str("\n\n");
                }
                if let MessageContent::Text(text) = &item.as_ref().content {
                    composed.push_str(text);
                }
            }
            projected.push(Cow::Owned(MessageRecord {
                role: MessageRole::System,
                content: MessageContent::Text(composed),
                tool_calls: Vec::new(),
                tool_call_id: None,
                meta: None,
                output: Vec::new(),
                is_error: false,
            }));
        }
    }
    let coalesce =
        |left: &mut MessageContent, right: &MessageContent, separator: &str| match (left, right) {
            (MessageContent::Text(a), MessageContent::Text(b)) => {
                if a.is_empty() {
                    a.clone_from(b);
                } else if !b.is_empty() {
                    a.push_str(separator);
                    a.push_str(b);
                }
            }
            (MessageContent::Parts(parts), _) => {
                if !separator.is_empty() {
                    parts.extend([ContentPart::Text(separator.to_owned())]);
                }
                match right {
                    MessageContent::Text(text) if !text.is_empty() => {
                        parts.extend([ContentPart::Text(text.clone())]);
                    }
                    MessageContent::Text(_) => {}
                    MessageContent::Parts(more) => parts.extend(more.iter().cloned()),
                }
            }
            (left @ MessageContent::Text(_), MessageContent::Parts(parts)) => {
                let leading_text =
                    match std::mem::replace(left, MessageContent::Text(String::new())) {
                        MessageContent::Text(text) => text,
                        MessageContent::Parts(_) => unreachable!("matched MessageContent::Text"),
                    };
                let mut combined =
                    Vec::with_capacity(parts.len() + usize::from(!leading_text.is_empty()) + 1);
                if !leading_text.is_empty() {
                    combined.push(ContentPart::Text(leading_text));
                }
                if !separator.is_empty() {
                    combined.push(ContentPart::Text(separator.to_owned()));
                }
                combined.extend(parts.iter().cloned());
                if let Some(non_empty) = NonEmpty::from_vec(combined) {
                    *left = MessageContent::Parts(non_empty);
                }
            }
        };
    for item in &messages[system_len..] {
        let record = item.as_ref();
        match projected.last_mut() {
            Some(last) if !last.output.is_empty() || !record.output.is_empty() => {
                projected.push(Cow::Borrowed(record));
            }
            Some(last)
                if last.role == record.role
                    && last.tool_calls.is_empty()
                    && record.tool_calls.is_empty()
                    && matches!(last.role, MessageRole::User | MessageRole::Assistant) =>
            {
                let separator = if last.role == MessageRole::User {
                    "\n\n"
                } else {
                    ""
                };
                coalesce(&mut last.to_mut().content, &record.content, separator);
            }
            Some(last)
                if last.role == MessageRole::Assistant
                    && last.tool_calls.is_empty()
                    && record.role == MessageRole::Assistant =>
            {
                let last = last.to_mut();
                coalesce(&mut last.content, &record.content, "");
                last.tool_calls.clone_from(&record.tool_calls);
            }
            _ => projected.push(Cow::Borrowed(record)),
        }
    }
    let mut history = Vec::with_capacity(projected.len());
    let mut original_ids = BTreeMap::new();
    for record in projected {
        if !record.output.is_empty() {
            let calls = record
                .output
                .iter()
                .flat_map(Message::tool_calls)
                .filter(|call| call.executor == ToolExecutor::Client);
            for (local, original) in record.tool_calls.iter().zip(calls) {
                if local.id != original.id {
                    original_ids.insert(local.id.clone(), original.id.clone());
                }
            }
            history.extend_from_slice(&record.output);
        } else if let Some(id) = &record.tool_call_id {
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
                call_id: original_ids.remove(id).unwrap_or_else(|| id.clone()),
                content,
                is_error: record.is_error,
            }));
        } else {
            let mut blocks = match &record.content {
                MessageContent::Text(text) if text.is_empty() && !record.tool_calls.is_empty() => {
                    Vec::new()
                }
                MessageContent::Text(text) => vec![MessageBlock::text(text)],
                MessageContent::Parts(parts) => parts
                    .iter()
                    .map(|part| match part {
                        ContentPart::Text(text) => MessageBlock::text(text),
                        ContentPart::ImageUrl(url) => {
                            MessageBlock::new(BlockContent::Image(ImageSource { url: url.clone() }))
                        }
                    })
                    .collect(),
            };
            for call in &record.tool_calls {
                let call = ToolCall::from_parts(&call.id, &call.name, call.arguments.clone())
                    .map_err(|error| make_lua_runtime_error(error.message))?;
                blocks.push(MessageBlock::tool_call(call));
            }
            history.push(Message::new(record.role, blocks));
        }
    }
    Ok(history)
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
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut pending: Option<(usize, Vec<&str>)> = None;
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
                reject_unanswered(pending.as_ref())?;
                for call in &record.tool_calls {
                    if !seen.insert(call.id.as_str()) {
                        return Err(make_lua_runtime_error(format!(
                            "messages[{index}] tool call id {:?} duplicates an earlier \
                             tool call",
                            call.id
                        )));
                    }
                }
                pending = Some((
                    index,
                    record
                        .tool_calls
                        .iter()
                        .map(|call| call.id.as_str())
                        .collect(),
                ));
            }
            MessageRole::Tool => {
                let id = record.tool_call_id.as_deref().unwrap_or_default();
                match &mut pending {
                    Some((_, unanswered)) if unanswered.contains(&id) => {
                        unanswered.retain(|open| *open != id);
                        if unanswered.is_empty() {
                            pending = None;
                        }
                    }
                    Some(_) | None => {
                        return Err(make_lua_runtime_error(format!(
                            "messages[{index}] is an orphan tool record: no pending \
                             assistant tool call with id {id:?}"
                        )));
                    }
                }
            }
            _ => {
                reject_unanswered(pending.as_ref())?;
            }
        }
    }
    reject_unanswered(pending.as_ref())
}

/// The incomplete-pairing failure for the open batch, if one is open.
fn reject_unanswered(pending: Option<&(usize, Vec<&str>)>) -> Result<()> {
    if let Some((index, unanswered)) = pending
        && let Some(id) = unanswered.first()
    {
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
