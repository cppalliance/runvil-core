//! Project catalog arguments into shell syntax. Only explicit arguments go
//! over the wire: defaults such as occurrence apply only to some selectors.

use std::{fs, io, path};

use agent_host::{InputSource, Operation, OperationOption, OptionKind};
use clap::builder::PossibleValuesParser;
use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use serde_json::{Map, Value, json};

use super::{CliError, ErrorFormat, parse_input_file, parse_role_spec, role_bindings};

#[cfg(test)]
mod tests;

#[derive(Debug, PartialEq)]
pub(crate) struct DaemonArgs {
    pub(crate) verb: &'static str,
    pub(crate) arguments: Map<String, Value>,
    pub(crate) json: bool,
    pub(crate) error_format: ErrorFormat,
}

pub(super) fn command() -> Command {
    Command::new("daemon")
        .about("Call a tool on the shared Runvil daemon. Use service to manage it.")
        .subcommand_required(true)
        .subcommands(agent_host::operations().iter().map(verb))
}

fn verb(op: &Operation) -> Command {
    let mut cmd = Command::new(op.name)
        .about(op.description)
        .args(op.options.iter().map(argument))
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the daemon's structured result as JSON"),
        )
        .arg(
            Arg::new("error_format")
                .long("error-format")
                .value_parser(value_parser!(ErrorFormat))
                .default_value("text")
                .help("Diagnostic format on stderr"),
        );
    if op.option("prompt").is_some() {
        cmd = cmd.arg(
            Arg::new("prompt_flag")
                .long("prompt")
                .value_name("PROMPT")
                .conflicts_with("prompt")
                .help("Use this prompt instead of a positional prompt"),
        );
    }
    if op.option("input").is_some() {
        cmd = cmd.arg(
            Arg::new("input_file")
                .long("input-file")
                .value_name("PATH")
                .value_parser(parse_input_file)
                .conflicts_with("input")
                .help("Read a UTF-8 JSON object here, or use - for stdin"),
        );
    }
    cmd
}

fn argument(option: &OperationOption) -> Arg {
    let name = option.name;
    let mut arg = Arg::new(name)
        .help(option.help)
        .required(option.required)
        .value_name(name.to_ascii_uppercase());
    let positional = option.is_shell_positional();
    if !positional {
        arg = arg.long(name.replace('_', "-"));
    }
    if let Some(default) = option.default_value() {
        arg = arg.default_value(default.to_string());
    }
    arg = match option.kind {
        OptionKind::Boolean { default } => arg
            .value_parser(value_parser!(bool))
            .num_args(0..=1)
            .require_equals(!default)
            .default_missing_value("true"),
        OptionKind::Integer { min, max, .. } => {
            arg.value_parser(value_parser!(u64).range(min..=max))
        }
        OptionKind::Choice(values) => {
            arg.value_parser(PossibleValuesParser::new(values.iter().copied()))
        }
        OptionKind::Roles => arg
            .action(ArgAction::Append)
            .visible_alias("role")
            .value_name("ROLE=SPEC")
            .value_parser(parse_role_spec),
        OptionKind::Strings if positional => arg.num_args(1..).value_name("TOPIC"),
        OptionKind::Strings => arg.action(ArgAction::Append),
        OptionKind::Input | OptionKind::Uuid | OptionKind::Text => arg,
    };
    match name {
        "include_dirs" => arg
            .visible_aliases(["include-dir", "prompts-dir"])
            .value_name("DIR"),
        "timeout_seconds" => arg.visible_alias("timeout"),
        "output" => arg.short('o'),
        "source" | "input" => arg.allow_hyphen_values(true),
        _ => arg,
    }
}

pub(super) fn parse(matches: &ArgMatches) -> Result<DaemonArgs, CliError> {
    let Some((op, args)) = matches
        .subcommand()
        .and_then(|(name, args)| agent_host::operation(name).map(|op| (op, args)))
    else {
        unreachable!("daemon requires a catalog subcommand");
    };
    let error_format = args
        .get_one::<ErrorFormat>("error_format")
        .copied()
        .unwrap_or_default();
    let arguments = arguments(op, args).map_err(|message| CliError {
        message,
        fix: format!(
            "See `runvil daemon {} --help` for valid arguments.",
            op.name
        ),
        error_format,
    })?;
    Ok(DaemonArgs {
        verb: op.name,
        arguments,
        json: args.get_flag("json"),
        error_format,
    })
}

fn arguments(op: &Operation, args: &ArgMatches) -> Result<Map<String, Value>, String> {
    let mut values = Map::new();
    for option in &op.options {
        if args.value_source(option.name) == Some(ValueSource::CommandLine) {
            values.insert(option.name.into(), argument_value(args, option)?);
        }
    }
    if op.option("prompt").is_some()
        && let Some(prompt) = args.get_one::<String>("prompt_flag")
    {
        values.insert("prompt".into(), Value::String(prompt.clone()));
    }
    // Reject invalid selectors before blocking on stdin or contacting the daemon.
    op.validate(&values)?;
    if op.option("input").is_some() || op.option("source").is_some() {
        let input_file = op
            .option("input")
            .and_then(|_| args.get_one::<InputSource>("input_file"));
        resolve_input(&mut values, input_file, op, io::stdin())?;
    }
    resolve_paths(&mut values)?;
    Ok(values)
}

fn argument_value(args: &ArgMatches, option: &OperationOption) -> Result<Value, String> {
    let name = option.name;
    let value = match option.kind {
        OptionKind::Boolean { .. } => args.get_one::<bool>(name).copied().map(Value::Bool),
        OptionKind::Integer { .. } => args.get_one::<u64>(name).copied().map(Value::from),
        OptionKind::Strings => args
            .get_many::<String>(name)
            .map(|items| Value::Array(items.cloned().map(Value::String).collect())),
        OptionKind::Roles => {
            let roles = args
                .get_many::<(String, Value)>(name)
                .into_iter()
                .flatten()
                .cloned();
            Some(json!(role_bindings(roles.collect())?))
        }
        OptionKind::Input => args.get_one::<String>(name).map(|text| {
            serde_json::from_str::<Map<String, Value>>(text)
                .map_or_else(|_| Value::String(text.clone()), Value::Object)
        }),
        OptionKind::Choice(_) | OptionKind::Text | OptionKind::Uuid => {
            args.get_one::<String>(name).cloned().map(Value::String)
        }
    };
    value.ok_or_else(|| format!("Missing value for {name}."))
}

fn resolve_input(
    values: &mut Map<String, Value>,
    input: Option<&InputSource>,
    op: &Operation,
    mut stdin: impl io::Read,
) -> Result<(), String> {
    if values.get("prompt").and_then(Value::as_str) == Some("-") {
        if op.option("source").is_none()
            || input == Some(&InputSource::Stdin)
            || ["workspace", "workspace_id", "include_dirs"]
                .iter()
                .any(|k| values.contains_key(*k))
        {
            return Err(
                "A stdin prompt needs a standalone check or run and exclusive use of stdin.".into(),
            );
        }
        let source = io::read_to_string(&mut stdin)
            .map_err(|e| format!("Cannot read a UTF-8 prompt from stdin: {e}"))?;
        values.remove("prompt");
        values.insert("source".into(), Value::String(source));
    }
    let raw = match input {
        Some(InputSource::Stdin) => io::read_to_string(stdin),
        Some(InputSource::File(path)) => fs::read_to_string(path),
        Some(InputSource::Inline(_)) => unreachable!("input-file takes a file or stdin"),
        None => return Ok(()),
    }
    .map_err(|e| format!("Cannot read --input-file: {e}"))?;
    let object = serde_json::from_str::<Map<String, Value>>(&raw)
        .map_err(|e| format!("Expected a JSON object in --input-file: {e}"))?;
    values.insert("input".into(), Value::Object(object));
    Ok(())
}

fn resolve_paths(values: &mut Map<String, Value>) -> Result<(), String> {
    // The daemon may have started in another shell. Absolutize workdir first
    // so relative prompt/journal/output paths match daemon-side resolution.
    // Never absolutize workspace names, archived paths, or add an implicit disk grant.
    let base = if let Some(workdir) = values.get_mut("workdir") {
        absolute(workdir, None)?;
        workdir.as_str().map(path::PathBuf::from)
    } else {
        None
    };
    let workspace = values.contains_key("workspace") || values.contains_key("workspace_id");
    for (name, value) in values {
        match name.as_str() {
            "prompt" if workspace => {}
            "journal" if value.as_str() == Some(":memory:") => {}
            "workspace" | "directory" => absolute(value, None)?,
            "prompt" | "journal" | "output" | "trace" | "dump_store" => {
                absolute(value, base.as_deref())?;
            }
            "include_dirs" => {
                if let Value::Array(dirs) = value {
                    for dir in dirs {
                        absolute(dir, base.as_deref())?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn absolute(value: &mut Value, base: Option<&path::Path>) -> Result<(), String> {
    let Value::String(text) = value else {
        unreachable!("catalog path values are strings");
    };
    let raw = path::Path::new(text.as_str());
    let resolved = if raw.is_absolute() {
        raw.to_path_buf()
    } else if let Some(dir) = base {
        dir.join(raw)
    } else {
        path::absolute(raw)
            .map_err(|e| format!("Cannot resolve the path from this directory: {e}"))?
    };
    *text = resolved
        .into_os_string()
        .into_string()
        .map_err(|_| String::from("The resolved path must be UTF-8."))?;
    Ok(())
}
