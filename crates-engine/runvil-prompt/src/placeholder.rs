//! Syntax checks and error formatting for `{{...}}` prose placeholders.
//!
//! Substitution runs lazily when Lua reads `prose`, so this module checks the
//! syntax rules that depend on template text alone. At parse time, its
//! crate-internal scanner checks closed delimiters (honoring `\{`, `\}`, and
//! `\\` escapes, where a backslash consumes itself and escapes only the single
//! following character) and checks each placeholder body with the four public
//! helpers that parse-time validation and runtime substitution share: no
//! whitespace inside delimiters, nonempty `.`-separated segments, no bare
//! `{{var}}` or `{{sys}}`, and no recursive `{{prose}}`.
//!
//! Reach for these helpers when scanning prose templates or building
//! [`ErrorCode::Substitution`] diagnostics so parse-time and runtime failures
//! match in code, message format, and facts. This module is private to
//! `runvil-prompt`; Engine crates outside it reach these four functions
//! through `runvil_prompt::detail`. For resolving placeholders against runtime
//! state (`args`, `item`, `var`, `sys`, and Lua globals), use the substitution
//! pass in `runvil-runtime` instead.

use std::fmt::Write as _;
use std::num::NonZeroU32;

use runvil_types::{Error, ErrorCode, ErrorFact};
use serde_json::Value;

use crate::error::on_line;

/// Builds an [`ErrorCode::Substitution`] failure for the placeholder opening
/// at byte `offset` of the prose template.
///
/// `message` is formatted as `"{detail} [{Kind} at byte {offset}]"`, where
/// `Kind` splits `reason` on `_`, uppercases the first ASCII character of each
/// segment, and concatenates the segments. `prose` is set to
/// `"{detail}. {code.prose()}"`, and `reason` is stored verbatim under
/// [`ErrorFact::Reason`].
///
/// This function does not attach a file or line location (`at` is `None`) and
/// does not escape or truncate `detail`. Callers must pass prompt-controlled
/// paths through [`path_preview`] before embedding them in `detail`, and must
/// place the returned error (for example with [`placeholder_line`] and
/// [`runvil_types::place`]).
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

/// Computes the 1-based file line of a placeholder preceded by `before` in
/// prose that starts on `line`.
///
/// Counts `\n` bytes in `before` (so CRLF counts as one line break and a lone
/// CR is not counted) and adds the count to `line` using checked arithmetic.
/// Returns `None` when `line` is `None`, the newline count exceeds `u32`, or
/// the sum overflows `u32`.
///
/// Pass the raw prose slice before the placeholder's opening `{{` so line
/// numbers match the source file.
#[must_use]
pub fn placeholder_line(line: Option<NonZeroU32>, before: &str) -> Option<NonZeroU32> {
    let newlines = u32::try_from(before.matches('\n').count()).ok()?;
    line?.checked_add(newlines)
}

/// Escapes control characters in a prompt-controlled placeholder path after
/// reading at most 80 input `char` values, appending `"..."` if input remains.
///
/// Because control characters expand to escape sequences, the returned string
/// can exceed 80 characters even before `"..."` is appended. LF is written as
/// `\n`, CR as `\r`, tab as `\t`, and every other `char::is_control` value as
/// `\u{xxxx}` (lowercase hex, zero-padded to at least 4 digits). All other
/// characters pass through unchanged. Use this before placing raw placeholder
/// text into `detail` for [`make_substitution_error`] or any `Display`
/// diagnostic so malformed input cannot forge multiline log records or emit an
/// oversized diagnostic.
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

/// Validates the inner text of a `{{...}}` placeholder (without its opening
/// `{{` or closing `}}`) against syntax rules that do not require runtime
/// state.
///
/// Call this after scanning prose, honoring `\{`, `\}`, and `\\` escapes
/// (where a backslash consumes itself and escapes only the single following
/// character), and rejecting unclosed `{{` delimiters; those checks are the
/// caller's responsibility. `offset` is the byte offset of the opening `{{` in
/// the prose buffer and is recorded in any returned error message. This
/// function does not look up namespaces, keys, or Lua globals.
///
/// # Errors
/// Returns an [`ErrorCode::Substitution`] error built with
/// [`make_substitution_error`] (with no file or line location attached) for
/// the first failing rule, checked in this order:
/// - `whitespace`: `path` contains any `char::is_whitespace` character.
/// - `empty_segment`: `path` is empty or any `.`-separated segment is empty.
/// - `bad_path`: `path` is bare `var` or bare `sys`.
/// - `serialize`: the root segment (before the first `.`, or all of `path`
///   when there is no `.`) is `prose`.
///
/// Attach file and line location (for example with [`placeholder_line`] and
/// [`runvil_types::place`]) before surfacing the error. No state is mutated on
/// failure.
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

/// Validates every placeholder in `prose`, honoring `\{`, `\}`, and `\\`
/// escapes (where a backslash consumes itself and escapes only the single
/// following character) and placing any failure on its 1-based file line
/// relative to `start_line`.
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
