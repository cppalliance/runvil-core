//! Source-preserving Markdown parsing, rendering, section paths, and block
//! selectors as plain Rust data.
//!
//! Reach for this crate when you need to split Markdown (with optional leading
//! YAML frontmatter) into a tree of source-preserving [`Block`] values, write
//! those blocks back to text with [`render`](fn@render) or [`Writer`], shift
//! embedded headings down with [`write_shifted`], resolve section paths with
//! [`split`] and [`Path`], or select blocks with [`Selector`] and [`pick`].
//! Pick `pulldown-cmark` directly when you need a full CommonMark AST with
//! inline nodes, HTML output, or syntax extensions such as tables and task
//! lists; this crate uses CommonMark with no extensions and keeps
//! `pulldown-cmark` confined to the internal `parse::events` module.
//!
//! This crate is standalone plain data with zero workspace dependencies and
//! holds no Lua state. The caller owns Lua table conversion and wraps returned
//! error strings with its own function name and universal error type.
//!
//! # Main Entry Points
//!
//! - Parsing: call [`parse`](fn@parse) for a full document (handles optional
//!   leading YAML frontmatter) or [`parse_body`] for a slice without
//!   frontmatter when you need line numbers offset from a starting line.
//! - Block model: inspect the returned [`Block`] tree and its [`Kind`] tags.
//! - Rendering: call [`render`](fn@render) for a slice of blocks, use
//!   [`Writer`] to assemble blocks incrementally while separating adjacent
//!   prose blocks, or call [`write_shifted`] to shift top-level headings down
//!   into a larger document.
//! - Section paths: call [`split`] for the shared grammar returning [`Steps`]
//!   and [`Step`], or [`Path::parse`] for a validated path starting at `/`
//!   with no `..` steps; build steps safely with [`escape_title`] or
//!   [`push_escaped_title`].
//! - Selectors: call [`Selector::parse`] to match `*`, a [`Kind`], or a fence
//!   language; choose one match with [`pick`] and [`Pick`]; and map 1-based
//!   positive or negative indices with [`position`] and [`nth`].
//!
//! # Automatic Behavior and Caller Duties
//!
//! - Parsing never fails: any `&str` is accepted as a document.
//! - [`parse`](fn@parse) and [`parse_body`] automatically strip a single
//!   leading UTF-8 byte order mark (`\u{feff}`) and normalize `\r\n` and lone
//!   `\r` line endings to `\n`.
//! - Every character of normalized input belongs to exactly one block's
//!   source, so `render(&parse(text))` reproduces `text` without its byte
//!   order mark and with `\n` line endings. Blank-only input (spaces, tabs,
//!   line endings, or a single leading byte order mark alone) is the one
//!   exception: it produces no blocks and renders to an empty string.
//! - [`write_shifted`] copies `text` verbatim when the shift is 0; for a
//!   nonzero shift it parses with [`parse_body`] (which strips a single
//!   leading byte order mark, normalizes line endings to `\n`, skips
//!   frontmatter detection, and drops blank-only input), shifts headings down
//!   (clamped at level 6), and rewrites headings as ATX headings.
//! - Grammar and lookup errors return plain `String` messages explaining what
//!   was wrong and what was required. The caller prepends its own function
//!   name and raises the result as the universal error.
//! - [`Writer`] skips empty sources (without resetting prose tracking),
//!   inserts `\n` before a non-empty block when prior output does not end
//!   with `\n`, and inserts a blank line between adjacent prose blocks
//!   unless one is already present at the boundary. When combining any two
//!   blocks that are not both prose (including blocks from separate parses)
//!   whose Markdown syntax could merge, the caller supplies any separating
//!   blank lines.
//!
//! # Example
//!
//! ```text
//! Input:  "\u{feff}# Hello\r\n\r\nWorld.\r\n"
//! parse:  [Block::Section { level: 1, title: "Hello", blocks: [Block::Prose { text: "World.", .. }], .. }]
//! render: "# Hello\n\nWorld.\n"
//! ```
//!
//! # Invariants
//!
//! - Zero workspace dependencies as a crate convention (`cargo test -p
//!   build-xtask` checks Engine boundaries and forbidden async, HTTP, and
//!   entropy dependencies).
//! - `pulldown-cmark` appears only in the internal `parse::events` module.

mod block;
mod parse;
mod path;
mod render;
mod selector;
#[cfg(test)]
mod test_support;

pub use block::{Block, Kind};
pub use parse::{parse, parse_body};
pub use path::{Path, Step, Steps, escape_title, push_escaped_title, split};
pub use render::{Writer, render, write_shifted};
pub use selector::{Pick, Selector, nth, pick, position};
