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
pub(crate) fn make_frontmatter_decode_error(cause: &serde_yaml_ng::Error) -> Error {
    let location = cause.location();
    let mut error = make_failure_error(
        ErrorCode::FrontmatterInvalid,
        format!("invalid frontmatter: {cause}"),
    );
    error.at = location.and_then(|location| {
        let line = u32::try_from(location.line())
            .ok()
            .and_then(NonZeroU32::new)?;
        match u32::try_from(location.column())
            .ok()
            .and_then(NonZeroU32::new)
        {
            Some(column) => SourceSpan::new(String::new(), line, column, line, column),
            None => Some(SourceSpan::line(String::new(), line)),
        }
    });
    error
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
