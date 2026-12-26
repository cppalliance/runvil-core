//! Unified tool, prompt, and function metadata: [`ToolDescriptor`].
//!
//! A [`ToolDescriptor`] describes one callable tool across catalog registration,
//! model-specific rendering, wire serialization, and prompt contract
//! inspection. Optional fields serialize only when `Some`, and execution flags
//! serialize only when `true`, keeping default JSON representations compact.

use std::borrow::Cow;
use std::ops::Not;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The full description of a tool, prompt contract, or function schema.
///
/// Use it to register a tool with its name, description, input schema, and any
/// rules for running it. Each tool in a Pack has its own name. For example,
/// the `web` Pack's `fetch` tool normally appears to the model as `web_fetch`.
/// Convert the descriptor to a [`ToolOffer`](crate::ToolOffer) to send just
/// the name the model can call, the description, and the input schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the five execution flags are independent properties of one tool"
)]
pub struct ToolDescriptor {
    /// The tool's name within its pack, or its standalone identifier.
    pub name: String,
    /// The pack identifier when the tool belongs to a pack, such as `"web"`
    /// for `"web/fetch"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack: Option<String>,
    /// An explicit function name advertised to a model on the wire, overriding
    /// the derived default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_name: Option<String>,
    /// A short human-facing display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Prose shown to the model or caller describing what the tool does.
    pub description: String,
    /// The JSON Schema object describing the tool's input parameters.
    pub input_schema: Value,
    /// An optional JSON Schema object describing the tool's structured output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// Advisory hint stating whether the tool leaves its environment unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    /// Advisory hint stating whether the tool may perform destructive changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    /// Advisory hint stating whether repeated identical calls have one effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    /// Advisory hint stating whether the tool reaches external systems.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
    /// Whether script callers decode the tool's output text as structured JSON.
    #[serde(default, skip_serializing_if = "Not::not")]
    pub structured_output: bool,
    /// Whether calls to this tool keep running past a cooperative stop signal.
    #[serde(default, skip_serializing_if = "Not::not")]
    pub survives_stop: bool,
    /// Whether the owning Pack must observe each recorded answer on replay.
    #[serde(default, skip_serializing_if = "Not::not")]
    pub observe_replay: bool,
    /// Whether the tool inspects or discloses deferred tool definitions.
    #[serde(default, skip_serializing_if = "Not::not")]
    pub describes_tools: bool,
    /// Whether only a model round may invoke the tool.
    #[serde(default, skip_serializing_if = "Not::not")]
    pub model_only_call: bool,
    /// Whether a call to the tool modifies files in the run's workspace.
    #[serde(default, skip_serializing_if = "Not::not")]
    pub changes_files: bool,
}

impl ToolDescriptor {
    /// Builds a [`ToolDescriptor`] from its required `name`, `description`, and
    /// `input_schema`, setting every optional field to `None` and every
    /// execution flag to `false`.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> ToolDescriptor {
        ToolDescriptor {
            name: name.into(),
            pack: None,
            wire_name: None,
            title: None,
            description: description.into(),
            input_schema,
            output_schema: None,
            read_only_hint: None,
            destructive_hint: None,
            idempotent_hint: None,
            open_world_hint: None,
            structured_output: false,
            survives_stop: false,
            observe_replay: false,
            describes_tools: false,
            model_only_call: false,
            changes_files: false,
        }
    }

    /// Sets the pack identifier for this tool.
    #[must_use]
    pub fn with_pack(mut self, pack: impl Into<String>) -> Self {
        self.pack = Some(pack.into());
        self
    }

    /// Sets the explicit function name advertised to the model on the wire.
    #[must_use]
    pub fn with_wire_name(mut self, wire_name: impl Into<String>) -> Self {
        self.wire_name = Some(wire_name.into());
        self
    }

    /// Sets the human-facing display title.
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Replaces the tool's description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// Replaces the tool's input parameter JSON Schema.
    #[must_use]
    pub fn with_input_schema(mut self, input_schema: Value) -> Self {
        self.input_schema = input_schema;
        self
    }

    /// Sets the JSON Schema describing the tool's structured output.
    #[must_use]
    pub fn with_output_schema(mut self, output_schema: Value) -> Self {
        self.output_schema = Some(output_schema);
        self
    }

    /// Sets the advisory read-only hint.
    #[must_use]
    pub fn with_read_only_hint(mut self, hint: Option<bool>) -> Self {
        self.read_only_hint = hint;
        self
    }

    /// Sets the advisory destructive hint.
    #[must_use]
    pub fn with_destructive_hint(mut self, hint: Option<bool>) -> Self {
        self.destructive_hint = hint;
        self
    }

    /// Sets the advisory idempotent hint.
    #[must_use]
    pub fn with_idempotent_hint(mut self, hint: Option<bool>) -> Self {
        self.idempotent_hint = hint;
        self
    }

    /// Sets the advisory open-world hint.
    #[must_use]
    pub fn with_open_world_hint(mut self, hint: Option<bool>) -> Self {
        self.open_world_hint = hint;
        self
    }

    /// Sets whether script callers decode the tool's output as structured JSON.
    #[must_use]
    pub fn with_structured_output(mut self, structured: bool) -> Self {
        self.structured_output = structured;
        self
    }

    /// Sets whether calls to this tool keep running past a cooperative stop.
    #[must_use]
    pub fn with_survives_stop(mut self, survives: bool) -> Self {
        self.survives_stop = survives;
        self
    }

    /// Sets whether the Pack must restore its state from recorded answers.
    #[must_use]
    pub fn with_observe_replay(mut self, observe: bool) -> Self {
        self.observe_replay = observe;
        self
    }

    /// Sets whether the tool inspects or discloses deferred tool definitions.
    #[must_use]
    pub fn with_describes_tools(mut self, describes: bool) -> Self {
        self.describes_tools = describes;
        self
    }

    /// Sets whether only a model round may invoke the tool.
    #[must_use]
    pub fn with_model_only_call(mut self, model_only: bool) -> Self {
        self.model_only_call = model_only;
        self
    }

    /// Sets whether calls to this tool modify files in the run's workspace.
    #[must_use]
    pub fn with_changes_files(mut self, changes: bool) -> Self {
        self.changes_files = changes;
        self
    }

    /// Returns the tool's name within its pack, or its standalone identifier.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the pack identifier when the tool belongs to a pack.
    #[must_use]
    pub fn pack(&self) -> Option<&str> {
        self.pack.as_deref()
    }

    /// Returns the explicit wire name when one was set.
    #[must_use]
    pub fn wire_name(&self) -> Option<&str> {
        self.wire_name.as_deref()
    }

    /// Returns the human-facing display title when one was set.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Returns the prose description of what the tool does.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Returns the JSON Schema for the tool's input parameters.
    #[must_use]
    pub fn input_schema(&self) -> &Value {
        &self.input_schema
    }

    /// Returns the JSON Schema for the tool's structured output, when set.
    #[must_use]
    pub fn output_schema(&self) -> Option<&Value> {
        self.output_schema.as_ref()
    }

    /// Returns the advisory read-only hint, when set.
    #[must_use]
    pub fn read_only_hint(&self) -> Option<bool> {
        self.read_only_hint
    }

    /// Returns the advisory destructive hint, when set.
    #[must_use]
    pub fn destructive_hint(&self) -> Option<bool> {
        self.destructive_hint
    }

    /// Returns the advisory idempotent hint, when set.
    #[must_use]
    pub fn idempotent_hint(&self) -> Option<bool> {
        self.idempotent_hint
    }

    /// Returns the advisory open-world hint, when set.
    #[must_use]
    pub fn open_world_hint(&self) -> Option<bool> {
        self.open_world_hint
    }

    /// Returns whether script callers decode the output text as structured JSON.
    #[must_use]
    pub fn structured_output(&self) -> bool {
        self.structured_output
    }

    /// Returns whether calls keep running past a cooperative stop signal.
    #[must_use]
    pub fn survives_stop(&self) -> bool {
        self.survives_stop
    }

    /// Returns whether the Pack must observe recorded answers during replay.
    #[must_use]
    pub fn observe_replay(&self) -> bool {
        self.observe_replay
    }

    /// Returns whether the tool inspects or discloses deferred tool definitions.
    #[must_use]
    pub fn describes_tools(&self) -> bool {
        self.describes_tools
    }

    /// Returns whether only a model round may invoke the tool.
    #[must_use]
    pub fn model_only_call(&self) -> bool {
        self.model_only_call
    }

    /// Returns whether calls to this tool modify files in the run's workspace.
    #[must_use]
    pub fn changes_files(&self) -> bool {
        self.changes_files
    }

    /// Returns `"<pack>/<name>"` when [`ToolDescriptor::pack`] is `Some`, or borrows
    /// [`ToolDescriptor::name`] when ungrouped.
    #[must_use]
    pub fn qualified_name(&self) -> Cow<'_, str> {
        match self.pack.as_deref() {
            Some(pack) => Cow::Owned(format!("{pack}/{}", self.name)),
            None => Cow::Borrowed(&self.name),
        }
    }

    /// Returns [`ToolDescriptor::wire_name`] when set, otherwise derives a wire name
    /// from [`ToolDescriptor::pack`] (when `Some`) and [`ToolDescriptor::name`] by joining
    /// `"<pack>_<name>"` and replacing every `'/'` and `'.'` with `'_'`.
    ///
    /// When [`ToolDescriptor::pack`] is `None`, such as before a host attaches pack
    /// membership, derivation uses [`ToolDescriptor::name`] alone.
    #[must_use]
    pub fn effective_wire_name(&self) -> Cow<'_, str> {
        if let Some(wire) = self.wire_name.as_deref() {
            Cow::Borrowed(wire)
        } else if let Some(pack) = self.pack.as_deref() {
            Cow::Owned(format!("{pack}_{}", self.name).replace(['/', '.'], "_"))
        } else if self.name.contains(['/', '.']) {
            Cow::Owned(self.name.replace(['/', '.'], "_"))
        } else {
            Cow::Borrowed(&self.name)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use serde_json::{Value, json};

    use super::ToolDescriptor;

    fn object_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string" }
            },
            "required": ["url"]
        })
    }

    #[test]
    fn new_sets_required_fields_and_defaults_optional_fields_and_flags() {
        let schema = object_schema();
        let tool = ToolDescriptor::new("fetch", "Fetch a page.", schema.clone());

        assert_eq!(tool.name(), "fetch");
        assert_eq!(tool.pack(), None);
        assert_eq!(tool.wire_name(), None);
        assert_eq!(tool.title(), None);
        assert_eq!(tool.description(), "Fetch a page.");
        assert_eq!(tool.input_schema(), &schema);
        assert_eq!(tool.output_schema(), None);
        assert_eq!(tool.read_only_hint(), None);
        assert_eq!(tool.destructive_hint(), None);
        assert_eq!(tool.idempotent_hint(), None);
        assert_eq!(tool.open_world_hint(), None);
        assert!(!tool.structured_output());
        assert!(!tool.survives_stop());
        assert!(!tool.observe_replay());
        assert!(!tool.describes_tools());
        assert!(!tool.model_only_call());
        assert!(!tool.changes_files());
    }

    #[test]
    fn builders_and_getters_round_trip_every_field() {
        let input = json!({ "type": "object" });
        let updated_input = object_schema();
        let output = json!({ "type": "object", "properties": { "ok": { "type": "boolean" } } });

        let tool = ToolDescriptor::new("edit", "Initial.", input)
            .with_pack("fs")
            .with_wire_name("FsEdit")
            .with_title("Edit File")
            .with_description("Edit a file.")
            .with_input_schema(updated_input.clone())
            .with_output_schema(output.clone())
            .with_read_only_hint(Some(false))
            .with_destructive_hint(Some(true))
            .with_idempotent_hint(Some(false))
            .with_open_world_hint(Some(true))
            .with_structured_output(true)
            .with_survives_stop(true)
            .with_observe_replay(true)
            .with_describes_tools(true)
            .with_model_only_call(true)
            .with_changes_files(true);

        assert_eq!(tool.name(), "edit");
        assert_eq!(tool.pack(), Some("fs"));
        assert_eq!(tool.wire_name(), Some("FsEdit"));
        assert_eq!(tool.title(), Some("Edit File"));
        assert_eq!(tool.description(), "Edit a file.");
        assert_eq!(tool.input_schema(), &updated_input);
        assert_eq!(tool.output_schema(), Some(&output));
        assert_eq!(tool.read_only_hint(), Some(false));
        assert_eq!(tool.destructive_hint(), Some(true));
        assert_eq!(tool.idempotent_hint(), Some(false));
        assert_eq!(tool.open_world_hint(), Some(true));
        assert!(tool.structured_output());
        assert!(tool.survives_stop());
        assert!(tool.observe_replay());
        assert!(tool.describes_tools());
        assert!(tool.model_only_call());
        assert!(tool.changes_files());
    }

    #[test]
    fn default_tool_info_serializes_compactly_and_round_trips() {
        let tool = ToolDescriptor::new("ping", "Check health.", json!({ "type": "object" }));
        let value = serde_json::to_value(&tool).expect("default ToolDescriptor serializes");
        assert_eq!(
            value,
            json!({
                "name": "ping",
                "description": "Check health.",
                "input_schema": { "type": "object" }
            })
        );

        let encoded = serde_json::to_string(&tool).expect("default ToolDescriptor encodes");
        let decoded: ToolDescriptor =
            serde_json::from_str(&encoded).expect("compact ToolDescriptor deserializes");
        assert_eq!(decoded, tool);
    }

    #[test]
    fn populated_tool_info_round_trips_all_fields_through_json() {
        let tool = ToolDescriptor::new("write", "Write text.", object_schema())
            .with_pack("std")
            .with_wire_name("StdWrite")
            .with_title("Write")
            .with_output_schema(json!({ "type": "object" }))
            .with_read_only_hint(Some(false))
            .with_destructive_hint(Some(true))
            .with_idempotent_hint(Some(true))
            .with_open_world_hint(Some(false))
            .with_structured_output(true)
            .with_survives_stop(true)
            .with_observe_replay(true)
            .with_describes_tools(true)
            .with_model_only_call(true)
            .with_changes_files(true);

        let value = serde_json::to_value(&tool).expect("populated ToolDescriptor serializes");
        assert_eq!(value["read_only_hint"], json!(false));
        assert_eq!(value["open_world_hint"], json!(false));
        assert_eq!(value["changes_files"], json!(true));
        assert_eq!(value["observe_replay"], json!(true));

        let encoded = serde_json::to_string(&tool).expect("populated ToolDescriptor encodes");
        let decoded: ToolDescriptor =
            serde_json::from_str(&encoded).expect("populated ToolDescriptor deserializes");
        assert_eq!(decoded, tool);
    }

    #[test]
    fn qualified_name_joins_pack_and_name_or_borrows_bare_name() {
        let standalone = ToolDescriptor::new("search", "Search.", json!({ "type": "object" }));
        assert!(matches!(
            standalone.qualified_name(),
            Cow::Borrowed("search")
        ));

        let packed =
            ToolDescriptor::new("fetch", "Fetch.", json!({ "type": "object" })).with_pack("web");
        assert_eq!(packed.qualified_name(), "web/fetch");

        let multi_segment =
            ToolDescriptor::new("tools/inspect", "Inspect.", json!({ "type": "object" }))
                .with_pack("fixtures");
        assert_eq!(multi_segment.qualified_name(), "fixtures/tools/inspect");
    }

    #[test]
    fn effective_wire_name_prefers_explicit_then_pack_then_sanitized_name() {
        let bare = ToolDescriptor::new("search", "Search.", json!({ "type": "object" }));
        assert!(matches!(
            bare.effective_wire_name(),
            Cow::Borrowed("search")
        ));

        let dotted_bare =
            ToolDescriptor::new("tools/inspect.v1", "Inspect.", json!({ "type": "object" }));
        assert_eq!(dotted_bare.effective_wire_name(), "tools_inspect_v1");

        let packed =
            ToolDescriptor::new("tools/inspect.v1", "Inspect.", json!({ "type": "object" }))
                .with_pack("acme.dev");
        assert_eq!(packed.effective_wire_name(), "acme_dev_tools_inspect_v1");

        let explicit = packed.with_wire_name("InspectTool");
        assert!(matches!(
            explicit.effective_wire_name(),
            Cow::Borrowed("InspectTool")
        ));
    }
}
