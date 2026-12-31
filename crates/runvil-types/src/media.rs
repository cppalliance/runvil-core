//! Media shared by conversation blocks and tool replies.

use serde::{Deserialize, Serialize};

/// An image for a conversation or a tool reply, supplied as a URL.
///
/// Use an image URL the provider can read or a data URL to include the bytes
/// directly. In a user or assistant message, use `BlockContent::Image`.
/// Inside a tool reply, use `ToolReplyPart::Image` instead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ImageSource {
    /// Image address or inline data URL.
    pub url: String,
}

/// A document for a user or assistant message, supplied as a URL.
///
/// Use a document URL the provider can read or a data URL to include the bytes
/// directly. Wrap it in
/// [`BlockContent::Document`](crate::BlockContent::Document) to place it
/// alongside text or images. Tool replies accept only text and images.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct DocumentSource {
    /// Document address or inline data URL.
    pub url: String,
}
