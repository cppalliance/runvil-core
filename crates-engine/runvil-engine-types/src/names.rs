//! The one global naming grammar.
//!
//! [`GlobalName`], [`PackId`](runvil_types::PackId), and
//! [`ToolId`](runvil_types::ToolId) use the same rules for each
//! slash-separated segment. Prompt-local aliases follow a different
//! grammar, checked by [`is_alias`](runvil_types::is_alias).

use std::fmt;
use std::str::FromStr;

use runvil_types::{Error, make_invalid_id_error, validate_name_segment};

#[cfg(test)]
#[path = "names-tests.rs"]
mod tests;

/// A validated slash-separated name, such as `web` or `web/fetch`.
///
/// A name has one or more segments separated by `/`. Each segment
/// consists of lowercase ASCII letters, digits, `-`, `_`, or `.`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GlobalName {
    /// The `/`-separated segments: one or more.
    segments: Vec<String>,
}

impl GlobalName {
    /// Parses a string into a global name.
    ///
    /// The string must have one or more segments separated by `/`. Each
    /// segment must consist of one or more lowercase ASCII letters, digits,
    /// `-`, `_`, and `.`.
    ///
    /// # Errors
    ///
    /// Returns an [`InvalidValue`](runvil_types::ErrorCode::InvalidValue) error when:
    ///
    /// - a segment is empty, including the whole string being empty;
    /// - a segment contains a control byte;
    /// - a segment contains any other character outside the set.
    pub fn parse(s: &str) -> Result<GlobalName, Error> {
        GlobalName::validate(s)
            // lint-allow(flattened-error): validate returns &'static str with no source chain
            .map_err(|reason| make_invalid_id_error(format!("invalid global name: {reason}"), s))
    }

    /// Returns the reason alone so a prompt can report a malformed `uses:` entry.
    pub(crate) fn validate(s: &str) -> Result<GlobalName, &'static str> {
        let segments = s
            .split('/')
            .map(|segment| {
                validate_name_segment(segment)?;
                Ok(segment.to_owned())
            })
            .collect::<Result<Vec<String>, &'static str>>()?;
        Ok(GlobalName { segments })
    }

    /// Returns the segments (one or more by construction).
    pub(crate) fn segments(&self) -> &[String] {
        &self.segments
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
