//! Tool-call transport records and crate-internal chat-message record
//! validation for the Lua coroutine protocol.
//!
//! This module solves two closely related boundary jobs:
//!
//! - [`ToolCallRecord`] (re-exported at `crate::ToolCallRecord`) carries one
//!   model-requested tool call across the `models.loop` coroutine boundary,
//!   [`crate::Request::ToolCalls`], and the scheduler's dispatch path while
//!   preserving its JSON argument value.
//! - The crate-internal `parse_record` helper validates author-supplied
//!   `context` message content (a string or non-empty array of `text` and
//!   `image_url` part tables) and enforces JSON nesting depth, value count,
//!   and string/key byte budgets before building a [`Record`].
//!
//! ## When to Use It
//!
//! Outside `runvil-lua`, reach for the re-exported [`ToolCallRecord`] when
//! routing, batch-checking, or dispatching model-issued tool calls without
//! carrying a full [`ToolCall`]. Pick [`ToolCall`] when you need the
//! protocol type with non-blank identifiers, object-typed arguments, and
//! `executor`. Pick [`crate::Request`] for the full suspending call
//! vocabulary, [`crate::Answer`] for resume outcomes, and
//! [`crate::MessageList`] for appending validated conversation records from
//! Lua rather than calling `parse_record` directly.
//!
//! ## Automatic Behavior vs Caller Duties
//!
//! - **Automatic:** Converting a [`ToolCall`] via `ToolCallRecord::from`
//!   copies `id` and `name` and wraps `arguments` in
//!   [`serde_json::Value::Object`]. During loop transit, the shim moves
//!   arguments through Lua as internal userdata so large unsigned integers
//!   and non-object JSON values survive without rounding or coercion. Inside
//!   `runvil-lua`, `parse_record` rejects malformed parts, empty part arrays,
//!   and messages exceeding the depth, value, or byte limits with
//!   `messages[index]` error prose before constructing a [`Record`].
//! - **Caller duties:** [`ToolCallRecord`] performs no validation on `id`,
//!   `name`, or `arguments`. When constructing one with
//!   [`ToolCallRecord::new`], supply the correlation id, expected wire tool
//!   name, and argument shape the target tool expects. When dispatching
//!   [`crate::Request::ToolCalls`], match each tool result back to its
//!   request with [`ToolCallRecord::id`].

use crate::walk_budget::DEPTH_LIMIT;
use runvil_context::{Authored, ContentPart, MessageContent, Record};
use runvil_types::{MessageRole, ToolCall};

/// One model-requested tool call as it travels through `models.loop`,
/// [`crate::Request::ToolCalls`], and the scheduler's dispatch path.
///
/// Re-exported at the crate root as `crate::ToolCallRecord`, one instance
/// holds the three fields needed to route and execute a call: its correlation
/// id, its wire tool name, and its JSON arguments. Reach for it instead of
/// [`ToolCall`] when crossing the loop's coroutine boundary or inspecting
/// [`crate::Request::ToolCalls`], because storing `arguments` as an
/// arbitrary [`serde_json::Value`] allows non-object JSON values without
/// object coercion, and passing `args` through the loop trampoline as
/// internal `ModelToolArgs` userdata preserves unsigned integers above
/// `i64::MAX` without float rounding. It omits [`ToolCall::executor`] and
/// does not enforce [`ToolCall`]'s construction invariants.
///
/// When the loop shim places a call into a Lua `tool_call` or `tool_calls`
/// request table, these fields appear under the keys `call_id`, `alias`, and
/// `args` (with `args` carried as internal `ModelToolArgs` userdata).
/// Serializing via [`serde::Serialize`] emits the Rust field names `id`,
/// `name`, and `arguments`.
///
/// Converting from `&`[`ToolCall`] via `ToolCallRecord::from` copies
/// `id` and `name` and wraps `arguments` as [`serde_json::Value::Object`]
/// automatically; constructing via [`ToolCallRecord::new`] stores all three
/// fields verbatim, so callers reading [`ToolCallRecord::arguments`] during
/// dispatch must handle absent keys or non-object JSON values.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolCallRecord {
    /// Call identifier that tool results correlate against.
    ///
    /// Copy this value into the resulting `ToolReply::call_id` (or dispatch
    /// call site) so the model can match each reply to its request. Values
    /// converted via `ToolCallRecord::from` copy `call.id` directly from a
    /// [`ToolCall`], which rejects blank ids during deserialization and
    /// [`ToolCall::from_parts`]; values built via [`ToolCallRecord::new`]
    /// store the supplied string verbatim without checking for blankness.
    pub id: String,
    /// Wire name of the tool the model asked to invoke.
    ///
    /// The loop shim emits this as the `alias` field in Lua request tables,
    /// and the scheduler resolves it against the section's rendered tool
    /// bindings rather than treating it as a script catalog id. Values
    /// converted via `ToolCallRecord::from` copy `call.name` directly from a
    /// [`ToolCall`], which rejects blank names during deserialization and
    /// [`ToolCall::from_parts`]; values built via [`ToolCallRecord::new`]
    /// store the supplied string verbatim with no blankness or binding check.
    pub name: String,
    /// JSON arguments supplied for the call, preserved verbatim in transit.
    ///
    /// Values converted from `&`[`ToolCall`] via `ToolCallRecord::from`
    /// always hold a [`serde_json::Value::Object`] cloned from
    /// `call.arguments` (the `arguments` field on [`ToolCall`]). When a
    /// `tool_calls` yield table omits `args` or sets it to `nil`, the yield
    /// parser defaults this field to an empty JSON object `{}`. Because
    /// [`ToolCallRecord::new`] accepts any [`serde_json::Value`] and the loop
    /// trampoline passes arguments through userdata instead of Lua tables,
    /// non-object values and unsigned integers above `i64::MAX` can appear
    /// here; callers reading object keys must tolerate their absence or
    /// non-object shape.
    pub arguments: serde_json::Value,
}

impl ToolCallRecord {
    /// Builds a `ToolCallRecord` from `id`, `name`, and `arguments` without
    /// validating or normalizing them.
    ///
    /// Choose `new` when assembling a record from already-parsed parts (for
    /// example in the yield parser after checking that `call_id` and `alias`
    /// are strings, or in tests exercising non-object `arguments` or large
    /// unsigned integers). Prefer `ToolCallRecord::from` when converting an
    /// existing `&`[`ToolCall`] so you copy its fields directly into an
    /// object-typed record.
    ///
    /// All three inputs are stored verbatim: no blankness check runs on `id`
    /// or `name`, and `null` or non-object `arguments` are kept as-is rather
    /// than replaced with `{}`.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: serde_json::Value,
    ) -> ToolCallRecord {
        ToolCallRecord {
            id: id.into(),
            name: name.into(),
            arguments,
        }
    }
}

impl From<&ToolCall> for ToolCallRecord {
    /// Converts a [`ToolCall`] reference into a `ToolCallRecord` for loop
    /// transport and scheduler dispatch.
    ///
    /// Allocates owned copies of `call.id` and `call.name` and wraps a clone
    /// of `call.arguments` in [`serde_json::Value::Object`], leaving `call`
    /// borrowed and unchanged. [`ToolCall::executor`] is omitted and no
    /// additional validation runs, so the resulting record always holds a
    /// JSON object in [`ToolCallRecord::arguments`] and mirrors `call.id` and
    /// `call.name` verbatim.
    fn from(call: &ToolCall) -> Self {
        Self::new(
            &call.id,
            &call.name,
            serde_json::Value::Object(call.arguments.clone()),
        )
    }
}

/// Size of the normalized Lua record, excluding ignored fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct JsonSize {
    /// How many arrays and objects deep the value nests: 0 for a value
    /// that is neither, and 1 for an array or an object that holds none.
    depth: usize,
    /// How many values it holds, itself included.
    values: usize,
    /// The bytes of its strings, the keys of its objects included.
    bytes: usize,
}

impl JsonSize {
    fn text(text: &str) -> Self {
        Self {
            bytes: text.len(),
            ..Self::LEAF
        }
    }

    fn content(content: &MessageContent) -> Self {
        match content {
            MessageContent::Text(text) => Self::text(text),
            MessageContent::Parts(parts) => Self::holding(parts.iter().map(|part| {
                let size = match part {
                    ContentPart::Text(text) => {
                        Self::holding([("type", Self::text("text")), ("text", Self::text(text))])
                    }
                    ContentPart::ImageUrl(url) => Self::holding([
                        ("type", Self::text("image_url")),
                        ("image_url", Self::holding([("url", Self::text(url))])),
                    ]),
                };
                ("", size)
            })),
        }
    }

    /// A value that is no string, array, or object.
    const LEAF: Self = Self {
        depth: 0,
        values: 1,
        bytes: 0,
    };

    /// An array or an object of the `entries`, each under its key, which
    /// is empty for an item of an array.
    fn holding<'key>(entries: impl IntoIterator<Item = (&'key str, Self)>) -> Self {
        let empty = Self {
            depth: 1,
            ..Self::LEAF
        };
        entries.into_iter().fold(empty, |whole, (key, part)| Self {
            depth: whole.depth.max(part.depth + 1),
            values: whole.values + part.values,
            bytes: whole.bytes + key.len() + part.bytes,
        })
    }
}

const CHAT_PART_TYPES: [&str; 2] = ["text", "image_url"];

/// Consume the author's content, retaining Lua locations in validation errors.
pub(crate) fn parse_record(
    index: usize,
    role: MessageRole,
    content: serde_json::Value,
    values: usize,
    bytes: usize,
) -> Result<Record, String> {
    let content_refusal = || {
        format!("messages[{index}] content must be a string or a non-empty array of content parts")
    };
    let content = match content {
        serde_json::Value::String(text) => MessageContent::Text(text),
        serde_json::Value::Array(parts) => {
            let parsed_parts = parts
                .into_iter()
                .enumerate()
                .map(|(position, part)| {
                    let part_index = position + 1;
                    let malformed = || {
                        format!(
                            "messages[{index}] content part {part_index} must be a table \
                             with a string type field"
                        )
                    };
                    let serde_json::Value::Object(mut part) = part else {
                        return Err(malformed());
                    };
                    let Some(serde_json::Value::String(kind)) = part.remove("type") else {
                        return Err(malformed());
                    };
                    match kind.as_str() {
                        "text" => match part.remove("text") {
                            Some(serde_json::Value::String(text)) => Ok(ContentPart::Text(text)),
                            _ => Err(format!(
                                "messages[{index}] content part {part_index} is a text part \
                                 and must set a string text field"
                            )),
                        },
                        "image_url" => {
                            let image_refusal = || {
                                format!(
                                    "messages[{index}] content part {part_index} is an image_url \
                                     part and must set an image_url table with a string url field"
                                )
                            };
                            let Some(serde_json::Value::Object(mut image)) =
                                part.remove("image_url")
                            else {
                                return Err(image_refusal());
                            };
                            match image.remove("url") {
                                Some(serde_json::Value::String(url)) => {
                                    Ok(ContentPart::ImageUrl(url))
                                }
                                _ => Err(image_refusal()),
                            }
                        }
                        unknown => Err(format!(
                            "messages[{index}] content part {part_index} has unknown type \
                             {unknown:?}; known types: {}",
                            CHAT_PART_TYPES.join(", ")
                        )),
                    }
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if parsed_parts.is_empty() {
                return Err(content_refusal());
            }
            MessageContent::Parts(parsed_parts)
        }
        _ => return Err(content_refusal()),
    };
    let size = JsonSize::holding([
        ("role", JsonSize::text(role.as_str())),
        ("content", JsonSize::content(&content)),
    ]);
    if size.depth > DEPTH_LIMIT {
        return Err(format!(
            "messages[{index}] is nested {} levels deep as JSON; the limit is {DEPTH_LIMIT} \
             levels",
            size.depth
        ));
    }
    if size.values > values {
        return Err(format!(
            "messages[{index}] holds {} values as JSON; the limit is {values} values",
            size.values
        ));
    }
    if size.bytes > bytes {
        return Err(format!(
            "messages[{index}] holds {} bytes of text as JSON; the limit is {bytes} bytes",
            size.bytes
        ));
    }

    let fragment = match role {
        MessageRole::System => Authored::System(content),
        MessageRole::User => Authored::User(content),
        MessageRole::Assistant => Authored::Assistant(content),
        MessageRole::Tool => unreachable!("the Engine supplies tool results"),
    };
    Record::authored(fragment).map_err(|error| format!("messages[{index}] {}", error.message))
}

/// Test fixtures can also describe exact calls and replies. Authors only
/// reach `parse_record` with one of the three append roles.
#[cfg(test)]
pub(super) fn fixture_record(index: usize, mut entry: serde_json::Value) -> Record {
    use runvil_context::SharedItem;
    use runvil_types::MessageBlock;
    let role = entry["role"]
        .as_str()
        .unwrap()
        .parse::<MessageRole>()
        .unwrap();
    let content = entry["content"].take();
    if role == MessageRole::Tool {
        return Record::exact(SharedItem::tool(
            entry["tool_call_id"].as_str().unwrap(),
            content.as_str().unwrap(),
        ))
        .unwrap();
    }
    if let Some(calls) = entry["tool_calls"].as_array_mut() {
        let mut blocks = Vec::new();
        if let Some(text) = content.as_str().filter(|text| !text.is_empty()) {
            blocks.push(MessageBlock::text(text));
        }
        for call in calls {
            let args = call["arguments"].take();
            let args = if args.is_null() {
                serde_json::json!({})
            } else {
                args
            };
            let call = ToolCall::from_parts(
                call["id"].as_str().unwrap(),
                call["name"].as_str().unwrap(),
                args,
            )
            .unwrap();
            blocks.push(MessageBlock::tool_call(call));
        }
        return Record::exact(SharedItem::new(role, blocks)).unwrap();
    }
    parse_record(index, role, content, usize::MAX, usize::MAX).unwrap()
}
