//! Writes source-preserving Markdown [`Block`] trees back to text and shifts
//! heading levels in embedded Markdown.
//!
//! Reach for [`render`](fn@render) when you already have a slice of [`Block`]
//! values and want one owned `String`. Reach for [`Writer`] when blocks arrive
//! one at a time as `(kind, source)` pairs (for example, when re-emitting
//! blocks from another representation) and you want to avoid building a
//! `Vec<Block>`. Reach for [`write_shifted`] when embedding raw Markdown under
//! an outer heading and appending it directly to an existing `String` with its
//! headings moved down.
//!
//! Pick another module when you need to parse Markdown into blocks
//! ([`parse`](fn@crate::parse), [`parse_body`](crate::parse_body)) or navigate
//! and filter a parsed tree ([`split`](crate::split), [`Path`](crate::Path),
//! [`Selector`](crate::Selector)). Pick `pulldown-cmark` directly when you
//! need to render HTML or rebuild Markdown from an inline AST.
//!
//! Rendering preserves each block's source text rather than re-serializing its
//! other fields, and [`Writer`] inserts only the line endings needed to keep
//! blocks on separate lines and adjacent prose blocks separated by a blank
//! line. When combining any two blocks that are not both prose whose Markdown
//! syntax could merge without a blank line, the caller supplies that blank
//! line.

use std::borrow::Cow;

use crate::{Block, Kind};

/// Writes a slice of [`Block`] values as Markdown by emitting each block's raw
/// source in file order, placing a section's source before the blocks nested
/// under it.
///
/// Choose `render` when you already have a `&[Block]` slice and want a single
/// owned `String`. Choose [`Writer`] when blocks arrive one at a time as
/// `(kind, source)` pairs or when you do not want to construct [`Block`]
/// values. Choose [`write_shifted`] when you have raw `&str` Markdown and want
/// to append it to an existing `String` while shifting headings down.
///
/// Only each block's `source`, its nesting under [`Block::Section`], and
/// whether its kind is [`Kind::Prose`] affect the output; other fields on a
/// block (such as a section's `title` or `level`, a fence's `lang` or `text`,
/// or a prose block's `text`) are never serialized. Internally, `render` feeds
/// every block to a [`Writer`] in order, pre-sizing the output buffer to the
/// total byte length of all block sources (it grows if separators are added).
///
/// # Automatic Behavior and Caller Duties
///
/// - For non-blank input parsed by a single [`parse`](fn@crate::parse) or
///   [`parse_body`](crate::parse_body) call, every character of normalized
///   input belongs to a block, prose runs are maximal, and only the last block
///   can lack a trailing newline. `render` therefore reproduces the input
///   without a leading UTF-8 byte order mark (`\u{feff}`) and with `\n` line
///   endings.
/// - Blank-only input produces no blocks, so passing an empty slice returns an
///   empty `String`.
/// - When combining blocks from different parses or synthetic blocks, the
///   [`Writer`] separation rules apply: a `\n` is inserted before any
///   non-empty block that follows earlier non-empty output, if the output so
///   far does not end with `\n`, and a blank line is inserted between two
///   adjacent non-empty prose blocks if neither the previous output ends with
///   a blank line nor the next source starts with one.
/// - A block with an empty `source` writes nothing and does not keep adjacent
///   prose blocks from being separated; a [`Block::Section`] with an empty
///   `source` still renders its nested `blocks`.
/// - If two neighboring blocks (other than two prose blocks) could merge in
///   Markdown without a blank line, the caller must include the separating
///   blank line in their sources.
#[must_use]
pub fn render(blocks: &[Block]) -> String {
    let mut writer = Writer {
        out: String::with_capacity(source_bytes(blocks)),
        after_prose: false,
    };
    write_blocks(&mut writer, blocks);
    writer.finish()
}

/// Sums the raw source byte length of `blocks` and any nested blocks.
fn source_bytes(blocks: &[Block]) -> usize {
    blocks
        .iter()
        .map(|block| {
            let nested = match block {
                Block::Section { blocks, .. } => source_bytes(blocks),
                _ => 0,
            };
            block.source().len() + nested
        })
        .sum()
}

/// Appends Markdown `text` to `out`, shifting every heading down by `delta`
/// levels (clamped at level 6).
///
/// Choose `write_shifted` when embedding raw Markdown under an outer heading
/// and appending directly into an existing `String` buffer. Choose
/// [`render`](fn@render) or [`Writer`] when you already have parsed blocks or
/// want verbatim source output without rewriting headings.
///
/// # Behavior by Input
///
/// - **Empty `text`:** returns immediately without changing `out`, regardless
///   of `delta`.
/// - **Zero `delta`:** appends `text` to `out` verbatim. No parsing, byte
///   order mark removal, line-ending normalization, or heading rewriting runs,
///   and blank-only input is copied as given.
/// - **Nonzero `delta`:** parses `text` with [`parse_body`](crate::parse_body)
///   starting at line 1. Opening delimiter lines are treated as body Markdown
///   rather than YAML frontmatter, a single leading UTF-8 byte order mark
///   (`\u{feff}`) is dropped, `\r\n` and lone `\r` line endings become `\n`,
///   and blank-only input produces no blocks and appends nothing. Every
///   [`Block::Section`] heading (including nested sections) is rewritten as an
///   ATX heading at `level.saturating_add(delta).min(6)`. Non-section blocks
///   (such as fenced code blocks, including `#` comments inside them) keep
///   their normalized source unchanged.
///
/// # Heading Rewriting Details
///
/// - Both ATX and setext headings become ATX headings, preserving inline
///   Markdown as well as leading and trailing blank lines belonging to the
///   heading's source. Multi-line setext headings drop their underline and join
///   non-empty trimmed lines with single spaces.
/// - An empty heading emits only the `#` markers with no trailing space.
/// - A trailing newline on the heading line is preserved when the original
///   heading line had one or when trailing blank lines follow it.
/// - If a heading's text ends with a run of `#` preceded by a space or tab (or
///   consists only of `#`), a backslash (`\`) is inserted before that run so
///   the rewritten ATX heading preserves it as literal text instead of treating
///   it as a closing sequence.
///
/// # Caller Duties
///
/// `write_shifted` appends directly to `out` without checking how `out` ends.
/// If `out` is already non-empty and does not end with a newline, the caller
/// must push one before calling `write_shifted`.
///
/// # Example
///
/// With `delta` 1 and an empty `out` (`\n` marks a newline):
///
/// ```text
/// input:  Topic #\n---\n
/// output: ### Topic \#\n
/// ```
pub fn write_shifted(text: &str, delta: u8, out: &mut String) {
    if text.is_empty() {
        return;
    }
    if delta == 0 {
        out.push_str(text);
        return;
    }
    let blocks = crate::parse_body(text, 1);
    write_shifted_blocks(&blocks, delta, out);
}

/// Recursively writes `blocks` into `out` with headings shifted by `delta`.
fn write_shifted_blocks(blocks: &[Block], delta: u8, out: &mut String) {
    for block in blocks {
        match block {
            Block::Section {
                source,
                level,
                title,
                blocks,
                ..
            } => {
                let new_level = level.saturating_add(delta).min(6);
                write_shifted_heading(source, new_level, title, out);
                write_shifted_blocks(blocks, delta, out);
            }
            _ => out.push_str(block.source()),
        }
    }
}

/// Writes one heading's `source` at `new_level` (1..=6), preserving leading
/// and trailing blank lines and inline heading Markdown.
fn write_shifted_heading(source: &str, new_level: u8, title: &str, out: &mut String) {
    let lines: Vec<&str> = source.split_inclusive('\n').collect();
    let first = lines
        .iter()
        .position(|line| !is_blank(Some(line)))
        .unwrap_or(lines.len());
    for line in &lines[..first] {
        out.push_str(line);
    }
    let rest = &lines[first..];
    let last_non_blank = rest
        .iter()
        .rposition(|line| !is_blank(Some(line)))
        .map_or(0, |idx| idx + 1);
    let heading_lines = &rest[..last_non_blank];
    let trailing_blanks = &rest[last_non_blank..];

    let had_newline = heading_lines
        .last()
        .is_some_and(|line| line.ends_with('\n'));
    let content = extract_heading_text(heading_lines, title);
    for _ in 0..new_level {
        out.push('#');
    }
    if !content.is_empty() {
        out.push(' ');
        // A literal hash run at the end of the title would close the new
        // ATX heading, even if the original heading had its own closer.
        if let Some(prefix) = before_closing_hashes(&content) {
            out.push_str(prefix);
            out.push('\\');
            out.push_str(&content[prefix.len()..]);
        } else {
            out.push_str(&content);
        }
    }
    if had_newline || !trailing_blanks.is_empty() {
        out.push('\n');
    }
    for line in trailing_blanks {
        out.push_str(line);
    }
}

/// The prefix before a terminal run of hashes that ATX treats as a closer.
fn before_closing_hashes(text: &str) -> Option<&str> {
    let prefix = text.trim_end_matches('#');
    (prefix.len() < text.len() && (prefix.is_empty() || prefix.ends_with([' ', '\t'])))
        .then_some(prefix)
}

/// Extracts the inline Markdown text of an ATX or setext heading's lines,
/// borrowing from the source or fallback title until two parts need joining.
fn extract_heading_text<'a>(heading_lines: &[&'a str], title: &'a str) -> Cow<'a, str> {
    let Some(first_raw) = heading_lines.first() else {
        return Cow::Borrowed(title);
    };
    let trimmed = first_raw.trim_end_matches(['\r', '\n']);
    let after_indent = trimmed.trim_start_matches(' ');
    if heading_lines.len() == 1 && after_indent.starts_with('#') {
        let rest = after_indent.trim_start_matches('#');
        let rest = rest.trim_start_matches([' ', '\t']);
        let without_trailing_ws = rest.trim_end_matches([' ', '\t']);
        let content = before_closing_hashes(without_trailing_ws)
            .unwrap_or(without_trailing_ws)
            .trim_end_matches([' ', '\t']);
        return Cow::Borrowed(content);
    }
    // Setext heading: all lines except the final underline (`===` or `---`).
    let text_lines = if heading_lines.len() >= 2 {
        &heading_lines[..heading_lines.len() - 1]
    } else {
        heading_lines
    };
    let mut parts = text_lines
        .iter()
        .map(|line| line.trim())
        .filter(|part| !part.is_empty());
    let Some(first) = parts.next() else {
        return Cow::Borrowed(title);
    };
    let mut joined = Cow::Borrowed(first);
    for part in parts {
        let text = joined.to_mut();
        text.push(' ');
        text.push_str(part);
    }
    joined
}

/// Writes `blocks` and the blocks under them to `writer`.
fn write_blocks(writer: &mut Writer, blocks: &[Block]) {
    for block in blocks {
        writer.write(block.kind().name(), block.source());
        if let Block::Section { blocks, .. } = block {
            write_blocks(writer, blocks);
        }
    }
}

/// Incrementally assembles block sources into a single Markdown `String`,
/// adding only the minimal line endings needed to keep blocks separated.
///
/// One `Writer` holds the Markdown text emitted so far and remembers whether
/// the most recent non-empty block was prose. Choose `Writer` when blocks
/// arrive one at a time as `(kind, source)` pairs (for example, when
/// re-emitting blocks from another representation) or when you want to avoid
/// allocating a `Vec<Block>`. Choose [`render`](fn@render) when you already
/// have a `&[Block]` slice, and choose [`write_shifted`] when appending raw
/// Markdown whose headings must be shifted down.
///
/// # Separation Rules
///
/// A block's `source` is written verbatim. Before a non-empty block that
/// follows earlier non-empty output, the writer may add up to two `\n`
/// characters:
///
/// 1. **New line per block:** if the output so far does not end with `\n`, one
///    `\n` is written first.
/// 2. **Blank line between prose:** if both the previous non-empty block and
///    the incoming block have kind `"prose"` (matching [`Kind::Prose`]'s
///    [`name`](Kind::name) exactly), and neither the output so far ends with a
///    blank line nor the incoming `source` starts with one, one extra `\n` is
///    written first so they do not merge into one paragraph. Lines containing
///    only spaces, tabs, `\r`, and `\n` count as blank.
///
/// Neither rule triggers between consecutive blocks from a single
/// [`parse`](fn@crate::parse) or [`parse_body`](crate::parse_body) call
/// (because only the last block can lack a trailing newline and parsed prose
/// runs are maximal), so writing a parsed document reproduces its normalized
/// source.
///
/// # Caller Duties
///
/// - Pass a section's own source before calling [`write`](Writer::write) for
///   each block nested under it.
/// - No blank line is added between any pair other than two consecutive prose
///   blocks. When combining other blocks whose Markdown syntax could merge
///   without a blank line, the caller supplies that blank line in `source`.
/// - Call [`finish`](Writer::finish) to consume the writer and retrieve the
///   accumulated `String`.
///
/// # Example
///
/// Calling `write` twice on a new `Writer` and then calling `finish`:
///
/// ```text
/// write("prose", "one")
/// write("prose", "two\n")
/// finish() -> "one\n\ntwo\n"
/// ```
#[derive(Debug, Default)]
pub struct Writer {
    /// The text written so far.
    out: String,
    /// Whether the last block written was prose.
    after_prose: bool,
}

impl Writer {
    /// Creates an empty `Writer` ready to accept block sources.
    ///
    /// Equivalent to `Writer::default()`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one block's raw `source` with the writer's separation rules.
    ///
    /// Pass the block's kind name (for example, from [`Kind::name`]). The
    /// writer checks `kind` strictly against `"prose"` (case-sensitive): any
    /// other string - including `"Prose"`, `""`, or an unknown name - is
    /// accepted and written without prose blank-line separation, and it clears
    /// the previous-block-was-prose state so surrounding prose blocks are no
    /// longer treated as adjacent.
    ///
    /// If `source` is empty, nothing is written and the
    /// previous-block-was-prose state is left unchanged (so an empty block
    /// between two prose blocks does not prevent a blank line between them).
    ///
    /// For a section, write the section's own `source` first, then call
    /// `write` for each nested block in file order.
    pub fn write(&mut self, kind: &str, source: &str) {
        if source.is_empty() {
            return;
        }
        let prose = kind == Kind::Prose.name();
        if !self.out.is_empty() {
            if !self.out.ends_with('\n') {
                self.out.push('\n');
            }
            if prose && self.after_prose {
                let parted = is_blank(self.out.split_inclusive('\n').next_back())
                    || is_blank(source.split_inclusive('\n').next());
                if !parted {
                    self.out.push('\n');
                }
            }
        }
        self.out.push_str(source);
        self.after_prose = prose;
    }

    /// Consumes the writer and returns the accumulated Markdown text.
    ///
    /// Returns an empty `String` if no non-empty source was written. No
    /// trailing newline is added beyond what the written sources and
    /// between-block separators already emitted.
    #[must_use]
    pub fn finish(self) -> String {
        self.out
    }
}

/// Whether `line` is a blank line. No line is not one.
fn is_blank(line: Option<&str>) -> bool {
    line.is_some_and(|line| line.trim_matches([' ', '\t', '\r', '\n']).is_empty())
}

#[cfg(test)]
#[path = "render-tests.rs"]
mod tests;
