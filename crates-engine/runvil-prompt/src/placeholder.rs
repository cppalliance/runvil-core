//! Syntax checks for `{{...}}` prose placeholders.
//!
//! Substitution runs lazily when Lua reads `prose`, so this module checks the
//! syntax rules that depend on the template text alone at parse time and
//! shares them with runtime substitution: `\{{`, `\}}`, and `\\` escapes,
//! closed delimiters, no whitespace inside delimiters, nonempty dotted
//! segments, no bare `{{var}}` or `{{sys}}`, and no recursive `{{prose}}`.

use std::fmt::Write as _;
use std::num::NonZeroU32;

use runvil_types::{Error, ErrorCode, ErrorFact};
use serde_json::Value;

use crate::error::on_line;

/// Builds a [`ErrorCode::Substitution`] failure for the placeholder opening at
/// byte `offset` of the prose.
///
/// `detail` names what failed with a bounded, control-escaped preview of the
/// placeholder path. `message` appends `[{Kind} at byte {offset}]`, where
/// `Kind` is `reason` converted to CamelCase. `reason` is stored under
/// [`ErrorFact::Reason`].
#[must_use]
pub fn make_substitution_error(reason: &str, offset: usize, detail: String) -> Error {
    let code = ErrorCode::Substitution;
    let kind: String = reason
        .split('_')
        .flat_map(|word| {
            let mut letters = word.chars();
            letters
                .next()
                .map(|first| first.to_ascii_uppercase())
                .into_iter()
                .chain(letters)
        })
        .collect();
    let message = format!("{detail} [{kind} at byte {offset}]");
    let mut error = Error::new(code, message, detail + ". " + code.prose());
    error.facts.insert(ErrorFact::Reason, Value::from(reason));
    error
}

/// The prompt line of a placeholder preceded by `before` in prose starting on
/// `line`; `None` when `line` is unknown or the sum overflows.
#[must_use]
pub fn placeholder_line(line: Option<NonZeroU32>, before: &str) -> Option<NonZeroU32> {
    let newlines = u32::try_from(before.matches('\n').count()).ok()?;
    line?.checked_add(newlines)
}

/// Renders a prompt-controlled placeholder path for a diagnostic.
///
/// Control characters are escaped and the text is truncated to a bounded
/// length so a malformed placeholder cannot forge multiline log records or
/// leak an oversized span through `Display`.
#[must_use]
pub fn path_preview(path: &str) -> String {
    const MAX_PREVIEW_CHARS: usize = 80;
    let mut out = String::with_capacity(path.len().min(MAX_PREVIEW_CHARS));
    let mut chars = path.chars();
    for ch in chars.by_ref().take(MAX_PREVIEW_CHARS) {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:04x}}}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    if chars.next().is_some() {
        out.push_str("...");
    }
    out
}

/// Checks the text inside `{{...}}` for syntax rules independent of runtime
/// state.
///
/// # Errors
/// Returns a [`ErrorCode::Substitution`] error with `Reason` set to:
/// - `whitespace`: `path` contains any whitespace character.
/// - `empty_segment`: `path` or any `.`-separated segment is empty.
/// - `bad_path`: `path` is bare `var` or `sys`.
/// - `serialize`: the root segment is `prose`.
pub fn check_placeholder_path(path: &str, offset: usize) -> Result<(), Error> {
    if path.chars().any(char::is_whitespace) {
        return Err(make_substitution_error(
            "whitespace",
            offset,
            format!(
                "whitespace is not allowed inside {{{{{}}}}}",
                path_preview(path)
            ),
        ));
    }
    if path.split('.').any(str::is_empty) {
        return Err(make_substitution_error(
            "empty_segment",
            offset,
            format!("empty path segment in {{{{{}}}}}", path_preview(path)),
        ));
    }
    if matches!(path, "var" | "sys") {
        return Err(make_substitution_error(
            "bad_path",
            offset,
            format!("bad path: {{{{{}}}}}", path_preview(path)),
        ));
    }
    let root = path.split_once('.').map_or(path, |(root, _)| root);
    if root == "prose" {
        return Err(make_substitution_error(
            "serialize",
            offset,
            format!(
                "recursive {{{{{}}}}}: prose cannot reference itself",
                path_preview(path)
            ),
        ));
    }
    Ok(())
}

/// Validates every placeholder in `prose`, honoring `\{{`, `\}}`, and `\\`
/// escapes and placing any failure on its 1-based file line relative to
/// `start_line`.
pub(crate) fn validate_prose_placeholders(
    prose: &str,
    start_line: NonZeroU32,
) -> crate::Result<()> {
    let bytes = prose.as_bytes();
    let mut i = 0;
    while i < prose.len() {
        if bytes[i] == b'\\' && i + 1 < prose.len() && matches!(bytes[i + 1], b'{' | b'}' | b'\\') {
            i += 2;
            continue;
        }
        if bytes[i] == b'{' && i + 1 < prose.len() && bytes[i + 1] == b'{' {
            let start = i;
            let place_err =
                |error| on_line(error, placeholder_line(Some(start_line), &prose[..start]));
            let after = &prose[i + 2..];
            let end = after.find("}}").ok_or_else(|| {
                place_err(make_substitution_error(
                    "unclosed",
                    start,
                    "unclosed '{{' in prose".to_string(),
                ))
            })?;
            let path = &after[..end];
            check_placeholder_path(path, start).map_err(place_err)?;
            i += 2 + end + 2;
            continue;
        }
        let Some(ch) = prose[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();
    }
    Ok(())
}
