//! Lua content conversion, VM walk limits and the scheduler's call envelope.

use crate::walk_budget::DEPTH_LIMIT;
use runvil_context::{Authored, ContentPart, MessageContent, Record};
use runvil_types::{MessageRole, ToolCall};

/// One client call as exposed to the loop and Lua.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolCallRecord {
    /// The call identifier tool results correlate against.
    pub id: String,
    /// The wire name of the tool the model asked for.
    pub name: String,
    /// Authored arguments are objects, defaulting to `{}`. In transit the
    /// loop preserves the supplied JSON value for dispatch.
    pub arguments: serde_json::Value,
}

impl ToolCallRecord {
    /// Keeps the supplied arguments verbatim.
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
