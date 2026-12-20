//! The message-record vocabulary a chat request is built from: one
//! validated record, its role, its content, the tool calls it holds, and
//! the metadata the projection never sends, plus the per-record
//! validation the list's builders run as they add a record.

use runvil_types::Role;

use super::NonEmpty;
use crate::compactors::ByteCounter;
use crate::walk_budget::DEPTH_LIMIT;

/// The most bytes a record's `meta` may take as compact JSON.
const MAX_RECORD_META_BYTES: usize = 8 * 1024;

/// One content part of a multimodal message: visible text or an image URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentPart {
    /// Visible text.
    Text(String),
    /// An image URL; the record parse does not restrict its scheme.
    ImageUrl(String),
}

/// A message record's content: plain visible text, or a content-parts
/// array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageContent {
    /// Plain visible text.
    Text(String),
    /// A multimodal content-parts array.
    Parts(NonEmpty<ContentPart>),
}

/// One normalized tool call an assistant message holds: the
/// provider-neutral `{id, name, arguments}` record every later component
/// consumes, plus any opaque reasoning signature preserved for multi-turn
/// replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallRecord {
    /// The call identifier tool results correlate against.
    pub id: String,
    /// The wire name of the tool the model asked for.
    pub name: String,
    /// The call arguments; always an object, normalized to `{}` when the
    /// record had none.
    pub arguments: serde_json::Value,
    /// Opaque reasoning signature carried across rounds for providers that
    /// validate replayed tool calls; omitted from Lua record views.
    pub thought_signature: Option<String>,
}

impl ToolCallRecord {
    /// Builds a normalized tool-call record with no provider signature.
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
            thought_signature: None,
        }
    }

    /// Attaches an opaque reasoning signature when `thought_signature` is
    /// `Some` and non-empty.
    #[must_use]
    pub fn with_thought_signature(mut self, thought_signature: Option<String>) -> ToolCallRecord {
        self.thought_signature = thought_signature.filter(|sig| !sig.is_empty());
        self
    }
}

/// How compaction treats a message record, from its `meta.compact` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompactHint {
    /// No `meta.compact` hint: eligible for summarization.
    #[default]
    Default,
    /// `meta.compact = "pin"`: kept verbatim across compaction.
    Pin,
    /// `meta.compact = "discard"`: dropped without summarization.
    Discard,
}

/// One validated message record: the plain-message contract every later
/// component (projection, `models.loop`, the message builders) consumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRecord {
    /// The message role.
    pub role: Role,
    /// The visible content.
    pub content: MessageContent,
    /// The normalized tool calls the record holds; the record parse refuses
    /// them on every role but assistant.
    pub tool_calls: Vec<ToolCallRecord>,
    /// The ID of the call a tool result answers; `None` for every other role.
    pub tool_call_id: Option<String>,
    /// Metadata the projection never sends; `None` when absent or JSON null.
    pub meta: Option<serde_json::Value>,
}

impl AsRef<MessageRecord> for MessageRecord {
    fn as_ref(&self) -> &Self {
        self
    }
}

impl MessageRecord {
    /// How compaction treats this record, read from `meta.compact`.
    #[must_use]
    pub fn compact_hint(&self) -> CompactHint {
        match self.meta.as_ref().and_then(|meta| meta.get("compact")) {
            Some(serde_json::Value::String(hint)) if hint == "pin" => CompactHint::Pin,
            Some(serde_json::Value::String(hint)) if hint == "discard" => CompactHint::Discard,
            _ => CompactHint::Default,
        }
    }

    /// The record's JSON form: `role`, `content`, and `tool_calls`,
    /// `tool_call_id`, and `meta` when present, in the shapes the record
    /// parse accepts, so the parse turns it back into an equal record.
    #[must_use]
    pub(crate) fn to_json(&self) -> serde_json::Value {
        self.form()
    }

    /// The size of the record's JSON form, read from the record without
    /// building the form.
    pub(crate) fn json_size(&self) -> JsonSize {
        self.form()
    }

    /// The `tool_calls` field's JSON form: an array of `{id, name,
    /// arguments}` objects, or `None` when the record holds no calls.
    pub(crate) fn tool_calls_json(&self) -> Option<serde_json::Value> {
        self.calls_form()
    }

    /// The record's JSON form, made as `F`.
    fn form<F: Form>(&self) -> F {
        let fields = [
            Some(("role", F::text(self.role.as_str()))),
            Some(("content", self.content.form())),
            self.calls_form().map(|calls| ("tool_calls", calls)),
            self.tool_call_id
                .as_deref()
                .map(|id| ("tool_call_id", F::text(id))),
            self.meta.as_ref().map(|meta| ("meta", F::json(meta))),
        ];
        F::object(fields.into_iter().flatten())
    }

    /// The `tool_calls` field's JSON form, made as `F`, or `None` when the
    /// record holds no calls.
    fn calls_form<F: Form>(&self) -> Option<F> {
        if self.tool_calls.is_empty() {
            return None;
        }
        Some(F::array(self.tool_calls.iter().map(|call| {
            F::object([
                ("id", F::text(&call.id)),
                ("name", F::text(&call.name)),
                ("arguments", F::json(&call.arguments)),
            ])
        })))
    }
}

impl MessageContent {
    /// The `content` field's JSON form: the text, or an array of `text`
    /// and `image_url` parts.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        self.form()
    }

    /// The `content` field's JSON form, made as `F`.
    fn form<F: Form>(&self) -> F {
        match self {
            MessageContent::Text(text) => F::text(text),
            MessageContent::Parts(parts) => F::array(parts.iter().map(|part| match part {
                ContentPart::Text(text) => {
                    F::object([("type", F::text("text")), ("text", F::text(text))])
                }
                ContentPart::ImageUrl(url) => F::object([
                    ("type", F::text("image_url")),
                    ("image_url", F::object([("url", F::text(url))])),
                ]),
            })),
        }
    }
}

/// How large a JSON value is. A walk that meets a view of a record counts
/// the record's JSON form by this, without building the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JsonSize {
    /// How many arrays and objects deep the value nests: 0 for a value
    /// that is neither, and 1 for an array or an object that holds none.
    pub(crate) depth: usize,
    /// How many values it holds, itself included.
    pub(crate) values: usize,
    /// The bytes of its strings, the keys of its objects included.
    pub(crate) bytes: usize,
}

impl JsonSize {
    /// The size of `json`.
    pub(crate) fn of(json: &serde_json::Value) -> Self {
        match json {
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
                Self::LEAF
            }
            serde_json::Value::String(text) => Self::text(text),
            serde_json::Value::Array(items) => Self::array(items.iter().map(Self::of)),
            serde_json::Value::Object(fields) => Self::holding(
                fields
                    .iter()
                    .map(|(name, value)| (name.as_str(), Self::of(value))),
            ),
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

/// What the JSON form of a record is made as: the JSON itself, or its
/// [`JsonSize`]. Both are made from the one description of the form, so
/// the size is that of the JSON.
trait Form: Sized {
    /// The string `text`.
    fn text(text: &str) -> Self;

    /// The JSON value `json`.
    fn json(json: &serde_json::Value) -> Self;

    /// An array of the `items`.
    fn array(items: impl Iterator<Item = Self>) -> Self;

    /// An object of the `fields`, each under its name.
    fn object(fields: impl IntoIterator<Item = (&'static str, Self)>) -> Self;
}

impl Form for serde_json::Value {
    fn text(text: &str) -> Self {
        Self::from(text)
    }

    fn json(json: &serde_json::Value) -> Self {
        json.clone()
    }

    fn array(items: impl Iterator<Item = Self>) -> Self {
        items.collect()
    }

    fn object(fields: impl IntoIterator<Item = (&'static str, Self)>) -> Self {
        let fields = fields
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value));
        Self::Object(fields.collect())
    }
}

impl Form for JsonSize {
    fn text(text: &str) -> Self {
        Self {
            bytes: text.len(),
            ..Self::LEAF
        }
    }

    fn json(json: &serde_json::Value) -> Self {
        Self::of(json)
    }

    fn array(items: impl Iterator<Item = Self>) -> Self {
        Self::holding(items.map(|item| ("", item)))
    }

    fn object(fields: impl IntoIterator<Item = (&'static str, Self)>) -> Self {
        Self::holding(fields)
    }
}

/// The message roles the chat protocol accepts, comma-separated.
const CHAT_ROLES: &str = "system, user, assistant, tool";

/// The content-part types the chat protocol accepts.
const CHAT_PART_TYPES: [&str; 2] = ["text", "image_url"];

/// Validates one record in its JSON form, as a list builder adds it.
/// `index` is the 1-based position the record takes, named in the
/// error.
pub(crate) fn parse_record(
    index: usize,
    entry: &serde_json::Value,
    values: usize,
    bytes: usize,
) -> std::result::Result<MessageRecord, String> {
    let serde_json::Value::Object(entry) = entry else {
        return Err(format!("messages[{index}] must be a message table"));
    };
    let role = match entry.get("role") {
        Some(serde_json::Value::String(role)) => match role.parse::<Role>() {
            Ok(role) => role,
            Err(_) => {
                return Err(format!(
                    "messages[{index}] role {role:?} is unknown; known roles: {CHAT_ROLES}"
                ));
            }
        },
        _ => {
            return Err(format!(
                "messages[{index}] role must be a string, one of: {CHAT_ROLES}"
            ));
        }
    };
    let content_refusal = || {
        format!("messages[{index}] content must be a string or a non-empty array of content parts")
    };
    let content = match entry.get("content") {
        Some(serde_json::Value::String(text)) => MessageContent::Text(text.clone()),
        Some(serde_json::Value::Array(parts)) => {
            let parsed_parts = parts
                .iter()
                .enumerate()
                .map(|(position, part)| {
                    let part_index = position + 1;
                    let malformed = || {
                        format!(
                            "messages[{index}] content part {part_index} must be a table \
                             with a string type field"
                        )
                    };
                    let serde_json::Value::Object(part) = part else {
                        return Err(malformed());
                    };
                    let kind = match part.get("type") {
                        Some(serde_json::Value::String(kind)) => kind.as_str(),
                        _ => return Err(malformed()),
                    };
                    match kind {
                        "text" => match part.get("text") {
                            Some(serde_json::Value::String(text)) => {
                                Ok(ContentPart::Text(text.clone()))
                            }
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
                            let Some(serde_json::Value::Object(image)) = part.get("image_url")
                            else {
                                return Err(image_refusal());
                            };
                            match image.get("url") {
                                Some(serde_json::Value::String(url)) => {
                                    Ok(ContentPart::ImageUrl(url.clone()))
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
            match NonEmpty::from_vec(parsed_parts) {
                Some(parts) => MessageContent::Parts(parts),
                None => return Err(content_refusal()),
            }
        }
        _ => return Err(content_refusal()),
    };
    let tool_call_id = match entry.get("tool_call_id") {
        None => None,
        Some(serde_json::Value::String(id)) => Some(id.clone()),
        Some(_) => {
            return Err(format!("messages[{index}] tool_call_id must be a string"));
        }
    };
    match (role, &tool_call_id) {
        (Role::Tool, Some(_)) | (Role::System | Role::User | Role::Assistant, None) => {}
        (Role::Tool, None) => {
            return Err(format!(
                "messages[{index}] is a tool message and must set a string tool_call_id"
            ));
        }
        (Role::System | Role::User | Role::Assistant, Some(_)) => {
            return Err(format!(
                "messages[{index}] sets a tool_call_id but is not a tool message"
            ));
        }
    }
    let tool_calls = match entry.get("tool_calls") {
        None => Vec::new(),
        Some(serde_json::Value::Array(calls)) => calls
            .iter()
            .enumerate()
            .map(|(position, call)| {
                let call_index = position + 1;
                let serde_json::Value::Object(call) = call else {
                    return Err(format!(
                        "messages[{index}] tool_calls[{call_index}] must be a table"
                    ));
                };
                let id = match call.get("id") {
                    Some(serde_json::Value::String(id)) => id.clone(),
                    _ => {
                        return Err(format!(
                            "messages[{index}] tool_calls[{call_index}] must set a string id"
                        ));
                    }
                };
                let name = match call.get("name") {
                    Some(serde_json::Value::String(name)) => name.clone(),
                    _ => {
                        return Err(format!(
                            "messages[{index}] tool_calls[{call_index}] must set a string name"
                        ));
                    }
                };
                let arguments = match call.get("arguments") {
                    None | Some(serde_json::Value::Null) => {
                        serde_json::Value::Object(serde_json::Map::new())
                    }
                    Some(arguments @ serde_json::Value::Object(_)) => arguments.clone(),
                    Some(_) => {
                        return Err(format!(
                            "messages[{index}] tool_calls[{call_index}] arguments must be a table"
                        ));
                    }
                };
                Ok(ToolCallRecord::new(id, name, arguments))
            })
            .collect::<std::result::Result<Vec<_>, _>>()?,
        Some(_) => {
            return Err(format!("messages[{index}] tool_calls must be an array"));
        }
    };
    if role != Role::Assistant && !tool_calls.is_empty() {
        return Err(format!(
            "messages[{index}] sets tool_calls but is not an assistant message"
        ));
    }
    let meta = match entry.get("meta") {
        None | Some(serde_json::Value::Null) => None,
        Some(meta) => {
            if let Some(compact) = meta.get("compact") {
                match compact {
                    serde_json::Value::Null => {}
                    serde_json::Value::String(hint) if hint == "pin" || hint == "discard" => {}
                    _ => {
                        return Err(format!(
                            "messages[{index}] meta.compact must be \"pin\" or \"discard\""
                        ));
                    }
                }
            }
            let mut counter = ByteCounter(0);
            let _ = serde_json::to_writer(&mut counter, meta);
            let size = usize::try_from(counter.0).unwrap_or(usize::MAX);
            if size > MAX_RECORD_META_BYTES {
                return Err(format!(
                    "messages[{index}] meta is {size} bytes as JSON; the limit is \
                     {MAX_RECORD_META_BYTES} bytes"
                ));
            }
            Some(meta.clone())
        }
    };
    let record = MessageRecord {
        role,
        content,
        tool_calls,
        tool_call_id,
        meta,
    };
    let size = record.json_size();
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
    Ok(record)
}
