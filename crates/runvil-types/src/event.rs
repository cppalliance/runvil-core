//! Live, non-authoritative previews of a single model turn.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{Role, Usage};

/// Inline stream callback. A preview is never permission to execute a tool.
pub type EventSink = Arc<dyn Fn(InferenceEvent) + Send + Sync>;

/// A displayable fragment of a reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delta {
    /// A fragment of the visible answer.
    Text(String),
    /// A fragment of the model's reasoning.
    Reasoning(String),
}

/// Zero-based location in the ordered output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockIndex {
    /// Output message index.
    pub message: u32,
    /// Block index within that message.
    pub block: u32,
}

/// The kind of block that is starting, before its data is complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockType {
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
    ToolResult,
    /// A refusal.
    Refusal,
    /// Provider-specific content.
    Opaque,
}

/// An indexed preview. The final [`crate::InferenceResponse`] is authoritative
/// even if the caller ignores all events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum InferenceEvent {
    /// The provider started an output message.
    MessageStart {
        /// Zero-based output position.
        index: u32,
        /// Speaker.
        role: Role,
    },
    /// A block began.
    BlockStart {
        /// Position in the reply.
        at: BlockIndex,
        /// Expected block kind.
        kind: BlockType,
    },
    /// Displayable text arrived.
    BlockDelta {
        /// Position in the reply.
        at: BlockIndex,
        /// Incremental text.
        piece: Delta,
    },
    /// An incomplete JSON fragment for a tool block. Only the final
    /// response supplies validated arguments for dispatch.
    ArgumentDelta {
        /// Position in the reply.
        at: BlockIndex,
        /// Part of the argument object, in stream order.
        fragment: String,
    },
    /// A block ended.
    BlockEnd {
        /// Position in the reply.
        at: BlockIndex,
    },
    /// A message ended.
    MessageEnd {
        /// Zero-based output position.
        index: u32,
    },
    /// An interim usage snapshot, not an amount to add to final usage.
    Usage(Usage),
}

impl InferenceEvent {
    /// Extracts only displayable fragments for a text callback.
    #[must_use]
    pub fn into_delta(self) -> Option<Delta> {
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
        let at = BlockIndex {
            message: 2,
            block: 4,
        };
        let piece = Delta::Reasoning("think".into());
        let events = [
            InferenceEvent::MessageStart {
                index: 2,
                role: Role::Assistant,
            },
            InferenceEvent::BlockStart {
                at,
                kind: BlockType::Reasoning,
            },
            InferenceEvent::BlockDelta {
                at,
                piece: piece.clone(),
            },
            InferenceEvent::ArgumentDelta {
                at,
                fragment: "{}".into(),
            },
            InferenceEvent::BlockEnd { at },
            InferenceEvent::MessageEnd { index: 2 },
            InferenceEvent::Usage(Usage::new(4, 5, 9)),
        ];
        let wire = serde_json::to_string(&events).expect("stream encodes");
        let restored: Vec<InferenceEvent> = serde_json::from_str(&wire).expect("stream decodes");
        assert_eq!(restored, events);
        assert_eq!(
            restored
                .into_iter()
                .filter_map(InferenceEvent::into_delta)
                .collect::<Vec<_>>(),
            [piece]
        );
    }
}
