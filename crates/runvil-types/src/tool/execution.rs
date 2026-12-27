//! Who requested a tool call and what the tool returned on success.

use serde::{Deserialize, Serialize};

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
    use super::{ToolCaller, ToolOutput, ToolOutputTrust};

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
}
