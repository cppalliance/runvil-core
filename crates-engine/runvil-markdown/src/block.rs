//! Source-preserving block types for parsed Markdown documents.
//!
//! Reach for [`Block`] and [`Kind`] when inspecting, filtering, or rendering
//! the tree returned by [`parse`](fn@crate::parse) or [`parse_body`](crate::parse_body).
//! Use [`Kind`] instead of matching [`Block`] directly when you only need a
//! block's category or its canonical lowercase name for [`Selector`](crate::Selector)
//! or [`Writer::write`](crate::Writer::write).

use serde_json::Value as Json;

/// A single node in a parsed Markdown document tree.
///
/// Each instance carries both structured fields (such as heading level, fence
/// language, or decoded frontmatter) and the normalized `source` slice it came
/// from, so callers can inspect structure without losing the original text
/// when calling [`render`](fn@crate::render).
///
/// A parsed document is a `Vec<Block>` where [`Block::Section`] nodes nest
/// child content and subsections underneath them. For parsed documents, every
/// character of the normalized input (with a leading UTF-8 byte order mark
/// stripped and `\r\n` or `\r` converted to `\n`) appears in the `source` of
/// exactly one block:
///
/// - Leading blank lines before the first block stay in the first block's
///   `source`.
/// - Trailing blank lines after a block stay in that block's `source`.
/// - A [`Block::Section`]'s `source` holds only its heading lines and their
///   blank lines; child blocks hold their own `source`.
///
/// Input containing only blank lines (spaces, tabs, line endings, or a byte
/// order mark alone) produces an empty `Vec`.
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    /// Leading YAML frontmatter mapping parsed at the start of a document.
    ///
    /// Only [`parse`](fn@crate::parse) produces this variant, and only as the
    /// first block. Both opening and closing `---` delimiters must be present
    /// (the opening line may have surrounding whitespace; the closing line may
    /// have only trailing whitespace), and the YAML between them must decode as
    /// a mapping within internal node, string-byte, and nesting-depth budgets.
    /// Otherwise the lines remain ordinary Markdown.
    Frontmatter {
        /// Line number of the opening `---` delimiter (always 1 from
        /// [`parse`](fn@crate::parse)).
        line: usize,
        /// Opening delimiter line, YAML lines, closing delimiter line, and
        /// any blank lines that follow (spaces, tabs, and `\n`).
        source: String,
        /// Decoded YAML mapping as a JSON object (`serde_json::Value::Object`).
        ///
        /// Non-string keys convert to strings, repeated keys keep their last
        /// value, YAML null and non-finite floats become JSON `null`, and
        /// integers wider than 64 bits degrade to `f64` (or `null` when
        /// non-finite).
        data: Json,
    },
    /// A top-level heading and every block nested beneath it.
    ///
    /// A section absorbs all subsequent blocks until the next heading of the
    /// same or smaller level, nesting deeper headings directly even when
    /// levels are skipped (for example, level 3 directly under level 1).
    Section {
        /// Starting line number of the heading (1-based from
        /// [`parse`](fn@crate::parse), or offset from `first_line` in
        /// [`parse_body`](crate::parse_body), saturating at [`usize::MAX`]).
        line: usize,
        /// The heading's lines (ATX or setext) and the blank lines after them,
        /// plus leading blank lines when this is the first block.
        ///
        /// Nested blocks in `blocks` store their own `source` separately.
        source: String,
        /// Heading level from 1 to 6.
        level: u8,
        /// Trimmed heading text and inline code spans with inline markup
        /// removed and each soft or hard break replaced by a single space.
        ///
        /// Empty for a heading with no text (such as `###`).
        title: String,
        /// Child blocks in file order: the section's own content followed by
        /// its subsections.
        blocks: Vec<Block>,
    },
    /// A contiguous run of top-level Markdown that is not frontmatter, a
    /// heading, a fenced code block, a list, or a thematic break.
    ///
    /// Includes paragraphs, block quotes, indented code, HTML blocks, link
    /// reference definitions, and any constructs nested inside them. Because
    /// parsing uses CommonMark with no extensions, syntax such as tables and
    /// task lists also stays in `Prose`.
    Prose {
        /// First non-blank line of the run (1-based from
        /// [`parse`](fn@crate::parse), or offset from `first_line` in
        /// [`parse_body`](crate::parse_body), saturating at [`usize::MAX`]).
        ///
        /// When this is the first block and `source` has leading blank lines,
        /// `line` still points at the first non-blank line.
        line: usize,
        /// The run's lines and the blank lines after them, plus leading blank
        /// lines when this is the first block.
        source: String,
        /// Slice of the run starting at its first non-blank line (preserving
        /// that line's leading indentation) with trailing spaces, tabs, and
        /// `\n` removed.
        ///
        /// Always non-empty for parsed blocks because blank-only gaps are
        /// skipped.
        text: String,
    },
    /// A top-level fenced code block (backticks or tildes).
    Fence {
        /// Line number of the opening fence (1-based from
        /// [`parse`](fn@crate::parse), or offset from `first_line` in
        /// [`parse_body`](crate::parse_body), saturating at [`usize::MAX`]).
        line: usize,
        /// Opening fence line, body lines, closing fence line when present,
        /// and the blank lines after (plus leading blank lines when this is
        /// the first block).
        source: String,
        /// First whitespace-delimited token of `info`, or an empty string when
        /// `info` is empty.
        lang: String,
        /// Full info string from the opening fence line, trimmed.
        info: String,
        /// Body lines between the fences with one trailing `\n` removed if
        /// present.
        text: String,
    },
    /// A top-level bullet or numbered list.
    List {
        /// Line number of the first item's marker (1-based from
        /// [`parse`](fn@crate::parse), or offset from `first_line` in
        /// [`parse_body`](crate::parse_body), saturating at [`usize::MAX`]).
        line: usize,
        /// The list's lines (markers included) and the blank lines after them,
        /// plus leading blank lines when this is the first block.
        ///
        /// Trailing link reference definitions and leading indentation of the
        /// following paragraph stay outside this list block.
        source: String,
        /// `true` for a numbered list, `false` for a bullet list.
        ordered: bool,
        /// Each top-level item's source with its marker and continuation
        /// indent removed.
        ///
        /// Leading blank lines after the marker and trailing spaces, tabs, or
        /// `\n` are trimmed; a tab crossing the continuation indent column
        /// expands to the remaining spaces.
        items: Vec<String>,
    },
    /// A top-level thematic break (such as `---`, `***`, or `___`).
    Rule {
        /// Line number of the thematic break (1-based from
        /// [`parse`](fn@crate::parse), or offset from `first_line` in
        /// [`parse_body`](crate::parse_body), saturating at [`usize::MAX`]).
        line: usize,
        /// The thematic break's line and the blank lines after it, plus
        /// leading blank lines when this is the first block.
        source: String,
    },
}

impl Block {
    /// Returns the [`Kind`] tag for this block without matching all six
    /// variants.
    ///
    /// To test a block against a [`Selector`](crate::Selector), call
    /// [`Selector::selects`](crate::Selector::selects) directly. Use `kind`
    /// when matching [`Selector::Kind`](crate::Selector::Kind) or passing
    /// [`Kind::name`] to [`Writer::write`](crate::Writer::write) or
    /// [`Selector::matches`](crate::Selector::matches).
    #[must_use]
    pub fn kind(&self) -> Kind {
        match self {
            Block::Frontmatter { .. } => Kind::Frontmatter,
            Block::Section { .. } => Kind::Section,
            Block::Prose { .. } => Kind::Prose,
            Block::Fence { .. } => Kind::Fence,
            Block::List { .. } => Kind::List,
            Block::Rule { .. } => Kind::Rule,
        }
    }

    /// Returns this block's starting line number without matching each
    /// variant.
    ///
    /// For [`parse`](fn@crate::parse), line numbers are 1-based; for
    /// [`parse_body`](crate::parse_body), they start at `first_line` and
    /// saturate at [`usize::MAX`]. For [`Block::Prose`], this points at the
    /// first non-blank line even when `source` includes leading blank lines.
    #[must_use]
    pub fn line(&self) -> usize {
        match self {
            Block::Frontmatter { line, .. }
            | Block::Section { line, .. }
            | Block::Prose { line, .. }
            | Block::Fence { line, .. }
            | Block::List { line, .. }
            | Block::Rule { line, .. } => *line,
        }
    }

    /// Returns this block's stored source text without matching each variant.
    ///
    /// For parsed blocks, this is normalized text (leading UTF-8 byte order
    /// mark stripped and `\r\n` or `\r` converted to `\n`) including trailing
    /// blank lines, and leading blank lines on the first block. For
    /// [`Block::Section`], it contains only the heading lines and their blank
    /// lines; nested child blocks hold their own source.
    #[must_use]
    pub fn source(&self) -> &str {
        match self {
            Block::Frontmatter { source, .. }
            | Block::Section { source, .. }
            | Block::Prose { source, .. }
            | Block::Fence { source, .. }
            | Block::List { source, .. }
            | Block::Rule { source, .. } => source,
        }
    }
}

/// A lightweight category tag for a [`Block`], carrying no source or payload.
///
/// Reach for `Kind` when you want to filter, list, compare, or name block
/// categories without owning or cloning full [`Block`] values. Each variant's
/// lowercase [`Kind::name`] matches the word used by
/// [`Selector`](crate::Selector) and [`Writer::write`](crate::Writer::write).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Tag for [`Block::Frontmatter`].
    Frontmatter,
    /// Tag for [`Block::Section`].
    Section,
    /// Tag for [`Block::Prose`].
    Prose,
    /// Tag for [`Block::Fence`].
    Fence,
    /// Tag for [`Block::List`].
    List,
    /// Tag for [`Block::Rule`].
    Rule,
}

impl Kind {
    /// All six block kinds in canonical display order, matching the order used
    /// in selector error messages.
    pub const ALL: [Kind; 6] = [
        Kind::Frontmatter,
        Kind::Section,
        Kind::Prose,
        Kind::Fence,
        Kind::List,
        Kind::Rule,
    ];

    /// Returns the canonical lowercase name for this kind.
    ///
    /// The returned string is `"frontmatter"`, `"section"`, `"prose"`,
    /// `"fence"`, `"list"`, or `"rule"`. Pass it to
    /// [`Writer::write`](crate::Writer::write),
    /// [`Selector::matches`](crate::Selector::matches),
    /// [`Selector::parse`](crate::Selector::parse), or a caller's serialized
    /// block `kind` field.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Kind::Frontmatter => "frontmatter",
            Kind::Section => "section",
            Kind::Prose => "prose",
            Kind::Fence => "fence",
            Kind::List => "list",
            Kind::Rule => "rule",
        }
    }

    /// The kind `name` names, or `None` for any other text.
    #[must_use]
    pub(crate) fn from_name(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

#[cfg(test)]
mod tests {
    use super::{Block, Kind};

    #[test]
    fn every_kind_is_found_by_its_own_name_and_no_other_text_names_one() {
        for kind in Kind::ALL {
            assert_eq!(Kind::from_name(kind.name()), Some(kind));
        }
        for other in ["", "Fence", "fences", "break", "code"] {
            assert_eq!(Kind::from_name(other), None, "{other:?}");
        }
    }

    #[test]
    fn a_block_reports_its_kind_its_line_and_its_source() {
        let block = Block::Rule {
            line: 7,
            source: "---\n\n".to_owned(),
        };
        assert_eq!(
            (block.kind(), block.line(), block.source()),
            (Kind::Rule, 7, "---\n\n")
        );
        // A section's source is its heading's, not its members'.
        let block = Block::Section {
            line: 3,
            source: "## A\n".to_owned(),
            level: 2,
            title: "A".to_owned(),
            blocks: vec![block],
        };
        assert_eq!(
            (block.kind(), block.line(), block.source()),
            (Kind::Section, 3, "## A\n")
        );
    }
}
