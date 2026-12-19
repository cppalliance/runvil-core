//! Canonical model-call metrics vocabulary.
//!
//! Everything measured about one model call - token accounting, backend
//! timings, and the calling client's own clock - plus the tool-call record
//! a model's request includes. The [`Event`](crate::event::Event) content
//! variants embed these values, and the caller fills them from the backend's
//! response and from its own clock; they cross every boundary as plain serde
//! data.
//!
//! # Serialized form
//! Every type here serializes with serde; absent optional fields are
//! omitted and deserialize back as `None`.

pub use runvil_types::{CallMetrics, ClientTiming, LlamaTimings, Usage, VllmMetrics};
use serde::{Deserialize, Serialize};

use crate::tools::ToolId;

/// Records one tool call the model requested.
///
/// It holds the call's id, name, and raw arguments, the bound tool the
/// name resolved to, and the vendor of the Pack that answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ToolCallEvent {
    /// The provider-issued tool-call id. Providers recycle ids like
    /// `call_1` across rounds, so consumers scope the id by turn.
    pub id: String,
    /// The tool name the model called: the prompt's alias, such as `fetch`.
    pub name: String,
    /// The call arguments exactly as the model produced them.
    pub arguments: serde_json::Value,
    /// The tool `name` resolved to; `None` for a name outside the round's
    /// scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolId>,
    /// The vendor of the Pack that answers `tool`, as the caller reported
    /// it, such as `runvil`; `None` for an adhoc tool, a name outside the
    /// round's scope, or a run given no roster. A vendor is one segment,
    /// so `vendor/tool` is the vendor-qualified name, such as
    /// `runvil/web/fetch`, and only when `vendor` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
}

impl ToolCallEvent {
    /// Builds the record of call `id` to `name` with `arguments`, bound to
    /// no tool and naming no vendor.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: serde_json::Value,
    ) -> ToolCallEvent {
        ToolCallEvent {
            id: id.into(),
            name: name.into(),
            arguments,
            tool: None,
            vendor: None,
        }
    }

    /// Sets the bound tool the name resolved to.
    #[must_use]
    pub fn with_tool(mut self, tool: Option<ToolId>) -> ToolCallEvent {
        self.tool = tool;
        self
    }

    /// Sets the vendor of the Pack that answers the bound tool.
    #[must_use]
    pub fn with_vendor(mut self, vendor: Option<String>) -> ToolCallEvent {
        self.vendor = vendor;
        self
    }
}

#[cfg(test)]
mod tests {
    //! Tests for `ToolCallEvent` construction, serde round trips, and
    //! persisted line shape.

    use serde_json::json;

    use super::*;
    use crate::test_support::{assert_wire, round_trip};

    #[test]
    fn tool_call_event_round_trips_through_serde() {
        let call = ToolCallEvent::new("call_1", "fetch", json!({}));
        assert_eq!((call.tool, call.vendor), (None, None));
        for call in [
            ToolCallEvent::new(
                "call_1",
                "read_file",
                json!({ "path": "notes.txt", "lines": 3 }),
            ),
            ToolCallEvent::new("call_1", "fetch", json!({}))
                .with_tool(Some(ToolId::parse("web/fetch").expect("a valid tool id")))
                .with_vendor(Some("runvil".to_owned())),
        ] {
            assert_eq!(round_trip(&call), call);
        }
    }

    #[test]
    fn a_tool_call_without_a_bound_tool_keeps_its_logged_shape() {
        // A call logged without `tool` or `vendor` reads back with neither,
        // and a call with neither writes that same line.
        let line = r#"{"id":"call_1","name":"fetch","arguments":{}}"#;
        let call: ToolCallEvent =
            serde_json::from_str(line).expect("a call without a bound tool deserializes");
        assert_eq!((&call.tool, &call.vendor), (&None, &None));
        assert_wire(&call, line);
    }
}
