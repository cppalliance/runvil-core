//! Provider stop labels and optional diagnostic captures.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Why the provider ended a model turn.
///
/// A normal `Stop` can include tool calls, and `ToolCalls` requires at least
/// one. Only those endings establish that the whole batch is complete.
/// A token limit, content filter, or unknown ending can interrupt a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum InferenceStopReason {
    /// The model stopped normally, possibly after emitting calls.
    Stop,
    /// The model requested tools.
    ToolCalls,
    /// Output reached a token limit.
    Length,
    /// A content filter interrupted the reply.
    ContentFilter,
    /// A provider-specific ending without a neutral interpretation.
    Unknown(String),
}

impl InferenceStopReason {
    /// Returns the normalized label or the provider's unknown label.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Stop => "stop",
            Self::ToolCalls => "tool_calls",
            Self::Length => "length",
            Self::ContentFilter => "content_filter",
            Self::Unknown(value) => value,
        }
    }
}

/// The request sent to the model provider and the response the client captured
/// for debugging.
///
/// Use these JSON values to inspect the provider's original format, which
/// may include private conversation data. Serializing the inference response
/// omits this local capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RawProviderExchange {
    /// The request as it left for the backend.
    pub request: Value,
    /// The response as the client captured it.
    pub response: Value,
}

impl RawProviderExchange {
    /// Creates a raw exchange from the request that was sent and the
    /// response that was read. It accepts any two JSON values and stores
    /// them as given.
    #[must_use]
    pub fn new(request: Value, response: Value) -> RawProviderExchange {
        RawProviderExchange { request, response }
    }

    /// Returns the request as it left for the backend.
    #[must_use]
    pub fn request(&self) -> &Value {
        &self.request
    }

    /// Returns the response as the backend returned it.
    #[must_use]
    pub fn response(&self) -> &Value {
        &self.response
    }
}
