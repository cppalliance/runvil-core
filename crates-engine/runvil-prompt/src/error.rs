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

pub(crate) use runvil_engine_types::error::make_failure_error;
use runvil_engine_types::error::{Error, ErrorCode, ErrorFact, SourceLoc, coordinates, place};
use runvil_engine_types::packs::PackId;
pub(crate) use runvil_lua::make_internal_error;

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
/// line and byte column. It is `None` when either end is out of bounds or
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

/// Builds the failure for frontmatter that did not decode: it was not
/// valid YAML, or a key or value broke the frontmatter schema.
///
/// The location is the file position the YAML parser reported: its line
/// and column when it reported both, or the whole line when the column is
/// unknown.
pub(crate) fn make_frontmatter_decode_error(cause: &serde_yaml_ng::Error) -> Error {
    let location = cause.location();
    let raw = cause.to_string();
    let message = match location.as_ref().and_then(|loc| {
        let rel = loc.line();
        let shifted = rel.checked_add(1)?;
        let span = yaml_line_number_span(&raw, rel)?;
        Some((span, shifted))
    }) {
        Some((span, shifted)) => format!(
            "invalid frontmatter: {}{shifted}{}",
            &raw[..span.start],
            &raw[span.end..]
        ),
        None => format!("invalid frontmatter: {raw}"),
    };
    let mut error = make_failure_error(ErrorCode::FrontmatterInvalid, message);
    error.at = location.and_then(|location| {
        // The location is relative to the frontmatter block, which starts
        // on file line 2 (line 1 is the opening `---` delimiter).
        let line = u32::try_from(location.line())
            .ok()
            .and_then(|line| line.checked_add(1))
            .and_then(NonZeroU32::new)?;
        match u32::try_from(location.column())
            .ok()
            .and_then(NonZeroU32::new)
        {
            Some(column) => SourceLoc::new(String::new(), line, column, line, column),
            None => Some(SourceLoc::line(String::new(), line)),
        }
    });
    error
}

/// Finds the byte span of `rel` inside `serde_yaml_ng`'s trailing
/// ` at line {rel} column ...` (preferred) or ` at line {rel}` suffix without
/// allocating temporary search strings.
fn yaml_line_number_span(message: &str, rel: usize) -> Option<Range<usize>> {
    const PREFIX: &str = " at line ";
    let mut bare_match = None;
    for (at, _) in message.rmatch_indices(PREFIX) {
        let digits_start = at + PREFIX.len();
        let rest = &message[digits_start..];
        let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digit_len == 0 {
            continue;
        }
        let digits = &rest[..digit_len];
        // Reject leading zeros so only canonical decimal formatting matches.
        if digits.len() > 1 && digits.starts_with('0') {
            continue;
        }
        if digits.parse::<usize>().ok() != Some(rel) {
            continue;
        }
        let digits_end = digits_start + digit_len;
        let tail = &message[digits_end..];
        if tail.starts_with(" column ") {
            return Some(digits_start..digits_end);
        }
        if tail.is_empty() && bare_match.is_none() {
            bare_match = Some(digits_start..digits_end);
        }
    }
    bare_match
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
fn span_location(body: &str, span: Range<usize>, frontmatter_lines: u32) -> Option<SourceLoc> {
    let (start_line, start_column) = body_line_column(body, span.start, frontmatter_lines)?;
    let (end_line, end_column) = body_line_column(body, span.end, frontmatter_lines)?;
    SourceLoc::new(
        String::new(),
        start_line,
        start_column,
        end_line,
        end_column,
    )
}

/// Returns the 1-based file line and byte column of `byte_offset` within
/// `body`, offset past the frontmatter lines.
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
    let column = u32::try_from(prefix.len() - prefix.rfind('\n').map_or(0, |index| index + 1))
        .ok()
        .and_then(|offset| NonZeroU32::MIN.checked_add(offset))?;
    Some((line, column))
}

#[cfg(test)]
#[path = "error-tests.rs"]
mod tests;
