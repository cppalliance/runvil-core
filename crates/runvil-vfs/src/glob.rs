//! Segment-aware glob matching for stores and claims.
use crate::error::{PathReason, VfsError};

/// The largest glob pattern, in bytes, a caller may supply.
///
/// The recursion-free matcher is linear, but an unbounded pattern is still
/// a cheap denial-of-service lever, so an over-long pattern is refused
/// outright.
const MAX_GLOB_PATTERN_BYTES: usize = 1024;

/// Validates a raw glob pattern as written, before canonicalization: the
/// length, control characters, backslashes, and then the wildcard
/// grammar. Each refusal names the rule the pattern broke, so every glob
/// site reports the same [`PathReason`].
pub(crate) fn validate_glob_pattern(pattern: &str) -> Result<(), PathReason> {
    if pattern.len() > MAX_GLOB_PATTERN_BYTES {
        return Err(PathReason::TooLong);
    }
    if pattern.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(PathReason::Control);
    }
    if pattern.contains('\\') {
        return Err(PathReason::Backslash);
    }
    validate_glob_grammar(pattern).map_err(|_| PathReason::Wildcard)
}

/// A backend sees the root slash even for a relative pattern. Allow that
/// byte only at the backend, after the caller's spelling has been checked.
pub(crate) fn validate_canonical_glob(pattern: &str) -> Result<(), VfsError> {
    validate_glob_pattern(pattern.strip_prefix('/').unwrap_or(pattern)).map_err(|reason| {
        VfsError::InvalidPath {
            path: pattern.to_owned(),
            reason,
        }
    })
}

/// Validates the glob grammar, rejecting unsupported forms.
///
/// Globset parses each segment independently, so braces and classes cannot
/// span directories. Only a whole `**` segment can cross a separator.
/// There is no escape syntax, so a backslash is unsupported and runs of
/// three or more `*` are rejected rather than silently reinterpreted.
pub(crate) fn validate_glob_grammar(pattern: &str) -> Result<(), &'static str> {
    if pattern.contains('\\') {
        return Err("pattern does not support backslash escapes");
    }
    let bytes = pattern.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'*' {
            index += 1;
            continue;
        }
        let run_start = index;
        while index < bytes.len() && bytes[index] == b'*' {
            index += 1;
        }
        let run_len = index - run_start;
        if run_len > 2 {
            return Err("more than two consecutive '*' are not supported");
        }
        if run_len == 2 {
            let before_ok = run_start == 0 || bytes[run_start - 1] == b'/';
            let after_ok = index == bytes.len() || bytes[index] == b'/';
            if !before_ok || !after_ok {
                return Err("'**' must occupy a whole path segment");
            }
        }
    }
    for part in pattern.split('/') {
        segment(part).map_err(|_| "Close classes and braces within one segment; use separate patterns for different paths")?;
    }
    Ok(())
}

fn segment(part: &str) -> Result<globset::Glob, globset::Error> {
    globset::GlobBuilder::new(part)
        .literal_separator(true)
        .backslash_escape(false)
        .build()
}

pub(crate) enum GlobToken {
    Recursive,
    Literal(Box<str>),
    Component(globset::GlobMatcher),
}

pub(crate) fn compile_glob(pattern: &[u8]) -> Vec<GlobToken> {
    let Ok(pattern) = std::str::from_utf8(pattern) else {
        return Vec::new();
    };
    debug_assert!(
        validate_glob_grammar(pattern).is_ok(),
        "compile_glob requires validated grammar"
    );
    crate::handle::path_segments(pattern)
        .map(|part| {
            if part == "**" {
                GlobToken::Recursive
            } else if !part.contains(['*', '?', '[', '{']) {
                GlobToken::Literal(part.into())
            } else {
                #[expect(
                    clippy::expect_used,
                    reason = "segments were validated before compilation"
                )]
                GlobToken::Component(segment(part).expect("validated segment").compile_matcher())
            }
        })
        .collect()
}

pub(crate) fn matches_tokens(tokens: &[GlobToken], text: &[u8]) -> bool {
    std::str::from_utf8(text).is_ok_and(|path| accepts(tokens, path, false))
}

/// Prefix mode also accepts a reachable state with segments still to consume.
pub(crate) fn accepts(tokens: &[GlobToken], path: &str, prefix: bool) -> bool {
    let mut state = vec![false; tokens.len() + 1];
    state[0] = true;
    for (i, t) in tokens.iter().enumerate() {
        if i + 1 < tokens.len() && matches!(t, GlobToken::Recursive) {
            state[i + 1] = state[i];
        }
    }
    for name in crate::handle::path_segments(path) {
        let mut before = state[0];
        state[0] = false;
        for (i, t) in tokens.iter().enumerate() {
            let after = match t {
                // A final ** must consume at least one descendant.
                GlobToken::Recursive if i + 1 == tokens.len() => before || state[i + 1],
                GlobToken::Recursive => state[i + 1] || state[i],
                GlobToken::Literal(literal) => before && literal.as_ref() == name,
                GlobToken::Component(m) => before && m.is_match(name),
            };
            before = std::mem::replace(&mut state[i + 1], after);
        }
    }
    if prefix {
        state.into_iter().any(|x| x)
    } else {
        state[tokens.len()]
    }
}
#[cfg(test)]
mod tests {
    use super::{
        MAX_GLOB_PATTERN_BYTES, compile_glob, matches_tokens, validate_canonical_glob,
        validate_glob_pattern,
    };
    use crate::error::PathReason;

    /// Matches `text` against a glob `pattern` where `*` stays within a
    /// segment and `**` spans `/`. Bounded iterative dynamic programming over
    /// reachable text positions, with no recursion and no suffix backtracking:
    /// `O(tokens * text_len)` time and `O(text_len)` space. Compiles and
    /// matches in one shot; retained as the parity reference for
    /// [`matches_tokens`].
    fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
        matches_tokens(&compile_glob(pattern), text)
    }

    #[test]
    fn pattern_validation_names_the_rule_each_broken_pattern_breaks() {
        let over_long = "a".repeat(MAX_GLOB_PATTERN_BYTES + 1);
        assert_eq!(validate_glob_pattern(&over_long), Err(PathReason::TooLong));
        assert!(validate_canonical_glob(&over_long).is_err());
        assert!(validate_canonical_glob(&format!("/{over_long}")).is_err());
        assert_eq!(validate_glob_pattern("a\u{0}b"), Err(PathReason::Control));
        assert_eq!(validate_glob_pattern("a\\b"), Err(PathReason::Backslash));
        assert_eq!(validate_glob_pattern("a/***/b"), Err(PathReason::Wildcard));
        assert_eq!(validate_glob_pattern("a/**b"), Err(PathReason::Wildcard));
        assert_eq!(validate_glob_pattern("ok/*.txt"), Ok(()));
    }

    #[test]
    fn compiled_and_one_shot_match_expected_results_across_many_paths() {
        // A pattern compiled once and reused across many keys must produce
        // the pinned result for every key. The one-shot matcher is checked
        // against the same independent expectations.
        let paths = [
            "a.txt",
            "src/a.rs",
            "src/b.rs",
            "src/deep/c.rs",
            "src/deep/deeper/d.rs",
            "notes/today.md",
        ];
        for (pattern, expected) in [
            ("*.txt", [true, false, false, false, false, false]),
            ("src/*.rs", [false, true, true, false, false, false]),
            ("src/**/*.rs", [false, true, true, true, true, false]),
            ("**/*.md", [false, false, false, false, false, true]),
            ("src/**", [false, true, true, true, true, false]),
            ("no*match", [false, false, false, false, false, false]),
        ] {
            let tokens = compile_glob(pattern.as_bytes());
            for (path, expected) in paths.iter().zip(expected) {
                assert_eq!(
                    matches_tokens(&tokens, path.as_bytes()),
                    expected,
                    "compiled pattern {pattern:?} produced the wrong result for {path:?}",
                );
                assert_eq!(
                    glob_match(pattern.as_bytes(), path.as_bytes()),
                    expected,
                    "one-shot pattern {pattern:?} produced the wrong result for {path:?}",
                );
            }
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "compile_glob requires validated grammar")]
    fn compile_glob_rejects_unvalidated_direct_input_in_debug_builds() {
        let _ = compile_glob(b"bad/***/pattern");
    }
}
