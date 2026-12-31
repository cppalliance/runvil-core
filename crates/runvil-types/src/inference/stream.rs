//! Live, non-authoritative previews of a single model turn.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{MessageRole, TokenUsage};

/// A callback you give a broker to receive previews of one model reply.
///
/// The broker calls it inline, one event at a time in order, until the request
/// finishes or is dropped. Return promptly and avoid calling back into the
/// broker. Use previews for display. Wait for the finished response before
/// acting on a tool call.
pub type StreamEventSink = Arc<dyn Fn(StreamEvent) + Send + Sync>;

/// A piece of visible answer text or reasoning text from a streaming model.
///
/// Append it to the block identified by the `at` field of
/// [`StreamEvent::BlockDelta`]. Keep reasoning separate from the visible
/// answer. The broker sends tool arguments in separate events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum StreamDelta {
    /// A fragment of the visible answer.
    Text(String),
    /// A fragment of the model's reasoning.
    Reasoning(String),
}

/// The address of a block in the output of one model turn.
///
/// A stream can contain several messages, each with several blocks. Both
/// indexes start at zero. For example, `message: 1, block: 0` identifies the
/// first block of the second message. Use both indexes to put each incoming
/// fragment in the right place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct StreamBlockPosition {
    /// Output message index.
    pub message: u32,
    /// Block index within that message.
    pub block: u32,
}

/// The kind of content the broker expects when a block starts.
///
/// Read it from [`StreamEvent::BlockStart`] to prepare a place for text,
/// reasoning, a tool call, or other content. A tool call at this point is only
/// a preview. The completed response determines which calls are ready for
/// authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum StreamBlockKind {
    /// Visible text.
    Text,
    /// Image data.
    Image,
    /// Document data.
    Document,
    /// Reasoning text or its signature.
    Reasoning,
    /// A client or provider tool call.
    ToolCall,
    /// A tool response.
    ToolReply,
    /// A refusal.
    Refusal,
    /// Provider-specific content.
    Opaque,
}

/// One preview from a broker while a model reply is forming.
///
/// Use message and block positions to place incoming fragments. An argument
/// fragment can be incomplete JSON, and a usage update is a snapshot, not an
/// amount to add. Always use the finished response for the answer and for
/// decisions about running tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum StreamEvent {
    /// The provider started an output message.
    MessageStart {
        /// Zero-based output position.
        index: u32,
        /// Speaker.
        role: MessageRole,
    },
    /// A block began.
    BlockStart {
        /// Position in the reply.
        at: StreamBlockPosition,
        /// Expected block kind.
        kind: StreamBlockKind,
    },
    /// Displayable text arrived.
    BlockDelta {
        /// Position in the reply.
        at: StreamBlockPosition,
        /// Incremental text.
        piece: StreamDelta,
    },
    /// An incomplete JSON fragment for a tool block. Only the final
    /// response supplies validated arguments for dispatch.
    ArgumentDelta {
        /// Position in the reply.
        at: StreamBlockPosition,
        /// Part of the argument object, in stream order.
        fragment: String,
    },
    /// A block ended.
    BlockEnd {
        /// Position in the reply.
        at: StreamBlockPosition,
    },
    /// A message ended.
    MessageEnd {
        /// Zero-based output position.
        index: u32,
    },
    /// An interim usage snapshot, not an amount to add to final usage.
    Usage(TokenUsage),
}

impl StreamEvent {
    /// Extracts only displayable fragments for a text callback.
    #[must_use]
    pub fn into_delta(self) -> Option<StreamDelta> {
        match self {
            Self::BlockDelta { piece, .. } => Some(piece),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_round_trip_and_only_text_reaches_the_display() {
        let at = StreamBlockPosition {
            message: 2,
            block: 4,
        };
        let piece = StreamDelta::Reasoning("think".into());
        let events = [
            StreamEvent::MessageStart {
                index: 2,
                role: MessageRole::Assistant,
            },
            StreamEvent::BlockStart {
                at,
                kind: StreamBlockKind::Reasoning,
            },
            StreamEvent::BlockDelta {
                at,
                piece: piece.clone(),
            },
            StreamEvent::ArgumentDelta {
                at,
                fragment: "{}".into(),
            },
            StreamEvent::BlockEnd { at },
            StreamEvent::MessageEnd { index: 2 },
            StreamEvent::Usage(TokenUsage::new(4, 5, 9)),
        ];
        let wire = serde_json::to_string(&events).expect("stream encodes");
        let restored: Vec<StreamEvent> = serde_json::from_str(&wire).expect("stream decodes");
        assert_eq!(restored, events);
        assert_eq!(
            restored
                .into_iter()
                .filter_map(StreamEvent::into_delta)
                .collect::<Vec<_>>(),
            [piece]
        );
    }
}
