//! Checks the strict `lua` fence rule and compiles section content into Lua and prose blocks.
//!
//! A section's content is an alternating sequence of `lua` fences and
//! prose. [`Prompt::parse`](crate::Prompt::parse) states the strict fence
//! rule. This module finds the first fence or line in the body that breaks
//! its Label, Opener, Closer, or Lookalike case, so the parse can reject it,
//! and compiles each section's content directly into [`Block`]s.

use std::borrow::Cow;
use std::num::NonZeroU32;
use std::ops::Range;

use pulldown_cmark::CowStr;
use runvil_lua::LuaProgram;
use runvil_types::{Error, ErrorCode, ErrorFact};

use crate::sections::{LineCursor, PromptBody, line_add, nz_source_line};
use crate::{Block, Result, error, placeholder};

/// The message for a `lua` fence whose opening line breaks the Opener rule,
/// and for a Lookalike line.
const OPENER_MESSAGE: &str = "`lua` fence opening line must be exactly ```lua";

/// Removes complete leading lines that contain only whitespace.
pub(crate) fn trim_leading_blank_lines(content: &str) -> &str {
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        if line.trim().is_empty() {
            offset += line.len();
        } else {
            break;
        }
    }
    &content[offset..]
}

/// Extracts source through the first closing line, the line the Markdown parser
/// closes the fence on. The validator refuses any closing line that is not
/// exactly three backticks before a split runs, so a split that meets one has
/// broken an invariant, and it reports an internal error. A fence with no
/// closing line fails on `opening_line`, the file line of its opening line.
fn extract_exact_fence<'a>(
    content: &'a str,
    location: &str,
    role: &'static str,
    opening_line: Option<NonZeroU32>,
) -> Result<(&'a str, &'a str)> {
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let text = line.strip_suffix('\n').unwrap_or(line);
        let text = text.strip_suffix('\r').unwrap_or(text);
        if closes_three_backtick_fence(text) {
            if text != "```" {
                return Err(error::make_internal_error(
                    "parser: fence split met a closing line the validator refuses",
                ));
            }
            let source = content[..offset].trim_end_matches(['\r', '\n']);
            return Ok((source, &content[offset + line.len()..]));
        }
        offset += line.len();
    }
    Err(error::on_line(
        runvil_types::make_failure_error(
            ErrorCode::FenceInvalid,
            format!("{location} {role} `lua` fence is not closed"),
        ),
        opening_line,
    ))
}

/// Removes one exact unindented `lua` opening line from `content`.
fn strip_exact_lua_opening(content: &str) -> Option<&str> {
    content
        .strip_prefix("```lua\r\n")
        .or_else(|| content.strip_prefix("```lua\n"))
        .or_else(|| (content == "```lua").then_some(""))
}

/// Returns the first violation in `body` in source order, as a fence
/// failure located at its line without the terminator, for a body that
/// starts in the file after `frontmatter_lines` lines.
pub(crate) fn first_fence_violation(
    body: &str,
    frontmatter_lines: u32,
    fences: &[(Range<usize>, CowStr<'_>)],
) -> Option<Error> {
    let fence = fences
        .iter()
        .find_map(|(extent, label)| fence_violation(body, extent.clone(), label));
    let lookalike = body
        .split_inclusive('\n')
        .scan(0, |next, line| {
            let start = *next;
            *next += line.len();
            Some(start)
        })
        .filter(|start| !fences.iter().any(|(extent, _)| extent.contains(start)))
        .map(|start| line_at(body, start))
        .find(|line| is_lua_lookalike(&body[line.clone()]))
        .map(|line| (line, "lookalike", Cow::Borrowed(OPENER_MESSAGE)));
    let (line, rule, message) = [fence, lookalike]
        .into_iter()
        .flatten()
        .min_by_key(|(line, ..)| line.start)?;
    let mut violation = error::make_failure_at_error(
        ErrorCode::FenceInvalid,
        message,
        body,
        line,
        frontmatter_lines,
    );
    violation.facts.insert(ErrorFact::Reason, rule.into());
    Some(violation)
}

/// Checks one reported fence against the Label, Opener, and Closer rules, in
/// that order, and returns the offending line's byte range, without its
/// terminator, the rule it breaks, and the message.
fn fence_violation(
    body: &str,
    extent: Range<usize>,
    label: &str,
) -> Option<(Range<usize>, &'static str, Cow<'static, str>)> {
    let opening = line_at(body, extent.start);
    if label != "lua" {
        return is_lua_like(label).then(|| {
            let message =
                format!("unrecognized fence label `{label}`; the only Lua fence label is `lua`");
            (opening, "label", Cow::Owned(message))
        });
    }
    if &body[opening.clone()] != "```lua" {
        return Some((opening, "opener", Cow::Borrowed(OPENER_MESSAGE)));
    }
    let closing = closing_line(body, extent)?;
    (&body[closing.clone()] != "```").then_some((
        closing,
        "closer",
        Cow::Borrowed("`lua` fence closing line must be exactly ```"),
    ))
}

/// Byte range of the line starting at `start`, without its terminator.
pub(crate) fn line_at(content: &str, start: usize) -> Range<usize> {
    let rest = &content[start..];
    let line = rest.find('\n').map_or(rest, |end| &rest[..end]);
    let line = line.strip_suffix('\r').unwrap_or(line);
    start..start + line.len()
}

/// Byte range of the closing line of a three-backtick fence whose block covers
/// `extent`, or `None` when the block is unclosed.
pub(crate) fn closing_line(body: &str, extent: Range<usize>) -> Option<Range<usize>> {
    let block = body[extent.clone()].trim_end_matches(['\r', '\n']);
    let last = block.rfind('\n')? + 1;
    let line = line_at(body, extent.start + last);
    closes_three_backtick_fence(&body[line.clone()]).then_some(line)
}

/// Whether `line` has the shape of a line that closes a fence opened by three
/// backticks: at most three spaces of indent, three or more backticks, then
/// only spaces or tabs. The splitter and the validator both use this one rule.
fn closes_three_backtick_fence(line: &str) -> bool {
    let unindented = line.trim_start_matches(' ');
    let marker = unindented.trim_start_matches('`');
    line.len() - unindented.len() <= 3
        && unindented.len() - marker.len() >= 3
        && marker.trim_matches([' ', '\t']).is_empty()
}

/// Whether `line` breaks the Lookalike rule.
fn is_lua_lookalike(line: &str) -> bool {
    let text = line.trim_start_matches([' ', '\t']);
    let Some(marker) = text.chars().next().filter(|c| matches!(c, '`' | '~')) else {
        return false;
    };
    let after_marker = text.trim_start_matches(marker);
    text.len() - after_marker.len() >= 3
        && is_lua_like(after_marker.trim_start_matches([' ', '\t']))
}

/// Whether `text` starts with `lua` in any letter case.
fn is_lua_like(text: &str) -> bool {
    text.get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("lua"))
}

/// Returns the pending Markdown of one prose segment: everything after the
/// segment's last thematic break.
fn pending_prose<'a>(
    content: &'a str,
    sec_start: usize,
    segment: Range<usize>,
    rules: &[Range<usize>],
) -> &'a str {
    let abs_start = sec_start + segment.start;
    let abs_end = sec_start + segment.end;
    let start = rules
        .iter()
        .filter(|rule| rule.start >= abs_start && rule.end <= abs_end)
        .map(|rule| rule.end - sec_start)
        .max()
        .unwrap_or(segment.start);
    &content[start..segment.end]
}

/// Splits a section into alternating exact `lua` fences and prose segments and
/// compiles them directly into [`Block`]s.
pub(crate) fn compile_section_blocks<L: AsRef<str>>(
    body: &PromptBody<'_>,
    content: &str,
    location: impl FnOnce() -> L,
    content_abs_line: u32,
) -> Result<Vec<Block>> {
    let sec_start = content
        .as_ptr()
        .addr()
        .checked_sub(body.shared.as_ptr().addr())
        .ok_or_else(|| {
            error::make_internal_error("parser: section text is not a slice of the prompt body")
        })?;
    let sec_end = sec_start + content.len();
    let start_idx = body.lua_openings.partition_point(|&o| o < sec_start);
    let end_idx = body.lua_openings.partition_point(|&o| o < sec_end);
    let openings = &body.lua_openings[start_idx..end_idx];
    let mut lines = LineCursor::new(content, content_abs_line);

    if openings.is_empty() {
        let pending = pending_prose(content, sec_start, 0..content.len(), &body.rules).trim();
        let line = lines.line_of(pending)?;
        placeholder::validate_prose_placeholders(pending, line)?;
        return Ok(vec![Block::Prose {
            text: body.body_text(pending)?,
            line,
        }]);
    }

    // Only Lua blocks need the diagnostic label. Resolving it can scan every heading.
    let location = location();
    let location = location.as_ref();
    let leading_start = content.len() - trim_leading_blank_lines(content).len();
    let mut blocks = Vec::with_capacity(openings.len() * 2 + 1);
    let mut pos = 0usize;

    for (index, &abs_opening) in openings.iter().enumerate() {
        let opening = abs_opening - sec_start;
        let after_open = if opening < pos {
            None
        } else {
            strip_exact_lua_opening(&content[opening..])
        };
        let Some(after_open) = after_open else {
            return Err(error::make_internal_error(
                "parser: section fence split disagrees with the Markdown parser",
            ));
        };
        let is_leading = index == 0 && opening == leading_start;
        let role_word = if is_leading { "prologue" } else { "epilog" };
        // Keep the previous cursor for any prose before this fence.
        let next = lines.at(opening);
        let opening_line = next
            .as_ref()
            .ok()
            .map(LineCursor::line)
            .and_then(NonZeroU32::new);
        let (source, rest) = extract_exact_fence(after_open, location, role_word, opening_line)?;
        let fence_end = content.len() - rest.len();

        if !(pos == 0 && opening == leading_start) {
            let pending = pending_prose(content, sec_start, pos..opening, &body.rules).trim();
            let line = lines.line_of(pending)?;
            placeholder::validate_prose_placeholders(pending, line)?;
            blocks.push(Block::Prose {
                text: body.body_text(pending)?,
                line,
            });
        }

        lines = next?;
        let abs_line = line_add(lines.line(), 1)?;
        let is_last = index + 1 == openings.len()
            && pending_prose(content, sec_start, fence_end..content.len(), &body.rules)
                .trim()
                .is_empty();
        let compile_loc = if is_leading {
            format!("{location} prologue")
        } else if is_last {
            format!("{location} epilog")
        } else {
            format!("{location} lua {}", index + 1)
        };
        let program =
            LuaProgram::compile(source, body.file, &compile_loc, nz_source_line(abs_line)?)
                .map_err(|mut err| {
                    err.facts.clear();
                    err
                })?;
        blocks.push(Block::Lua(program));
        pos = fence_end;
    }

    let trailing = pending_prose(content, sec_start, pos..content.len(), &body.rules).trim();
    if !trailing.is_empty() {
        let line = lines.line_of(trailing)?;
        placeholder::validate_prose_placeholders(trailing, line)?;
        blocks.push(Block::Prose {
            text: body.body_text(trailing)?,
            line,
        });
    }

    Ok(blocks)
}
