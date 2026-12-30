//! Section path parsing, escaping, and error formatting for `/`-separated
//! titles.
//!
//! Reach for [`split`] when the caller enforces its own rules on which
//! path forms are allowed, such as relative paths, `..`, `//`, or `[n]`
//! indices. Reach for [`Path`] when targeting a section inside parsed
//! Markdown blocks, where paths must start with `/` and cannot contain
//! `..`. Use [`escape_title`] or [`push_escaped_title`] to turn a
//! non-empty, trimmed section title back into a step that [`split`] reads
//! unchanged.
//!
//! For matching blocks by kind (or `*` for every block) rather than
//! locating a section by heading path, use [`crate::Selector`] instead.
//!
//! This module only parses syntax, escapes titles, and formats lookup
//! diagnostics; it never walks blocks or evaluates indices itself. Every
//! failure is a plain `String` message with no caller function name in
//! front, so the caller wraps it into its own error type.

use std::fmt;

use crate::selector::at_lines;

/// One parsed step in a section path: its search depth, decoded title, and
/// optional match index.
///
/// You inspect `Step` values from [`Steps::steps`] or [`Path::steps`] when
/// walking a section tree. Its [`fmt::Display`] output formats the step
/// back into path syntax (`//` prefix if [`Step::deep`], escaped
/// [`Step::title`], and `[n]` suffix if [`Step::index`] is set).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// Whether this step was preceded by `//`, asking the caller's lookup
    /// to search at any depth rather than only direct children.
    ///
    /// Note that a leading `//` in a path such as `//Extras` sets both
    /// [`Steps::from_top`] and `deep: true` on the first step.
    pub deep: bool,
    /// The section title named by this step, with escapes decoded and
    /// surrounding Unicode whitespace trimmed.
    ///
    /// Guaranteed non-empty for steps returned by [`split`] and
    /// [`Path::parse`].
    pub title: String,
    /// The optional nonzero `[n]` index written at the end of this step.
    ///
    /// [`split`] accepts any nonzero `i64` without interpreting its sign
    /// (overflowing digits saturate to `i64::MAX` or `i64::MIN`). Callers
    /// following this crate's indexing convention ([`crate::position`] and
    /// [`crate::nth`]) count positive values from 1 at the front and
    /// negative values from -1 at the back.
    pub index: Option<i64>,
}

/// The raw result of [`split`]: whether a path started with `/` and its
/// ordered steps.
///
/// Use `Steps` when the caller applies custom rules to path forms - for
/// example, accepting relative or `..` steps while rejecting `//` or `[n]`
/// indices. If you are addressing a section in parsed Markdown blocks, use
/// [`Path`] via [`Path::parse`] instead so those rules are enforced for
/// you.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Steps {
    /// Whether the trimmed path began with `/`.
    ///
    /// A leading `//` also sets this to `true` and marks the first step's
    /// [`Step::deep`] as `true`.
    pub from_top: bool,
    /// The parsed steps in order, guaranteed to contain at least one step
    /// when returned by [`split`].
    pub steps: Vec<Step>,
}

/// Parses a `/`-separated section path into [`Steps`] using the shared
/// path grammar.
///
/// Use `split` when the caller decides for itself whether to allow
/// relative paths, `..`, `//`, or `[n]` indices (for example, prompt
/// section paths). To enforce parsed-text rules up front (leading `/`
/// required, `..` rejected, `//` and `[n]` allowed), call [`Path::parse`]
/// instead.
///
/// # Grammar
///
/// - Leading and trailing Unicode whitespace around `given` and around
///   each step's title is trimmed.
/// - A single leading `/` sets [`Steps::from_top`] to `true`; `//` before
///   any step sets [`Step::deep`] to `true` on that step (including a
///   leading `//`, which sets both).
/// - The only escape sequences are `\/` (literal `/`), `\\` (literal `\`),
///   and `\[` (literal `[` that does not open an index).
/// - Only the last `[` in a step can open an index. A trailing `[integer]`
///   (an optional `-` followed by one or more ASCII digits) whose `[` is
///   not escaped is parsed as [`Step::index`]. Trailing whitespace after
///   `]` is allowed. Other brackets (such as `[old]`, `[+1]`, `[1.5]`,
///   `[ 1 ]`, or `[]`) stay in the title.
/// - Integer values outside `i64` saturate to `i64::MAX` for positive
///   numbers or `i64::MIN` for negative numbers.
/// - `..` is returned as a normal [`Step::title`] without special meaning.
///
/// For example, `"/a\\[1][2]"` splits into one step with title `a[1]` and
/// index `Some(2)`, while `"/a[1]\\[2]"` keeps `a[1][2]` as the title with
/// index `None`.
///
/// # Errors
///
/// Returns an `Err(String)` message (without a caller function prefix) if
/// `given` contains:
///
/// - an empty step (such as `""`, `"/"`, `"//"`, `"a/"`, `"///a"`,
///   `"/a/ /b"`, or `"[1]"` with no title before the index),
/// - an unknown escape (any `\` not followed by `/`, `\`, or `[`) or a
///   trailing `\`, or
/// - an index equal to zero (such as `[0]`, `[-0]`, or `[000]`).
pub fn split(given: &str) -> Result<Steps, String> {
    let trimmed = given.trim();
    let (from_top, mut rest) = match trimmed.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, trimmed),
    };
    let mut steps = Vec::new();
    loop {
        let (deep, text) = match rest.strip_prefix('/') {
            Some(text) => (true, text),
            None => (false, rest),
        };
        let (step, after) = step(given, deep, text)?;
        steps.push(step);
        match after {
            Some(after) => rest = after,
            None => return Ok(Steps { from_top, steps }),
        }
    }
}

/// Reads one step from the front of `text`. Returns it with the text
/// after the slash that ends it, or `None` when the step ends the path.
fn step<'a>(given: &str, deep: bool, text: &'a str) -> Result<(Step, Option<&'a str>), String> {
    let mut title = String::new();
    // Where the last `[` sits in `title`, and whether it was escaped.
    let mut bracket = None;
    let mut after = None;
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '/' => {
                after = text.get(at + 1..);
                break;
            }
            '\\' => match chars.next() {
                Some((_, escaped @ ('/' | '\\' | '['))) => {
                    if escaped == '[' {
                        bracket = Some((title.len(), true));
                    }
                    title.push(escaped);
                }
                Some((_, other)) => {
                    return Err(format!(
                        "path \"{given}\" has an unknown escape \"\\{other}\"; the escapes are \
                         \"\\/\", \"\\\\\", and \"\\[\""
                    ));
                }
                None => return Err(format!("path \"{given}\" ends in a backslash")),
            },
            _ => {
                if c == '[' {
                    bracket = Some((title.len(), false));
                }
                title.push(c);
            }
        }
    }
    let index = index(given, &mut title, bracket)?;
    let Some(title) = finish_title(title) else {
        return Err(format!("path \"{given}\" has an empty step"));
    };
    let step = Step { deep, title, index };
    Ok((step, after))
}

/// Trim the decoded title in place, unless a long index or whitespace
/// would leave it holding more than twice its size. Allow a small buffer
/// even for one-letter titles.
fn finish_title(mut title: String) -> Option<String> {
    let right_trimmed = title.trim_end();
    let trimmed = right_trimmed.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    if title.capacity() > trimmed.len().saturating_mul(2).max(8) {
        return Some(trimmed.to_owned());
    }
    let end = right_trimmed.len();
    let start = end - trimmed.len();
    title.truncate(end);
    if start != 0 {
        title.drain(..start);
    }
    Some(title)
}

/// Takes the index off the end of a step's text, when it has one: a
/// bracketed integer at the very end whose bracket, at `bracket`, was not
/// escaped.
fn index(
    given: &str,
    title: &mut String,
    bracket: Option<(usize, bool)>,
) -> Result<Option<i64>, String> {
    let Some((open, false)) = bracket else {
        return Ok(None);
    };
    let Some(digits) = title
        .trim_end()
        .get(open + 1..)
        .and_then(|inner| inner.strip_suffix(']'))
        .filter(|inner| is_integer(inner))
    else {
        return Ok(None);
    };
    let n = digits.parse::<i64>().unwrap_or(if digits.starts_with('-') {
        i64::MIN
    } else {
        i64::MAX
    });
    if n == 0 {
        return Err(format!(
            "path \"{given}\" has index 0; an index is a nonzero integer"
        ));
    }
    title.truncate(open);
    Ok(Some(n))
}

/// Whether `text` is digits, with or without a `-` in front.
fn is_integer(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// Returns `title` escaped for use as a single path step, without adding
/// any `/` separator, so [`split`] reads a non-empty, trimmed `title` back
/// unchanged.
///
/// Escapes every `\`, every `/`, and the `[` of a trailing `[integer]`
/// suffix (an optional `-` followed by one or more ASCII digits at the very
/// end of `title`). For example, `"Appendix [2]"` becomes `r"Appendix \[2]"`
/// and `"Notes [old]"` is returned unchanged. Trailing zero or oversized
/// integer suffixes such as `"[0]"` are also escaped so [`split`] does not
/// reject or parse them as indices.
///
/// This function does not trim `title` or reject empty strings; if `title`
/// is empty or whitespace-only, [`split`] will still reject the resulting
/// step. Choose [`push_escaped_title`] instead when building a multi-step
/// path into an existing `String` buffer.
#[must_use]
pub fn escape_title(title: &str) -> String {
    let mut step = String::new();
    push_escaped_title(&mut step, title);
    step
}

/// Appends `title`, escaped as a single path step, onto `path` without
/// adding a `/` separator.
///
/// Applies the exact same escaping rules as [`escape_title`]: escapes every
/// `\`, every `/`, and the `[` of a trailing `[integer]` suffix (an
/// optional `-` followed by one or more ASCII digits at the very end of
/// `title`). The caller is responsible for pushing any `/` separator before
/// calling this function.
///
/// Prefer this over [`escape_title`] when assembling a multi-step path in a
/// loop so all steps reuse `path`'s buffer. It writes directly into `path`
/// with no intermediate `String`, calling `push_str` directly when nothing
/// needs escaping and reserving `title.len() + extra` bytes upfront (for
/// `title` plus the inserted backslashes) otherwise.
pub fn push_escaped_title(path: &mut String, title: &str) {
    // Size the output before writing. Only the last bracket can open
    // an index, and an integer suffix contains no characters to escape.
    let mut separators = 0;
    let mut bracket = None;
    for (at, byte) in title.bytes().enumerate() {
        match byte {
            b'\\' | b'/' => separators += 1,
            b'[' => bracket = Some(at),
            _ => {}
        }
    }
    let index = bracket.filter(|&open| {
        title
            .get(open + 1..)
            .and_then(|inner| inner.strip_suffix(']'))
            .is_some_and(is_integer)
    });
    let extra = separators + usize::from(index.is_some());
    if extra == 0 {
        path.push_str(title);
        return;
    }
    path.reserve(title.len() + extra);
    for (at, ch) in title.char_indices() {
        if matches!(ch, '\\' | '/') || index == Some(at) {
            path.push('\\');
        }
        path.push(ch);
    }
}

impl fmt::Display for Step {
    /// Formats this step back into path syntax: `//` if [`Step::deep`] is
    /// `true`, the escaped [`Step::title`], and `[n]` if [`Step::index`]
    /// is `Some(n)`.
    ///
    /// Does not write a single leading `/` for non-deep steps, so callers
    /// assembling a full path add `/` before non-deep steps except the
    /// first step of a relative path (`Steps::from_top == false`), and
    /// never add an extra `/` directly before a deep step (which already
    /// starts with `//`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.deep {
            f.write_str("//")?;
        }
        f.write_str(&escape_title(&self.title))?;
        match self.index {
            Some(n) => write!(f, "[{n}]"),
            None => Ok(()),
        }
    }
}

/// A validated section path over parsed Markdown blocks.
///
/// For a `Path`, its trimmed input started with `/`, decoded into at least
/// one non-empty step, and contains no `..` step, while allowing `//` deep
/// searches and nonzero `[n]` indices.
///
/// Use `Path` via [`Path::parse`] when looking up sections in parsed
/// Markdown documents. For path grammars with different rules (such as
/// relative or `..` paths without `//` or `[n]`), use [`split`] instead.
/// `Path` does not retain the original input string or perform the lookup
/// itself; the caller walks its blocks using [`Path::steps`] and passes the
/// original string to [`Path::no_match`] or [`Path::ambiguous`] to format
/// failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Path {
    /// The steps, in order. There is at least one.
    steps: Vec<Step>,
}

impl Path {
    /// Parses and validates a section path over parsed Markdown blocks.
    ///
    /// Calls [`split`] for the shared step, escape, trimming, and index
    /// grammar, then enforces that the path starts with `/` and contains no
    /// `..` step. Deep `//` steps (including a leading `//`) and nonzero
    /// `[n]` indices are accepted.
    ///
    /// Use [`split`] instead if the caller allows relative paths or `..`
    /// steps, or needs to reject `//` or `[n]`.
    ///
    /// # Errors
    ///
    /// Returns an `Err(String)` message (without a caller function prefix)
    /// if [`split`] rejects `given`, if the trimmed path does not start
    /// with `/`, or if any step's decoded title is `".."`.
    pub fn parse(given: &str) -> Result<Path, String> {
        let Steps { from_top, steps } = split(given)?;
        if !from_top {
            return Err(format!("a path starts with \"/\", got \"{given}\""));
        }
        if steps.iter().any(|step| step.title == "..") {
            return Err(format!(
                "path \"{given}\" uses \"..\"; parsed text has no parent to step to"
            ));
        }
        Ok(Path { steps })
    }

    /// Returns the validated steps in order, guaranteed non-empty.
    ///
    /// The caller walks its parsed blocks against this slice to resolve the
    /// path, using [`Step::deep`] to choose between direct children and
    /// descendants and [`Step::index`] to pick among duplicate titles.
    #[must_use]
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// Formats an error message reporting that step `number` (1-based)
    /// matched no section.
    ///
    /// Pass the original `given` string handed to [`Path::parse`] (it is
    /// trimmed in the output) and the 1-based index of the step that failed
    /// to match. The referenced step is rendered with [`Step`]'s [`fmt::Display`]
    /// implementation.
    /// If `number` is zero or greater than the step count, the quoted step
    /// name in the message is empty.
    #[must_use]
    pub fn no_match(&self, given: &str, number: usize) -> String {
        let step = number
            .checked_sub(1)
            .and_then(|at| self.steps.get(at))
            .map(Step::to_string)
            .unwrap_or_default();
        format!(
            "path \"{}\" matches no section; step {number}, \"{step}\", matches nothing",
            given.trim()
        )
    }

    /// Formats an error message reporting that the final step of `given`
    /// matched multiple sections and suggesting an index such as
    /// `"{given}[1]"`.
    ///
    /// Pass the original path string (it is trimmed in the output) and one
    /// entry in `lines` per matching section, holding that section's line
    /// number or `None` if unknown. The message includes `, at line ...` or
    /// `, at lines ...` only when every entry in `lines` is `Some(_)`; if
    /// any entry is `None` or `lines` is empty, line numbers are omitted so
    /// the message never prints a partial list.
    ///
    /// This helper formats the message verbatim without checking that
    /// `lines.len() >= 2` or whether `given` already ends with an index.
    #[must_use]
    pub fn ambiguous(given: &str, lines: &[Option<i64>]) -> String {
        let given = given.trim();
        format!(
            "path \"{given}\" is ambiguous; it matches {} sections{}; add an index such as \
             \"{given}[1]\"",
            lines.len(),
            at_lines(lines)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Path, Step, Steps, escape_title, split};

    fn step(title: &str) -> Step {
        Step {
            deep: false,
            title: title.to_owned(),
            index: None,
        }
    }

    fn deep(title: &str) -> Step {
        Step {
            deep: true,
            ..step(title)
        }
    }

    fn indexed(title: &str, n: i64) -> Step {
        Step {
            index: Some(n),
            ..step(title)
        }
    }

    /// Asserts that `given` has no leading slash and splits into `steps`.
    #[track_caller]
    fn assert_relative(given: &str, steps: &[Step]) {
        let expected = Steps {
            from_top: false,
            steps: steps.to_vec(),
        };
        assert_eq!(split(given), Ok(expected), "{given:?}");
    }

    /// Asserts that `given` starts with a slash and splits into `steps`.
    #[track_caller]
    fn assert_from_top(given: &str, steps: &[Step]) {
        let expected = Steps {
            from_top: true,
            steps: steps.to_vec(),
        };
        assert_eq!(split(given), Ok(expected), "{given:?}");
    }

    #[test]
    fn a_path_is_steps_separated_by_slashes() {
        assert_relative("Template", &[step("Template")]);
        assert_relative("../Review", &[step(".."), step("Review")]);
        assert_relative("a/b/c", &[step("a"), step("b"), step("c")]);
        assert_from_top("/Guide/Setup", &[step("Guide"), step("Setup")]);
        assert_relative("## Rules", &[step("## Rules")]);
    }

    #[test]
    fn a_doubled_slash_marks_the_step_after_it() {
        assert_from_top("//Extras", &[deep("Extras")]);
        assert_from_top("/Guide//Extras", &[step("Guide"), deep("Extras")]);
        assert_from_top("//A//B", &[deep("A"), deep("B")]);
        assert_relative("a//b", &[step("a"), deep("b")]);
    }

    #[test]
    fn whitespace_around_the_path_and_around_each_step_is_ignored() {
        assert_relative(" .. / Review ", &[step(".."), step("Review")]);
        assert_from_top("\t/ Guide /  Set up \n", &[step("Guide"), step("Set up")]);
        assert_from_top("/Log/ Entry [2] ", &[step("Log"), indexed("Entry", 2)]);
    }

    #[test]
    fn trimming_reuses_the_decoded_buffer_and_preserves_unicode_boundaries() {
        for raw in ["Guide", "\u{2003}東京\u{3000}", "🍵\t"] {
            let decoded = raw.to_owned();
            let buffer = decoded.as_ptr();
            let title = super::finish_title(decoded).unwrap();
            assert_eq!(title, raw.trim());
            assert_eq!(title.as_ptr(), buffer);
        }
    }

    #[test]
    fn short_titles_do_not_retain_long_indices_or_whitespace() {
        let padding = " ".repeat(8192);
        let path = format!("/a[{}]/{padding}β{padding}/c", "9".repeat(8192));
        let parsed = split(&path).unwrap();
        assert_eq!(parsed.steps, [indexed("a", i64::MAX), step("β"), step("c")]);
        assert!(parsed.steps.iter().all(|s| s.title.capacity() <= 8));
    }

    #[test]
    fn a_bracketed_integer_at_the_end_of_a_step_is_its_index() {
        assert_from_top("/Log/Entry[1]", &[step("Log"), indexed("Entry", 1)]);
        assert_from_top("/Log/Entry[-1]", &[step("Log"), indexed("Entry", -1)]);
        let second = Step {
            index: Some(2),
            ..deep("A")
        };
        assert_from_top("//A[2]/B[12]", &[second, indexed("B", 12)]);
        assert_relative("Topics[1]", &[indexed("Topics", 1)]);
        assert_from_top("/a[1][2]", &[indexed("a[1]", 2)]);
    }

    #[test]
    fn any_other_bracket_is_part_of_the_title() {
        for title in [
            "[Draft] Notes",
            "Notes [old]",
            "a[1]b",
            "a[]",
            "a[1.5]",
            "a[+1]",
            "a[ 1 ]",
            "a[--1]",
            "a]",
            "a[1",
        ] {
            assert_from_top(&format!("/{title}"), &[step(title)]);
        }
    }

    #[test]
    fn the_three_escapes_put_a_slash_a_backslash_and_a_bracket_in_a_title() {
        assert_relative(r"Input\/Output", &[step("Input/Output")]);
        assert_from_top(r"/a\\b/c", &[step(r"a\b"), step("c")]);
        assert_from_top(r"/Appendix \[2]", &[step("Appendix [2]")]);
        assert_from_top(r"/a\[1][2]", &[indexed("a[1]", 2)]);
        assert_from_top(r"/a[1]\[2]", &[step("a[1][2]")]);
        assert_relative(r"\/\/", &[step("//")]);
    }

    #[test]
    fn an_index_too_large_to_count_with_is_kept_as_the_largest() {
        assert_from_top("/a[99999999999999999999]", &[indexed("a", i64::MAX)]);
        assert_from_top("/a[-99999999999999999999]", &[indexed("a", i64::MIN)]);
    }

    #[test]
    fn an_empty_step_is_refused() {
        for path in [
            "", "  ", "/", "//", "Guide/", "../", "/Guide/", "///a", "/a/ /b", "[1]", "/a/[2]",
        ] {
            assert_eq!(
                split(path),
                Err(format!("path \"{path}\" has an empty step")),
                "{path:?}"
            );
        }
    }

    #[test]
    fn any_other_backslash_is_refused() {
        for (path, escape) in [(r"/a\b", r"\b"), (r"a\]", r"\]"), (r"\.\./a", r"\.")] {
            assert_eq!(
                split(path),
                Err(format!(
                    r#"path "{path}" has an unknown escape "{escape}"; the escapes are "\/", "\\", and "\[""#
                )),
                "{path}"
            );
        }
        assert_eq!(
            split(r"/a\"),
            Err(r#"path "/a\" ends in a backslash"#.to_owned())
        );
    }

    #[test]
    fn an_index_of_zero_is_refused() {
        for path in ["/Log/Entry[0]", "/Log/Entry[-0]", "/Log/Entry[000]"] {
            assert_eq!(
                split(path),
                Err(format!(
                    "path \"{path}\" has index 0; an index is a nonzero integer"
                )),
                "{path}"
            );
        }
    }

    #[test]
    fn a_step_is_written_as_a_path_shows_it() {
        assert_eq!(step("Nope").to_string(), "Nope");
        assert_eq!(deep("Nope").to_string(), "//Nope");
        assert_eq!(indexed("Entry", 3).to_string(), "Entry[3]");
        assert_eq!(indexed("Entry", -1).to_string(), "Entry[-1]");
        assert_eq!(step("Input/Output").to_string(), r"Input\/Output");
    }

    #[test]
    fn an_escaped_title_reads_back_as_the_title() {
        for title in [
            "Plain",
            "Input/Output",
            r"back\slash",
            "Appendix [2]",
            "Appendix [-2]",
            "[Draft] Notes",
            "Notes [old]",
            r"a\/b[3]",
            "a[1][2]",
            "## Rules",
        ] {
            assert_from_top(&format!("/{}", escape_title(title)), &[step(title)]);
        }
        assert_eq!(escape_title("Appendix [2]"), r"Appendix \[2]");
        assert_eq!(escape_title("Notes [old]"), "Notes [old]");
        assert_eq!(escape_title(r"C:\Users"), r"C:\\Users");
    }

    #[test]
    fn a_path_keeps_its_buffer_and_each_escaped_title_reads_back_separately() {
        let mut path = String::with_capacity(256);
        let original = path.as_ptr();
        let titles = ["Main", r"Input/Output\", "東京[-2]", "A[0]", r"\/[3]"];
        for title in titles {
            path.push('/');
            super::push_escaped_title(&mut path, title);
        }
        assert_eq!(path.as_ptr(), original);
        assert_from_top(&path, &titles.map(step));
    }

    #[test]
    fn escaped_unicode_titles_preserve_literal_brackets_and_backslashes() {
        for (title, escaped) in [
            ("東京[0]", r"東京\[0]"),
            (r"🍵\/a[1][-2]", r"🍵\\\/a[1]\[-2]"),
            (r"é\[00]", r"é\\\[00]"),
            ("a[1][x]", "a[1][x]"),
            ("a[1/2]", r"a[1\/2]"),
            ("β[999999999999999999999]", r"β\[999999999999999999999]"),
        ] {
            assert_eq!(escape_title(title), escaped);
            assert_from_top(&format!("/{escaped}"), &[step(title)]);
        }
    }

    #[test]
    fn a_path_over_parsed_text_starts_at_the_top_and_has_no_parent_step() {
        let path = Path::parse("/Guide//Extras[1]").unwrap();
        let last = Step {
            index: Some(1),
            ..deep("Extras")
        };
        assert_eq!(path.steps(), [step("Guide"), last]);
        assert_eq!(
            Path::parse("Guide/Setup"),
            Err(r#"a path starts with "/", got "Guide/Setup""#.to_owned())
        );
        assert_eq!(
            Path::parse("/Guide/../Usage"),
            Err(
                r#"path "/Guide/../Usage" uses ".."; parsed text has no parent to step to"#
                    .to_owned()
            )
        );
        assert_eq!(
            Path::parse("/Guide/"),
            Err(r#"path "/Guide/" has an empty step"#.to_owned())
        );
    }

    #[test]
    fn a_path_that_names_nothing_says_which_step_kept_nothing() {
        for (given, number, message) in [
            (
                "/Guide/Nope",
                2,
                r#"path "/Guide/Nope" matches no section; step 2, "Nope", matches nothing"#,
            ),
            (
                "/Log/Entry[3]",
                2,
                r#"path "/Log/Entry[3]" matches no section; step 2, "Entry[3]", matches nothing"#,
            ),
            (
                " //Nope ",
                1,
                r#"path "//Nope" matches no section; step 1, "//Nope", matches nothing"#,
            ),
        ] {
            let path = Path::parse(given).unwrap();
            assert_eq!(path.no_match(given, number), message);
        }
    }

    #[test]
    fn a_path_that_names_several_sections_asks_for_an_index() {
        assert_eq!(
            Path::ambiguous("//Items", &[Some(5), Some(12)]),
            r#"path "//Items" is ambiguous; it matches 2 sections, at lines 5 and 12; add an index such as "//Items[1]""#
        );
        assert_eq!(
            Path::ambiguous("/Log/Entry", &[Some(3), None, Some(9)]),
            r#"path "/Log/Entry" is ambiguous; it matches 3 sections; add an index such as "/Log/Entry[1]""#
        );
    }
}
