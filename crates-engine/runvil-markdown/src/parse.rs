//! Parses Markdown text into a source-preserving tree of [`Block`]s without
//! failing.
//!
//! Reach for [`parse`] when you have a complete document that may open with
//! YAML frontmatter, and reach for [`parse_body`] when you have a
//! frontmatter-free slice (such as one section's content) whose line numbers
//! should stay anchored to the original file.
//!
//! Pick another module when you need to write blocks back to text or shift
//! heading levels ([`render`](fn@crate::render), [`write_shifted`](crate::write_shifted),
//! [`Writer`](crate::Writer)), or when you need to address sections or select
//! blocks from a parsed tree ([`split`](crate::split), [`Path`](crate::Path),
//! [`Selector`](crate::Selector)). This module holds no Lua state and depends
//! on no other workspace crate; callers convert blocks to other
//! representations or enforce stricter frontmatter rules outside it.
//!
//! Internally, the work runs in layers:
//!
//! 1. `frontmatter` splits an opening YAML mapping off the front before the
//!    body layers see the text (used only by [`parse`]).
//! 2. `events` runs `pulldown-cmark` and reports each top-level heading,
//!    fence, list, and rule by its byte range. It is the only module that
//!    names the library, and it knows nothing of lines or blocks.
//! 3. `flatten` turns those marks into the body's blocks in file order:
//!    non-blank text between two marks becomes prose, every line number is
//!    counted, and every source is cut here. Nothing above it sees a byte
//!    range.
//! 4. `fold` nests that flat sequence under headings into sections.

mod events;
mod frontmatter;

use std::borrow::Cow;
use std::ops::Range;

use crate::Block;
use events::{Item, Mark, What};

/// The characters that leave a Markdown line blank.
pub(crate) const BLANK: [char; 3] = [' ', '\t', '\n'];

/// Parses a complete Markdown document, including optional opening YAML
/// frontmatter, into a tree of [`Block`]s.
///
/// Choose `parse` for a full document. If the text is a slice cut from inside
/// a document (such as a section's body) and must not be checked for
/// frontmatter, call [`parse_body`] instead.
///
/// Any `&str` is accepted and parsing never fails. Before frontmatter
/// detection and parsing run, the parser drops a single leading UTF-8 byte
/// order mark (`\u{feff}`) and normalizes `\r\n` and lone `\r` to `\n`.
///
/// The opening lines become [`Block::Frontmatter`] only when:
///
/// - The very first line (after normalization) equals `---` when trimmed on
///   both sides.
/// - A later line equals `---` when trimmed only on the right (an indented
///   `---` stays inside the YAML content).
/// - The lines between decode as a YAML mapping within the decode limits
///   (65,536 nodes, 4 MiB of decoded string bytes, nesting depth 127).
///
/// Numbers wider than 64 bits degrade to `f64` (or JSON null if non-finite)
/// instead of discarding frontmatter, and non-finite floats such as `.inf`
/// and `.nan` become JSON null. Blank lines immediately after the closing
/// delimiter belong to the frontmatter block's `source` and advance the line
/// number of the first body block.
///
/// Everything after the frontmatter (or the whole text) is read as CommonMark
/// with no extensions. Only top-level headings, fenced code blocks, lists,
/// and thematic breaks become their own block kinds; everything else
/// (paragraphs, block quotes, indented code, raw HTML, link definitions,
/// tables, and escaped syntax) stays inside maximal [`Block::Prose`] runs.
/// Headings nest every following block until the next heading of the same or
/// smaller level, nesting deeper headings directly even when levels are
/// skipped.
///
/// Each block's `source` is cut from the normalized text so every character
/// belongs to exactly one block: blank lines at the top of the document sit
/// in the first block's `source` (while its `line` stays its own first
/// non-blank line), and blank lines after any block sit in that block's
/// `source`. Passing the result to [`render`](fn@crate::render) reproduces
/// the normalized input, except for blank-only text.
///
/// # Edge cases and caller duties
///
/// - Blank-only text (empty, or only spaces, tabs, and line endings after
///   normalization) returns an empty `Vec`, so no block keeps those blank
///   characters and [`render`](fn@crate::render) returns `""`. Text with
///   frontmatter followed only by blank lines still returns its
///   [`Block::Frontmatter`].
/// - A leading blank line before `---`, a missing closing delimiter,
///   malformed or non-mapping YAML, or YAML past the decode limits is parsed
///   as ordinary Markdown with no error. If the caller needs to reject bad or
///   missing frontmatter, inspect the first returned block or validate the
///   YAML separately.
/// - Callers that need byte-for-byte preservation of a leading byte order
///   mark or `\r\n` / `\r` line endings must retain that outside `parse`.
///
/// # Examples
///
/// ```text
/// use runvil_markdown::{parse, render};
///
/// let text = "\u{feff}---\r\ntitle: Notes\r\n---\r\n\r\n# Intro\r\nHello.\r\n";
/// let blocks = parse(text);
/// assert_eq!(blocks.len(), 2);
/// assert_eq!(render(&blocks), "---\ntitle: Notes\n---\n\n# Intro\nHello.\n");
/// ```
#[must_use]
pub fn parse(text: &str) -> Vec<Block> {
    let text = normalize(text);
    match frontmatter::split(&text) {
        Some(opening) => {
            let root = vec![Block::Frontmatter {
                line: 1,
                source: text.get(..opening.end).unwrap_or_default().to_owned(),
                data: opening.data,
            }];
            let rest = text.get(opening.end..).unwrap_or_default();
            fold(flatten(rest, events::marks(rest), opening.lines + 1), root)
        }
        None => fold(flatten(&text, events::marks(&text), 1), Vec::new()),
    }
}

/// Parses a frontmatter-free Markdown slice into a tree of [`Block`]s,
/// counting line numbers from `first_line`.
///
/// Choose `parse_body` for text cut from inside a document (such as one
/// section's content) so opening `---` lines stay ordinary Markdown and block
/// line numbers match the original file. Choose [`parse`] for a complete
/// document that may open with YAML frontmatter.
///
/// Any `&str` is accepted and parsing never fails. Normalization and block
/// parsing match [`parse`]: one leading UTF-8 byte order mark (`\u{feff}`)
/// is dropped, `\r\n` and lone `\r` become `\n`, the body is read as
/// CommonMark with no extensions, headings nest subsequent blocks, and every
/// character of the normalized slice belongs to one block's `source` (leading
/// blank lines go into the first block's `source`; trailing blank lines go
/// into the preceding block's `source`). Line numbers advance from
/// `first_line` with saturating addition, so lines beyond [`usize::MAX`] are
/// reported as [`usize::MAX`].
///
/// # Edge cases and caller duties
///
/// - Pass `first_line` as the 1-based line number of `text`'s first line in
///   the original file (or 1 when `text` starts a file). Any `usize` value is
///   accepted without validation.
/// - Frontmatter detection is skipped entirely: an opening `---` block is
///   parsed as ordinary Markdown.
/// - Blank-only text (empty, or only spaces, tabs, and line endings after
///   normalization) returns an empty `Vec`, so no block keeps those blank
///   characters.
///
/// # Examples
///
/// ```text
/// use runvil_markdown::{Kind, parse_body};
///
/// let blocks = parse_body("---\na: 1\n---\n", 10);
/// assert_eq!(blocks[0].kind(), Kind::Rule);
/// assert_eq!(blocks[0].line(), 10);
/// // Setext heading: `a: 1` directly above `---`.
/// assert_eq!(blocks[1].kind(), Kind::Section);
/// assert_eq!(blocks[1].line(), 11);
/// ```
#[must_use]
pub fn parse_body(text: &str, first_line: usize) -> Vec<Block> {
    let text = normalize(text);
    fold(flatten(&text, events::marks(&text), first_line), Vec::new())
}

/// Drops a leading byte order mark and reads `\r\n` and `\r` as `\n`.
fn normalize(text: &str) -> Cow<'_, str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            let _ = chars.next_if_eq(&'\n');
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Returns the flat form of `body`, whose top-level constructs are
/// `marks`, in file order. `first_line` is the line number of the body's
/// first line. A body of blank lines alone has no entry.
fn flatten(body: &str, marks: Vec<Mark<'_>>, first_line: usize) -> Vec<Block> {
    let mut lines = Lines::new(body, first_line);
    // Each entry beside the byte its first line starts at. Its source is
    // empty until every start is known.
    let mut starts = Vec::with_capacity(marks.len() * 2 + 1);
    let mut cursor = 0;
    for mark in marks {
        // The library starts a mark after the indentation of its first
        // line. The indentation is the mark's too, so the entry starts
        // where the line does.
        let start = line_start(body, mark.range.start);
        starts.extend(prose(body, cursor..start, &mut lines));
        cursor = cursor.max(mark.range.end);
        let line = lines.at(mark.range.start);
        let source = String::new();
        let entry = match mark.what {
            What::Heading { level, title } => Block::Section {
                line,
                source,
                level,
                title: title.trim().to_owned(),
                blocks: Vec::new(),
            },
            What::Fence { info, text } => fence(line, &info, text),
            What::List { ordered, items } => Block::List {
                line,
                source,
                ordered,
                items: items.iter().map(|item| item_text(body, item)).collect(),
            },
            What::Rule => Block::Rule { line, source },
        };
        starts.push((start, entry));
    }
    starts.extend(prose(body, cursor..body.len(), &mut lines));
    cut(body, starts)
}

/// Returns the byte at which the line that holds `offset` starts.
fn line_start(body: &str, offset: usize) -> usize {
    body.get(..offset)
        .and_then(|before| before.rfind('\n'))
        .map_or(0, |ending| ending + 1)
}

/// Gives each entry its source and returns the entries. Each is beside
/// the byte its first line starts at.
///
/// A source runs to the start of the next entry, or to the end of the
/// body, and the first one starts at the top of the body, so it takes the
/// blank lines above it. Each source starts where the one before ended,
/// which is what makes the sources the whole body.
fn cut(body: &str, starts: Vec<(usize, Block)>) -> Vec<Block> {
    let mut from = 0;
    let mut iter = starts.into_iter().peekable();
    let mut out = Vec::with_capacity(iter.len());
    while let Some((_, mut entry)) = iter.next() {
        let end = iter.peek().map_or(body.len(), |&(next, _)| next).max(from);
        let source = body.get(from..end).unwrap_or_default();
        from = end;
        match &mut entry {
            Block::Frontmatter { source: own, .. }
            | Block::Section { source: own, .. }
            | Block::Prose { source: own, .. }
            | Block::Fence { source: own, .. }
            | Block::List { source: own, .. }
            | Block::Rule { source: own, .. } => source.clone_into(own),
        }
        out.push(entry);
    }
    out
}

/// Counts lines for offsets that only move forward, so a whole body is
/// counted once.
struct Lines<'a> {
    /// The body.
    body: &'a str,
    /// The offset counted up to.
    counted: usize,
    /// The line number at `counted`.
    line: usize,
}

impl<'a> Lines<'a> {
    /// Starts at the front of `body`, on line `first_line`.
    fn new(body: &'a str, first_line: usize) -> Self {
        Self {
            body,
            counted: 0,
            line: first_line,
        }
    }

    /// Returns the line number of the byte at `offset`, which is at or
    /// past every offset asked for before.
    fn at(&mut self, offset: usize) -> usize {
        if let Some(passed) = self.body.get(self.counted..offset) {
            self.line = self.line.saturating_add(passed.matches('\n').count());
            self.counted = offset;
        }
        self.line
    }
}

/// Returns the prose block for the text of `gap`, the bytes between two
/// marks, beside the byte its first line starts at, or `None` when the
/// gap holds only blank lines.
///
/// The text is the source as written, without leading blank lines or
/// trailing whitespace, so its first line keeps its indentation.
fn prose(body: &str, gap: Range<usize>, lines: &mut Lines<'_>) -> Option<(usize, Block)> {
    let text = body.get(gap.clone())?;
    let blank: usize = text
        .split_inclusive('\n')
        .take_while(|line| line.trim_matches(BLANK).is_empty())
        .map(str::len)
        .sum();
    let text = text.get(blank..)?.trim_end_matches(BLANK);
    if text.is_empty() {
        return None;
    }
    let start = gap.start + blank;
    let block = Block::Prose {
        line: lines.at(start),
        source: String::new(),
        text: text.to_owned(),
    };
    Some((start, block))
}

/// Returns the fence block on `line` for an info string and the lines
/// between the fence lines.
fn fence(line: usize, info: &str, mut text: String) -> Block {
    if text.ends_with('\n') {
        text.pop();
    }
    let info = info.trim();
    Block::Fence {
        line,
        source: String::new(),
        lang: info
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned(),
        info: info.to_owned(),
        text,
    }
}

/// Returns an item's source with its marker removed.
///
/// Remove only the columns the marker owns, even if the first content
/// comes on a later line. A tab crossing that boundary leaves spaces.
fn item_text(body: &str, item: &Item) -> String {
    let source = &body[item.marker_end..item.range.end];
    let mut column = item.marker_end - line_start(body, item.marker_end);
    let mut text = String::with_capacity(source.len());
    for line in source.split_inclusive('\n') {
        let (end, rest) = events::indentation(line, column, item.indent);
        column = 0;
        if text.is_empty() && rest.trim_matches(BLANK).is_empty() {
            continue;
        }
        text.extend(std::iter::repeat_n(' ', end.saturating_sub(item.indent)));
        text.push_str(rest);
    }
    text.truncate(text.trim_end_matches(BLANK).len());
    text
}

/// Folds `flat` into a tree and returns it after the blocks of `root`.
///
/// A heading opens a section, which holds every entry up to the next
/// heading of the same or a smaller level. A heading of a larger level
/// opens a subsection inside it, however many levels it skips.
fn fold(flat: Vec<Block>, mut root: Vec<Block>) -> Vec<Block> {
    let mut open: Vec<Block> = Vec::new();
    for entry in flat {
        if let Block::Section { level, .. } = &entry {
            close(&mut open, &mut root, *level);
            open.push(entry);
        } else {
            place(&mut open, &mut root, entry);
        }
    }
    close(&mut open, &mut root, 0);
    root
}

/// Closes every open section at `level` or deeper, innermost first.
fn close(open: &mut Vec<Block>, root: &mut Vec<Block>, level: u8) {
    while let Some(section) = open.pop_if(
        |section| matches!(section, Block::Section { level: open_level, .. } if *open_level >= level),
    ) {
        place(open, root, section);
    }
}

/// Puts `block` in the innermost open section, or in `root` when none is
/// open.
fn place(open: &mut [Block], root: &mut Vec<Block>, block: Block) {
    match open.last_mut() {
        Some(Block::Section { blocks, .. }) => blocks.push(block),
        _ => root.push(block),
    }
}

#[cfg(test)]
#[path = "parse-tests.rs"]
mod tests;
