//! Immutable conversation records. Local correlation and summary identity
//! are separate from the provider items used for inference.

use std::sync::Arc;

use runvil_types::{
    BlockContent, Error, ImageSource, MessageBlock, MessageRole, ToolCall, ToolExecutor, ToolReply,
};
use serde::Serialize;

use crate::SharedItem;

/// One part of an authored multimodal fragment.
#[derive(Debug, PartialEq, Eq)]
pub enum ContentPart {
    /// Visible text.
    Text(String),
    /// An image URL, including a data URL.
    ImageUrl(String),
}

/// Text or a nonempty sequence of parts, checked by [`Record::authored`].
#[derive(Debug, PartialEq, Eq)]
pub enum MessageContent {
    /// A plain text fragment.
    Text(String),
    /// Individual text and image blocks.
    Parts(Vec<ContentPart>),
}

/// Adjacent fragments of the same role compose into one inference item.
#[derive(Debug, PartialEq, Eq)]
pub enum Authored {
    /// Leading instructions.
    System(MessageContent),
    /// User input.
    User(MessageContent),
    /// A fragment of an assistant answer.
    Assistant(MessageContent),
}

/// A borrowed view of the authoritative inference payload.
#[derive(Debug, Clone, Copy)]
pub enum InferenceRef<'a> {
    /// An authored fragment, eligible for composition.
    Authored(FragmentView<'a>),
    /// An independent input item.
    Exact(&'a SharedItem),
    /// Original provider output in provider order.
    Output(OutputView<'a>),
}

/// An authored fragment before composition with adjacent fragments.
#[derive(Debug, Clone, Copy)]
pub struct FragmentView<'a> {
    item: &'a SharedItem,
    parts: bool,
}

impl<'a> FragmentView<'a> {
    /// The original item, including individual part boundaries.
    #[must_use]
    pub fn item(self) -> &'a SharedItem {
        self.item
    }

    /// Whether the author supplied a parts array, including a single text part.
    #[must_use]
    pub fn is_multipart(self) -> bool {
        self.parts
    }
}

/// Original output of one model turn.
#[derive(Debug, Clone, Copy)]
pub struct OutputView<'a>(&'a [SharedItem]);

impl<'a> OutputView<'a> {
    /// Borrows each original output item in order.
    pub fn messages(self) -> std::slice::Iter<'a, SharedItem> {
        self.0.iter()
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
enum Payload {
    Authored { item: SharedItem, parts: bool },
    Exact(SharedItem),
    Output(Vec<SharedItem>),
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Entry {
    payload: Payload,
    // Empty for exact input and for an output whose ids need no aliases.
    aliases: Vec<String>,
    reply_alias: Option<String>,
    summary: bool,
}

/// A shared immutable conversation entry. Serialization includes local state
/// for record digests. Use the projection for inference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record(Arc<Entry>);

impl Serialize for Record {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl Record {
    fn new(payload: Payload) -> Self {
        Self(Arc::new(Entry {
            payload,
            aliases: Vec::new(),
            reply_alias: None,
            summary: false,
        }))
    }

    /// A standalone user item. Adjacent standalone items remain separate.
    #[must_use]
    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Payload::Exact(SharedItem::user(text)))
    }

    /// Preserves exactly one inference item.
    ///
    /// # Errors
    /// Rejects malformed blocks and replay data. Pairing is checked on projection.
    pub fn exact(item: SharedItem) -> Result<Self, Error> {
        item.validate()?;
        Ok(Self::new(Payload::Exact(item)))
    }

    /// Validates a fragment and moves its owned strings into inference blocks.
    ///
    /// # Errors
    /// Rejects empty part arrays. A single system fragment preserves its
    /// parts for request validation; composing systems requires plain text.
    pub fn authored(fragment: Authored) -> Result<Self, Error> {
        let (role, content) = match fragment {
            Authored::System(content) => (MessageRole::System, content),
            Authored::User(content) => (MessageRole::User, content),
            Authored::Assistant(content) => (MessageRole::Assistant, content),
        };
        let parts = matches!(content, MessageContent::Parts(_));
        let item = match content {
            MessageContent::Text(text) => SharedItem::text(role, text),
            MessageContent::Parts(parts) => SharedItem::new(
                role,
                parts
                    .into_iter()
                    .map(|part| match part {
                        ContentPart::Text(text) => MessageBlock::text(text),
                        ContentPart::ImageUrl(url) => {
                            MessageBlock::new(BlockContent::Image(ImageSource { url }))
                        }
                    })
                    .collect(),
            ),
        };
        if item.blocks.is_empty() {
            return Err(Error::invalid_request(
                "a content parts array must be nonempty",
            ));
        }
        Ok(Self::new(Payload::Authored { item, parts }))
    }

    pub(crate) fn summary(text: String) -> Self {
        Self(Arc::new(Entry {
            payload: Payload::Authored {
                item: SharedItem::user(text),
                parts: false,
            },
            aliases: Vec::new(),
            reply_alias: None,
            summary: true,
        }))
    }

    pub(crate) fn output(items: Vec<SharedItem>, aliases: Vec<String>) -> Self {
        Self(Arc::new(Entry {
            payload: Payload::Output(items),
            aliases,
            reply_alias: None,
            summary: false,
        }))
    }

    pub(crate) fn reply(item: SharedItem, alias: Option<String>) -> Self {
        Self(Arc::new(Entry {
            payload: Payload::Exact(item),
            aliases: Vec::new(),
            reply_alias: alias,
            summary: false,
        }))
    }

    /// The kind and contents of this record, before projection.
    #[must_use]
    pub fn inference(&self) -> InferenceRef<'_> {
        match &self.0.payload {
            Payload::Authored { item, parts } => InferenceRef::Authored(FragmentView {
                item,
                parts: *parts,
            }),
            Payload::Exact(item) => InferenceRef::Exact(item),
            Payload::Output(items) => InferenceRef::Output(OutputView(items)),
        }
    }

    /// Whether a summary pass generated this record.
    #[must_use]
    pub fn is_summary(&self) -> bool {
        self.0.summary
    }

    /// The speaker of the record.
    #[must_use]
    pub fn role(&self) -> MessageRole {
        self.items()[0].role
    }

    /// Original items, before composing authored fragments.
    #[must_use]
    pub fn items(&self) -> &[SharedItem] {
        match &self.0.payload {
            Payload::Authored { item, .. } | Payload::Exact(item) => std::slice::from_ref(item),
            Payload::Output(items) => items,
        }
    }

    /// Visible text and refusal fragments, in provider order, excluding reasoning.
    pub fn visible_fragments(&self) -> impl Iterator<Item = &str> {
        self.items().iter().flat_map(SharedItem::visible_fragments)
    }

    /// Client calls paired with their unique conversation-local ids.
    pub fn local_calls(&self) -> impl Iterator<Item = (&str, &ToolCall)> {
        self.items()
            .iter()
            .flat_map(SharedItem::tool_calls)
            .filter(|call| call.executor == ToolExecutor::Client)
            .enumerate()
            .map(|(index, call)| {
                (
                    self.0.aliases.get(index).map_or(call.id(), String::as_str),
                    call,
                )
            })
    }

    /// The local id for a single tool result.
    #[must_use]
    pub fn local_reply_id(&self) -> Option<&str> {
        self.0
            .reply_alias
            .as_deref()
            .or_else(|| self.result().map(|result| result.call_id.as_str()))
    }

    pub(crate) fn result(&self) -> Option<&ToolReply> {
        let [block] = self.items()[0].blocks.as_slice() else {
            return None;
        };
        match &block.kind {
            BlockContent::ToolReply(reply) => Some(reply),
            _ => None,
        }
    }

    pub(crate) fn replace_items(&self, mut items: Vec<SharedItem>) -> Self {
        match &self.0.payload {
            Payload::Output(_) => Self::output(items, self.0.aliases.clone()),
            Payload::Exact(_) => Self::reply(items.remove(0), self.0.reply_alias.clone()),
            Payload::Authored { .. } => {
                unreachable!("authored fragments cannot contain tool exchanges")
            }
        }
    }
}
