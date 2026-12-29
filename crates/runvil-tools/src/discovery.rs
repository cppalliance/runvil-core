//! Discovery tool generation (`GetDynamicTools`, `CallDynamicTool`), regex
//! search, description truncation, and dynamic target resolution.

use std::borrow::Cow;
use std::sync::Arc;

use regex::{Regex, RegexBuilder};
use runvil_types::{Error, ErrorCode, ToolCall, ToolExecutor, ToolOutput, make_failure_error};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{BoundTool, DiscoveryReply, DiscoveryTool, Invocation, OfferMode, Resolution, ToolSet};

/// The most Dynamic Set wire names `GetDynamicTools`'s description lists.
pub const LISTED_NAMES: usize = 100;

/// The longest `pattern` a `GetDynamicTools` search compiles, in characters.
pub const PATTERN_LIMIT: usize = 256;

/// Compiled NFA and DFA size ceiling for `GetDynamicTools` pattern searches.
pub const REGEX_SIZE_LIMIT: usize = 256 * 1024;

/// The longest description a multi-tool search result keeps whole, in
/// characters.
pub const DESCRIPTION_LIMIT: usize = 200;

/// One Dynamic Set tool as a `GetDynamicTools` answer shows it.
#[derive(Debug, Serialize)]
struct Listed<'a> {
    tool: &'a str,
    description: Cow<'a, str>,
    #[serde(rename = "inputSchema", skip_serializing_if = "Option::is_none")]
    input_schema: Option<&'a Value>,
}

/// Builds both discovery tools in the order they join the Static Set for a
/// non-empty `dynamic_set`.
pub(crate) fn discovery_tools(dynamic_set: &[BoundTool]) -> Vec<BoundTool> {
    let mut names: Vec<&str> = dynamic_set.iter().map(BoundTool::wire_name).collect();
    names.sort_unstable();
    let search_name = DiscoveryTool::Search.wire_name();
    let call_name = DiscoveryTool::Call.wire_name();
    let shown = names[..names.len().min(LISTED_NAMES)].join(", ");
    let listed = if names.len() > LISTED_NAMES {
        let more = names.len() - LISTED_NAMES;
        format!("{shown}, and {more} more; call {search_name} to search")
    } else {
        shown
    };
    DiscoveryTool::ALL
        .into_iter()
        .map(|tool| {
            let (description, parameters) = match tool {
                DiscoveryTool::Search => (
                    format!(
                        "Lists and searches the dynamic tools, which {call_name} calls: pass \
                         toolName for one tool's description and input schema, pattern for a \
                         regex search of their names, or neither to list them all ({listed})"
                    ),
                    json!({
                        "type": "object",
                        "properties": {
                            "toolName": {
                                "type": "string",
                                "description": "A dynamic tool's name, for its description and input schema."
                            },
                            "pattern": {
                                "type": "string",
                                "description": format!(
                                    "A regex of at most {PATTERN_LIMIT} characters matched against dynamic tool \
                                     names; (?i) makes it case-insensitive."
                                )
                            }
                        }
                    }),
                ),
                DiscoveryTool::Call => (
                    format!(
                        "Calls a dynamic tool: pass its name from {search_name} as toolName and \
                         its arguments as arguments."
                    ),
                    json!({
                        "type": "object",
                        "properties": {
                            "toolName": {
                                "type": "string",
                                "description": format!("The dynamic tool's name, from {search_name}.")
                            },
                            "arguments": {
                                "type": "object",
                                "description": "The tool's arguments, as its input schema describes them."
                            }
                        },
                        "required": ["toolName"]
                    }),
                ),
            };
            let id = tool.tool_id();
            let info = id
                .clone()
                .into_tool_info(description, parameters)
                .with_wire_name(tool.wire_name());
            BoundTool::new(tool.wire_name().to_owned(), id, Arc::new(info))
        })
        .collect()
}

/// Evaluates one `GetDynamicTools` call against `tools`.
pub(crate) fn search(
    tools: &ToolSet,
    call: &ToolCall,
    binding: &BoundTool,
) -> Result<DiscoveryReply, Error> {
    let tool = DiscoveryTool::Search.wire_name();
    let refused = |refusal: String| {
        Ok(DiscoveryReply {
            call_id: call.id.clone(),
            binding: binding.clone(),
            counted_id: DiscoveryTool::Search.id(),
            output: ToolOutput::trusted(refusal),
            is_error: true,
        })
    };
    let listed_reply = |text: String| DiscoveryReply {
        call_id: call.id.clone(),
        binding: binding.clone(),
        counted_id: DiscoveryTool::Search.id(),
        output: ToolOutput::untrusted(text),
        is_error: false,
    };

    match text_arg(tool, &call.arguments, "toolName") {
        Err(refusal) => return refused(refusal),
        Ok(Some(name)) => {
            return match dynamic_target_by_name(tool, tools, name) {
                Ok(target) => listing(&Listed {
                    tool: target.wire_name(),
                    description: Cow::Borrowed(target.description()),
                    input_schema: Some(target.schema()),
                })
                .map(listed_reply),
                Err(refusal) => refused(refusal),
            };
        }
        Ok(None) => {}
    }

    let pattern = match text_arg(tool, &call.arguments, "pattern") {
        Err(refusal) => return refused(refusal),
        Ok(None) => None,
        Ok(Some(pattern)) => match compiled(pattern) {
            Ok(regex) => Some(regex),
            Err(refusal) => return refused(refusal),
        },
    };
    let found: Vec<Listed<'_>> = tools
        .dynamic_set()
        .iter()
        .filter(|bound| {
            pattern
                .as_ref()
                .is_none_or(|regex| regex.is_match(bound.wire_name()))
        })
        .map(|bound| Listed {
            tool: bound.wire_name(),
            description: cut(bound.description()),
            input_schema: None,
        })
        .collect();
    listing(&found).map(listed_reply)
}

/// Evaluates one `CallDynamicTool` call against `tools`.
pub(crate) fn reach(tools: &ToolSet, mut call: ToolCall, binding: &BoundTool) -> Resolution {
    let tool = DiscoveryTool::Call.wire_name();
    let target = match text_arg(tool, &call.arguments, "toolName") {
        Ok(Some(name)) => dynamic_target_by_name(tool, tools, name).cloned(),
        Ok(None) => Err(format!(
            "{tool}: toolName is required; pass a name from {search}",
            search = DiscoveryTool::Search.wire_name(),
        )),
        Err(refusal) => Err(refusal),
    };
    let target = match target {
        Ok(target) => target,
        Err(refusal) => {
            return Resolution::Reply(DiscoveryReply {
                call_id: call.id,
                binding: binding.clone(),
                counted_id: DiscoveryTool::Call.id(),
                output: ToolOutput::trusted(refusal),
                is_error: true,
            });
        }
    };
    match call.arguments.remove("arguments") {
        None => Resolution::Invoke(Invocation {
            call: ToolCall {
                id: call.id,
                name: target.wire_name().to_owned(),
                arguments: Map::new(),
                executor: ToolExecutor::Client,
            },
            binding: target,
        }),
        Some(Value::Object(inner)) => Resolution::Invoke(Invocation {
            call: ToolCall {
                id: call.id,
                name: target.wire_name().to_owned(),
                arguments: inner,
                executor: ToolExecutor::Client,
            },
            binding: target,
        }),
        Some(other) => Resolution::Reply(DiscoveryReply {
            call_id: call.id,
            binding: binding.clone(),
            counted_id: DiscoveryTool::Call.id(),
            output: ToolOutput::trusted(format!(
                "{tool}: arguments must be an object of the tool's arguments, got {}",
                json_kind(&other)
            )),
            is_error: true,
        }),
    }
}

fn text_arg<'a>(
    tool: &str,
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(other) => Err(format!(
            "{tool}: {key} must be a string, got {}",
            json_kind(other)
        )),
    }
}

fn dynamic_target_by_name<'a>(
    tool: &str,
    tools: &'a ToolSet,
    name: &str,
) -> Result<&'a BoundTool, String> {
    match tools.binding(name) {
        Some((bound, OfferMode::Dynamic)) => Ok(bound),
        Some((_, OfferMode::Static)) => Err(format!(
            "{tool}: {name:?} is in your tool list, not a dynamic tool; call it directly"
        )),
        None => Err(format!(
            "{tool}: no dynamic tool is named {name:?}; call {search} with a pattern or \
             no arguments to find the names",
            search = DiscoveryTool::Search.wire_name(),
        )),
    }
}

fn compiled(pattern: &str) -> Result<Regex, String> {
    let tool = DiscoveryTool::Search.wire_name();
    let length = pattern.chars().count();
    if length > PATTERN_LIMIT {
        return Err(format!(
            "{tool}: pattern is {length} characters, over the limit of \
             {PATTERN_LIMIT}; shorten it"
        ));
    }
    RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
        // lint-allow(flattened-error): formats a concise single-line regex error string for the model
        .map_err(|error| {
            let report = error.to_string();
            let reason = report.lines().next_back().unwrap_or_default().trim();
            let reason = reason
                .strip_prefix("error: ")
                .unwrap_or(reason)
                .trim_end_matches('.');
            format!(
                "{tool}: pattern {pattern:?} is not a valid regex: {reason}; fix it, or \
                 omit it to list every tool"
            )
        })
}

fn cut(description: &str) -> Cow<'_, str> {
    match description.char_indices().nth(DESCRIPTION_LIMIT) {
        Some((end, _)) => Cow::Owned(format!("{}... [truncated]", &description[..end])),
        None => Cow::Borrowed(description),
    }
}

fn listing(listed: &impl Serialize) -> Result<String, Error> {
    serde_json::to_string(listed).map_err(|cause| {
        make_failure_error(
            ErrorCode::Internal,
            "a discovery listing failed to serialize",
        )
        .with_cause(&cause)
    })
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
