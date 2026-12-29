//! The render: sparse multiple-of-10 line numbers, omitted-line markers,
//! the 100,000 raw-character cap, and decoding notes.

use super::{read_capped, seeded, text_of};
use crate::read::CHAR_CAP;
use crate::read::render::{notes, render};
use crate::read::window::Window;

/// The three lines most render tests print.
const LINES: [&str; 3] = ["aaa", "bbb", "ccc"];

/// The window over every line of [`LINES`].
const ALL: Window = Window { first: 1, last: 3 };

#[test]
fn every_tenth_line_prints_with_a_six_wide_number_and_lines_between_do_not() {
    let lines: Vec<String> = (1..=12).map(|n| format!("l{n}")).collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let text = render(&refs, &Window { first: 1, last: 12 }, &[]);
    assert_eq!(
        text,
        "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\n    10|l10\nl11\nl12"
    );
}

#[test]
fn a_window_in_the_middle_has_no_start_anchor_unless_multiple_of_ten() {
    let text = render(&LINES, &Window { first: 2, last: 3 }, &[]);
    assert_eq!(text, "... 1 line not shown ...\nbbb\nccc");
}

#[test]
fn a_window_that_stops_early_prints_both_top_and_bottom_markers() {
    let text = render(&LINES, &Window { first: 2, last: 2 }, &[]);
    assert_eq!(
        text,
        "... 1 line not shown ...\nbbb\n... 1 line not shown ..."
    );
}

#[test]
fn notes_come_after_the_lines_and_markers_without_double_blank_lines() {
    let note_lines = ["[Note: one]".to_owned(), "[Note: two]".to_owned()];
    let with_marker = render(&LINES, &Window { first: 1, last: 1 }, &note_lines);
    assert_eq!(
        with_marker,
        "aaa\n... 2 lines not shown ...\n[Note: one]\n[Note: two]"
    );
    let without = render(&LINES, &ALL, &note_lines);
    assert_eq!(without, "aaa\nbbb\nccc\n[Note: one]\n[Note: two]");
    let trailing_empty = ["aaa", ""];
    let with_trailing_nl = render(&trailing_empty, &Window { first: 1, last: 2 }, &note_lines);
    assert_eq!(with_trailing_nl, "aaa\n[Note: one]\n[Note: two]");
}

#[test]
fn a_utf16_file_adds_a_note_naming_its_byte_order() {
    assert_eq!(
        notes(Some("UTF-16LE"), 0),
        ["[Note: the file is UTF-16LE and was decoded to text.]"]
    );
    assert_eq!(
        notes(Some("UTF-16BE"), 0),
        ["[Note: the file is UTF-16BE and was decoded to text.]"]
    );
}

#[test]
fn replaced_bytes_add_a_note_that_counts_the_sequences() {
    assert_eq!(
        notes(None, 1),
        ["[Note: 1 invalid UTF-8 sequence in this file were shown as U+FFFD.]"]
    );
    assert_eq!(
        notes(None, 3),
        ["[Note: 3 invalid UTF-8 sequences in this file were shown as U+FFFD.]"]
    );
}

#[test]
fn the_utf16_note_comes_before_the_replacement_note_and_clean_text_has_none() {
    assert_eq!(
        notes(Some("UTF-16LE"), 2),
        [
            "[Note: the file is UTF-16LE and was decoded to text.]",
            "[Note: 2 invalid UTF-8 sequences in this file were shown as U+FFFD.]"
        ]
    );
    assert_eq!(notes(None, 0), Vec::<String>::new());
}

#[test]
fn a_request_at_the_raw_char_cap_succeeds_even_when_prefixes_push_rendered_over() {
    // 100 lines of 999 'x's + 99 '\n's = 99,999 raw chars (plus 10 prefixes of 7 bytes = 100,069 rendered).
    let file = (0..100)
        .map(|_| "x".repeat(999))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(file.len(), 99_999);
    let files = seeded("/fit.txt", file.as_bytes());
    let text = text_of(read_capped(&files, "/fit.txt", None, None, CHAR_CAP));
    assert!(
        text.len() > CHAR_CAP,
        "prefixes push rendered output past cap"
    );
    assert!(text.contains("    10|"), "10th line is numbered");
}

#[test]
fn a_request_one_char_over_the_cap_returns_cursors_refusal_with_file_bytes() {
    let file = "x".repeat(CHAR_CAP + 1);
    let files = seeded("/over.txt", file.as_bytes());
    let text = text_of(read_capped(&files, "/over.txt", None, None, CHAR_CAP));
    assert_eq!(
        text,
        "Requested content exceeds maximum allowed characters (100000 characters). \
         The file is 100001 bytes.\n\
         Please use offset and limit parameters to read specific portions of the file, \
         or use the 'grep' tool to search for specific content."
    );
}

#[test]
fn a_long_single_line_under_the_cap_is_never_truncated() {
    let line = "x".repeat(12_147);
    let files = seeded("/bidi.min.js", line.as_bytes());
    let text = text_of(read_capped(&files, "/bidi.min.js", None, None, CHAR_CAP));
    assert_eq!(text, line);
}
