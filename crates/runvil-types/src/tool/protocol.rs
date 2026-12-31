//! Tools offered to a model, the calls it requests, and the replies it receives.

use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Map, Value};

use crate::message::nonblank;
use crate::{
    Error, ErrorCode, ErrorFact, ImageSource, ToolDescriptor, is_alias, make_invalid_parts_error,
};

#[cfg(test)]
#[path = "protocol-tests.rs"]
mod tests;

/// Validates a tool's wire name and input parameters schema.
///
/// # Errors
/// Returns [`ToolSchemaInvalid`](ErrorCode::ToolSchemaInvalid) with reason
/// `invalid_name` when `name` is not a valid alias, or `non_object_schema`
/// when `parameters` is not a JSON object.
pub fn validate_tool_schema(name: &str, parameters: &Value) -> Result<(), Error> {
    if !is_alias(name) {
        return Err(make_schema_error(
            "invalid_name",
            format!("invalid tool wire name {name:?}: expected [A-Za-z][A-Za-z0-9_-]{{0,63}}"),
            name,
        ));
    }
    if !parameters.is_object() {
        return Err(make_schema_error(
            "non_object_schema",
            format!("tool {name:?} parameters schema must be a JSON object"),
            name,
        ));
    }
    Ok(())
}

/// The error for a refused tool schema: a `ToolSchemaInvalid` that names the
/// tool, with the broken rule as its reason.
#[must_use]
pub fn make_schema_error(reason: &'static str, message: String, name: &str) -> Error {
    let mut error = Error::new(
        ErrorCode::ToolSchemaInvalid,
        message,
        ErrorCode::ToolSchemaInvalid.prose(),
    );
    error.facts.insert(ErrorFact::Name, Value::from(name));
    error.facts.insert(ErrorFact::Reason, Value::from(reason));
    error
}

/// What the model sees when you offer it a tool: the name to call, a
/// description, and a JSON schema for arguments.
///
/// Build an offer from a [`ToolDescriptor`] and include it in the model
/// request. The model can then request a call by that name. Your code still
/// decides whether to run it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ToolOffer {
    /// Effective wire name.
    pub name: String,
    /// Description shown to the model.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// JSON Schema for the arguments.
    pub input_schema: Value,
}

impl From<&ToolDescriptor> for ToolOffer {
    fn from(tool: &ToolDescriptor) -> Self {
        Self {
            name: tool.effective_wire_name().into_owned(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
        }
    }
}

/// Which side runs a tool call requested by the model.
///
/// For `Client`, your code decides whether to run the tool and sends back a
/// [`ToolReply`]. For `Provider`, the model service handles the call. Keep it
/// in the conversation without running it again or sending a separate reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutor {
    /// The caller authorizes the work and returns a result.
    Client,
    /// The provider handles the work. The caller must not dispatch it.
    Provider,
}

/// A model's request to run a named tool with arguments parsed as a JSON
/// object.
///
/// Check [`ToolExecutor`] to see who runs it. For local work, authorize each
/// pending client call from the finished response.
/// Copy [`ToolCall::id`] into [`ToolReply::call_id`] so the model can
/// match each answer to its request. Keep any signature on the original message
/// block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    /// The id the model assigned to this call, echoed back with its result.
    #[serde(deserialize_with = "nonblank")]
    pub id: String,
    /// The name of the tool to invoke.
    #[serde(deserialize_with = "nonblank")]
    pub name: String,
    /// The parsed arguments for the call, as a JSON object.
    pub arguments: Map<String, Value>,
    /// Who executes the call.
    pub executor: ToolExecutor,
}

impl ToolCall {
    /// Builds a client tool call from its id, tool name, and arguments.
    ///
    /// `arguments` is the parsed argument payload, already decoded from
    /// JSON text.
    ///
    /// # Errors
    /// Returns an [`Error`] with code `InvalidParts` when `id` or `name` is
    /// blank or `arguments` is not a JSON object. It is not retryable: the
    /// same parts fail the same way.
    pub fn from_parts(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
    ) -> Result<ToolCall, Error> {
        let Value::Object(arguments) = arguments else {
            return Err(make_invalid_parts_error(
                "tool call arguments were not a JSON object",
            ));
        };
        let call = Self {
            id: id.into(),
            name: name.into(),
            arguments,
            executor: ToolExecutor::Client,
        };
        call.validate()?;
        Ok(call)
    }

    /// Checks the identifying fields after construction or editing.
    ///
    /// # Errors
    /// Returns `InvalidParts` if the call id or name is blank.
    pub fn validate(&self) -> Result<(), Error> {
        if self.id.trim().is_empty() {
            return Err(make_invalid_parts_error("tool call id was blank"));
        }
        if self.name.trim().is_empty() {
            return Err(make_invalid_parts_error("tool call name was blank"));
        }
        Ok(())
    }

    /// Sets the party that executes this call.
    #[must_use]
    pub fn with_executor(mut self, executor: ToolExecutor) -> Self {
        self.executor = executor;
        self
    }

    /// Returns the id the model assigned to this call.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the name of the tool to invoke.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns a borrowed view of the call's arguments.
    ///
    /// The [`ToolArguments`] view gives the arguments as canonical JSON text,
    /// says whether a key is present, and lists the argument names.
    #[must_use]
    pub fn arguments(&self) -> ToolArguments<'_> {
        ToolArguments {
            map: &self.arguments,
        }
    }
}

/// A read-only view of the JSON object a model supplied for a tool call.
///
/// Get it from [`ToolCall::arguments()`] to check for a required key, list the
/// names, or serialize the arguments as JSON without taking ownership of the
/// call.
#[derive(Debug, Clone, Copy)]
pub struct ToolArguments<'a> {
    map: &'a Map<String, Value>,
}

impl ToolArguments<'_> {
    /// Returns the arguments object serialized as canonical JSON text.
    #[must_use]
    pub fn to_json_string(&self) -> String {
        // A map built from a `Value` tree always serializes, so the fallback
        // arm is unreachable. `unwrap_or_default` is still wrong here: it
        // would publish an empty arguments string, which a tool cannot parse.
        serde_json::to_string(self.map).unwrap_or_else(|_| "{}".to_owned())
    }

    /// Returns whether the arguments object is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Returns whether the arguments object has a top-level key named `key`.
    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    /// Returns the top-level argument names of the arguments object.
    pub fn names(&self) -> ToolArgumentNames<'_> {
        ToolArgumentNames {
            keys: self.map.keys(),
        }
    }
}

/// An iterator over the top-level keys of a model's tool arguments.
///
/// Use [`ToolArguments::names`] to check which arguments the model supplied.
/// For example, an object with a single `filter` field yields just `filter`,
/// even if the value contains more fields.
#[derive(Debug, Clone)]
#[must_use = "an iterator does nothing until it is consumed"]
pub struct ToolArgumentNames<'a> {
    /// The object's keys.
    keys: serde_json::map::Keys<'a>,
}

impl<'a> Iterator for ToolArgumentNames<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        self.keys.next().map(String::as_str)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.keys.size_hint()
    }
}

/// One piece of the answer sent to the model for a tool call.
///
/// Put text and images in [`ToolReply::content`] in the order the model should
/// receive them. A reply needs at least one part. If the tool returned nothing,
/// use a text part with an empty string.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolReplyPart {
    /// Text, including an empty string for a tool returning nothing.
    Text {
        /// Literal result text.
        text: String,
    },
    /// An image returned by the tool.
    Image(ImageSource),
}

/// The answer you send the model for one client tool call, including a failure.
///
/// Use [`Self::text`] for success or [`Self::error`] for failure. Both copy
/// [`ToolCall::id`] into [`ToolReply::call_id`] so the model can match the
/// reply to its request. Include at least one content part and provide one
/// reply per pending client call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ToolReply {
    /// The id of the call being answered.
    #[serde(deserialize_with = "nonblank")]
    pub call_id: String,
    /// Result parts, in display order.
    #[serde(deserialize_with = "result_parts")]
    pub content: Vec<ToolReplyPart>,
    /// Whether the tool reported a failure.
    pub is_error: bool,
}

fn result_parts<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<ToolReplyPart>, D::Error> {
    let parts = Vec::deserialize(de)?;
    if parts.is_empty() {
        return Err(de::Error::custom("tool result requires at least one part"));
    }
    Ok(parts)
}

impl ToolReply {
    /// Answers a call with a successful text result.
    #[must_use]
    pub fn text(call: &ToolCall, text: impl Into<String>) -> Self {
        Self::for_id(call.id.clone(), text.into())
    }

    /// Answers a call with an error from its handler.
    #[must_use]
    pub fn error(call: &ToolCall, text: impl Into<String>) -> Self {
        Self {
            is_error: true,
            ..Self::text(call, text)
        }
    }

    /// Builds a successful text result when only the call id is available.
    #[must_use]
    pub fn for_id(call_id: String, text: String) -> Self {
        Self {
            call_id,
            content: vec![ToolReplyPart::Text { text }],
            is_error: false,
        }
    }

    /// Checks the result after construction or editing.
    ///
    /// # Errors
    /// Returns `InvalidParts` if the call id is blank or content is empty.
    pub fn validate(&self) -> Result<(), Error> {
        if self.call_id.trim().is_empty() || self.content.is_empty() {
            return Err(make_invalid_parts_error(
                "tool result requires a call id and at least one part",
            ));
        }
        Ok(())
    }
}
