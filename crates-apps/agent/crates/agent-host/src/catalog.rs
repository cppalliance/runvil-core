//! Shared operations for command parsing, tool discovery and reference help.

use std::sync::LazyLock;

use serde_json::{Map, Value, json};

mod definitions;
#[cfg(test)]
mod tests;
mod validate;

pub use validate::normalize_roles;

/// Operations in alphabetical order by short verb.
#[must_use]
pub fn operations() -> &'static [Operation] {
    static CATALOG: LazyLock<Vec<Operation>> = LazyLock::new(definitions::catalog);
    &CATALOG
}

/// Look up a short verb such as `get-job`.
#[must_use]
pub fn operation(name: &str) -> Option<&'static Operation> {
    operations().iter().find(|op| op.name == name)
}

/// One operation and the effects callers can expect from it.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "The four independent effect hints are part of the public catalog"
)]
pub struct Operation {
    /// Short kebab-case verb.
    pub name: &'static str,
    /// Human-readable display name.
    pub title: &'static str,
    /// Task summary shared by discovery and help.
    pub description: &'static str,
    /// Accepted arguments in reference order.
    pub options: Vec<OperationOption>,
    /// Only reads existing state.
    pub read_only: bool,
    /// May overwrite or discard state.
    pub destructive: bool,
    /// Repeating the same call has no additional effects.
    pub idempotent: bool,
    /// May interact with external services.
    pub open_world: bool,
}

impl Operation {
    /// Canonical tool name, for example `runvil_get_job`.
    #[must_use]
    pub fn tool_name(&self) -> String {
        format!("runvil_{}", self.name.replace('-', "_"))
    }

    /// Look up an argument by its snake_case name.
    #[must_use]
    pub fn option(&self, name: &str) -> Option<&OperationOption> {
        self.options.iter().find(|option| option.name == name)
    }

    /// Flat input schema. [`Self::validate`] also checks selector combinations.
    #[must_use]
    pub fn input_schema(&self) -> Value {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for option in &self.options {
            properties.insert(option.name.into(), option.schema());
            if option.required {
                required.push(option.name);
            }
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        })
    }
}

/// One named argument in the shared catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationOption {
    /// Canonical snake_case argument name.
    pub name: &'static str,
    /// How to supply the argument and what it does.
    pub help: &'static str,
    /// Whether every request must supply this argument.
    pub required: bool,
    /// Accepted values and any default.
    pub kind: OptionKind,
}

/// Argument shapes shared by both front ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionKind {
    /// Nonblank text, including paths and opaque handles.
    Text,
    /// List of nonblank strings.
    Strings,
    /// One of the listed exact strings.
    Choice(&'static [&'static str]),
    /// Private caller-generated UUID in hyphenated form.
    Uuid,
    /// Free text or an object of prompt arguments.
    Input,
    /// Maps model roles to single bindings or ordered arrays of bindings.
    Roles,
    /// Boolean switch.
    Boolean {
        /// Value when omitted.
        default: bool,
    },
    /// Unsigned integer in an inclusive interval.
    Integer {
        /// Smallest valid value.
        min: u64,
        /// Largest valid value.
        max: u64,
        /// Value when omitted and the argument applies.
        default: Option<u64>,
    },
}

impl OperationOption {
    /// Whether the daemon CLI takes this argument by position. An optional
    /// workspace handle is a flag so it cannot displace the prompt name.
    #[must_use]
    pub fn is_shell_positional(&self) -> bool {
        matches!(
            self.name,
            "prompt" | "run_id" | "directory" | "job_id" | "topics"
        ) || (self.name == "workspace_id" && self.required)
    }

    /// Read defaults after validation, only for active selectors. For example,
    /// a section occurrence has meaning only with a section cutoff.
    #[must_use]
    pub fn default_value(&self) -> Option<Value> {
        match self.kind {
            OptionKind::Boolean { default } => Some(Value::Bool(default)),
            OptionKind::Integer { default, .. } => default.map(Value::from),
            _ => None,
        }
    }

    fn schema(&self) -> Value {
        let text = || json!({"type": "string", "pattern": "\\S"});
        let mut schema = match self.kind {
            OptionKind::Text => text(),
            OptionKind::Strings => json!({"type": "array", "items": text()}),
            OptionKind::Choice(values) => json!({"type": "string", "enum": values}),
            OptionKind::Uuid => json!({"type": "string", "format": "uuid"}),
            OptionKind::Input => json!({"type": ["string", "object"]}),
            OptionKind::Roles => {
                // Tool schemas stay flat for clients that reject combinators.
                let binding = json!({"type": ["string", "object"]});
                json!({
                    "type": "object",
                    "properties": {"default": binding},
                    "additionalProperties": {"type": ["string", "object", "array"], "items": binding}
                })
            }
            OptionKind::Boolean { .. } => json!({"type": "boolean"}),
            OptionKind::Integer { min, max, .. } => {
                json!({"type": "integer", "minimum": min, "maximum": max})
            }
        };
        schema["description"] = self.help.into();
        if let Some(default) = self.default_value() {
            schema["default"] = default;
        }
        schema
    }
}
