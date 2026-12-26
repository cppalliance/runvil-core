//! Ordered conversation items shared by requests, replies, and replay.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;

use crate::{
    DocumentSource, Error, ErrorCode, ErrorFact, ImageSource, ToolCall, ToolReply, ToolReplyPart,
    make_invalid_parts_error,
};

#[cfg(test)]
#[path = "message-tests.rs"]
mod tests;

/// Who supplied a message and which kinds of content it can contain.
///
/// Use `system` for instructions and `user` for input. The model speaks as
/// `assistant`, including when it requests a tool. Send the answer to that call
/// as `tool`. These lowercase names are also the exact names in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    /// Instructions that frame the conversation.
    System,
    /// A turn from the user.
    User,
    /// A turn from the model.
    Assistant,
    /// The result of a tool call the model requested.
    Tool,
}

impl MessageRole {
    /// Lists every role, in declaration order.
    pub const ALL: &'static [MessageRole] = &[
        MessageRole::System,
        MessageRole::User,
        MessageRole::Assistant,
        MessageRole::Tool,
    ];

    /// Returns the role's wire name: `system`, `user`, `assistant`, or
    /// `tool`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            MessageRole::System => "system",
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
            MessageRole::Tool => "tool",
        }
    }
}

impl fmt::Display for MessageRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MessageRole {
    type Err = Error;

    /// Parses a role from its exact wire name, never case-folded. Other text
    /// is an [`InvalidValue`](ErrorCode::InvalidValue) error that names it
    /// and lists every role.
    fn from_str(name: &str) -> Result<MessageRole, Error> {
        if let Some(role) = MessageRole::ALL
            .iter()
            .copied()
            .find(|role| role.as_str() == name)
        {
            return Ok(role);
        }
        let text =
            format!("invalid role `{name}`: required one of `system`, `user`, `assistant`, `tool`");
        let mut error = Error::from_text(ErrorCode::InvalidValue, text);
        error.facts.insert(ErrorFact::Name, Value::from(name));
        Err(error)
    }
}

/// Private data a model provider needs when it sees a message or block again.
///
/// For example, a provider may sign a tool call. Keep the payload unchanged on
/// its original message or block, even when the visible text is empty.
/// The provider adapter checks the provider name, format, and size before
/// it accepts or resends the data. Runvil's built-in adapters limit each
/// JSON payload to 1 MiB.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderReplayData {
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

impl ProviderReplayData {
    fn validate(&self) -> Result<(), Error> {
        if self.provider.trim().is_empty() || self.format.trim().is_empty() {
            return Err(make_invalid_parts_error(
                "replay requires a provider and format",
            ));
        }
        Ok(())
    }
}

/// A source the model cites in one block of text.
///
/// Use the URL and optional title to show readers where the information came
/// from. Keep the citation with the text block it supports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextCitation {
    /// Source address.
    pub url: String,
    /// Source title, when supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// What a single [`MessageBlock`] contains.
///
/// Match on this value to distinguish visible text, reasoning, media, tool
/// calls, tool replies, refusals, and content only the provider understands.
/// Blocks can be mixed: a tool call can come before or after text in the same
/// assistant message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BlockContent {
    /// Visible text and its sources.
    Text {
        /// Literal text.
        text: String,
        /// Sources cited in this block.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        citations: Vec<TextCitation>,
    },
    /// An image in the conversation.
    Image(ImageSource),
    /// A document in the conversation.
    Document(DocumentSource),
    /// Reasoning, which may be signed even when its text is empty.
    Reasoning {
        /// Exposed reasoning, distinguishing a missing value from `""`.
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// A request for a client or provider tool.
    ToolCall(ToolCall),
    /// The caller's answer to a client call.
    ToolReply(ToolReply),
    /// A visible refusal from the model.
    Refusal {
        /// Explanation given to the caller.
        text: String,
    },
    /// An entire provider block, preserved at this position.
    Opaque(ProviderReplayData),
}

/// One piece of a [`Message`], with its content and any provider data for that
/// piece.
///
/// Build a message from blocks in order. For example, an assistant can explain
/// what it will do in one block and request a tool in the next. Keep a
/// signature with the exact block it came from when sending the conversation
/// back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageBlock {
    /// Typed content.
    #[serde(flatten)]
    pub kind: BlockContent,
    /// Information required to replay just this block.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<ProviderReplayData>,
}

impl MessageBlock {
    /// Wraps content without additional replay data.
    #[must_use]
    pub fn new(kind: BlockContent) -> Self {
        Self { kind, replay: None }
    }

    /// Builds plain visible text.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::new(BlockContent::Text {
            text: text.into(),
            citations: Vec::new(),
        })
    }

    /// Builds a tool call block.
    #[must_use]
    pub fn tool_call(call: ToolCall) -> Self {
        Self::new(BlockContent::ToolCall(call))
    }

    /// Attaches replay data to this block alone.
    #[must_use]
    pub fn with_replay(mut self, replay: ProviderReplayData) -> Self {
        self.replay = Some(replay);
        self
    }
}

/// One item in a conversation: a role and one or more blocks in order.
///
/// Start with [`Message::user`] for a text prompt. A model can return several
/// assistant messages in one turn. Keep them in order with all their blocks and
/// provider data when building the next request.
/// [`InferenceResponse::exchange`](crate::InferenceResponse::exchange) adds the
/// corresponding tool replies after them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Message {
    /// Who speaks.
    pub role: MessageRole,
    /// Content in original order.
    pub blocks: Vec<MessageBlock>,
    /// Replay data for the whole item, such as an item identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<ProviderReplayData>,
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Item {
            role: MessageRole,
            blocks: Vec<MessageBlock>,
            replay: Option<ProviderReplayData>,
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
    pub fn new(role: MessageRole, blocks: Vec<MessageBlock>) -> Self {
        Self {
            role,
            blocks,
            replay: None,
        }
    }

    /// Constructs a single text block. Use [`Self::tool`] for tool results.
    #[must_use]
    pub fn text(role: MessageRole, content: impl Into<String>) -> Self {
        Self::new(role, vec![MessageBlock::text(content)])
    }

    /// Constructs system instructions.
    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self::text(MessageRole::System, content)
    }

    /// Constructs a user prompt.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self::text(MessageRole::User, content)
    }

    /// Constructs a plain model reply.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::text(MessageRole::Assistant, content)
    }

    /// Constructs a successful text result for the given call id.
    #[must_use]
    pub fn tool(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::tool_reply(ToolReply::for_id(call_id.into(), content.into()))
    }

    /// Constructs a tool message from an entire result.
    #[must_use]
    pub fn tool_reply(result: ToolReply) -> Self {
        Self::new(
            MessageRole::Tool,
            vec![MessageBlock::new(BlockContent::ToolReply(result))],
        )
    }

    /// Returns the speaker.
    #[must_use]
    pub fn role(&self) -> MessageRole {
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
            BlockContent::Text { text, .. } | BlockContent::Refusal { text } => text,
            BlockContent::ToolReply(result) => match result.content.as_slice() {
                [ToolReplyPart::Text { text }] => text,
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
                BlockContent::Text { text, .. } | BlockContent::Refusal { text } => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect()
    }

    /// Iterates over all calls in order, including provider work.
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.blocks.iter().filter_map(|block| match &block.kind {
            BlockContent::ToolCall(call) => Some(call),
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
                (MessageRole::Tool, BlockContent::ToolReply(result)) => result.validate()?,
                (MessageRole::Assistant, BlockContent::ToolCall(call)) => call.validate()?,
                (MessageRole::Assistant, BlockContent::Opaque(data)) => data.validate()?,
                (
                    MessageRole::Assistant,
                    BlockContent::Reasoning { .. } | BlockContent::Refusal { .. },
                )
                | (
                    MessageRole::User | MessageRole::Assistant,
                    BlockContent::Image(_) | BlockContent::Document(_),
                )
                | (
                    MessageRole::System | MessageRole::User | MessageRole::Assistant,
                    BlockContent::Text { .. },
                ) => {}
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
