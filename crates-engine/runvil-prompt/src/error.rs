//! Builds the parser's failures as the universal [`Error`].
//!
//! Every parsing module returns its failure through [`Result`], built by
//! the constructors here: the code names what failed and the message is
//! the full diagnostic. [`with_prompt_context`] runs once on every failure
//! [`Prompt::parse`](crate::Prompt::parse) returns: it names the file the
//! failure is in, the prompt a failure in the body belongs to, and writes
//! the prose.

use std::num::NonZeroU32;
use std::ops::Range;

pub(crate) use runvil_lua::make_internal_error;
use runvil_types::{
    Error, ErrorCode, ErrorFact, PackId, SourceSpan, coordinates, make_failure_error, place,
};

/// The parser's result type over the universal [`Error`].
pub(crate) type Result<T> = std::result::Result<T, Error>;

/// Places `error` on the whole file `line`, when known, as [`place`] does,
/// leaving the location's file for [`with_prompt_context`] to fill.
pub(crate) fn on_line(error: Error, line: Option<NonZeroU32>) -> Error {
    place(error, "", line)
}

/// Builds a failure at `span`, the byte range of the offending region
/// within `body` (after the frontmatter and a leading BOM, CRLF normalized
/// to LF), which starts in the file after `frontmatter_lines` lines.
///
/// The location runs from the span's start to its end, each a 1-based file
/// line and character column. It is `None` when either end is out of bounds or
/// its arithmetic overflows - an invariant break that must not replace the
/// original failure.
pub(crate) fn make_failure_at_error(
    code: ErrorCode,
    message: impl Into<String>,
    body: &str,
    span: Range<usize>,
    frontmatter_lines: u32,
) -> Error {
    let mut error = make_failure_error(code, message);
    error.at = span_location(body, span, frontmatter_lines);
    error
}

/// Builds the frontmatter failure for a refused `uses:` list: `reason` is
/// its `Reason` fact and the refused Pack id its `Name` fact.
pub(crate) fn make_pack_refusal_error(reason: &str, pack: &PackId, message: String) -> Error {
    let mut error = make_failure_error(ErrorCode::FrontmatterInvalid, message);
    error.facts.insert(ErrorFact::Reason, reason.into());
    error.facts.insert(ErrorFact::Name, pack.to_string().into());
    error
}

/// Builds the frontmatter failure for a refused `prompts:` list: `reason`
/// is its `Reason` fact, and `name`, the refused entry when it has text,
/// its `Name` fact.
pub(crate) fn make_prompts_refusal_error(
    reason: &str,
    name: Option<&str>,
    message: String,
) -> Error {
    let mut error = make_failure_error(ErrorCode::FrontmatterInvalid, message);
    error.facts.insert(ErrorFact::Reason, reason.into());
    if let Some(name) = name {
        error.facts.insert(ErrorFact::Name, name.into());
    }
    error
}

/// Builds the failure for a duplicate top-level frontmatter key whose first
/// and second column-0 declarations were located during splitting.
pub(crate) fn make_duplicate_key_error(key: &str, first: NonZeroU32, second: NonZeroU32) -> Error {
    on_line(
        make_failure_error(
            ErrorCode::FrontmatterInvalid,
            format!(
                "invalid frontmatter: duplicate field `{key}` at line {second} (first declared at line {first})"
            ),
        ),
        Some(second),
    )
}

/// Builds the failure for frontmatter that did not decode: it was not
/// valid YAML, or a key or value broke the frontmatter schema.
///
/// The location is the file position the YAML parser reported: its line
/// and column when it reported both, or the whole line when the column is
/// unknown.
pub(crate) fn make_frontmatter_decode_error(
    cause: &serde_saphyr::Error,
    path: &str,
    yaml: &str,
) -> Error {
    let path = if cause.to_string().starts_with("unknown keyword ")
        || cause.to_string().starts_with("unknown field ")
    {
        path.rsplit_once('.').map_or(".", |(parent, _)| parent)
    } else {
        path
    };
    let mut location = cause.location().map(|at| (at.line(), at.column()));
    let prefix = if path == "." {
        String::new()
    } else {
        format!("{path}: ")
    };
    let mut message = cause.to_string();
    if let Some((line, column)) = location {
        let suffix = format!(" at line {line}, column {column}");
        if let Some(reason) = message.strip_suffix(&suffix) {
            let (reason, row, col, context) = diagnostic(yaml, path, reason, line, column);
            location = Some((row, col));
            message = format!("{reason} at line {row} column {col}{context}");
        }
    }
    let mut error = make_failure_error(
        ErrorCode::FrontmatterInvalid,
        format!("invalid frontmatter: {prefix}{message}"),
    );
    error.at = location.and_then(|(row, col)| {
        let line = u32::try_from(row).ok().and_then(NonZeroU32::new)?;
        match u32::try_from(col).ok().and_then(NonZeroU32::new) {
            Some(column) => SourceSpan::new(String::new(), line, column, line, column),
            None => Some(SourceSpan::line(String::new(), line)),
        }
    });
    error
}

// Serde visitor refusals can point to the key instead of the rejected value.
// Only adjust a position if the source at that position confirms the key.
fn diagnostic(
    yaml: &str,
    path: &str,
    reason: &str,
    mut line: u64,
    mut col: u64,
) -> (String, u64, u64, String) {
    let mut context = String::new();
    let mut message = reason.to_owned();
    let index_of = |n| usize::try_from(n).unwrap_or(usize::MAX);
    let row = yaml
        .lines()
        .nth(index_of(line.saturating_sub(1)))
        .unwrap_or_default();
    let mut token = &row[row
        .char_indices()
        .nth(index_of(col.saturating_sub(1)))
        .map_or(row.len(), |(i, _)| i)..];
    let key = path.rsplit('.').next().unwrap_or_default();
    if !reason.starts_with("duplicate ")
        && let Some(rest) = token.strip_prefix(key).and_then(|t| t.strip_prefix(':'))
    {
        let value = rest.trim_start();
        let empty = value.is_empty() || value.starts_with('#');
        if empty
            && reason.starts_with("invalid type: unit value, expected a map of schema keywords")
        {
            col += key.len() as u64 + 1;
            message = "a node needs a `type`: `string`, `boolean`, `integer`, `number`, `array`, or `object`".into();
        } else if empty
            && reason.starts_with("invalid type:")
            && let Some((index, next)) = yaml
                .lines()
                .enumerate()
                .skip(index_of(line))
                .find(|(_, s)| !s.trim().is_empty() && !s.trim_start().starts_with('#'))
            && (next.len() - next.trim_start().len() > row.len() - token.len()
                || next
                    .get(..row.len() - token.len())
                    .is_some_and(|s| s.trim().is_empty())
                    && next
                        .trim_start()
                        .strip_prefix('-')
                        .is_some_and(|s| s.is_empty() || s.starts_with(char::is_whitespace)))
        {
            token = next.trim_start();
            line = index as u64 + 1;
            col = (next.len() - token.len()) as u64 + 1;
        } else if !empty {
            col += (token.len() - value.len()) as u64;
            token = value;
        }
    }
    if reason.starts_with("mismatched bracket '['")
        && let Some(end) = token.rfind('}')
    {
        context = format!(", while parsing a flow sequence at line {line} column {col}");
        col += token[..end].chars().count() as u64;
    }
    if reason == "unclosed bracket '['" {
        context = format!(", while parsing a flow sequence at line {line} column {col}");
        line = yaml.lines().count() as u64 + 1;
        col = 1;
    }
    if reason.starts_with("invalid title ")
        && line > 1
        && let Some(prev) = yaml.lines().nth(index_of(line - 2))
        && let Some(rest) = prev.strip_prefix("title:")
        && rest.trim_start().starts_with(['|', '>'])
    {
        line -= 1;
        col = (prev.len() - rest.trim_start().len() + 1) as u64;
    }
    let expected = match reason {
        s if s.starts_with("invalid boolean") => Some("a boolean"),
        "expected mapping start" if path == "annotations" => Some("a map of behavior hints"),
        "expected sequence start" => Some("a sequence"),
        "expected string scalar" if key == "additionalProperties" => Some("a boolean"),
        "expected string scalar" if key == "type" => {
            Some("one type word: `string`, `boolean`, `integer`, `number`, `array`, or `object`")
        }
        "expected string scalar" => Some("a string"),
        _ => None,
    };
    if let Some(expected) = expected {
        let kind = if token.starts_with('[') {
            "sequence".into()
        } else if token.starts_with('{') || token.contains(": ") {
            "map".into()
        } else {
            let word = token
                .split([',', ']', '}', '#'])
                .next()
                .unwrap_or_default()
                .trim();
            match word.parse::<i64>() {
                Ok(n) => format!("integer `{n}`"),
                Err(_) => format!("string {word:?}"),
            }
        };
        message = format!("invalid type: {kind}, expected {expected}");
    }
    (message, line, col, context)
}

/// Gives a failure the parse returns its file, its prompt name, and its
/// prose; the Engine reaches it through [`crate::detail::with_prompt_context`]
/// for a failure it raises about a parsed prompt.
pub(crate) fn with_prompt_context(error: Error, name: Option<&str>, file: &str) -> Error {
    let mut error = place(error, file, None);
    let code = error.code;
    if let Some(name) = name
        && code != ErrorCode::Internal
    {
        error.facts.insert(ErrorFact::Name, name.into());
    }
    error.prose = match (code, &error.at) {
        (ErrorCode::Internal, _) => code.prose().to_owned(),
        (_, Some(at)) => format!("{}: {}. {}", coordinates(at), error.message, code.prose()),
        (_, None) => format!("{file}: {}. {}", error.message, code.prose()),
    };
    error
}

/// Returns the location of `span` within `body`, offset past the
/// frontmatter lines, or `None` when either end cannot be located.
fn span_location(body: &str, span: Range<usize>, frontmatter_lines: u32) -> Option<SourceSpan> {
    let (start_line, start_column) = body_line_column(body, span.start, frontmatter_lines)?;
    let (end_line, end_column) = body_line_column(body, span.end, frontmatter_lines)?;
    SourceSpan::new(
        String::new(),
        start_line,
        start_column,
        end_line,
        end_column,
    )
}

/// Returns the 1-based file line and column at a byte boundary. Like
/// [`SourceSpan`], count each Rust `char` as one column.
fn body_line_column(
    body: &str,
    byte_offset: usize,
    frontmatter_lines: u32,
) -> Option<(NonZeroU32, NonZeroU32)> {
    let prefix = body.get(..byte_offset)?;
    let line = u32::try_from(prefix.matches('\n').count())
        .ok()
        .and_then(|newlines| NonZeroU32::MIN.checked_add(newlines))
        .and_then(|line| line.checked_add(frontmatter_lines))?;
    let column = u32::try_from(prefix.chars().rev().take_while(|&c| c != '\n').count())
        .ok()
        .and_then(|offset| NonZeroU32::MIN.checked_add(offset))?;
    Some((line, column))
}

#[cfg(test)]
#[path = "error-tests.rs"]
mod tests;

#[test]
fn null_keys_do_not_point_to_siblings() {
    for suffix in ["", " # comment"] {
        let yaml = format!("description:{suffix}\nuses: [web]");
        let (_, line, col, _) = diagnostic(&yaml, "description", "invalid type: unit value", 1, 1);
        assert_eq!((line, col), (1, 1));
    }
}
