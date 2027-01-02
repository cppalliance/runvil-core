//! Only the fields named at their schema positions here are diagnostic.
//! Messages, signatures, tool schemas and arguments compare as whole values.

use std::borrow::Cow;

use runvil_harness::harness::RecordKind;
use serde_json::Value;

const AUXILIARY: &[&str] = &["attribution", "cancel"];

/// Strip journal annotations before decoding an externally tagged value.
pub(crate) fn semantic_detail(value: &Value) -> Cow<'_, Value> {
    let Value::Object(fields) = value else {
        return Cow::Borrowed(value);
    };
    if !AUXILIARY.iter().any(|key| fields.contains_key(*key)) {
        return Cow::Borrowed(value);
    }
    Cow::Owned(Value::Object(
        fields
            .iter()
            .filter(|(key, _)| !AUXILIARY.contains(&key.as_str()))
            .map(|(key, field)| (key.clone(), field.clone()))
            .collect(),
    ))
}

// Compare in place, including unexpected keys on either side. In particular,
// avoid copying a conversation or a file just to skip one diagnostic field.
fn fields(
    current: &Value,
    saved: &Value,
    omit: &[&str],
    matches: impl Fn(&str, &Value, &Value) -> bool,
) -> bool {
    let (Value::Object(current), Value::Object(saved)) = (current, saved) else {
        return current == saved;
    };
    current.iter().all(|(key, value)| {
        omit.contains(&key.as_str()) || saved.get(key).is_some_and(|old| matches(key, value, old))
    }) && saved
        .keys()
        .all(|key| omit.contains(&key.as_str()) || current.contains_key(key))
}

fn except_model(current: &Value, saved: &Value) -> bool {
    fields(current, saved, &["model"], |_, a, b| a == b)
}

fn tool_call(current: &Value, saved: &Value, omit: &[&str]) -> bool {
    fields(current, saved, omit, |key, a, b| match key {
        "origin" => except_model(a, b),
        _ => a == b,
    })
}

pub(crate) fn matches_payload(kind: RecordKind, current: &Value, saved: &Value) -> bool {
    match kind {
        RecordKind::Effect => fields(current, saved, &[], |key, a, b| match key {
            "Chat" => fields(a, b, &["effective"], |_, x, y| x == y),
            "ToolCall" => tool_call(a, b, &[]),
            _ => a == b,
        }),
        RecordKind::Answer => fields(current, saved, &[], |key, a, b| match key {
            "Chat" => fields(a, b, &[], |result, a, b| match result {
                "Ok" => except_model(a, b),
                _ => a == b,
            }),
            _ => a == b,
        }),
        RecordKind::Event => match current.get("kind").and_then(Value::as_str) {
            Some("thinking" | "assistant_reply" | "assistant_tool_calls") => {
                except_model(current, saved)
            }
            Some("request" | "response") => fields(current, saved, &[], |key, a, b| match key {
                "body" => except_model(a, b),
                _ => a == b,
            }),
            _ => current == saved,
        },
    }
}

fn bound_request(current: &Value, saved: &Value) -> bool {
    const DEPLOYMENT: &[&str] = &[
        "id",
        "description",
        "context",
        "max_output",
        "provider",
        "binding_options",
        "options",
        "render_info",
    ];
    fields(current, saved, &[], |key, a, b| match key {
        "binding" => {
            let kind = a.pointer("/target/kind").and_then(Value::as_str);
            if !matches!(kind, Some("role" | "role_member")) && a.get("id") != b.get("id") {
                return false;
            }
            fields(a, b, DEPLOYMENT, |field, x, y| {
                if field == "target" && kind == Some("role_member") {
                    fields(x, y, &["id"], |_, left, right| left == right)
                } else {
                    x == y
                }
            })
        }
        _ => a == b,
    })
}

fn annotated_only(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        !object.is_empty() && object.keys().all(|key| AUXILIARY.contains(&key.as_str()))
    })
}

pub(crate) fn matches_detail(
    kind: RecordKind,
    current: Option<&Value>,
    saved: Option<&Value>,
) -> bool {
    let current = current.filter(|value| !annotated_only(value));
    let saved = saved.filter(|value| !annotated_only(value));
    let (Some(current), Some(saved)) = (current, saved) else {
        return current == saved;
    };
    fields(current, saved, AUXILIARY, |key, a, b| match (kind, key) {
        (RecordKind::Effect, "Chat" | "Render") => bound_request(a, b),
        (RecordKind::Effect, "ToolCall") => tool_call(a, b, &["model"]),
        // The typed result omits the effect tag. Only a chat success has
        // ordered output and a stop reason, unlike tool and file successes.
        (RecordKind::Answer, "Ok")
            if a.get("output").is_some() && a.get("stop_reason").is_some() =>
        {
            except_model(a, b)
        }
        _ => a == b,
    })
}
