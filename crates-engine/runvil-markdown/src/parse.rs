//! Text to blocks.
//!
//! The work is done in layers:
//!
//! 1. `events` runs `pulldown-cmark` and reports each top-level heading,
//!    fence, list, and rule by its byte range. It is the only module that
//!    names the library, and it knows nothing of lines or blocks.
//! 2. `flatten` turns those marks into the body's blocks in file order: the
//!    text between two marks is prose, and every line number is counted
//!    and every source is cut here. Nothing above it sees a byte range.
//! 3. `fold` folds that sequence into sections.
//!
//! `frontmatter` splits the YAML mapping off the front before the layers
//! see the text.

mod events;
mod frontmatter;

use std::borrow::Cow;
use std::ops::Range;

use crate::Block;
use events::{Item, Mark, What};

/// The characters that leave a Markdown line blank.
pub(crate) const BLANK: [char; 3] = [' ', '\t', '\n'];

/// Parses Markdown text into blocks.
///
/// The text is read as CommonMark with no extensions. A byte order mark
/// at the very start is dropped, and `\r\n` and a lone `\r` are read as
/// `\n`. Only a top-level heading, fence, list, or rule becomes a block of
/// its kind; everything else is prose, so every non-blank line belongs to
/// exactly one block. Any text is a document: nothing here fails.
///
/// Each block's source is the lines it was read from and the blank lines
/// after them, so the sources in file order are the text as it was read,
/// which is what [`render`](fn@crate::render) writes. Text that holds
/// nothing but blank lines is the one exception: it has no block.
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

/// Parses text that has no frontmatter, such as one section's own
/// content, into blocks.
///
/// `first_line` is the line number of the text's first line, so each
/// block's line counts in the file the text was cut from. The sources are
/// the text, as [`parse`]'s are.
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
            self.line += passed.matches('\n').count();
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
/// The text starts where the item's content starts. Each later line loses
/// as much leading whitespace as the marker gave the first, so nested
/// content keeps its own shape and parses again as Markdown.
fn item_text(body: &str, item: &Item) -> String {
    let Some(start) = item.content else {
        return String::new();
    };
    let (Some(before), Some(source)) = (body.get(..start), body.get(start..item.range.end)) else {
        return String::new();
    };
    let width = start - before.rfind('\n').map_or(0, |at| at + 1);
    let mut lines = source.split('\n');
    let mut text = String::with_capacity(source.len());
    text.push_str(lines.next().unwrap_or_default());
    for line in lines {
        let indent = line
            .bytes()
            .take(width)
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
        text.push('\n');
        text.push_str(line.get(indent..).unwrap_or_default());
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
