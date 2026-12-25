//! Ordered conversation items shared by requests, replies, and replay.

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;

use crate::{Error, Role, ToolCall, make_invalid_parts_error};

/// A provider-defined payload attached to its original message or block.
/// A translator must recognize the format and enforce its size limit before
/// accepting or resending it. Treat payloads as private replay data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderData {
    /// The dialect that owns this payload.
    #[serde(deserialize_with = "nonblank")]
    pub provider: String,
    /// Versioned format within that dialect.
    #[serde(deserialize_with = "nonblank")]
    pub format: String,
    /// Data interpreted only by that dialect.
    pub payload: Value,
}

pub(crate) fn nonblank<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let value = String::deserialize(de)?;
    if value.trim().is_empty() {
        return Err(de::Error::custom("expected a non-blank string"));
    }
    Ok(value)
}

impl ProviderData {
    fn validate(&self) -> Result<(), Error> {
        if self.provider.trim().is_empty() || self.format.trim().is_empty() {
            return Err(make_invalid_parts_error(
                "replay requires a provider and format",
            ));
        }
        Ok(())
    }
}

/// A source cited by the text of a block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Citation {
    /// Source address.
    pub url: String,
    /// Source title, when supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// An image supplied as a URL, including a data URL for inline bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    /// Image address or inline data URL.
    pub url: String,
}

/// A document supplied as a URL, including a data URL for inline bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    /// Document address or inline data URL.
    pub url: String,
}

/// Which side runs a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Executor {
    /// The caller authorizes the work and returns a result.
    Client,
    /// The provider handles the work. The caller must not dispatch it.
    Provider,
}

/// One ordered part of a tool result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResultPart {
    /// Text, including an empty string for a tool returning nothing.
    Text {
        /// Literal result text.
        text: String,
    },
    /// An image returned by the tool.
    Image(Image),
}

/// A client tool's answer, identified by the provider's original call id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolResult {
    /// The id of the call being answered.
    #[serde(deserialize_with = "nonblank")]
    pub call_id: String,
    /// Result parts, in display order.
    #[serde(deserialize_with = "result_parts")]
    pub content: Vec<ResultPart>,
    /// Whether the tool reported a failure.
    pub is_error: bool,
}

fn result_parts<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<ResultPart>, D::Error> {
    let parts = Vec::deserialize(de)?;
    if parts.is_empty() {
        return Err(de::Error::custom("tool result requires at least one part"));
    }
    Ok(parts)
}

impl ToolResult {
    /// Answers a call with a successful text result.
    #[must_use]
    pub fn text(call: &ToolCall, text: impl Into<String>) -> Self {
        Self::for_id(call.id.clone(), text.into())
    }

    /// Answers a call with an error from its handler.
    #[must_use]
    pub fn error(call: &ToolCall, text: impl Into<String>) -> Self {
        Self {
            is_error: true,
            ..Self::text(call, text)
        }
    }

    fn for_id(call_id: String, text: String) -> Self {
        Self {
            call_id,
            content: vec![ResultPart::Text { text }],
            is_error: false,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.call_id.trim().is_empty() || self.content.is_empty() {
            return Err(make_invalid_parts_error(
                "tool result requires a call id and at least one part",
            ));
        }
        Ok(())
    }
}

/// The content of a block. Text and calls may occur in any order in a reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BlockKind {
    /// Visible text and its sources.
    Text {
        /// Literal text.
        text: String,
        /// Sources cited in this block.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        citations: Vec<Citation>,
    },
    /// An image in the conversation.
    Image(Image),
    /// A document in the conversation.
    Document(Document),
    /// Reasoning, which may be signed even when its text is empty.
    Reasoning {
        /// Exposed reasoning, distinguishing a missing value from `""`.
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// A request for a client or provider tool.
    ToolCall(ToolCall),
    /// The caller's answer to a client call.
    ToolResult(ToolResult),
    /// A visible refusal from the model.
    Refusal {
        /// Explanation given to the caller.
        text: String,
    },
    /// An entire provider block, preserved at this position.
    Opaque(ProviderData),
}

/// One ordered unit of content and its own replay data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    /// Typed content.
    #[serde(flatten)]
    pub kind: BlockKind,
    /// Information required to replay just this block.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<ProviderData>,
}

impl Block {
    /// Wraps content without additional replay data.
    #[must_use]
    pub fn new(kind: BlockKind) -> Self {
        Self { kind, replay: None }
    }

    /// Builds plain visible text.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::new(BlockKind::Text {
            text: text.into(),
            citations: Vec::new(),
        })
    }

    /// Builds a tool call block.
    #[must_use]
    pub fn tool_call(call: ToolCall) -> Self {
        Self::new(BlockKind::ToolCall(call))
    }

    /// Attaches replay data to this block alone.
    #[must_use]
    pub fn with_replay(mut self, replay: ProviderData) -> Self {
        self.replay = Some(replay);
        self
    }
}

/// One ordered conversation item. Build freely, then pass the sequence to
/// [`crate::InferenceRequest::new`] or [`crate::InferenceResponse::new`] to
/// validate the relationships between items.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Message {
    /// Who speaks.
    pub role: Role,
    /// Content in original order.
    pub blocks: Vec<Block>,
    /// Replay data for the whole item, such as an item identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<ProviderData>,
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Item {
            role: Role,
            blocks: Vec<Block>,
            replay: Option<ProviderData>,
        }
        let Item {
            role,
            blocks,
            replay,
        } = Item::deserialize(de)?;
        let message = Self {
            role,
            blocks,
            replay,
        };
        message.validate().map_err(de::Error::custom)?;
        Ok(message)
    }
}

impl Message {
    /// Groups ordered blocks under a role.
    #[must_use]
    pub fn new(role: Role, blocks: Vec<Block>) -> Self {
        Self {
            role,
            blocks,
            replay: None,
        }
    }

    /// Constructs a single text block. Use [`Self::tool`] for tool results.
    #[must_use]
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self::new(role, vec![Block::text(content)])
    }

    /// Constructs system instructions.
    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self::text(Role::System, content)
    }

    /// Constructs a user prompt.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self::text(Role::User, content)
    }

    /// Constructs a plain model reply.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::text(Role::Assistant, content)
    }

    /// Constructs a successful text result for the given call id.
    #[must_use]
    pub fn tool(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::tool_result(ToolResult::for_id(call_id.into(), content.into()))
    }

    /// Constructs a tool message from an entire result.
    #[must_use]
    pub fn tool_result(result: ToolResult) -> Self {
        Self::new(Role::Tool, vec![Block::new(BlockKind::ToolResult(result))])
    }

    /// Returns the speaker.
    #[must_use]
    pub fn role(&self) -> Role {
        self.role
    }

    /// Borrows a single plain text block or plain tool result. Returns `""`
    /// for multipart content. Use [`Self::visible_text`] for mixed output.
    #[must_use]
    pub fn content(&self) -> &str {
        let [block] = self.blocks.as_slice() else {
            return "";
        };
        match &block.kind {
            BlockKind::Text { text, .. } | BlockKind::Refusal { text } => text,
            BlockKind::ToolResult(result) => match result.content.as_slice() {
                [ResultPart::Text { text }] => text,
                _ => "",
            },
            _ => "",
        }
    }

    /// Joins visible text and refusals, without injecting separators.
    #[must_use]
    pub fn visible_text(&self) -> String {
        self.blocks
            .iter()
            .filter_map(|block| match &block.kind {
                BlockKind::Text { text, .. } | BlockKind::Refusal { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Iterates over all calls in order, including provider work.
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.blocks.iter().filter_map(|block| match &block.kind {
            BlockKind::ToolCall(call) => Some(call),
            _ => None,
        })
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.blocks.is_empty() {
            return Err(make_invalid_parts_error(
                "message requires at least one block",
            ));
        }
        if let Some(data) = &self.replay {
            data.validate()?;
        }
        for block in &self.blocks {
            if let Some(data) = &block.replay {
                data.validate()?;
            }
            match (self.role, &block.kind) {
                (Role::Tool, BlockKind::ToolResult(result)) => result.validate()?,
                (Role::Assistant, BlockKind::ToolCall(call)) => call.validate()?,
                (Role::Assistant, BlockKind::Opaque(data)) => data.validate()?,
                (Role::Assistant, BlockKind::Reasoning { .. } | BlockKind::Refusal { .. })
                | (Role::User | Role::Assistant, BlockKind::Image(_) | BlockKind::Document(_))
                | (Role::System | Role::User | Role::Assistant, BlockKind::Text { .. }) => {}
                _ => {
                    return Err(make_invalid_parts_error(format!(
                        "invalid block for {} role",
                        self.role
                    )));
                }
            }
        }
        Ok(())
    }
}
