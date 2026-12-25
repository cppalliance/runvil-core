//! Layer 1: what `pulldown-cmark` reports.
//!
//! This is the only module that names the library. It makes one pass over
//! the events and records each top-level heading, fence, list, and rule
//! as a [`Mark`]: what the construct is and the bytes it covers. Anything
//! nested in another construct is left alone, and so is everything the
//! library reports that is none of the four.

use std::borrow::Cow;
use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, CowStr, Event, Options, Parser, Tag};

/// One top-level construct of a body.
pub(super) struct Mark<'a> {
    /// The bytes of the body the construct covers.
    pub(super) range: Range<usize>,
    /// What the construct is.
    pub(super) what: What<'a>,
}

impl Mark<'_> {
    /// Returns the mark with its range ended where its construct ends.
    ///
    /// The library ends a list where the next block starts. That is past
    /// the link definitions that follow the list, and past the
    /// indentation of the paragraph after it. It ends an item where the
    /// item ends, so a list ends with its last item.
    fn ended(mut self) -> Self {
        if let What::List { items, .. } = &self.what
            && let Some(last) = items.last()
        {
            self.range.end = self.range.end.min(last.range.end);
        }
        self
    }
}

/// What a [`Mark`] records.
pub(super) enum What<'a> {
    /// A heading.
    Heading {
        /// The heading's level, 1 to 6.
        level: u8,
        /// The heading's text and code spans, with a line break read as a
        /// space.
        title: String,
    },
    /// A fenced code block.
    Fence {
        /// The info string as written.
        info: Cow<'a, str>,
        /// The lines between the fence lines, each with its line ending.
        text: String,
    },
    /// A bullet or numbered list.
    List {
        /// Whether the list is numbered.
        ordered: bool,
        /// The list's own items, in order.
        items: Vec<Item>,
    },
    /// A thematic break.
    Rule,
}

/// One item of a top-level list.
pub(super) struct Item {
    /// The bytes of the body the item covers, its marker included.
    pub(super) range: Range<usize>,
    /// The byte after the bullet or ordered marker, before any padding.
    pub(super) marker_end: usize,
    /// Columns before the item's content, including the marker's own indent.
    pub(super) indent: usize,
}

/// Returns the top-level headings, fences, lists, and rules of `body`, in
/// file order. No two overlap.
///
/// The body is read as CommonMark with no extensions, the options the
/// prompt parser uses.
pub(super) fn marks(body: &str) -> Vec<Mark<'_>> {
    let mut reader = Reader {
        body,
        marks: Vec::new(),
        depth: 0,
        open: None,
    };
    for (event, range) in Parser::new_ext(body, Options::empty()).into_offset_iter() {
        reader.read(event, range);
    }
    reader.marks
}

/// The state of one pass over the events.
struct Reader<'a> {
    /// The normalized body being parsed.
    body: &'a str,
    /// The marks recorded so far.
    marks: Vec<Mark<'a>>,
    /// How many constructs are open around the next event.
    depth: usize,
    /// The top-level construct being read, when it is one a mark records.
    open: Option<Mark<'a>>,
}

impl<'a> Reader<'a> {
    /// Takes the next event and the bytes it covers.
    fn read(&mut self, event: Event<'a>, range: Range<usize>) {
        match event {
            Event::Start(tag) => {
                if self.depth == 0 {
                    self.open = opened(tag).map(|what| Mark { range, what });
                } else if self.depth == 1 && matches!(tag, Tag::Item) {
                    self.open_item(range);
                }
                self.depth += 1;
            }
            Event::End(_) => {
                self.depth = self.depth.saturating_sub(1);
                if self.depth == 0 {
                    self.marks.extend(self.open.take().map(Mark::ended));
                }
            }
            Event::Rule if self.depth == 0 => self.marks.push(Mark {
                range,
                what: What::Rule,
            }),
            Event::Text(text) | Event::Code(text) => self.text(&text),
            Event::SoftBreak | Event::HardBreak => self.text(" "),
            _ => {}
        }
    }

    /// Takes a run of text inside the open construct.
    fn text(&mut self, piece: &str) {
        match self.open.as_mut().map(|mark| &mut mark.what) {
            Some(What::Heading { title, .. }) => title.push_str(piece),
            Some(What::Fence { text, .. }) => text.push_str(piece),
            _ => {}
        }
    }

    /// Records one item of an open top-level list, deriving its content start
    /// directly from the marker in `body` so leading backslash escapes and
    /// link definitions are never dropped.
    fn open_item(&mut self, range: Range<usize>) {
        let Some(What::List { items, .. }) = self.open.as_mut().map(|mark| &mut mark.what) else {
            return;
        };
        let source = &self.body[range.clone()];
        // The parser has recognized a bullet or digits followed by `.` or `)`.
        let suffix = source
            .trim_start_matches(' ')
            .trim_start_matches(|c: char| c.is_ascii_digit());
        let marker_end = range.end - suffix.len() + 1;
        let column = marker_end - super::line_start(self.body, marker_end);
        let rest = &self.body[marker_end..range.end];
        let (padding, after) = indentation(rest, column, column + 5);
        // CommonMark counts one space for an empty marker line or when
        // indented code starts on the marker line.
        let indent = if padding > column + 4 || after.is_empty() || after.starts_with('\n') {
            column + 1
        } else {
            padding
        };
        items.push(Item {
            range,
            marker_end,
            indent,
        });
    }
}

/// Reads indentation up to `limit` columns. A tab can end past the limit.
pub(super) fn indentation(mut line: &str, mut column: usize, limit: usize) -> (usize, &str) {
    while column < limit {
        match line.as_bytes().first() {
            Some(b' ') => column += 1,
            Some(b'\t') => column += 4 - column % 4,
            _ => break,
        }
        line = &line[1..];
    }
    (column, line)
}

/// Returns what a mark records for the top-level construct `tag` opens,
/// or `None` when it is not one of the four.
fn opened(tag: Tag<'_>) -> Option<What<'_>> {
    match tag {
        Tag::Heading { level, .. } => Some(What::Heading {
            level: level as u8,
            title: String::new(),
        }),
        Tag::CodeBlock(CodeBlockKind::Fenced(info)) => Some(What::Fence {
            info: match info {
                CowStr::Borrowed(s) => Cow::Borrowed(s),
                other => Cow::Owned(other.into_string()),
            },
            text: String::new(),
        }),
        Tag::List(first) => Some(What::List {
            ordered: first.is_some(),
            items: Vec::new(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{Mark, What, marks};

    /// Each mark of `body` as the text it covers and a word for its kind.
    fn covered(body: &str) -> Vec<(&str, &'static str)> {
        marks(body)
            .iter()
            .map(|Mark { range, what }| {
                let kind = match what {
                    What::Heading { .. } => "heading",
                    What::Fence { .. } => "fence",
                    What::List { .. } => "list",
                    What::Rule => "rule",
                };
                (&body[range.clone()], kind)
            })
            .collect()
    }

    #[test]
    fn each_top_level_construct_is_one_mark_and_a_paragraph_is_none() {
        let body = "Intro.\n\n# Title\n\n- a\n- b\n\n```lua\nx\n```\n\n---\n\nOutro.\n";
        // A mark covers whole lines of its construct, and may take the
        // line ending or the blank line after it.
        assert_eq!(
            covered(body),
            [
                ("# Title\n", "heading"),
                ("- a\n- b\n\n", "list"),
                ("```lua\nx\n```", "fence"),
                ("---\n", "rule"),
            ]
        );
    }

    #[test]
    fn a_list_ends_with_its_last_item_and_not_where_the_next_block_starts() {
        // A link definition after a list is not in it, with or without a
        // blank line between, and neither is the next paragraph's
        // indentation.
        for (body, list) in [
            ("-\n[ref]: http://x\ntext\n", "-\n"),
            ("- a\n\n[ref]: http://x\ntext\n", "- a\n\n"),
            ("- a\n  - b\n\n[ref]: http://x\n   tail\n", "- a\n  - b\n\n"),
            ("-\n\n   text\n", "-\n"),
            ("- a\n\n text\n", "- a\n\n"),
            (
                "1. a\n\n   ```\n   x\n   ```\n\n[r]: http://x\nnext\n",
                "1. a\n\n   ```\n   x\n   ```\n\n",
            ),
        ] {
            assert_eq!(covered(body), [(list, "list")], "{body:?}");
        }
        // A line that continues an item is in it.
        let body = "- a\n[ref]: http://x\n\n  more\n";
        assert_eq!(covered(body), [(body, "list")]);
    }

    #[test]
    fn a_dashed_line_after_a_bullet_marker_is_a_rule_not_an_item() {
        assert_eq!(
            covered("- a\n- ---\n- b\n"),
            [("- a\n", "list"), ("- ---\n", "rule"), ("- b\n", "list")]
        );
    }

    #[test]
    fn a_construct_inside_a_block_quote_or_a_list_item_is_not_a_mark() {
        assert!(marks("> # Quoted\n>\n> - a\n>\n> ```\n> x\n> ```\n>\n> ---\n").is_empty());
        let body = "- a\n\n  # Inner\n\n  ---\n\n  ```\n  x\n  ```\n";
        assert_eq!(covered(body), [(body, "list")]);
    }

    #[test]
    fn a_heading_reports_its_level_and_its_text_without_markup() {
        let titles: Vec<(u8, String)> =
            marks("## The *big* `foo` [API](x) ##\n\nA\nB\n===\n\n###\n")
                .into_iter()
                .filter_map(|mark| match mark.what {
                    What::Heading { level, title } => Some((level, title)),
                    _ => None,
                })
                .collect();
        assert_eq!(
            titles,
            [
                (2, "The big foo API".to_owned()),
                (1, "A B".to_owned()),
                (3, String::new()),
            ]
        );
    }

    #[test]
    fn a_fence_reports_its_info_string_and_its_lines() {
        let fences: Vec<(String, String)> = marks("~~~json strict\n{ }\n\n# not a heading\n~~~\n")
            .into_iter()
            .filter_map(|mark| match mark.what {
                What::Fence { info, text } => Some((info.into_owned(), text)),
                _ => None,
            })
            .collect();
        assert_eq!(
            fences,
            [(
                "json strict".to_owned(),
                "{ }\n\n# not a heading\n".to_owned()
            )]
        );
    }

    #[test]
    fn a_list_reports_each_of_its_own_items_and_the_marker_indent() {
        let body = "1. first\n   - nested\n2.\n3. third\n";
        let marks = marks(body);
        let [
            Mark {
                what: What::List { ordered, items },
                ..
            },
        ] = marks.as_slice()
        else {
            panic!("the body is one list");
        };
        assert!(*ordered);
        let items: Vec<_> = items
            .iter()
            .map(|item| {
                (
                    &body[item.range.clone()],
                    &body[item.marker_end..item.range.end],
                    item.indent,
                )
            })
            .collect();
        assert_eq!(
            items,
            [
                ("1. first\n   - nested\n", " first\n   - nested\n", 3),
                ("2.\n", "\n", 3),
                ("3. third\n", " third\n", 3),
            ]
        );
    }

    #[test]
    fn code_after_an_empty_marker_reparses_as_indented_code() {
        use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};

        let [crate::Block::List { items, .. }] = &crate::parse("-\n      # sample\n")[..] else {
            panic!("expected a list");
        };
        assert!(matches!(
            Parser::new(&items[0]).next(),
            Some(Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)))
        ));
    }
}
