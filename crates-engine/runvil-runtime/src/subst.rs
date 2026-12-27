//! `{{...}}` prose substitution.
//!
//! When a section's Lua first reads the lazy `prose` value, the Engine
//! resolves `{{path}}` placeholders in the pending Markdown template. Lua
//! source is never substituted. Four sources are available: `args` (the
//! chain's arguments, a JSON object), `item` (the item seeded into this
//! spawned task chain - a fanout arm's or a `tasks.spawn` task's - nil
//! otherwise), `var` (values the section's Lua wrote), and `sys`
//! (runtime-provided metadata). An unknown
//! first segment resolves as a bare global: a section-local Lua global
//! (`x = 42` without `local`) read through a caller-supplied lookup, with
//! dotted paths indexing into its JSON form. Resolution is a single pass with
//! no recursion: scalars render as strings, tables/arrays as JSON, and a
//! missing path is a hard error. `{{item}}` or `{{item.key}}` with no
//! item seeded into this section is a hard error. A missing bare global, or
//! one holding a function or userdata, is a hard error. Substitution does no
//! arithmetic - compute in Lua and reference the result. Whitespace is not
//! allowed inside `{{...}}`; syntax errors are also rejected at parse time.
//!
//! # Escape grammar
//!
//! A backslash escapes the following character when it is `{`, `}`, or `\\`:
//! the backslash is consumed and the next character is emitted literally.
//! Everywhere else a backslash is an ordinary literal. This lets prose
//! include a literal opening delimiter (`\{{` emits `{{`), a literal closing
//! delimiter (`\}}` emits `}}`), and a literal backslash (`\\` emits `\`).
//! Escapes compose, so adjacent escaped delimiters resolve independently.
//!
//! Substitution is a single left-to-right pass over the *input* prose only:
//! resolved output is appended to a separate buffer and never rescanned, so a
//! replacement that itself contains `{{...}}` is emitted verbatim and never
//! triggers a second round of substitution.

use std::num::NonZeroU32;

use runvil_lua::{GlobalLookup, append_item};
use runvil_prompt::detail::{
    check_placeholder_path, make_substitution_error as make_failure_error, path_preview,
    placeholder_line,
};
use runvil_types::{Error, place};
use serde_json::Value;

use crate::Result;

type SubstResult<T> = std::result::Result<T, Error>;

/// Resolves every `{{path}}` in `prose` against the given sources.
///
/// This function receives prose only; the compiled Lua phases are
/// untouched.
///
/// # Errors
/// Returns a `Substitution` failure whose `Reason` fact is one of:
/// `unclosed`, `whitespace`, `empty_segment`, `bad_path`,
/// `unknown_namespace`, `missing_key`, `null_value`, `nil_item`, or
/// `serialize`. Its message names the reason and the byte offset of the
/// offending placeholder after a detail with its bounded, control-escaped
/// path preview, and a `serialize` message then holds the lookup failure.
/// It is placed in `file` on the offending placeholder's line, when `line`
/// is known.
pub(crate) fn substitute(
    prose: &str,
    args: &Value,
    item: Option<&Value>,
    var: &Value,
    sys: &Value,
    globals: &dyn Fn(&[&str]) -> Result<GlobalLookup>,
    file: &str,
    line: Option<NonZeroU32>,
) -> Result<String> {
    let mut out = String::with_capacity(prose.len());
    let bytes = prose.as_bytes();
    let mut i = 0;
    while i < prose.len() {
        // Escape grammar: a backslash consumes itself and emits a literal `{`,
        // `}`, or `\` when one immediately follows.
        if bytes[i] == b'\\' && i + 1 < prose.len() {
            let next = bytes[i + 1];
            if matches!(next, b'{' | b'}' | b'\\') {
                out.push(next as char);
                i += 2;
                continue;
            }
        }
        if bytes[i] == b'{' && i + 1 < prose.len() && bytes[i + 1] == b'{' {
            let start = i;
            let placed = |error| place(error, file, placeholder_line(line, &prose[..start]));
            let after = &prose[i + 2..];
            let end = after.find("}}").ok_or_else(|| {
                placed(make_failure_error(
                    "unclosed",
                    start,
                    "unclosed '{{' in prose".to_string(),
                ))
            })?;
            let path = &after[..end];
            check_placeholder_path(path, start).map_err(placed)?;
            resolve(&mut out, path, start, args, item, var, sys, globals).map_err(placed)?;
            i += 2 + end + 2;
            continue;
        }
        let Some(ch) = prose[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    Ok(out)
}

/// Resolves a bare-global dotted path: the caller's lookup walks tables
/// hop-by-hop in Lua and converts only the leaf to JSON.
fn bare_global(
    segments: &[&str],
    path: &str,
    offset: usize,
    globals: &dyn Fn(&[&str]) -> Result<GlobalLookup>,
) -> SubstResult<Value> {
    let root = segments[0];
    match globals(segments).map_err(|error| {
        make_failure_error(
            "serialize",
            offset,
            format!(
                "global '{}' in {{{{{}}}}} is not JSON data",
                path_preview(root),
                path_preview(path)
            ),
        )
        .with_cause(&error)
    })? {
        GlobalLookup::Found(value) => Ok(value),
        GlobalLookup::MissingGlobal => Err(make_failure_error(
            "unknown_namespace",
            offset,
            format!(
                "unknown namespace or global '{}' in {{{{{}}}}}",
                path_preview(root),
                path_preview(path)
            ),
        )),
        GlobalLookup::MissingKey => Err(make_failure_error(
            "missing_key",
            offset,
            format!("missing {{{{{}}}}}", path_preview(path)),
        )),
    }
}

/// Appends one replacement after the whole path resolves successfully.
fn resolve(
    out: &mut String,
    path: &str,
    offset: usize,
    args: &Value,
    item: Option<&Value>,
    var: &Value,
    sys: &Value,
    globals: &dyn Fn(&[&str]) -> Result<GlobalLookup>,
) -> SubstResult<()> {
    let (namespace, keys) = match path.split_once('.') {
        Some((namespace, keys)) => (namespace, Some(keys)),
        None => (path, None),
    };

    let root = match namespace {
        "var" => var,
        "sys" => sys,
        "args" => args,
        "item" => {
            let Some(item) = item else {
                return Err(make_failure_error(
                    "nil_item",
                    offset,
                    format!(
                        "{{{{{}}}}} is nil (no item is seeded into this section)",
                        path_preview(path)
                    ),
                ));
            };
            if keys.is_none() {
                append_item(out, item);
                return Ok(());
            }
            item
        }
        _ => {
            let value = if keys.is_none() {
                bare_global(&[namespace], path, offset, globals)?
            } else {
                let segments: Vec<&str> = path.split('.').collect();
                bare_global(&segments, path, offset, globals)?
            };
            return render(out, &value, path, offset);
        }
    };

    let mut current = root;
    if let Some(keys) = keys {
        for key in keys.split('.') {
            current = current.get(key).ok_or_else(|| {
                make_failure_error(
                    "missing_key",
                    offset,
                    format!("missing {{{{{}}}}}", path_preview(path)),
                )
            })?;
        }
    }
    render(out, current, path, offset)
}

/// Renders a resolved JSON value as its substituted string, per
/// [`append_item`]. A null reached through a path is an error.
fn render(out: &mut String, value: &Value, path: &str, offset: usize) -> SubstResult<()> {
    if value.is_null() {
        return Err(make_failure_error(
            "null_value",
            offset,
            format!("{{{{{}}}}} resolves to JSON null", path_preview(path)),
        ));
    }
    append_item(out, value);
    Ok(())
}

#[cfg(test)]
#[path = "subst-tests.rs"]
mod tests;
