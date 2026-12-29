//! The window: which lines an offset and a limit pick, and what Read
//! prints for them.

use super::{failure_of, numbered_file, read, read_capped, seeded, text_of};
use crate::read::CHAR_CAP;
use crate::read::window::{Window, window};
use serde_json::json;

/// The window of a 10-line file, as first and last line numbers.
fn ten(offset: Option<i64>, limit: Option<usize>) -> Option<(usize, usize)> {
    window(10, offset, limit).map(|picked| (picked.first, picked.last))
}

/// An offset, a limit, and the first and last line they pick.
type Case = (Option<i64>, Option<usize>, Option<(usize, usize)>);

#[test]
fn the_window_table_on_a_ten_line_file() {
    let table: [Case; 13] = [
        (None, None, Some((1, 10))),
        (Some(0), None, Some((1, 10))),
        (Some(1), None, Some((1, 10))),
        (Some(10), None, Some((10, 10))),
        (Some(-1), None, Some((10, 10))),
        (Some(-2), None, Some((9, 10))),
        (Some(-100), None, Some((1, 10))),
        (Some(-2), Some(5), Some((9, 10))),
        (None, Some(3), Some((1, 3))),
        (Some(4), Some(3), Some((4, 6))),
        (Some(9), Some(5), Some((9, 10))),
        (Some(11), None, None),
        (Some(11), Some(3), None),
    ];
    for (offset, limit, expected) in table {
        assert_eq!(
            ten(offset, limit),
            expected,
            "offset {offset:?}, limit {limit:?}"
        );
    }
}

#[test]
fn the_extremes_of_both_arguments_do_not_overflow() {
    assert_eq!(ten(Some(i64::MIN), None), Some((1, 10)));
    assert_eq!(ten(Some(i64::MAX), None), None);
    assert_eq!(ten(None, Some(usize::MAX)), Some((1, 10)));
    assert_eq!(ten(Some(5), Some(usize::MAX)), Some((5, 10)));
    assert_eq!(ten(Some(-3), Some(usize::MAX)), Some((8, 10)));
}

#[test]
fn a_one_line_file_has_one_window() {
    assert_eq!(window(1, None, None), Some(Window { first: 1, last: 1 }));
    assert_eq!(
        window(1, Some(-1), None),
        Some(Window { first: 1, last: 1 })
    );
    assert_eq!(window(1, Some(2), None), None);
}

#[test]
fn a_whole_file_read_prints_every_line_and_preserves_trailing_newline() {
    let with = seeded("/notes.md", numbered_file(3, true).as_bytes());
    assert_eq!(
        text_of(read(&with, &json!({ "path": "/notes.md" }))),
        "line 1\nline 2\nline 3\n"
    );
    let without = seeded("/notes.md", numbered_file(3, false).as_bytes());
    assert_eq!(
        text_of(read(&without, &json!({ "path": "/notes.md" }))),
        "line 1\nline 2\nline 3"
    );
}

#[test]
fn a_trailing_newline_counts_as_a_trailing_empty_line() {
    let with = seeded("/a.md", b"a\nb\n");
    assert_eq!(
        text_of(read(&with, &json!({ "path": "/a.md", "offset": -1 }))),
        "... 2 lines not shown ...\n"
    );
    assert_eq!(
        failure_of(read(&with, &json!({ "path": "/a.md", "offset": 4 }))),
        "Error: Offset 4 is beyond file length (3 lines)"
    );
    let without = seeded("/b.md", b"a\nb");
    assert_eq!(
        text_of(read(&without, &json!({ "path": "/b.md", "offset": -1 }))),
        "... 1 line not shown ...\nb"
    );
    assert_eq!(
        failure_of(read(&without, &json!({ "path": "/b.md", "offset": 3 }))),
        "Error: Offset 3 is beyond file length (2 lines)"
    );
}

#[test]
fn carriage_returns_are_not_part_of_a_line() {
    let files = seeded("/a.md", b"a\r\nb\r\n");
    let text = text_of(read(&files, &json!({ "path": "/a.md" })));
    assert_eq!(text, "a\nb\n");
}

#[test]
fn a_lone_carriage_return_inside_a_line_stays_in_the_line() {
    let files = seeded("/a.md", b"first\rNEEDLE\rthird\n");
    let text = text_of(read(&files, &json!({ "path": "/a.md" })));
    assert_eq!(text, "first\rNEEDLE\rthird\n");
}

#[test]
fn a_limit_in_the_middle_prints_top_and_bottom_markers() {
    let files = seeded("/ten.md", numbered_file(10, false).as_bytes());
    let text = text_of(read(
        &files,
        &json!({ "path": "/ten.md", "offset": 4, "limit": 3 }),
    ));
    assert_eq!(
        text,
        "... 3 lines not shown ...\n\
         line 4\nline 5\nline 6\n\
         ... 4 lines not shown ..."
    );
}

#[test]
fn a_read_that_reaches_the_last_line_prints_no_bottom_marker() {
    let files = seeded("/ten.md", numbered_file(10, false).as_bytes());
    let tail = "... 8 lines not shown ...\nline 9\n    10|line 10";
    for args in [
        json!({ "path": "/ten.md", "offset": 9, "limit": 5 }),
        json!({ "path": "/ten.md", "offset": 9 }),
        json!({ "path": "/ten.md", "offset": -2 }),
        json!({ "path": "/ten.md", "offset": -2, "limit": 5 }),
        json!({ "path": "/ten.md", "offset": 9, "limit": 2 }),
    ] {
        assert_eq!(text_of(read(&files, &args)), tail, "{args}");
    }
}

#[test]
fn the_negative_offsets_read_the_tail_of_the_file() {
    let files = seeded("/ten.md", numbered_file(10, false).as_bytes());
    let last = text_of(read(&files, &json!({ "path": "/ten.md", "offset": -1 })));
    assert_eq!(last, "... 9 lines not shown ...\n    10|line 10");
    let all = text_of(read(&files, &json!({ "path": "/ten.md", "offset": -100 })));
    assert_eq!(all, text_of(read(&files, &json!({ "path": "/ten.md" }))));
}

#[test]
fn an_offset_of_zero_reads_as_the_first_line() {
    let files = seeded("/ten.md", numbered_file(10, false).as_bytes());
    let zero = text_of(read(
        &files,
        &json!({ "path": "/ten.md", "offset": 0, "limit": 2 }),
    ));
    assert_eq!(zero, "line 1\nline 2\n... 8 lines not shown ...");
}

#[test]
fn an_offset_past_the_end_fails_with_cursors_line_count() {
    let ten = seeded("/notes.md", numbered_file(10, false).as_bytes());
    assert_eq!(
        failure_of(read(&ten, &json!({ "path": "/notes.md", "offset": 11 }))),
        "Error: Offset 11 is beyond file length (10 lines)"
    );
    let one = seeded("/one.md", b"only");
    assert_eq!(
        failure_of(read(&one, &json!({ "path": "/one.md", "offset": 2 }))),
        "Error: Offset 2 is beyond file length (1 line)"
    );
}

#[test]
fn the_line_number_widens_past_six_digits() {
    // 1_000_000 '\n's produces 1_000_001 lines; line 1_000_000 is the second-to-last.
    let files = seeded("/many.txt", "\n".repeat(1_000_000).as_bytes());
    let two = text_of(read_capped(&files, "/many.txt", Some(-2), None, CHAR_CAP));
    assert_eq!(two, "... 999999 lines not shown ...\n1000000|\n");
}
