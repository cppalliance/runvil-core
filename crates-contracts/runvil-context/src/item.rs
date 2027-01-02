//! Immutable conversation items shared by requests, replies and replay.

use std::ops::Deref;
use std::sync::Arc;

use runvil_types::{
    BlockContent, Error, MessageBlock, MessageRole, ProviderReplayData, ToolCall, ToolReply,
    ToolReplyPart, make_invalid_parts_error,
};
use serde::{Deserialize, Deserializer, Serialize, de};

/// One item in a conversation. Cloning shares all blocks and replay data.
///
/// Start with [`SharedItem::user`] for a text prompt. A model can return several
/// assistant items in one turn. Keep them in order with all their blocks and
/// provider data when building the next request.
/// [`InferenceResponse::exchange`](crate::InferenceResponse::exchange) adds the
/// corresponding tool replies after them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SharedItem(Arc<ItemData>);

/// Read-only fields of a [`SharedItem`]. Attaching replay to an existing
/// item shares its original body even when another snapshot still uses it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ItemData {
    #[serde(flatten)]
    body: Arc<ItemBody>,
    /// Replay data for the whole item, such as an item identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<ProviderReplayData>,
}

/// The speaker and ordered content of a [`SharedItem`].
#[derive(Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ItemBody {
    /// Who speaks.
    pub role: MessageRole,
    /// Content in original order.
    pub blocks: Vec<Arc<MessageBlock>>,
}

impl Deref for SharedItem {
    type Target = ItemData;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Deref for ItemData {
    type Target = ItemBody;

    fn deref(&self) -> &Self::Target {
        &self.body
    }
}

impl<'de> Deserialize<'de> for SharedItem {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Item {
            role: MessageRole,
            blocks: Vec<MessageBlock>,
            replay: Option<ProviderReplayData>,
        }
        let item = Item::deserialize(de)?;
        let message = Self::new(item.role, item.blocks).with_replay(item.replay);
        message.validate().map_err(de::Error::custom)?;
        Ok(message)
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for SharedItem {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("SharedItem")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        #[derive(schemars::JsonSchema)]
        #[serde(deny_unknown_fields)]
        #[expect(
            dead_code,
            reason = "fields exist solely to generate the matching JSON Schema"
        )]
        struct SharedItemWire {
            /// Who speaks.
            role: MessageRole,
            /// Content in original order.
            blocks: Vec<MessageBlock>,
            /// Replay data for the whole item, such as an item identity.
            #[serde(skip_serializing_if = "Option::is_none")]
            replay: Option<ProviderReplayData>,
        }

        SharedItemWire::json_schema(generator)
    }
}

impl SharedItem {
    /// Groups ordered blocks under a role. A request or response checks
    /// the role and block combination before accepting the item.
    #[must_use]
    pub fn new(role: MessageRole, blocks: Vec<MessageBlock>) -> Self {
        Self::from_blocks(role, blocks.into_iter().map(Arc::new).collect())
    }

    pub(crate) fn from_blocks(role: MessageRole, blocks: Vec<Arc<MessageBlock>>) -> Self {
        Self(Arc::new(ItemData {
            body: Arc::new(ItemBody { role, blocks }),
            replay: None,
        }))
    }

    /// Attaches whole-item replay data, or clears it with `None`.
    #[must_use]
    pub fn with_replay(mut self, replay: impl Into<Option<ProviderReplayData>>) -> Self {
        let replay = replay.into();
        if let Some(item) = Arc::get_mut(&mut self.0) {
            item.replay = replay;
        } else {
            self.0 = Arc::new(ItemData {
                body: Arc::clone(&self.body),
                replay,
            });
        }
        self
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
        self.visible_fragments().collect()
    }

    pub(crate) fn visible_fragments(&self) -> impl Iterator<Item = &str> {
        self.blocks.iter().filter_map(|block| match &block.kind {
            BlockContent::Text { text, .. } | BlockContent::Refusal { text } => Some(text.as_str()),
            _ => None,
        })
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

#[cfg(test)]
#[path = "item-tests.rs"]
mod tests;
