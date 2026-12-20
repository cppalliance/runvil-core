//! The per-dispatch context projection: cross-record validation and
//! provider-shape healing over a validated message list.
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
//! - Provider-required alternation is healed, not rejected: multiple leading
//!   system messages compose into one (without mutating the source array),
//!   consecutive same-role user records coalesce into one message, and
//!   consecutive text-only assistant records - streaming fragments an author
//!   appended as they arrived - coalesce into one assistant result.
//! - Metadata is stripped: the wire message holds exactly `role`,
//!   `content`, `tool_call_id`, and `tool_calls`, so a record's `meta`
//!   (a copied credential, say) can never reach the provider.
//!
//! The output is the OpenAI wire shape the gateway speaks: replayed
//! assistant `tool_calls` render as the function-call
//! `{id, type, function: {name, arguments}}` object, the same shape a
//! reply's tool calls arrive in, so records stay neutral while the wire
//! dogfoods the gateway's ingress contract. The projection is recomputed per
//! dispatch and is the same for every model.

use std::borrow::Cow;
use std::collections::BTreeSet;

use runvil_types::{Message, Role};
use serde_json::Value;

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
                role: Role::System,
                content: MessageContent::Text(composed),
                tool_calls: Vec::new(),
                tool_call_id: None,
                meta: None,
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
            Some(last)
                if last.role == record.role
                    && last.tool_calls.is_empty()
                    && record.tool_calls.is_empty()
                    && matches!(last.role, Role::User | Role::Assistant) =>
            {
                let separator = if last.role == Role::User { "\n\n" } else { "" };
                coalesce(&mut last.to_mut().content, &record.content, separator);
            }
            Some(last)
                if last.role == Role::Assistant
                    && last.tool_calls.is_empty()
                    && record.role == Role::Assistant =>
            {
                let last = last.to_mut();
                coalesce(&mut last.content, &record.content, "");
                last.tool_calls.clone_from(&record.tool_calls);
            }
            _ => projected.push(Cow::Borrowed(record)),
        }
    }
    Ok(projected
        .into_iter()
        .map(|record| {
            let content = record.content.to_json();
            let tool_calls = (!record.tool_calls.is_empty()).then(|| {
                record
                    .tool_calls
                    .iter()
                    .map(|call| {
                        wire_tool_call(
                            &call.id,
                            &call.name,
                            &call.arguments,
                            call.thought_signature.as_deref(),
                        )
                    })
                    .collect()
            });
            Message::from_parts(
                record.role,
                content,
                record.tool_call_id.clone(),
                tool_calls,
            )
        })
        .collect())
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
            Role::System if position >= system_len => {
                return Err(make_lua_runtime_error(format!(
                    "messages[{index}] is a system message outside the leading system block"
                )));
            }
            Role::Assistant if !record.tool_calls.is_empty() => {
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
            Role::Tool => {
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
        .take_while(|item| item.as_ref().role == Role::System)
        .count()
}

/// Renders one tool call as the OpenAI function-call wire object, keeping
/// any provider `thought_signature` attached for multi-turn replay.
fn wire_tool_call(
    id: &str,
    name: &str,
    arguments: &Value,
    thought_signature: Option<&str>,
) -> Value {
    let mut call = serde_json::json!({
        "id": id,
        "type": "function",
        "function": {
            "name": name,
            "arguments": arguments.to_string(),
        },
    });
    if let Some(sig) = thought_signature.filter(|sig| !sig.is_empty()) {
        call["thought_signature"] = Value::String(sig.to_owned());
    }
    call
}

/// Builds the projected assistant [`Message`] that `outcome` appends to a
/// conversation, for [`UsageAnchor`](crate::compactors::UsageAnchor) to verify
/// that the next round's message at index `sent.len()` is still that reply.
#[must_use]
pub fn reply_message(outcome: &crate::protocol::ChatOutcome) -> Option<Message> {
    match outcome {
        crate::protocol::ChatOutcome::Reply(text) => {
            let stored = if text.trim().is_empty() {
                String::new()
            } else {
                text.clone()
            };
            Some(Message::assistant(stored))
        }
        crate::protocol::ChatOutcome::ToolCalls(calls) => {
            let tool_calls = (!calls.is_empty()).then(|| {
                calls
                    .iter()
                    .map(|call| {
                        wire_tool_call(
                            &call.id,
                            &call.name,
                            &call.arguments,
                            call.thought_signature.as_deref(),
                        )
                    })
                    .collect()
            });
            Some(Message::from_parts(
                Role::Assistant,
                Value::String(String::new()),
                None,
                tool_calls,
            ))
        }
        crate::protocol::ChatOutcome::Empty(_) | crate::protocol::ChatOutcome::Overflow(_) => None,
    }
}

#[cfg(test)]
#[path = "projection-tests.rs"]
mod tests;
