//! In-tree JSON Schema argument validator for Engine-dispatched tool calls.
//!
//! Validates a JSON argument value against a tool's `input_schema` with zero
//! external schema-validator dependencies. Supports the standard JSON Schema
//! keywords used in tool parameter definitions (`type`, `nullable`,
//! `properties`, `required`, `additionalProperties`, `items`, `enum`, `const`,
//! numeric bounds, string length and regex `pattern`, array item bounds,
//! `anyOf`, and `oneOf`), applies exact whole-float integer matching so Lua
//! numbers like `3.0` match `integer`, caps recursion depth, and formats
//! deterministic, concise, field-level error messages without dumping raw
//! input payloads.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt::{Display, Write as _};

use regex::RegexBuilder;
use serde_json::{Map, Number, Value};

/// Maximum recursion depth for schema and value traversal.
const MAX_DEPTH: usize = 127;

/// Maximum number of individual field errors collected before truncating.
const MAX_ERRORS: usize = 16;

/// Maximum number of `enum` choices rendered in a single error message.
const MAX_ENUM_SHOWN: usize = 16;

/// Maximum source characters shown for a string choice or an undeclared key.
const MAX_STRING_SHOWN: usize = 40;

/// Compiled NFA and DFA size ceiling for Engine-compiled regexes (schema
/// `pattern` checks and `GetDynamicTools` pattern searches).
pub(crate) const REGEX_SIZE_LIMIT: usize = 256 * 1024;

/// 2^63, one past the largest signed 64-bit integer.
const ABOVE_INTEGERS: f64 = 9_223_372_036_854_775_808.0;

/// -2^63, the smallest signed 64-bit integer, exact in `f64`.
const MIN_I64_F64: f64 = -9_223_372_036_854_775_808.0;

/// 2^64, one past the largest unsigned 64-bit integer, exact in `f64`.
const MAX_U64_NEXT_F64: f64 = 18_446_744_073_709_551_616.0;

/// Bounded error collector used during one validation walk.
#[derive(Default)]
struct Errors {
    items: Vec<String>,
    truncated: bool,
    checking_only: bool,
}

impl Errors {
    /// A combinator needs only the verdict. Mark the first omitted error
    /// and stop the walk wherever it checks the collector's limit.
    fn probe() -> Self {
        Self {
            checking_only: true,
            ..Self::default()
        }
    }

    fn is_empty(&self) -> bool {
        !self.truncated && self.items.is_empty()
    }

    fn is_full(&self) -> bool {
        if self.checking_only {
            self.truncated
        } else {
            self.items.len() >= MAX_ERRORS
        }
    }

    fn push(&mut self, path: &str, reason: impl Display) {
        if !self.checking_only && self.items.len() < MAX_ERRORS {
            self.items.push(format_error(path, reason));
        } else {
            self.truncated = true;
        }
    }

    fn finish(mut self) -> std::result::Result<(), String> {
        if self.items.is_empty() {
            return Ok(());
        }
        if self.truncated {
            self.items
                .push("additional validation errors omitted".to_owned());
        }
        Err(self.items.join("; "))
    }
}

/// Validates `value` against `schema`.
///
/// # Errors
/// Returns a deterministic, concise semicolon-separated summary of field
/// validation failures when `value` does not satisfy `schema`.
pub(crate) fn validate_arguments(schema: &Value, value: &Value) -> std::result::Result<(), String> {
    let mut errors = Errors::default();
    validate_node(schema, value, "", 0, &mut errors);
    errors.finish()
}

/// Recursively validates `value` at `path` against `schema`.
fn validate_node(schema: &Value, value: &Value, path: &str, depth: usize, errors: &mut Errors) {
    if errors.is_full() {
        return;
    }
    if depth > MAX_DEPTH {
        errors.push(
            path,
            format!("exceeds maximum nesting depth of {MAX_DEPTH}"),
        );
        return;
    }
    let obj = match schema {
        Value::Bool(false) => {
            errors.push(path, "value is not allowed");
            return;
        }
        Value::Object(obj) => obj,
        _ => return,
    };

    if obj.get("nullable") == Some(&Value::Bool(true)) && value.is_null() {
        return;
    }

    if !check_type(obj, value, path, errors) {
        return;
    }

    if let Some(expected) = obj.get("const")
        && !json_values_equal(value, expected, 0)
    {
        errors.push(path, format!("must equal {}", summarize_value(expected)));
    }

    if let Some(Value::Array(choices)) = obj.get("enum")
        && !choices
            .iter()
            .any(|choice| json_values_equal(value, choice, 0))
    {
        if choices.is_empty() {
            errors.push(path, "no value is allowed by empty enum");
        } else {
            errors.push(path, format!("must be one of {}", format_choices(choices)));
        }
    }

    match value {
        Value::Object(map) => check_object(obj, map, path, depth, errors),
        Value::Array(items) => check_array(obj, items, path, depth, errors),
        Value::String(text) => check_string(obj, text, path, errors),
        Value::Number(number) => check_number(obj, number, path, errors),
        Value::Null | Value::Bool(_) => {}
    }

    check_combinators(obj, value, path, depth, errors);
}

/// Checks the schema's `type` keyword (string or union array). Returns `true`
/// when `value` matches or when `type` is absent.
fn check_type(obj: &Map<String, Value>, value: &Value, path: &str, errors: &mut Errors) -> bool {
    let Some(type_decl) = obj.get("type") else {
        return true;
    };
    match type_decl {
        Value::String(expected) => {
            if matches_type(expected, value) {
                true
            } else {
                errors.push(
                    path,
                    format!("expected {expected}, got {}", json_kind(value)),
                );
                false
            }
        }
        Value::Array(types) => {
            let mut names = types.iter().filter_map(Value::as_str);
            let Some(first) = names.next() else {
                return true;
            };
            if matches_type(first, value) || names.clone().any(|kind| matches_type(kind, value)) {
                return true;
            }
            if errors.checking_only {
                errors.truncated = true;
                return false;
            }
            // Only a reported mismatch needs the names a second time.
            let mut reason = match (names.next(), names.next()) {
                (None, _) => format!("expected {first}"),
                (Some(second), None) => format!("expected {first} or {second}"),
                (Some(second), Some(third)) => {
                    let mut text = format!("expected one of {first}, {second}, {third}");
                    for name in names {
                        let _ = write!(text, ", {name}");
                    }
                    text
                }
            };
            let _ = write!(reason, ", got {}", json_kind(value));
            errors.push(path, reason);
            false
        }
        _ => true,
    }
}

/// Reports whether `value` satisfies JSON Schema type name `kind`.
fn matches_type(kind: &str, value: &Value) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => matches!(value, Value::Number(number) if is_whole_i64(number)),
        "number" => {
            matches!(value, Value::Number(number) if number.as_f64().is_some_and(f64::is_finite))
        }
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

/// Reports whether `number` is an exact finite whole number in `i64` range.
///
/// Exact whole floats such as `3.0` match `integer`, while fractional values
/// like `3.5` and integers outside signed 64-bit range do not.
fn is_whole_i64(number: &Number) -> bool {
    if number.as_i64().is_some() {
        return true;
    }
    match number.as_f64() {
        Some(float) if float.is_finite() && float.fract() == 0.0 => {
            !number.is_u64() && (MIN_I64_F64..ABOVE_INTEGERS).contains(&float)
        }
        _ => false,
    }
}

/// Checks `required`, `properties`, and `additionalProperties` on an object.
fn check_object(
    schema: &Map<String, Value>,
    map: &Map<String, Value>,
    path: &str,
    depth: usize,
    errors: &mut Errors,
) {
    if let Some(Value::Array(required)) = schema.get("required") {
        let mut names = BTreeSet::new();
        for entry in required {
            if let Some(name) = entry.as_str() {
                names.insert(name);
            }
        }
        for name in names {
            if errors.is_full() {
                return;
            }
            if !map.contains_key(name) {
                let child_path = join_field(path, name);
                errors.push(&child_path, "required");
            }
        }
    }

    let properties = schema.get("properties").and_then(Value::as_object);
    if let Some(props) = properties {
        let mut keys: Vec<&str> = props.keys().map(String::as_str).collect();
        keys.sort_unstable();
        for key in keys {
            if errors.is_full() {
                return;
            }
            if let Some(prop_val) = map.get(key) {
                let child_path = join_field(path, key);
                validate_node(&props[key], prop_val, &child_path, depth + 1, errors);
            }
        }
    }

    if let Some(additional) = schema.get("additionalProperties") {
        let extra_keys = additional_keys(additional, map, properties);
        match additional {
            Value::Bool(false) => {
                for key in extra_keys {
                    if errors.is_full() {
                        return;
                    }
                    let child_path = extra_field(path, key);
                    errors.push(&child_path, "additional property is not allowed");
                }
            }
            Value::Object(_) => {
                for key in extra_keys {
                    if errors.is_full() {
                        return;
                    }
                    let child_path = extra_field(path, key);
                    validate_node(additional, &map[key], &child_path, depth + 1, errors);
                }
            }
            _ => {}
        }
    }
}

/// Returns the extra keys the rule needs to check, in diagnostic order.
fn additional_keys<'a>(
    rule: &Value,
    map: &'a Map<String, Value>,
    properties: Option<&Map<String, Value>>,
) -> Vec<&'a str> {
    if !matches!(rule, Value::Bool(false) | Value::Object(_)) {
        return Vec::new();
    }
    let mut keys: Vec<&str> = map
        .keys()
        .map(String::as_str)
        .filter(|key| properties.is_none_or(|props| !props.contains_key(*key)))
        .collect();
    keys.sort_unstable();
    keys
}

/// Checks `minItems`, `maxItems`, and `items` on an array.
fn check_array(
    schema: &Map<String, Value>,
    items: &[Value],
    path: &str,
    depth: usize,
    errors: &mut Errors,
) {
    let count = items.len() as u64;
    if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
        && count < min
    {
        let noun = if min == 1 { "item" } else { "items" };
        errors.push(
            path,
            format!("must have at least {min} {noun}, got {count}"),
        );
    }
    if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
        && count > max
    {
        let noun = if max == 1 { "item" } else { "items" };
        errors.push(path, format!("must have at most {max} {noun}, got {count}"));
    }
    if let Some(item_schema) = schema.get("items")
        && matches!(item_schema, Value::Object(_) | Value::Bool(_))
        && !items.is_empty()
        && !errors.is_full()
    {
        // Reserve the prefix, brackets and enough digits for every index.
        let mut elem_path = String::with_capacity(path.len() + 3 + items.len().ilog10() as usize);
        elem_path.push_str(path);
        for (index, item) in items.iter().enumerate() {
            elem_path.truncate(path.len());
            let _ = write!(elem_path, "[{index}]");
            validate_node(item_schema, item, &elem_path, depth + 1, errors);
            if errors.is_full() {
                return;
            }
        }
    }
}

/// Checks `minLength`, `maxLength`, and `pattern` on a string.
fn check_string(schema: &Map<String, Value>, text: &str, path: &str, errors: &mut Errors) {
    if errors.checking_only && errors.truncated {
        return;
    }
    let min = schema.get("minLength").and_then(Value::as_u64);
    let max = schema.get("maxLength").and_then(Value::as_u64);
    if min.is_some() || max.is_some() {
        let count = text.chars().count() as u64;
        if let Some(min) = min
            && count < min
        {
            errors.push(
                path,
                format_args!("length must be at least {min}, got {count}"),
            );
        }
        if let Some(max) = max
            && count > max
        {
            errors.push(
                path,
                format_args!("length must be at most {max}, got {count}"),
            );
        }
    }
    // A failed length probe already decided this branch. A reporting
    // walk still needs the pattern verdict for ordering and truncation.
    if errors.checking_only && errors.truncated {
        return;
    }
    if let Some(pattern) = schema.get("pattern").and_then(Value::as_str)
        && let Ok(regex) = RegexBuilder::new(pattern)
            .size_limit(REGEX_SIZE_LIMIT)
            .dfa_size_limit(REGEX_SIZE_LIMIT)
            .build()
        && !regex.is_match(text)
    {
        errors.push(path, format_args!("does not match pattern {pattern:?}"));
    }
}

/// Checks numeric bounds (`minimum`, `maximum`, `exclusiveMinimum`,
/// `exclusiveMaximum`) on a finite number.
fn check_number(schema: &Map<String, Value>, number: &Number, path: &str, errors: &mut Errors) {
    if !number.as_f64().is_some_and(f64::is_finite) {
        errors.push(path, "must be a finite number");
        return;
    }
    if let Some(Value::Number(bound)) = schema.get("minimum")
        && let Some(ord) = compare_json_numbers(number, bound)
    {
        let exclusive = schema.get("exclusiveMinimum") == Some(&Value::Bool(true));
        if exclusive && ord != Ordering::Greater {
            errors.push(path, format_args!("must be > {bound}"));
        } else if !exclusive && ord == Ordering::Less {
            errors.push(path, format_args!("must be >= {bound}"));
        }
    }
    if let Some(Value::Number(bound)) = schema.get("exclusiveMinimum")
        && let Some(ord) = compare_json_numbers(number, bound)
        && ord != Ordering::Greater
    {
        errors.push(path, format_args!("must be > {bound}"));
    }
    if let Some(Value::Number(bound)) = schema.get("maximum")
        && let Some(ord) = compare_json_numbers(number, bound)
    {
        let exclusive = schema.get("exclusiveMaximum") == Some(&Value::Bool(true));
        if exclusive && ord != Ordering::Less {
            errors.push(path, format_args!("must be < {bound}"));
        } else if !exclusive && ord == Ordering::Greater {
            errors.push(path, format_args!("must be <= {bound}"));
        }
    }
    if let Some(Value::Number(bound)) = schema.get("exclusiveMaximum")
        && let Some(ord) = compare_json_numbers(number, bound)
        && ord != Ordering::Less
    {
        errors.push(path, format_args!("must be < {bound}"));
    }
}

/// A branch never contributes a path or a message to the caller's error.
fn accepts_branch(branch: &Value, value: &Value, depth: usize) -> bool {
    let mut errors = Errors::probe();
    validate_node(branch, value, "", depth, &mut errors);
    errors.is_empty()
}

/// Checks `anyOf` and `oneOf` combinators.
fn check_combinators(
    schema: &Map<String, Value>,
    value: &Value,
    path: &str,
    depth: usize,
    errors: &mut Errors,
) {
    if let Some(Value::Array(branches)) = schema.get("anyOf")
        && !branches.is_empty()
    {
        let matched = branches
            .iter()
            .any(|branch| accepts_branch(branch, value, depth + 1));
        if !matched {
            errors.push(path, "must match at least one schema in anyOf");
        }
    }
    if let Some(Value::Array(branches)) = schema.get("oneOf")
        && !branches.is_empty()
    {
        let matched = branches
            .iter()
            .filter(|branch| accepts_branch(branch, value, depth + 1))
            .count();
        if matched != 1 {
            errors.push(
                path,
                format!("must match exactly one schema in oneOf, matched {matched}"),
            );
        }
    }
}

/// Compares two JSON values under JSON Schema equality (where mathematically
/// equal numbers such as `3` and `3.0` compare equal), bounded by
/// [`MAX_DEPTH`].
fn json_values_equal(a: &Value, b: &Value, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(left), Value::Bool(right)) => left == right,
        (Value::Number(left), Value::Number(right)) => {
            compare_json_numbers(left, right) == Some(Ordering::Equal)
        }
        (Value::String(left), Value::String(right)) => left == right,
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(l, r)| json_values_equal(l, r, depth + 1))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, lval)| {
                    right
                        .get(key)
                        .is_some_and(|rval| json_values_equal(lval, rval, depth + 1))
                })
        }
        _ => false,
    }
}

/// Compares two JSON numbers accurately across `i64`, `u64`, and finite `f64`.
fn compare_json_numbers(a: &Number, b: &Number) -> Option<Ordering> {
    if let (Some(ai), Some(bi)) = (a.as_i64(), b.as_i64()) {
        return Some(ai.cmp(&bi));
    }
    if let (Some(au), Some(bu)) = (a.as_u64(), b.as_u64()) {
        return Some(au.cmp(&bu));
    }
    if let (Some(ai), Some(bu)) = (a.as_i64(), b.as_u64()) {
        return Some(match u64::try_from(ai) {
            Ok(au) => au.cmp(&bu),
            Err(_) => Ordering::Less,
        });
    }
    if let (Some(au), Some(bi)) = (a.as_u64(), b.as_i64()) {
        return Some(match u64::try_from(bi) {
            Ok(bu) => au.cmp(&bu),
            Err(_) => Ordering::Greater,
        });
    }
    let af = a.as_f64().filter(|v| v.is_finite())?;
    let bf = b.as_f64().filter(|v| v.is_finite())?;
    if let Some(ai) = a.as_i64() {
        return Some(cmp_i128_f64(i128::from(ai), bf));
    }
    if let Some(au) = a.as_u64() {
        return Some(cmp_i128_f64(i128::from(au), bf));
    }
    if let Some(bi) = b.as_i64() {
        return Some(cmp_i128_f64(i128::from(bi), af).reverse());
    }
    if let Some(bu) = b.as_u64() {
        return Some(cmp_i128_f64(i128::from(bu), af).reverse());
    }
    af.partial_cmp(&bf)
}

/// Compares an exact integer in `[-2^63, 2^64 - 1]` with a finite `f64`.
fn cmp_i128_f64(int: i128, float: f64) -> Ordering {
    if float >= MAX_U64_NEXT_F64 {
        return Ordering::Less;
    }
    if float < MIN_I64_F64 {
        return Ordering::Greater;
    }
    let truncated = float.trunc();
    #[expect(
        clippy::cast_possible_truncation,
        reason = "truncated is a whole finite f64 in [-2^63, 2^64), which fits in i128"
    )]
    let whole = truncated as i128;
    match int.cmp(&whole) {
        Ordering::Less => Ordering::Less,
        Ordering::Greater => Ordering::Greater,
        Ordering::Equal => {
            if float > truncated {
                Ordering::Less
            } else if float < truncated {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
    }
}

/// An undeclared key comes from the arguments. Preview only its first
/// characters and keep controls out of the diagnostic.
fn extra_field(path: &str, key: &str) -> String {
    let mut out = String::with_capacity(path.len() + 1 + key.len().min(MAX_STRING_SHOWN));
    if !path.is_empty() {
        out.push_str(path);
        out.push('.');
    }
    let mut chars = key.chars();
    for c in chars.by_ref().take(MAX_STRING_SHOWN) {
        out.extend(c.escape_debug());
    }
    if chars.next().is_some() {
        out.push_str("...");
    }
    out
}

/// Joins `field` onto `path` with `.` when `path` is non-empty.
fn join_field(path: &str, field: &str) -> String {
    if path.is_empty() {
        field.to_owned()
    } else {
        format!("{path}.{field}")
    }
}

/// Formats one validation error at `path` with `reason`.
fn format_error(path: &str, reason: impl Display) -> String {
    if path.is_empty() {
        reason.to_string()
    } else if path.contains('[') {
        format!("{path}: {reason}")
    } else {
        format!("field '{path}': {reason}")
    }
}

/// Formats an `enum` choice list compactly.
fn format_choices(choices: &[Value]) -> String {
    let shown: Vec<String> = choices
        .iter()
        .take(MAX_ENUM_SHOWN)
        .map(summarize_value)
        .collect();
    if choices.len() > MAX_ENUM_SHOWN {
        format!("{}, ... ({} total)", shown.join(", "), choices.len())
    } else {
        shown.join(", ")
    }
}

/// Formats a schema-declared `const` or `enum` value concisely without
/// producing unbounded output.
fn summarize_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => {
            let mut clipped: String = text.chars().take(MAX_STRING_SHOWN).collect();
            if clipped.len() < text.len() {
                clipped.push_str("...");
            }
            format!("{clipped:?}")
        }
        Value::Array(_) => "<array>".to_owned(),
        Value::Object(_) => "<object>".to_owned(),
    }
}

/// The JSON type name of `value` for validation error messages and refusals.
pub(crate) fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
#[path = "schema-tests.rs"]
mod tests;
