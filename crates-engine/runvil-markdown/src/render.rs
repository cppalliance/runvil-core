//! Blocks to text.

use std::borrow::Cow;

use crate::{Block, Kind};

/// Writes a list of blocks as Markdown: the source of each block in file
/// order, a section's before those of the blocks under it.
///
/// Nothing is rebuilt from a block's other fields, so the blocks that
/// [`parse`](fn@crate::parse) gave reproduce the normalized text, except
/// that blank-only input produces an empty string. Other blocks use a
/// [`Writer`], which keeps two of them from running into each other.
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

/// Writes Markdown `text` directly into `out`, shifting every top-level
/// heading down by `delta` levels (clamped at level 6). A zero shift copies
/// the input verbatim. Otherwise the parser removes a leading byte order
/// mark and normalizes line endings to LF. Blank-only input yields no blocks.
/// Headings become ATX headings; other blocks keep their normalized source.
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

/// Writes the sources of blocks one after another as one text.
///
/// A source is written as it is. The writer adds a line ending of its own
/// in two cases, neither of which occurs between two blocks of one parse,
/// so a parsed document keeps its normalized source:
///
/// 1. Every block starts on a new line. When the text so far does not end
///    with a line ending, one is written first. Of parsed blocks, only
///    the last of a text can lack one.
/// 2. A blank line sits between two prose blocks, which would otherwise
///    read as one paragraph. When neither the text so far ends with a
///    blank line nor the block starts with one, one is written first.
///    Parsed prose is a maximal run, so no two prose blocks of one parse
///    are neighbors.
///
/// Whether any other two blocks need a blank line depends on their text,
/// and the writer does not decide that.
#[derive(Debug, Default)]
pub struct Writer {
    /// The text written so far.
    out: String,
    /// Whether the last block written was prose.
    after_prose: bool,
}

impl Writer {
    /// Creates an empty writer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes the source of one block whose `kind` field is `kind`. The
    /// blocks under a section are written after it, each by its own call.
    /// An empty source writes nothing.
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

    /// Returns the written text.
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
