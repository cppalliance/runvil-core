//! Defines the record for the individual tool calls a model requested in a
//! round, reported alongside [`InferenceMetrics`](runvil_types::InferenceMetrics).
//!
//! Reach for this module when emitting or consuming
//! [`Event::AssistantToolCalls`](crate::event::Event::AssistantToolCalls) to
//! log, trace, or inspect unexecuted tool requests. For token counts and round
//! timings, use [`InferenceMetrics`](runvil_types::InferenceMetrics); for the
//! outcome after a tool runs, inspect
//! [`Event::ToolResult`](crate::event::Event::ToolResult). Events only report
//! outcomes, so Engine execution never branches on them.

use runvil_types::ToolId;
use serde::{Deserialize, Serialize};

/// One unexecuted tool call requested by a model during an inference round.
///
/// Holds the provider call id, the prompt-local alias the model emitted, raw
/// JSON arguments, and optional resolution metadata identifying the bound
/// [`ToolId`] and answering Pack vendor. Use it to correlate model requests
/// with later [`Event::ToolResult`](crate::event::Event::ToolResult) reports
/// in logs, UIs, or traces.
///
/// Because this struct is `#[non_exhaustive]`, construct instances with
/// [`ToolCallEvent::new`] and optionally chain [`with_tool`](Self::with_tool)
/// and [`with_vendor`](Self::with_vendor). Under `serde`, `tool` and `vendor`
/// are omitted when `None` and default to `None` when absent on read,
/// preserving the wire shape of calls without resolution metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ToolCallEvent {
    /// Provider-issued identifier for this tool call, used to match it to its
    /// result.
    ///
    /// Providers can recycle short ids such as `call_1` across rounds, so scope
    /// this value by turn (and round if needed) rather than treating it as
    /// globally unique.
    pub id: String,
    /// Tool name exactly as the model emitted it, typically the prompt's local
    /// alias such as `fetch`.
    ///
    /// This string can fall outside the round's active tool scope; inspect
    /// [`tool`](Self::tool) to tell whether it resolved to a bound tool.
    pub name: String,
    /// Raw JSON arguments exactly as the model produced them.
    ///
    /// This type stores the value verbatim without schema validation, so
    /// consumers should validate or handle unexpected shapes when reading it.
    pub arguments: serde_json::Value,
    /// The bound [`ToolId`] that [`name`](Self::name) resolved to in the
    /// round's frozen tool scope, or `None` for an out-of-scope name.
    ///
    /// Omitted during serialization when `None` and defaulted to `None` when
    /// missing on deserialization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolId>,
    /// Vendor segment of the Pack that answers [`tool`](Self::tool), or `None`
    /// for an adhoc tool, an out-of-scope name, or a tool with no known vendor.
    ///
    /// Engine discovery tools report `runvil` even without a roster. A vendor
    /// is one segment, so when present, prefixing `tool` with `{vendor}/`
    /// produces the vendor-qualified name such as `runvil/web/fetch`. Omitted
    /// during serialization when `None` and defaulted to `None` when missing on
    /// deserialization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
}

impl ToolCallEvent {
    /// Creates an event for call `id` invoking `name` with verbatim
    /// `arguments`, leaving [`tool`](Self::tool) and [`vendor`](Self::vendor)
    /// as `None`.
    ///
    /// Use this constructor to build a [`ToolCallEvent`] from a model response,
    /// then chain [`with_tool`](Self::with_tool) and
    /// [`with_vendor`](Self::with_vendor) once resolution metadata is known.
    /// Construction is pure and infallible.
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

    /// Sets [`tool`](Self::tool) to the resolved [`ToolId`] (or clears it with
    /// `None`) and returns the updated event.
    ///
    /// Call this after looking up [`name`](Self::name) in the round's frozen
    /// tool scope. Leave it `None` for an unverified or out-of-scope call.
    /// This helper leaves [`vendor`](Self::vendor) unchanged.
    #[must_use]
    pub fn with_tool(mut self, tool: Option<ToolId>) -> ToolCallEvent {
        self.tool = tool;
        self
    }

    /// Sets [`vendor`](Self::vendor) to the answering Pack's vendor segment (or
    /// clears it with `None`) and returns the updated event.
    ///
    /// Pass `Some("runvil".to_owned())` for Engine discovery tools or the
    /// Pack's roster vendor for other tools. This helper stores the string as
    /// given without checking segment syntax or matching it against
    /// [`tool`](Self::tool).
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
