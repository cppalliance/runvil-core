//! The render: turns a window of lines into the text Read answers with.
//!
//! Every 10th line prints as `{number:>6}|{text}`: a six-wide right-aligned
//! number, a pipe, and no space. The number widens past six digits, and it
//! is not part of the line. Lines between multiples of 10 print their text
//! with no prefix. When lines before or after the window are omitted, a
//! `... N line(s) not shown ...` marker sits above or below the lines.

use std::fmt::Write as _;

use crate::check::plural;

use super::window::Window;

/// The numbered prefix of line `number`: present on every 10th line and
/// empty otherwise.
fn line_prefix(number: usize) -> String {
    if number.is_multiple_of(10) {
        format!("{number:>6}|")
    } else {
        String::new()
    }
}

/// The text of `window` over `lines`, with `... N line(s) not shown ...`
/// markers when lines before or after the window are omitted, and any
/// decoding `notes` appended at the end.
///
/// `window` lies inside `lines`.
pub(super) fn render(lines: &[&str], window: &Window, notes: &[String]) -> String {
    let selected = lines.get(window.first - 1..window.last).unwrap_or_default();
    selection(selected, window, lines.len(), notes)
}

/// Render just the retained lines using their positions in the source.
pub(super) fn selection(lines: &[&str], window: &Window, total: usize, notes: &[String]) -> String {
    let mut body = String::new();
    if window.first > 1 {
        let _ = writeln!(
            body,
            "... {} not shown ...",
            plural(window.first - 1, "line")
        );
    }
    for (number, text) in (window.first..=window.last).zip(lines) {
        if number > window.first {
            body.push('\n');
        }
        body.push_str(&line_prefix(number));
        body.push_str(text);
    }
    if window.last < total {
        let _ = write!(
            body,
            "\n... {} not shown ...",
            plural(total - window.last, "line")
        );
    }
    if !notes.is_empty() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&notes.join("\n"));
    }
    body
}

/// The notes for a file that was decoded, in the order they print: the
/// UTF-16 note first, then the note that counts replaced bytes.
pub(super) fn notes(utf16: Option<&str>, invalid: usize) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(name) = utf16 {
        notes.push(format!(
            "[Note: the file is {name} and was decoded to text.]"
        ));
    }
    if invalid > 0 {
        notes.push(format!(
            "[Note: {} in this file were shown as U+FFFD.]",
            plural(invalid, "invalid UTF-8 sequence")
        ));
    }
    notes
}
