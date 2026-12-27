//! Walks a prompt body's markdown headings, tracks source positions, and builds
//! its [`Section`] tree.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use runvil_types::ErrorCode;

use pulldown_cmark::{CodeBlockKind, CowStr, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::{Block, BodyText, Result, Section, error, fence};

/// Wraps a computed 1-based source line for the Lua compiler.
///
/// Line numbers computed during parsing are always at least 1, so a zero means
/// a broken source-position invariant.
pub(crate) fn nz_source_line(line: u32) -> Result<NonZeroU32> {
    NonZeroU32::new(line)
        .ok_or_else(|| error::make_internal_error("parser: computed 1-based source line was zero"))
}

/// Adds two line components, at most one of them 1-based, with overflow
/// checking.
pub(crate) fn line_add(a: u32, b: u32) -> Result<u32> {
    a.checked_add(b)
        .ok_or_else(|| error::make_internal_error("parser: source line arithmetic overflowed"))
}

/// Tracks a line number across ordered byte offsets without rescanning earlier text.
#[derive(Debug)]
pub(crate) struct LineCursor<'a> {
    text: &'a str,
    offset: usize,
    line: u32,
}

impl<'a> LineCursor<'a> {
    pub(crate) fn new(text: &'a str, first_line: u32) -> Self {
        Self {
            text,
            offset: 0,
            line: first_line,
        }
    }

    pub(crate) fn line(&self) -> u32 {
        self.line
    }

    pub(crate) fn at(&self, offset: usize) -> Result<Self> {
        let gap = self.text.get(self.offset..offset).ok_or_else(|| {
            error::make_internal_error("parser: source byte offset invariant broken")
        })?;
        let newlines = u32::try_from(gap.matches('\n').count())
            .map_err(|_| error::make_internal_error("parser: newline count exceeded u32 range"))?;
        Ok(Self {
            text: self.text,
            offset,
            line: line_add(self.line, newlines)?,
        })
    }

    /// The first line of a subslice, including one trimmed to an empty string.
    pub(crate) fn line_of(&self, part: &str) -> Result<NonZeroU32> {
        let start = part
            .as_ptr()
            .addr()
            .checked_sub(self.text.as_ptr().addr())
            .ok_or_else(|| {
                error::make_internal_error("parser: section text is not a slice of the prompt body")
            })?;
        nz_source_line(self.at(start)?.line)
    }
}

/// Shared context and single-pass CommonMark index for a prompt body.
pub(crate) struct PromptBody<'a> {
    pub(crate) shared: &'a Arc<str>,
    pub(crate) frontmatter_lines: u32,
    pub(crate) file: &'a str,
    pub(crate) lua_openings: Vec<usize>,
    pub(crate) rules: Vec<Range<usize>>,
    /// Byte offset where the preamble begins: `0`, or the end of an ignored
    /// leading H1 document title.
    pub(crate) preamble_start: usize,
}

impl<'a> PromptBody<'a> {
    /// Scans `shared` in one CommonMark pass, validates the strict Lua fence
    /// rules over the whole body before any Lua compiles, and returns the
    /// body context alongside the section headings.
    ///
    /// When the first Markdown element in the body is a non-empty H1 heading,
    /// it is treated as the document title and omitted from `headings` (with
    /// `preamble_start` advancing past it); any later H1 heading in that body
    /// fails with [`ErrorCode::StructureInvalid`].
    pub(crate) fn scan(
        shared: &'a Arc<str>,
        frontmatter_lines: u32,
        file: &'a str,
    ) -> Result<(Self, Vec<Heading<'a>>)> {
        let body: &str = shared;
        let mut headings: Vec<Heading<'a>> = Vec::new();
        let mut current: Option<(u8, Range<usize>, String, bool)> = None;
        let mut container_depth: usize = 0;
        let mut seen_element = false;
        let mut has_title = false;
        let mut preamble_start: usize = 0;
        let mut fence_extents: Vec<(Range<usize>, CowStr<'a>)> = Vec::new();
        let mut lua_openings: Vec<usize> = Vec::new();
        let mut rules: Vec<Range<usize>> = Vec::new();
        let mut lines = LineCursor::new(body, 1);

        for (event, range) in Parser::new_ext(body, Options::empty()).into_offset_iter() {
            let is_first = !seen_element && container_depth == 0;
            match event {
                Event::Start(Tag::BlockQuote(_) | Tag::Item) => {
                    seen_element = true;
                    container_depth += 1;
                }
                Event::End(TagEnd::BlockQuote(_) | TagEnd::Item) => {
                    container_depth = container_depth.saturating_sub(1);
                }
                Event::Start(Tag::Heading { level, .. }) if container_depth == 0 => {
                    seen_element = true;
                    if let Some(prev) = headings.last_mut() {
                        prev.content = &body[prev.span.end..range.start];
                    }
                    let is_title_candidate = is_first && level == HeadingLevel::H1;
                    current = Some((level as u8, range, String::new(), is_title_candidate));
                }
                Event::End(TagEnd::Heading(_)) => {
                    if let Some((level, span, title, is_title_candidate)) = current.take() {
                        let trimmed = title.trim();
                        if is_title_candidate && !trimmed.is_empty() {
                            has_title = true;
                            preamble_start = span.end;
                        } else {
                            let heading = lines.at(span.start)?;
                            lines = heading.at(span.end)?;
                            headings.push(Heading {
                                level,
                                title: trimmed.to_owned(),
                                content: "",
                                content_body_line: lines.line(),
                                body_line: heading.line(),
                                span,
                            });
                        }
                    }
                }
                Event::Text(t) | Event::Code(t) => {
                    if let Some((_, _, ref mut title, _)) = current {
                        title.push_str(&t);
                    } else if container_depth == 0 {
                        seen_element = true;
                    }
                }
                Event::SoftBreak | Event::HardBreak => {
                    if let Some((_, _, ref mut title, _)) = current {
                        title.push(' ');
                    }
                }
                Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(label))) => {
                    seen_element = true;
                    let line_start = body[..range.start]
                        .rfind('\n')
                        .map_or(0, |newline| newline + 1);
                    let extent = line_start..range.end;
                    if body[extent.start..].lines().next() == Some("```lua") {
                        lua_openings.push(extent.start);
                    }
                    fence_extents.push((extent, label));
                }
                Event::Rule => {
                    seen_element = true;
                    rules.push(range);
                }
                Event::Start(_) | Event::Html(_) | Event::InlineHtml(_) if container_depth == 0 => {
                    seen_element = true;
                }
                _ => {}
            }
        }
        if let Some(last) = headings.last_mut() {
            last.content = &body[last.span.end..body.len()];
        }
        if let Some(violation) =
            fence::first_fence_violation(body, frontmatter_lines, &fence_extents)
        {
            return Err(violation);
        }
        if has_title && let Some(extra) = headings.iter().find(|h| h.level == 1) {
            let msg = if extra.title.is_empty() {
                "an H1 section heading must not be empty".to_owned()
            } else {
                format!(
                    "unexpected H1 heading `{}`: only a single leading H1 title is allowed",
                    extra.title
                )
            };
            return Err(error::make_failure_at_error(
                ErrorCode::StructureInvalid,
                msg,
                shared,
                extra.span.clone(),
                frontmatter_lines,
            ));
        }
        Ok((
            Self {
                shared,
                frontmatter_lines,
                file,
                lua_openings,
                rules,
                preamble_start,
            },
            headings,
        ))
    }

    /// Locates `part` inside `shared`, the text it was sliced from.
    pub(crate) fn body_text(&self, part: &str) -> Result<BodyText> {
        BodyText::within(self.shared, part).ok_or_else(|| {
            error::make_internal_error("parser: section text is not a slice of the prompt body")
        })
    }
}

/// A heading with its title and the prose/Lua that follows it (before the next
/// heading of any level).
#[derive(Debug, Clone)]
pub(crate) struct Heading<'a> {
    pub(crate) level: u8,
    /// The heading's text, trimmed.
    pub(crate) title: String,
    pub(crate) content: &'a str,
    /// 1-based line number within `body` where `content` begins.
    pub(crate) content_body_line: u32,
    /// 1-based line number within `body` of the heading line itself.
    pub(crate) body_line: u32,
    /// Byte range of the heading within `body`, kept for span diagnostics.
    span: Range<usize>,
}

/// The location that names the preamble in its Lua blocks' locations and in
/// a fence failure, where a heading's section has ``section `name` ``.
const PREAMBLE_LOCATION: &str = "preamble";

/// Compiles a prompt body's blocks and builds its section tree.
///
/// [`SectionWalker::build_sections`] consumes `headings` from `pos` onward, so
/// one walker builds one tree.
pub(crate) struct SectionWalker<'a> {
    /// The prompt body context.
    body: PromptBody<'a>,
    /// The body's headings, in document order.
    headings: &'a [Heading<'a>],
    /// Index in `headings` of the next heading to build.
    pos: usize,
}

impl<'a> SectionWalker<'a> {
    /// Returns a walker positioned at the first of `headings`.
    pub(crate) fn new(body: PromptBody<'a>, headings: &'a [Heading<'a>]) -> Self {
        Self {
            body,
            headings,
            pos: 0,
        }
    }

    /// Builds the preamble: the content before the body's first section
    /// heading (skipping any leading H1 document title), as a section at
    /// `level`, the top level, with an empty name and no children.
    pub(crate) fn build_preamble(&self, level: u8) -> Result<Option<Section>> {
        let body: &str = self.body.shared;
        let start = self.body.preamble_start;
        let end = self
            .headings
            .first()
            .map_or(body.len(), |heading| heading.span.start);
        let content = &body[start..end];
        let content_abs_line = line_add(
            self.body.frontmatter_lines,
            LineCursor::new(body, 1).at(start)?.line(),
        )?;
        let blocks = fence::compile_section_blocks(
            &self.body,
            content,
            || PREAMBLE_LOCATION,
            content_abs_line,
        )?;
        if !blocks.iter().any(|block| matches!(block, Block::Lua(_))) {
            return Ok(None);
        }
        let markdown = fence::trim_leading_blank_lines(content).trim_end();
        Ok(Some(Section {
            name: String::new(),
            level,
            blocks,
            children: Vec::new(),
            markdown: self.body.body_text(markdown)?,
            markdown_line: LineCursor::new(content, content_abs_line).line_of(markdown)?,
        }))
    }

    /// Builds a section tree from the walker's flat, document-ordered headings.
    pub(crate) fn build_sections(&mut self, parent_level: u8) -> Result<Vec<Section>> {
        let headings = self.headings;
        let mut result = Vec::new();
        let mut sibling_lines = HashMap::new();
        while self.pos < headings.len() {
            let h = &headings[self.pos];
            let level = h.level;
            if level <= parent_level {
                break;
            }
            self.check_child_level(h, parent_level)?;
            self.check_non_empty_heading(h)?;
            let name = h.title.as_str();
            let heading_abs_line = line_add(self.body.frontmatter_lines, h.body_line)?;
            let content_abs_line = line_add(self.body.frontmatter_lines, h.content_body_line)?;
            let blocks = fence::compile_section_blocks(
                &self.body,
                h.content,
                || self.section_location(name, heading_abs_line),
                content_abs_line,
            )?;
            self.pos += 1;
            let children = self.build_sections(level)?;
            self.record_sibling(&mut sibling_lines, name, h, heading_abs_line)?;

            let markdown = fence::trim_leading_blank_lines(h.content).trim_end();
            result.push(Section {
                name: name.to_owned(),
                level,
                blocks,
                children,
                markdown: self.body.body_text(markdown)?,
                markdown_line: LineCursor::new(h.content, content_abs_line).line_of(markdown)?,
            });
        }
        Ok(result)
    }

    /// Rejects an orphan deep heading, one that skips a level.
    fn check_child_level(&self, heading: &Heading<'_>, parent_level: u8) -> Result<()> {
        let level = heading.level;
        if level > parent_level + 1 {
            return Err(error::make_failure_at_error(
                ErrorCode::StructureInvalid,
                format!(
                    "section `{}` is an orphan H{level} heading with no parent H{}",
                    heading.title,
                    parent_level + 1
                ),
                self.body.shared,
                heading.span.clone(),
                self.body.frontmatter_lines,
            ));
        }
        Ok(())
    }

    /// Rejects an empty heading.
    fn check_non_empty_heading(&self, heading: &Heading<'_>) -> Result<()> {
        if heading.title.is_empty() {
            return Err(error::make_failure_at_error(
                ErrorCode::StructureInvalid,
                format!("an H{} section heading must not be empty", heading.level),
                self.body.shared,
                heading.span.clone(),
                self.body.frontmatter_lines,
            ));
        }
        Ok(())
    }

    /// Records each sibling's borrowed title once. A duplicate ends this
    /// level immediately, so the displaced line is its first declaration.
    fn record_sibling(
        &self,
        siblings: &mut HashMap<&'a str, u32>,
        name: &'a str,
        heading: &Heading<'_>,
        heading_abs_line: u32,
    ) -> Result<()> {
        if let Some(first_line) = siblings.insert(name, heading_abs_line) {
            return Err(error::make_failure_at_error(
                ErrorCode::StructureInvalid,
                format!(
                    "duplicate sibling section name `{name}`: first declared at line {first_line}, again at line {heading_abs_line}; sibling section names must be unique"
                ),
                self.body.shared,
                heading.span.clone(),
                self.body.frontmatter_lines,
            ));
        }
        Ok(())
    }

    /// Names a section in its Lua block locations.
    fn section_location(&self, name: &str, heading_abs_line: u32) -> String {
        if self
            .headings
            .iter()
            .filter(|other| other.title == name)
            .nth(1)
            .is_some()
        {
            format!("section `{name}` (line {heading_abs_line})")
        } else {
            format!("section `{name}`")
        }
    }
}
