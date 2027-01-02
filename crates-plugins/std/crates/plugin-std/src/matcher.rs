//! Glob, Grep and ListDir use segment-validated path globs.
/// The longest pattern, in bytes, the matcher takes.
pub(crate) const MAX_PATTERN_BYTES: usize = 1024;

/// Why a pattern was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PatternError {
    /// The pattern is empty.
    Empty,
    /// The pattern is longer than [`MAX_PATTERN_BYTES`].
    TooLong,
    /// The pattern holds a byte below 0x20, or 0x7f.
    Control,
    /// The pattern holds a backslash, and there is no escape syntax.
    Backslash,
    /// The pattern holds three or more `*` in a row.
    StarRun,
    /// A `**` that is not a whole path segment.
    PartialDoubleStar,
    /// Malformed class or alternation.
    Syntax,
}

impl PatternError {
    /// The text that says what rule the pattern broke.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            PatternError::Syntax => {
                "close classes and braces within one segment; use separate patterns for different paths"
            }
            PatternError::Empty => "pattern is empty",
            PatternError::TooLong => "pattern is longer than 1024 bytes",
            PatternError::Control => "pattern contains a control character",
            PatternError::Backslash => "pattern does not support backslash escapes",
            PatternError::StarRun => "more than two consecutive '*' are not supported",
            PatternError::PartialDoubleStar => "'**' must occupy a whole path segment",
        }
    }
}

/// A validated matcher for virtual paths.
#[derive(Debug)]
pub(crate) struct Matcher(globset::GlobMatcher);

fn parse(pattern: &str) -> Result<globset::Glob, PatternError> {
    globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(false)
        .build()
        .map_err(|_| PatternError::Syntax)
}
impl Matcher {
    /// Compile once before the walk.
    pub(crate) fn new(pattern: &str) -> Result<Self, PatternError> {
        validate(pattern)?;
        for part in pattern.split('/') {
            parse(part)?;
        }
        let anchored = if pattern.starts_with('/') {
            pattern.to_owned()
        } else {
            format!("**/{pattern}")
        };
        Ok(Self(parse(&anchored)?.compile_matcher()))
    }
    /// Match a virtual path.
    pub(crate) fn is_match(&self, path: &str) -> bool {
        self.0.is_match(path)
    }
}
/// Checks `pattern` against the rules, in a fixed order: empty, length,
/// control bytes, backslash, then the `*` grammar.
fn validate(pattern: &str) -> Result<(), PatternError> {
    if pattern.is_empty() {
        return Err(PatternError::Empty);
    }
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(PatternError::TooLong);
    }
    if pattern.bytes().any(|byte| byte < 0x20 || byte == 0x7f) {
        return Err(PatternError::Control);
    }
    if pattern.contains('\\') {
        return Err(PatternError::Backslash);
    }
    let bytes = pattern.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes.get(index) != Some(&b'*') {
            index += 1;
            continue;
        }
        let run_start = index;
        while bytes.get(index) == Some(&b'*') {
            index += 1;
        }
        match index - run_start {
            1 => {}
            2 => {
                let before_ok = run_start
                    .checked_sub(1)
                    .is_none_or(|before| bytes.get(before) == Some(&b'/'));
                let after_ok = bytes.get(index).is_none_or(|byte| *byte == b'/');
                if !(before_ok && after_ok) {
                    return Err(PatternError::PartialDoubleStar);
                }
            }
            _ => return Err(PatternError::StarRun),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
