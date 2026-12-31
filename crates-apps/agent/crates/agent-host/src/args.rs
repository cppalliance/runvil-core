//! Prompt `args:` input resolution from inline text, files, or `stdin`.

use std::fmt::Write as _;
use std::io::{self, Read};
use std::num::NonZeroU32;
use std::path::PathBuf;

use runvil_harness::Prompt;
use runvil_types::{Error, ErrorCode, ErrorFact, SourceSpan, make_failure_error, with_fact};
use serde_json::{Map, Value};

use crate::discovery::read_utf8_file;

const ABOVE_INTEGERS: f64 = 9_223_372_036_854_775_808.0;

/// Prompt input source configured by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputSource {
    /// Short inline text or inline JSON object (`--input`).
    Inline(String),
    /// UTF-8 JSON object file (`--input-file <PATH>`).
    File(PathBuf),
    /// UTF-8 JSON object read from standard input (`--input-file -`).
    Stdin,
}

/// Policy when no explicit input argument is supplied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OmittedArgsPolicy {
    /// Enforce required fields on `{}` (live execution).
    Validate,
    /// Accept `{}` without checking required fields (`--check` without `--input`).
    AllowEmpty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgsOrigin {
    InlineText,
    JsonObject,
}

#[derive(Debug)]
struct Mismatch {
    reason: &'static str,
    name: String,
    detail: String,
}

#[derive(Debug)]
enum IntMismatch {
    NotInteger(&'static str),
    Float,
    OutOfRange(String),
}

pub(crate) fn resolve_args(
    prompt: &Prompt,
    input: Option<&InputSource>,
    omitted_policy: OmittedArgsPolicy,
) -> Result<String, Error> {
    // Only lock process stdin when the caller explicitly requested stdin input;
    // locking eagerly deadlocks in-process stdio MCP servers whose transport
    // holds a blocking read on stdin while executing a tool call.
    if matches!(input, Some(InputSource::Stdin)) {
        resolve_args_from(prompt, input, omitted_policy, io::stdin().lock())
    } else {
        resolve_args_from(prompt, input, omitted_policy, io::empty())
    }
}

fn resolve_args_from(
    prompt: &Prompt,
    input: Option<&InputSource>,
    omitted_policy: OmittedArgsPolicy,
    stdin: impl Read,
) -> Result<String, Error> {
    let schema = prompt.tool_info().input_schema();
    match input {
        None => {
            if omitted_policy == OmittedArgsPolicy::Validate {
                let empty = Value::Object(Map::new());
                validate_object(schema, &empty, ArgsOrigin::JsonObject)?;
            }
            Ok(String::from("{}"))
        }
        Some(InputSource::Inline(text)) => {
            if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(text) {
                let value = Value::Object(object);
                validate_object(schema, &value, ArgsOrigin::JsonObject)?;
                return Ok(value.to_string());
            }
            let field = select_input_field(schema);
            let mut object = Map::new();
            object.insert(field, Value::String(text.clone()));
            let value = Value::Object(object);
            validate_object(schema, &value, ArgsOrigin::InlineText)?;
            Ok(value.to_string())
        }
        Some(InputSource::File(path)) => {
            let raw = read_utf8_file(path, "input file", "input_file")?;
            let parsed = parse_json_object(&raw, &path.to_string_lossy())?;
            validate_object(schema, &parsed, ArgsOrigin::JsonObject)?;
            Ok(parsed.to_string())
        }
        Some(InputSource::Stdin) => {
            let raw = read_stdin(stdin)?;
            let parsed = parse_json_object(&raw, "<stdin>")?;
            validate_object(schema, &parsed, ArgsOrigin::JsonObject)?;
            Ok(parsed.to_string())
        }
    }
}

fn read_stdin(mut reader: impl Read) -> Result<String, Error> {
    io::read_to_string(&mut reader).map_err(|error| {
        let (code, msg) = if error.kind() == io::ErrorKind::InvalidData {
            (
                ErrorCode::NotUtf8,
                format!("stdin is not valid UTF-8: {error}"),
            )
        } else {
            (
                ErrorCode::Io,
                format!("cannot read JSON from stdin: {error}"),
            )
        };
        let err = make_failure_error(code, msg);
        with_fact(err, ErrorFact::Reason, "stdin")
    })
}

fn parse_json_object(raw: &str, source_name: &str) -> Result<Value, Error> {
    let parsed = serde_json::from_str::<Value>(raw).map_err(|error| {
        let line = u32::try_from(error.line()).unwrap_or(1).max(1);
        let column = u32::try_from(error.column()).unwrap_or(1).max(1);
        let line_nz = NonZeroU32::new(line).unwrap_or(NonZeroU32::MIN);
        let col_nz = NonZeroU32::new(column).unwrap_or(NonZeroU32::MIN);
        let mut err = make_failure_error(
            ErrorCode::InvalidValue,
            format!("invalid JSON in {source_name}: {error}"),
        );
        err.at = SourceSpan::new(
            source_name,
            line_nz,
            col_nz,
            line_nz,
            col_nz.saturating_add(1),
        );
        if let Some(snippet) = nth_line(raw, line) {
            err = with_fact(err, ErrorFact::Anchor, snippet);
        }
        let err = with_fact(err, ErrorFact::Path, source_name);
        with_fact(err, ErrorFact::Reason, "invalid_json")
    })?;

    if !parsed.is_object() {
        let err = make_failure_error(
            ErrorCode::ArgsInvalid,
            format!(
                "prompt arguments in {source_name} must be a JSON object, got {}",
                json_kind(&parsed)
            ),
        );
        let err = with_fact(err, ErrorFact::Path, source_name);
        return Err(with_fact(err, ErrorFact::Reason, "not_an_object"));
    }

    Ok(parsed)
}

fn nth_line(text: &str, line_number: u32) -> Option<String> {
    let index = usize::try_from(line_number.checked_sub(1)?).ok()?;
    text.lines()
        .nth(index)
        .map(|line| line.trim_end_matches('\r').to_owned())
}

fn select_input_field(schema: &Value) -> String {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return String::from("text");
    };
    let required = required_names(schema);
    let is_string_property = |name: &str| {
        properties
            .get(name)
            .and_then(|node| node.get("type"))
            .and_then(Value::as_str)
            == Some("string")
    };

    if required.len() == 1 && is_string_property(required[0]) {
        return required[0].to_owned();
    }
    if properties.len() == 1
        && let Some((only_name, _)) = properties.iter().next()
        && is_string_property(only_name)
    {
        return only_name.clone();
    }
    if required.is_empty() {
        if is_string_property("text") {
            return String::from("text");
        }
        let mut string_iter = properties
            .iter()
            .filter(|(_, node)| node.get("type").and_then(Value::as_str) == Some("string"))
            .map(|(name, _)| name.as_str());
        if let (Some(only), None) = (string_iter.next(), string_iter.next()) {
            return only.to_owned();
        }
    }

    String::from("text")
}

fn required_names(schema: &Value) -> Vec<&str> {
    let Some(items) = schema.get("required").and_then(Value::as_array) else {
        return Vec::new();
    };
    items.iter().filter_map(Value::as_str).collect()
}

fn validate_object(schema: &Value, value: &Value, origin: ArgsOrigin) -> Result<(), Error> {
    let mut path = String::new();
    validate_node(schema, value, &mut path).map_err(|mismatch| {
        let mut err = make_failure_error(
            ErrorCode::ArgsInvalid,
            format!("argument `{}` {}", mismatch.name, mismatch.detail),
        );
        err = with_fact(err, ErrorFact::Reason, mismatch.reason);
        if !mismatch.name.is_empty() {
            err = with_fact(err, ErrorFact::Name, mismatch.name);
        }
        if origin == ArgsOrigin::InlineText {
            err = with_fact(err, ErrorFact::Rule, "inline_text");
        }
        err
    })
}

fn validate_node(schema: &Value, value: &Value, path: &mut String) -> Result<(), Mismatch> {
    let Some(kind) = schema.get("type").and_then(Value::as_str) else {
        return Ok(());
    };
    match kind {
        "string" => validate_string_node(schema, value, path),
        "boolean" if value.is_boolean() => Ok(()),
        "boolean" => Err(wrong_type(path, "a boolean", value)),
        "number" if value.is_number() => Ok(()),
        "number" => Err(wrong_type(path, "a number", value)),
        "integer" => validate_integer_node(schema, value, path),
        "array" => validate_array_node(schema, value, path),
        "object" => {
            let Some(fields) = value.as_object() else {
                return Err(wrong_type(path, "an object", value));
            };
            validate_object_fields(schema, fields, path)
        }
        _ => Ok(()),
    }
}

fn validate_string_node(schema: &Value, value: &Value, path: &str) -> Result<(), Mismatch> {
    let Some(text) = value.as_str() else {
        return Err(wrong_type(path, "a string", value));
    };
    if let Some(choices) = schema.get("enum").and_then(Value::as_array) {
        let allowed: Vec<&str> = choices.iter().filter_map(Value::as_str).collect();
        if !allowed.contains(&text) {
            let formatted = allowed
                .iter()
                .map(|choice| format!("{choice:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(Mismatch {
                reason: "enum",
                name: path.to_owned(),
                detail: format!("must be one of {formatted}, got {text:?}"),
            });
        }
    }
    Ok(())
}

fn validate_integer_node(schema: &Value, value: &Value, path: &str) -> Result<(), Mismatch> {
    let integer = whole_i64(value).map_err(|err| Mismatch {
        reason: "type",
        name: path.to_owned(),
        detail: match err {
            IntMismatch::NotInteger(got) => format!("must be an integer, got {got}"),
            IntMismatch::Float => String::from("must be an integer, got number"),
            IntMismatch::OutOfRange(raw) => {
                format!("must be an integer that fits in 64 bits, got {raw}")
            }
        },
    })?;
    if let Some(choices) = schema.get("enum").and_then(Value::as_array) {
        let allowed: Vec<i64> = choices.iter().filter_map(Value::as_i64).collect();
        if !allowed.contains(&integer) {
            let formatted = allowed
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(Mismatch {
                reason: "enum",
                name: path.to_owned(),
                detail: format!("must be one of {formatted}, got {integer}"),
            });
        }
    }
    Ok(())
}

fn validate_array_node(schema: &Value, value: &Value, path: &mut String) -> Result<(), Mismatch> {
    let Some(items) = value.as_array() else {
        return Err(wrong_type(path, "an array", value));
    };
    let Some(item_schema) = schema.get("items") else {
        return Ok(());
    };
    let prev = path.len();
    for (idx, item) in items.iter().enumerate() {
        let _ = write!(path, "[{idx}]");
        validate_node(item_schema, item, path)?;
        path.truncate(prev);
    }
    Ok(())
}

fn validate_object_fields(
    schema: &Value,
    fields: &Map<String, Value>,
    path: &mut String,
) -> Result<(), Mismatch> {
    let properties = schema.get("properties").and_then(Value::as_object);
    let required = required_names(schema);
    let allow_additional = schema
        .get("additionalProperties")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let prev = path.len();
    if let Some(properties) = properties {
        for (field, field_schema) in properties {
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(field);
            let is_required = required.contains(&field.as_str());
            let has_default = field_schema.get("default").is_some();

            match fields.get(field) {
                Some(Value::Null) if !is_required => {}
                Some(Value::Null) => {
                    return Err(Mismatch {
                        reason: "required",
                        name: path.clone(),
                        detail: String::from("is required, got null"),
                    });
                }
                Some(value) => validate_node(field_schema, value, path)?,
                None if is_required && !has_default => {
                    return Err(Mismatch {
                        reason: "required",
                        name: path.clone(),
                        detail: String::from("is required"),
                    });
                }
                None => {}
            }
            path.truncate(prev);
        }
    }

    if !allow_additional {
        check_undeclared_fields(properties, fields, path)?;
    }
    Ok(())
}

fn check_undeclared_fields(
    properties: Option<&Map<String, Value>>,
    fields: &Map<String, Value>,
    path: &str,
) -> Result<(), Mismatch> {
    for key in fields.keys() {
        if properties.is_some_and(|props| props.contains_key(key)) {
            continue;
        }
        let full_name = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        let suffix = match properties {
            Some(props) if !props.is_empty() => {
                let names = props
                    .keys()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("declared fields are {names}")
            }
            _ => String::from("no fields are declared"),
        };
        return Err(Mismatch {
            reason: "undeclared",
            name: full_name,
            detail: format!("is not declared; {suffix}"),
        });
    }
    Ok(())
}

fn wrong_type(path: &str, expected: &str, value: &Value) -> Mismatch {
    Mismatch {
        reason: "type",
        name: path.to_owned(),
        detail: format!("must be {expected}, got {}", json_kind(value)),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "guarded to integral finite f64 strictly below 2^63 (ABOVE_INTEGERS)"
)]
fn whole_i64(value: &Value) -> Result<i64, IntMismatch> {
    let Some(number) = value.as_number() else {
        return Err(IntMismatch::NotInteger(json_kind(value)));
    };
    if let Some(integer) = number.as_i64() {
        return Ok(integer);
    }
    match number.as_f64() {
        Some(float) if float.fract() != 0.0 => Err(IntMismatch::Float),
        Some(float) if !number.is_u64() && float.abs() < ABOVE_INTEGERS => Ok(float as i64),
        _ => Err(IntMismatch::OutOfRange(number.to_string())),
    }
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use runvil_harness::Host;
    use runvil_harness::harness::FindTextPrompt;

    use super::*;

    #[test]
    fn maps_inline_text_and_json_objects_against_schema() {
        let prompt = parse_prompt(
            "---\nname: test\ndescription: Test\nrunvil: 0\nargs:\n  type: object\n  properties:\n    company: { type: string }\n    depth: { type: string, default: quick }\n  required: [company]\n---\n\n## Run\n\n```lua\nreturn args.company\n```\n",
        );

        let plain = resolve_args_from(
            &prompt,
            Some(&InputSource::Inline(String::from("Alphabet Inc."))),
            OmittedArgsPolicy::Validate,
            &[][..],
        )
        .unwrap();
        assert_eq!(plain, r#"{"company":"Alphabet Inc."}"#);

        let json_inline = resolve_args_from(
            &prompt,
            Some(&InputSource::Inline(String::from(
                r#"{"company":"Alphabet Inc.","depth":"deep"}"#,
            ))),
            OmittedArgsPolicy::Validate,
            &[][..],
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&json_inline).unwrap(),
            serde_json::json!({"company": "Alphabet Inc.", "depth": "deep"})
        );
    }

    #[test]
    fn parses_stdin_json_and_reports_syntax_line_column_and_prose() {
        let prompt = parse_prompt(
            "---\nname: test\ndescription: Test\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn args.text\n```\n",
        );

        let ok = resolve_args_from(
            &prompt,
            Some(&InputSource::Stdin),
            OmittedArgsPolicy::Validate,
            br#"{"text":"from stdin"}"#.as_slice(),
        )
        .unwrap();
        assert_eq!(ok, r#"{"text":"from stdin"}"#);

        let err = resolve_args_from(
            &prompt,
            Some(&InputSource::Stdin),
            OmittedArgsPolicy::Validate,
            b"{\n  \"text\": \n}".as_slice(),
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidValue);
        assert!(!err.prose.is_empty());
        let loc = err.at.unwrap();
        assert_eq!(loc.file, "<stdin>");
        assert_eq!(loc.start_line.get(), 3);
    }

    #[test]
    fn check_mode_skips_omitted_args_validation_while_run_enforces_required() {
        let prompt = parse_prompt(
            "---\nname: test\ndescription: Test\nrunvil: 0\nargs:\n  type: object\n  properties:\n    company: { type: string }\n  required: [company]\n---\n\n## Run\n\n```lua\nreturn args.company\n```\n",
        );

        assert_eq!(
            resolve_args_from(&prompt, None, OmittedArgsPolicy::AllowEmpty, &[][..]).unwrap(),
            "{}"
        );

        let err =
            resolve_args_from(&prompt, None, OmittedArgsPolicy::Validate, &[][..]).unwrap_err();
        assert_eq!(err.code, ErrorCode::ArgsInvalid);
        assert_eq!(err.message, "argument `company` is required");
        assert_eq!(err.prose, ErrorCode::ArgsInvalid.prose());
    }

    fn parse_prompt(source: &str) -> std::sync::Arc<Prompt> {
        let host = Host::builder(FindTextPrompt::new("test.md", source)).build();
        host.parse("test.md").unwrap()
    }
}
