//! Paging: stepping through a file with `offset` and `limit` under the raw
//! character cap rebuilds the file exactly, and oversized slices are refused.

use super::{numbered_file, read_capped, seeded, text_of};
use crate::read::CHAR_CAP;

/// Reads `/file.txt` in fixed `limit`-line slices and returns every line
/// stripped of multiple-of-10 prefixes and omitted-line markers.
fn rebuild_with_limit(file: &str, total: usize, cap: usize, limit: usize) -> Vec<String> {
    let files = seeded("/file.txt", file.as_bytes());
    let mut rebuilt = Vec::new();
    let mut offset = 1i64;
    while rebuilt.len() < total {
        let text = text_of(read_capped(
            &files,
            "/file.txt",
            Some(offset),
            Some(limit),
            cap,
        ));
        let mut shown: Vec<&str> = text.split('\n').collect();
        if offset > 1 {
            let top = shown.remove(0);
            assert!(
                top.starts_with("... ") && top.ends_with(" not shown ..."),
                "{top}"
            );
        }
        let expected_end = (rebuilt.len() + limit).min(total);
        if expected_end < total {
            let bottom = shown.pop().expect("bottom marker exists");
            assert!(
                bottom.starts_with("... ") && bottom.ends_with(" not shown ..."),
                "{bottom}"
            );
        }
        for line in shown {
            let number = rebuilt.len() + 1;
            let content = if number.is_multiple_of(10) {
                let expected_prefix = format!("{number:>6}|");
                line.strip_prefix(&expected_prefix)
                    .unwrap_or_else(|| panic!("line {number}: {line}"))
            } else {
                line
            };
            rebuilt.push(content.to_owned());
        }
        offset = i64::try_from(rebuilt.len() + 1).expect("offset fits in i64");
    }
    assert_eq!(rebuilt.len(), total);
    rebuilt
}

#[test]
fn stepping_with_offset_and_limit_rebuilds_the_file_exactly() {
    for count in [1, 2, 10, 37] {
        for final_newline in [true, false] {
            let file = numbered_file(count, final_newline);
            let mut expected: Vec<String> = (1..=count).map(|n| format!("line {n}")).collect();
            if final_newline {
                expected.push(String::new());
            }
            for limit in [1, 5, 13, 50] {
                let rebuilt = rebuild_with_limit(&file, expected.len(), CHAR_CAP, limit);
                assert_eq!(
                    rebuilt, expected,
                    "{count} lines, final newline {final_newline}, limit {limit}"
                );
            }
        }
    }
}

#[test]
fn an_oversized_window_is_refused_while_a_smaller_slice_succeeds() {
    let file = numbered_file(20, true);
    let files = seeded("/file.txt", file.as_bytes());
    let refused = text_of(read_capped(&files, "/file.txt", None, None, 50));
    assert!(
        refused
            .starts_with("Requested content exceeds maximum allowed characters (50 characters).")
    );
    let slice = text_of(read_capped(&files, "/file.txt", Some(1), Some(3), 50));
    assert_eq!(slice, "line 1\nline 2\nline 3\n... 18 lines not shown ...");
}
