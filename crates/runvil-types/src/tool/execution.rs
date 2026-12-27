//! Who requested a tool call and what the tool returned on success.

use serde::{Deserialize, Serialize};

use crate::{Error, ErrorCode};

/// Who asked the Harness to run a tool: the prompt's Lua script or a model.
///
/// The Engine includes this choice in the call's origin. Check it when
/// deciding whether to allow a call. For example, you might let a script
/// write files but require approval when a model asks for the same tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolCaller {
    /// The section's own Lua called the tool through `tools.call`.
    Script,
    /// A model round requested the call.
    Model,
}

/// Records who made one tool call and where.
///
/// It names the section whose Lua was running and the entry of that
/// section that made the call, and whether the section's
/// script or a model round asked for the call, with that round's model. A
/// log uses it to attribute the call. The application can use it to
/// apply different policy to the same tool depending on who called it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ToolCallOrigin {
    /// The name of the section that made the call.
    pub section: String,
    caller: ToolCaller,
    /// The section entry that made the call: the value its Lua reads as
    /// `sys.id`, which differs between two entries of one section. An
    /// origin serialized without the field reads as `None`, and a `None` is
    /// left out when serializing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
}

impl<'de> Deserialize<'de> for ToolCallOrigin {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename = "ToolCallOrigin")]
        struct Wire {
            section: String,
            caller: ToolCaller,
            #[serde(default)]
            entry: Option<String>,
            #[serde(default)]
            model: Option<String>,
        }

        let wire = Wire::deserialize(deserializer)?;
        let mut origin = Self::new(wire.section, wire.caller);
        origin.entry = wire.entry;
        match wire.model {
            Some(name) => origin.with_model(name).map_err(serde::de::Error::custom),
            None => Ok(origin),
        }
    }
}

impl ToolCallOrigin {
    /// The origin of a call made by `caller` in the section named
    /// `section`, naming no entry and no model.
    #[must_use]
    pub fn new(section: impl Into<String>, caller: ToolCaller) -> ToolCallOrigin {
        ToolCallOrigin {
            section: section.into(),
            caller,
            entry: None,
            model: None,
        }
    }

    /// Names `entry` as the section entry that made the call.
    #[must_use]
    pub fn with_entry(mut self, entry: impl Into<String>) -> ToolCallOrigin {
        self.entry = Some(entry.into());
        self
    }

    /// Which kind of code asked for the call.
    #[must_use]
    pub fn caller(&self) -> ToolCaller {
        self.caller
    }

    /// The requesting model's name without its server namespace.
    /// Script calls and unnamed model calls return `None`.
    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// Names the model whose round requested the call.
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if a script requested the call.
    pub fn with_model(mut self, model: impl Into<String>) -> Result<Self, Error> {
        if self.caller != ToolCaller::Model {
            return Err(Error::from_text(
                ErrorCode::InvalidValue,
                "only a model tool call can name a requesting model",
            ));
        }
        self.model = Some(model.into());
        Ok(self)
    }
}

/// A label that tells you whether a tool's text may contain outside data.
///
/// The tool chooses this label when it builds a [`ToolOutput`]. Use
/// `Untrusted` for text someone else could influence, such as a web page,
/// even when you trust the tool that fetched it. Check the label before
/// passing the text to a model. The label itself leaves the text unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolOutputTrust {
    /// The output was produced by trusted, first-party code.
    Trusted,
    /// The output contains external data that an attacker could influence.
    Untrusted,
}

/// The text a tool returned on success and the tool's trust label for it.
///
/// Return this value to the Harness when the tool succeeds. Choose
/// [`trusted`](Self::trusted) for trusted text or [`untrusted`](Self::untrusted)
/// for text from an outside source. A script can use the result directly.
/// For a call requested by a model, the model receives a
/// [`ToolReply`](crate::ToolReply), which can also describe a failure.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ToolOutput {
    text: String,
    trust: ToolOutputTrust,
}

impl ToolOutput {
    /// Marks the text as trusted without changing it.
    #[must_use]
    pub fn trusted(text: impl Into<String>) -> ToolOutput {
        ToolOutput {
            text: text.into(),
            trust: ToolOutputTrust::Trusted,
        }
    }

    /// Builds an output marked as untrusted without changing its text.
    #[must_use]
    pub fn untrusted(text: impl Into<String>) -> ToolOutput {
        ToolOutput {
            text: text.into(),
            trust: ToolOutputTrust::Untrusted,
        }
    }

    /// Borrows the output text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Takes the text without copying it. Read [Self::trust] first when
    /// the caller still needs the trust label.
    #[must_use]
    pub fn into_text(self) -> String {
        self.text
    }

    /// Returns whether the output is trusted or untrusted.
    #[must_use]
    pub fn trust(&self) -> ToolOutputTrust {
        self.trust
    }
}

#[cfg(test)]
mod tests {
    use super::{ToolCallOrigin, ToolCaller, ToolOutput, ToolOutputTrust};
    use crate::ErrorCode;

    #[test]
    fn tool_output_has_mandatory_trust() {
        let text = "the exact text\n";
        for (output, trust, wire) in [
            (
                ToolOutput::trusted(text),
                ToolOutputTrust::Trusted,
                r#""trusted""#,
            ),
            (
                ToolOutput::untrusted(text),
                ToolOutputTrust::Untrusted,
                r#""untrusted""#,
            ),
        ] {
            assert_eq!(output.text(), text);
            assert_eq!(output.trust(), trust);
            assert_eq!(serde_json::to_string(&trust).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<ToolOutputTrust>(wire).unwrap(),
                trust
            );
        }
    }

    #[test]
    fn caller_round_trips_as_script_or_model() {
        for (caller, wire) in [
            (ToolCaller::Script, r#""script""#),
            (ToolCaller::Model, r#""model""#),
        ] {
            assert_eq!(serde_json::to_string(&caller).unwrap(), wire);
            assert_eq!(serde_json::from_str::<ToolCaller>(wire).unwrap(), caller);
        }
    }

    #[test]
    fn a_script_origin_rejects_a_model_at_construction_and_on_the_wire() {
        let script = ToolCallOrigin::new("Chat", ToolCaller::Script);
        assert_eq!(
            script.with_model("fast").unwrap_err().code,
            ErrorCode::InvalidValue
        );
        let line = r#"{"section":"Chat","caller":"script","model":"fast"}"#;
        assert!(serde_json::from_str::<ToolCallOrigin>(line).is_err());
    }

    #[test]
    fn tool_call_origin_serializes_and_deserializes_in_canonical_shape() {
        let bare_model = ToolCallOrigin::new("Chat", ToolCaller::Model);
        let wire = serde_json::to_string(&bare_model).unwrap();
        assert_eq!(wire, r#"{"section":"Chat","caller":"model"}"#);
        assert_eq!(
            serde_json::from_str::<ToolCallOrigin>(&wire).unwrap(),
            bare_model
        );
        assert_eq!(
            (bare_model.caller(), bare_model.model()),
            (ToolCaller::Model, None)
        );

        let line = r#"{"section":"Chat","caller":"script"}"#;
        let bare_script: ToolCallOrigin =
            serde_json::from_str(line).expect("an origin without entry or model deserializes");
        assert_eq!(
            (bare_script.entry.as_deref(), bare_script.model()),
            (None, None)
        );
        assert_eq!(serde_json::to_string(&bare_script).unwrap(), line);

        let with_entry = ToolCallOrigin::new("Chat", ToolCaller::Script).with_entry("0.1");
        let value = serde_json::to_value(&with_entry).expect("an origin converts to a JSON value");
        assert!(
            value.get("execution").is_none(),
            "an origin names no run label: {value}"
        );

        let full = ToolCallOrigin::new("Chat", ToolCaller::Model)
            .with_entry("0.1")
            .with_model("test-model")
            .unwrap();
        let expected = r#"{"section":"Chat","caller":"model","entry":"0.1","model":"test-model"}"#;
        assert_eq!(serde_json::to_string(&full).unwrap(), expected);
        assert_eq!(
            serde_json::from_str::<ToolCallOrigin>(expected).unwrap(),
            full
        );
    }
}
