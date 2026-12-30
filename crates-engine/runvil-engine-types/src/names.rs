//! Defines the shared slash-separated naming grammar for global identifiers.
//!
//! [`GlobalName`], [`PackId`](runvil_types::PackId), and
//! [`ToolId`](runvil_types::ToolId) validate every `/`-separated segment with
//! [`validate_name_segment`]. Reach for [`GlobalName`] when a name may have
//! any positive number of segments (one or more), such as `web` or
//! `web/fetch`.
//!
//! Pick [`PackId`](runvil_types::PackId) when exactly one segment is required,
//! [`ToolId`](runvil_types::ToolId) when at least two segments are required
//! (with the Pack id first), or [`is_alias`](runvil_types::is_alias) for
//! prompt-local aliases, which follow a different grammar.

use std::fmt;
use std::str::FromStr;

use runvil_types::{Error, make_invalid_id_error, validate_name_segment};

#[cfg(test)]
#[path = "names-tests.rs"]
mod tests;

/// A validated global name made of one or more `/`-separated segments, such as
/// `web` or `web/fetch`.
///
/// Each segment contains one or more lowercase ASCII letters, digits, `-`,
/// `_`, or `.`. Use this type when you need a validated, comparable, hashable
/// name that may represent either a single-segment name or a multi-segment
/// path.
///
/// Construct values with [`GlobalName::parse`] or `str::parse` (via
/// [`FromStr`], which delegates to `parse`). [`Display`](fmt::Display) joins
/// the validated segments with `/` and round-trips the parsed input string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlobalName {
    /// The `/`-separated segments: one or more.
    segments: Vec<String>,
}

impl GlobalName {
    /// Parses and validates `s` as a [`GlobalName`].
    ///
    /// Requires one or more non-empty segments separated by `/`. Each segment
    /// may contain only lowercase ASCII letters, digits, `-`, `_`, and `.`,
    /// with no control characters. Calling `s.parse::<GlobalName>()` delegates
    /// to this method and returns the same result and error.
    ///
    /// Prefer [`PackId::parse`](runvil_types::PackId::parse) when the input
    /// must have exactly one segment, or
    /// [`ToolId::parse`](runvil_types::ToolId::parse) when it must have two or
    /// more segments. Parsing is pure; on failure it still allocates the error
    /// message and rejected input.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::InvalidValue`](runvil_types::ErrorCode::InvalidValue)
    /// naming the rejected input when:
    ///
    /// - a segment is empty, including when `s` is empty or has a leading,
    ///   trailing, or consecutive `/`;
    /// - a segment contains a control character (bytes below 0x20 or 0x7f);
    /// - a segment contains any other character outside lowercase ASCII
    ///   letters, digits, `-`, `_`, and `.`.
    pub fn parse(s: &str) -> Result<GlobalName, Error> {
        let segments = GlobalName::validated_segments(s)
            .map_err(|reason| make_invalid_id_error(format!("invalid global name: {reason}"), s))?;
        Ok(GlobalName {
            segments: segments.map(str::to_owned).collect(),
        })
    }

    /// Check every segment before a `uses:` entry checks its shape or owns any text.
    pub(crate) fn validated_segments(s: &str) -> Result<std::str::Split<'_, char>, &'static str> {
        let segments = s.split('/');
        segments.clone().try_for_each(validate_name_segment)?;
        Ok(segments)
    }
}

impl FromStr for GlobalName {
    type Err = Error;

    fn from_str(s: &str) -> Result<GlobalName, Error> {
        GlobalName::parse(s)
    }
}

impl fmt::Display for GlobalName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (position, segment) in self.segments.iter().enumerate() {
            if position > 0 {
                f.write_str("/")?;
            }
            f.write_str(segment)?;
        }
        Ok(())
    }
}
