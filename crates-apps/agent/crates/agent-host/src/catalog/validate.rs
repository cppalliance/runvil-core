//! Validate explicit arguments before applying defaults or admitting a job.

use std::collections::BTreeMap;

use runvil_types::ModelRole;
use serde_json::{Map, Value};

use super::{Operation, OperationOption, OptionKind};
use crate::{RoleAssignment, RoleBindingSpec};
use serde::Deserialize as _;

impl Operation {
    /// Check explicit arguments without opening files or consulting daemon state.
    ///
    /// # Errors
    /// Returns a field-specific correction for an unknown, missing, malformed
    /// or inapplicable argument, or conflicting selectors.
    pub fn validate(&self, args: &Map<String, Value>) -> Result<(), String> {
        self.validate_and_normalize_roles(args).map(drop)
    }

    /// Validate all arguments and return the submitted role assignments before
    /// applying defaults or resolving models. Omitted roles yield an empty map.
    ///
    /// # Errors
    /// Returns the same argument corrections as [`Self::validate`].
    pub fn validate_and_normalize_roles(
        &self,
        args: &Map<String, Value>,
    ) -> Result<BTreeMap<String, RoleAssignment>, String> {
        let mut roles = BTreeMap::new();
        for (name, value) in args {
            let option = self.option(name).ok_or_else(|| unknown(self.name, name))?;
            option.validate_value(value, &mut roles)?;
        }
        for option in &self.options {
            if option.required && !args.contains_key(option.name) {
                return Err(format!(
                    "{} requires {}. {}",
                    self.name, option.name, option.help
                ));
            }
        }
        if self.name != "run" && args.get("journal").and_then(Value::as_str) == Some(":memory:") {
            return Err(
                "Use the recorded journal path. A memory-only run cannot be reopened.".into(),
            );
        }
        match self.name {
            "check" | "describe" | "run" | "replay" => validate_prompt(self.name, args),
            "inspect" => validate_inspect(args),
            "get-job" if args.contains_key("job_id") == args.contains_key("retry_key") => {
                Err("Pass exactly one of job_id or retry_key.".into())
            }
            "models"
                if args.contains_key("provider")
                    && args.get("discover") == Some(&Value::Bool(false)) =>
            {
                Err("provider filters live discovery. Enable discover or omit provider.".into())
            }
            _ => Ok(()),
        }?;
        Ok(roles)
    }
}

fn unknown(operation: &str, name: &str) -> String {
    let hint = match (operation, name) {
        ("inspect", "view") => "Combine flags such as manifest and rounds instead of view.",
        ("inspect", "job_id" | "retry_key" | "wait_seconds") => "Use get-job to read a job.",
        ("inspect", "dump_store" | "directory") => "Use export to write recorded files.",
        ("replay", "source") => "Use prompt for edited sources, or omit it to replay the archive.",
        ("replay", "until_seq") => "Use until_record for a record cutoff.",
        ("run" | "replay", "effect") => "Set step to effect or section.",
        ("run" | "replay", "timeout") => "Use timeout_seconds for the execution limit.",
        ("get-workspace" | "close", "workspace") => "Use the workspace_id returned by open.",
        (_, "no_keyring") => "Configure credential policy at startup.",
        _ => "Check the operation's arguments with doc.",
    };
    format!("Unknown argument {name} for {operation}. {hint}")
}

impl OperationOption {
    fn validate_value(
        &self,
        value: &Value,
        roles: &mut BTreeMap<String, RoleAssignment>,
    ) -> Result<(), String> {
        let invalid = |expected: &str| format!("{} must be {expected}.", self.name);
        match self.kind {
            OptionKind::Text if !nonblank(value) => Err(invalid("a nonblank string")),
            OptionKind::Strings if !value.as_array().is_some_and(|v| v.iter().all(nonblank)) => {
                Err(invalid("an array of nonblank strings"))
            }
            OptionKind::Choice(values) if !value.as_str().is_some_and(|v| values.contains(&v)) => {
                Err(invalid(&values.join(" or ")))
            }
            OptionKind::Uuid if !value.as_str().is_some_and(uuid_shape) => Err(invalid(
                "a private random UUID in 8-4-4-4-12 hexadecimal form",
            )),
            OptionKind::Input if !value.is_string() && !value.is_object() => {
                Err(invalid("text or an object"))
            }
            OptionKind::Roles => {
                let bindings = value
                    .as_object()
                    .ok_or_else(|| invalid("a role-to-model object"))?;
                *roles = normalize_roles(bindings)?;
                Ok(())
            }
            OptionKind::Boolean { .. } if !value.is_boolean() => {
                Err(invalid("a boolean (true or false)"))
            }
            OptionKind::Integer { min, max, .. }
                if !value.as_u64().is_some_and(|v| (min..=max).contains(&v)) =>
            {
                Err(invalid(&format!("an integer from {min} to {max}")))
            }
            _ => Ok(()),
        }
    }
}

fn nonblank(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.trim().is_empty())
}

fn uuid_shape(key: &str) -> bool {
    key.len() == 36
        && key.bytes().enumerate().all(|(i, byte)| match i {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// Canonicalize role names and validate role binding targets/options for a run or replay.
///
/// # Errors
/// Rejects malformed or duplicate normalized roles, missing or blank targets,
/// and invalid per-binding invocation options.
pub fn normalize_roles(
    roles: &Map<String, Value>,
) -> Result<BTreeMap<String, RoleAssignment>, String> {
    let mut result = BTreeMap::new();
    for (name, value) in roles {
        let canonical = name.trim().to_ascii_lowercase();
        let role = ModelRole::new(canonical).map_err(|_| {
            format!(
                "Invalid role `{name}` in roles: use 1 to 64 lowercase ASCII characters matching [a-z][a-z0-9_-]{{0,63}} (or default)."
            )
        })?;
        let spec = match value {
            Value::Array(_) if role.is_default() => {
                return Err("default requires a scalar model".into());
            }
            Value::Array(members) => RoleAssignment::List(
                members
                    .iter()
                    .enumerate()
                    .map(|(i, item)| {
                        RoleBindingSpec::deserialize(item)
                            .map_err(|err| format!("Invalid binding for {role}[{}]: {err}", i + 1))
                    })
                    .collect::<Result<_, _>>()?,
            ),
            _ => RoleAssignment::Scalar(
                RoleBindingSpec::deserialize(value)
                    .map_err(|err| format!("Invalid binding for role `{role}`: {err}"))?,
            ),
        };
        if result.insert(role.as_str().to_owned(), spec).is_some() {
            return Err(format!("Specify the {} role only once.", role.as_str()));
        }
    }
    Ok(result)
}

fn validate_prompt(operation: &str, args: &Map<String, Value>) -> Result<(), String> {
    let prompt = args.contains_key("prompt");
    let source = args.contains_key("source");
    if operation != "replay" && prompt == source {
        return Err("Pass exactly one of prompt or source.".into());
    }
    if args.contains_key("workspace") && args.contains_key("workspace_id") {
        return Err("Choose a workspace directory or a workspace_id, not both.".into());
    }
    let workspace = args.contains_key("workspace") || args.contains_key("workspace_id");
    if source && workspace {
        return Err(
            "Use source alone or select a prompt by name with workspace or workspace_id.".into(),
        );
    }
    if args.contains_key("include_dirs") && (!prompt || workspace) {
        return Err("include_dirs requires a standalone prompt file.".into());
    }
    if args.get("trace").and_then(Value::as_str) == Some("-") {
        return Err("trace requires a file path. Streaming to stderr is local to the CLI.".into());
    }
    if operation == "replay" {
        let section = exclusive(args, &["until_before", "until_after", "until_record"])?
            && !args.contains_key("until_record");
        if !section && (args.contains_key("until_task") || args.contains_key("occurrence")) {
            return Err("until_task and occurrence require until_before or until_after.".into());
        }
    }
    if !exclusive(args, &["stop_before", "stop_after", "step"])? && args.contains_key("task") {
        return Err("task requires stop_before, stop_after or step.".into());
    }
    Ok(())
}

/// A valid group has either zero or one selected member.
fn exclusive(args: &Map<String, Value>, names: &[&str]) -> Result<bool, String> {
    match names
        .iter()
        .filter(|name| args.contains_key(**name))
        .count()
    {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(format!("Choose at most one of {}.", names.join(", "))),
    }
}

fn validate_inspect(args: &Map<String, Value>) -> Result<(), String> {
    let enabled = |name: &str| args.get(name) == Some(&Value::Bool(true));
    for (all, single) in [
        ("sources", "source"),
        ("store", "read_store"),
        ("vfs", "read_vfs"),
    ] {
        if enabled(all) && args.contains_key(single) {
            return Err(format!("Choose {all} or {single}, not both."));
        }
    }
    let range = args.contains_key("from_seq") || args.contains_key("limit");
    let tail = args.contains_key("tail");
    if range && tail {
        return Err("Choose tail or a forward window with from_seq and limit.".into());
    }
    let windowed = ["events", "effects", "rounds", "details"]
        .into_iter()
        .any(enabled);
    if (range || tail) && !windowed {
        return Err("from_seq, limit and tail require events, effects, rounds or details.".into());
    }
    if args.contains_key("max_bytes")
        && !windowed
        && !["manifest", "sources", "store", "vfs"]
            .into_iter()
            .any(enabled)
        && !["source", "read_store", "read_vfs"]
            .iter()
            .any(|key| args.contains_key(*key))
    {
        return Err("max_bytes requires a file, source, manifest or record preview.".into());
    }
    Ok(())
}
