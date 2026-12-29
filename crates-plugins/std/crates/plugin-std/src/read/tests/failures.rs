//! What Read says when it cannot read, and how it treats the files it can:
//! encodings, binary data, blocked binary extensions, empty files, and the
//! size ceiling.

use runvil_plugin_sdk::testing::Files;
use runvil_plugin_sdk::{FileError, FileErrorKind, FileType};
use serde_json::json;

use super::{failure_of, read, read_capped, seeded, text_of};
use crate::fake::{FakeSource, Node};
use crate::read::{CHAR_CAP, check_read_type, check_type};

#[test]
fn a_missing_path_fails_with_cursors_not_found_text() {
    let files = Files::new();
    assert_eq!(
        failure_of(read(&files, &json!({ "path": "/nope.md" }))),
        "Error: File not found"
    );
}

#[test]
fn a_missing_relative_path_fails_with_cursors_not_found_text() {
    let files = Files::new();
    assert_eq!(
        failure_of(read(&files, &json!({ "path": "notes/a.md" }))),
        "Error: File not found"
    );
}

#[test]
fn a_directory_fails_with_cursors_directory_text() {
    let files = seeded("/dir/a.md", b"x\n");
    assert_eq!(
        failure_of(read(&files, &json!({ "path": "/dir" }))),
        "Error: Path is a directory, not a file: /dir"
    );
}

#[test]
fn the_file_type_decision_covers_every_kind_of_node() {
    assert_eq!(check_type("/p", FileType::File), Ok(()));
    assert_eq!(check_type("/p", FileType::Symlink), Ok(()));
    assert_eq!(
        check_type("/p", FileType::Directory),
        Err("Path is a directory, not a file: /p".to_owned())
    );
    assert_eq!(
        check_type("/p", FileType::Other),
        Err("Path is neither a file nor a directory: /p".to_owned())
    );
    assert_eq!(check_read_type("/p", FileType::File), Ok(()));
    assert_eq!(check_read_type("/p", FileType::Symlink), Ok(()));
    assert_eq!(
        check_read_type("/p", FileType::Directory),
        Err("Error: Path is a directory, not a file: /p".to_owned())
    );
    // A pipe, a socket, and a device all reach the Plugin as `Other`.
    assert_eq!(
        check_read_type("/p", FileType::Other),
        Err("Error: Path is neither a file nor a directory: /p".to_owned())
    );
}

#[test]
fn a_read_the_policy_denies_fails_with_the_policys_own_reason() {
    let reason = "Mode::Plan allows only markdown paths, and /secret.rs is not one";
    let files = Files::new().fails("/secret.rs", FileError::new(FileErrorKind::Denied, reason));
    assert_eq!(
        failure_of(read(&files, &json!({ "path": "/secret.rs" }))),
        reason
    );
}

#[test]
fn a_read_that_fails_after_the_stat_succeeded_is_worded_by_its_kind() {
    let fails = |kind, text: &str| Node::ReadFails(FileError::new(kind, text));
    let source = FakeSource::default()
        .with(
            "/busy.md",
            fails(FileErrorKind::Conflict, "conflicting claim: another call"),
        )
        .with(
            "/denied.md",
            fails(
                FileErrorKind::Denied,
                "Reading /denied.md is denied by policy.",
            ),
        )
        .with(
            "/io.md",
            fails(FileErrorKind::Io, "other error: disk error"),
        );
    assert_eq!(
        failure_of(read(&source, &json!({ "path": "/busy.md" }))),
        "/busy.md was changed, or is being changed, by another call in this round, so it \
         cannot be read in this round. Call Read again in your next message."
    );
    assert_eq!(
        failure_of(read(&source, &json!({ "path": "/denied.md" }))),
        "Reading /denied.md is denied by policy."
    );
    assert_eq!(
        failure_of(read(&source, &json!({ "path": "/io.md" }))),
        "I/O failure on /io.md: other error: disk error"
    );
}

#[test]
fn a_link_is_read_through_and_a_link_to_a_directory_is_a_directory() {
    let source = FakeSource::default()
        .with("/filelink", Node::LinkToFile(b"hello\n".to_vec()))
        .with("/dirlink", Node::Link);
    assert_eq!(
        text_of(read(&source, &json!({ "path": "/filelink" }))),
        "hello\n"
    );
    assert_eq!(
        failure_of(read(&source, &json!({ "path": "/dirlink" }))),
        "Error: Path is a directory, not a file: /dirlink"
    );
}

#[test]
fn a_pipe_is_refused_by_its_stat_and_never_read() {
    // The fake fails a read of the pipe as not found, so this text shows
    // that Read stopped at the stat.
    let source = FakeSource::default().with("/pipe", Node::Pipe);
    assert_eq!(
        failure_of(read(&source, &json!({ "path": "/pipe" }))),
        "Error: Path is neither a file nor a directory: /pipe"
    );
}

#[test]
fn blocked_binary_extensions_are_refused_by_type_after_stat() {
    let files = seeded("/app.EXE", b"plain text\n")
        .file("/lib.dll", b"\x00\x01")
        .file("/blob.bin", b"plain text\n");
    assert_eq!(
        failure_of(read(&files, &json!({ "path": "/app.EXE" }))),
        "Error: Cannot read binary files of type exe"
    );
    assert_eq!(
        failure_of(read(&files, &json!({ "path": "/lib.dll" }))),
        "Error: Cannot read binary files of type dll"
    );
    assert_eq!(
        failure_of(read(&files, &json!({ "path": "/blob.bin" }))),
        "Error: Cannot read binary files of type bin"
    );
    // Missing and denied blocked-extension paths still report not found / denied.
    assert_eq!(
        failure_of(read(&files, &json!({ "path": "/missing.dll" }))),
        "Error: File not found"
    );
}

#[test]
fn other_binary_files_are_refused_by_content_sniff() {
    let files = seeded("/data.md", &[0x00, 0x01, 0x02, 0x03, 0xFF])
        .file("/mod.wasm", [0x00, b'a', b's', b'm'])
        .file("/lib.rlib", [0x00, 0x01])
        .file("/obj.o", [0x7F, b'E', b'L', b'F', 0x00]);
    for path in ["/data.md", "/mod.wasm", "/lib.rlib", "/obj.o"] {
        assert_eq!(
            failure_of(read(&files, &json!({ "path": path }))),
            format!("Error: File content is binary data, not text: {path}")
        );
    }
}

#[test]
fn a_file_one_byte_over_the_ceiling_is_refused_and_never_truncated() {
    let files = seeded("/big.txt", &vec![b'a'; 16_777_217]);
    assert_eq!(
        failure_of(read(&files, &json!({ "path": "/big.txt" }))),
        "Error: File is too large to read: /big.txt is over the limit of 16777216 bytes."
    );
}

#[test]
fn large_text_windows_keep_line_numbers_and_bound_the_selection() {
    let mut bytes = b"hello\r\nsmall\n".to_vec();
    bytes.resize(16_777_215, b'x');
    bytes.extend_from_slice(b"\nlast");
    let files = seeded("/big.txt", &bytes);
    for (offset, expected) in [
        (1, "hello\n... 3 lines not shown ..."),
        (
            2,
            "... 1 line not shown ...\nsmall\n... 2 lines not shown ...",
        ),
        (-1, "... 3 lines not shown ...\nlast"),
    ] {
        let args = json!({"path": "/big.txt", "offset": offset, "limit": 1});
        assert_eq!(text_of(read(&files, &args)), expected);
    }
    let args = json!({"path": "/big.txt", "offset": 3, "limit": 1});
    let advice = text_of(read(&files, &args));
    assert!(advice.contains("exceeds maximum allowed characters"));
    assert!(!advice.contains("grep"), "{advice}");
    let args = json!({"path": "/big.txt", "offset": 5});
    assert_eq!(
        failure_of(read(&files, &args)),
        "Error: Offset 5 is beyond file length (4 lines)"
    );
}

#[test]
fn large_text_windows_decode_across_boundaries_and_keep_trailing_empty_lines() {
    let mut bytes = vec![b'x'; 16_777_214];
    bytes.extend_from_slice("\n\u{1f332}\r\n".as_bytes());
    let files = seeded("/utf8", &bytes);
    assert_eq!(
        text_of(read(&files, &json!({"path": "/utf8", "offset": -2}))),
        "... 1 line not shown ...\n\u{1f332}\n"
    );
    let mut bytes = vec![0xff, 0xfe, b'A', 0, 10, 0];
    bytes.resize(16_777_218, 0);
    let files = seeded("/utf16", &bytes);
    assert_eq!(
        text_of(read(&files, &json!({"path": "/utf16", "limit": 1}))),
        "A\n... 1 line not shown ...\n[Note: the file is UTF-16LE and was decoded to text.]"
    );
}

#[test]
fn range_reads_follow_links_and_detect_size_changes() {
    let mut bytes = vec![b'x'; 1 << 20];
    bytes.extend_from_slice(b"\nlast");
    let source = FakeSource::default()
        .with("/link", Node::LinkToFile(bytes))
        .with("/changed", Node::Sized(1, b"abc".to_vec()));
    assert_eq!(
        text_of(read(&source, &json!({"path": "/link", "offset": -1}))),
        "... 1 line not shown ...\nlast"
    );
    assert!(source.asked().iter().all(|len| *len <= 1 << 20));
    let args = json!({"path": "/changed", "limit": 1});
    assert!(failure_of(read(&source, &args)).contains("File changed"));
}

#[test]
fn a_utf16_surrogate_pair_split_between_blocks_stays_intact() {
    let mut bytes = vec![0xfe, 0xff];
    bytes.resize((1 << 20) - 4, 0);
    bytes.extend_from_slice(&[0, 10, 0xd8, 0x3c, 0xdf, 0x32, 0, 13, 0, 10, 0]);
    let files = seeded("/be", &bytes);
    assert_eq!(
        text_of(read(
            &files,
            &json!({"path": "/be", "offset": 2, "limit": 1})
        )),
        "... 1 line not shown ...\n\u{1f332}\n... 1 line not shown ...\n[Note: the file is UTF-16BE and was decoded to text.]"
    );
}

#[test]
fn a_file_exactly_at_the_ceiling_is_checked_against_the_char_cap() {
    let files = seeded("/edge.txt", &vec![b'a'; 16_777_216]);
    let text = text_of(read(&files, &json!({ "path": "/edge.txt" })));
    assert_eq!(
        text,
        "Requested content exceeds maximum allowed characters (100000 characters). \
         The file is 16777216 bytes.\n\
         Please use offset and limit parameters to read specific portions of the file, \
         or use the 'grep' tool to search for specific content."
    );
}

#[test]
fn the_ceiling_is_checked_before_the_binary_sniff() {
    let files = seeded("/big.dat", &vec![0u8; 16_777_217]);
    assert!(
        failure_of(read(&files, &json!({ "path": "/big.dat" })))
            .starts_with("Error: File is too large")
    );
}

#[test]
fn an_empty_file_answers_file_is_empty_whatever_the_window() {
    let files = seeded("/empty.md", b"");
    for args in [
        json!({ "path": "/empty.md" }),
        json!({ "path": "/empty.md", "offset": 500 }),
        json!({ "path": "/empty.md", "offset": -3, "limit": 2 }),
        json!({ "path": "/empty.md", "limit": 1 }),
    ] {
        assert_eq!(text_of(read(&files, &args)), "File is empty.", "{args}");
    }
}

#[test]
fn a_file_of_only_a_byte_order_mark_is_empty() {
    let files = seeded("/mark.md", b"\xEF\xBB\xBF");
    assert_eq!(
        text_of(read(&files, &json!({ "path": "/mark.md", "offset": 9 }))),
        "File is empty."
    );
    let utf16 = seeded("/mark16.md", &[0xFF, 0xFE]);
    assert_eq!(
        text_of(read(&utf16, &json!({ "path": "/mark16.md" }))),
        "File is empty."
    );
}

#[test]
fn a_utf8_byte_order_mark_is_not_part_of_the_first_line() {
    let files = seeded("/mark.md", b"\xEF\xBB\xBFhello\n");
    assert_eq!(
        text_of(read(&files, &json!({ "path": "/mark.md" }))),
        "hello\n"
    );
}

#[test]
fn a_utf16_file_is_decoded_and_the_note_names_its_byte_order() {
    let mut le = vec![0xFF, 0xFE];
    let mut be = vec![0xFE, 0xFF];
    for unit in "a\nb\n".encode_utf16() {
        le.extend_from_slice(&unit.to_le_bytes());
        be.extend_from_slice(&unit.to_be_bytes());
    }
    for (name, bytes, order) in [("/le.txt", le, "UTF-16LE"), ("/be.txt", be, "UTF-16BE")] {
        let files = seeded(name, &bytes);
        assert_eq!(
            text_of(read(&files, &json!({ "path": name }))),
            format!("a\nb\n[Note: the file is {order} and was decoded to text.]"),
            "{name}"
        );
    }
}

#[test]
fn a_utf16_file_without_a_mark_is_binary() {
    let files = seeded("/bare16.txt", &[b'h', 0, b'i', 0, b'\n', 0]);
    assert_eq!(
        failure_of(read(&files, &json!({ "path": "/bare16.txt" }))),
        "Error: File content is binary data, not text: /bare16.txt"
    );
}

#[test]
fn an_invalid_byte_is_shown_as_the_replacement_character_with_a_note() {
    let files = seeded("/latin.txt", &[0x61, 0xFF, 0x62, 0x0A]);
    assert_eq!(
        text_of(read(&files, &json!({ "path": "/latin.txt" }))),
        "a\u{FFFD}b\n\
         [Note: 1 invalid UTF-8 sequence in this file were shown as U+FFFD.]"
    );
}

#[test]
fn a_file_that_ends_mid_sequence_counts_one_replacement() {
    let files = seeded("/cut.txt", &[b'a', b'\n', b'b', 0xE2, 0x82]);
    assert_eq!(
        text_of(read(&files, &json!({ "path": "/cut.txt" }))),
        "a\nb\u{FFFD}\n\
         [Note: 1 invalid UTF-8 sequence in this file were shown as U+FFFD.]"
    );
}

#[test]
fn the_replacement_note_comes_after_the_bottom_marker() {
    let files = seeded("/two.txt", &[0x61, 0xFF, 0x0A, 0x62, 0x0A]);
    assert_eq!(
        text_of(read(&files, &json!({ "path": "/two.txt", "limit": 1 }))),
        "a\u{FFFD}\n\
         ... 2 lines not shown ...\n\
         [Note: 1 invalid UTF-8 sequence in this file were shown as U+FFFD.]"
    );
}

#[test]
fn every_successful_read_is_trusted_output() {
    let files = seeded("/a.md", b"one\ntwo\n")
        .file("/empty.md", b"")
        .file("/long.md", "x".repeat(150_000));
    for args in [
        json!({ "path": "/a.md" }),
        json!({ "path": "/a.md", "offset": 2 }),
        json!({ "path": "/a.md", "limit": 1 }),
        json!({ "path": "/empty.md" }),
        json!({ "path": "/long.md" }),
    ] {
        let output = read(&files, &args).expect("the read succeeds");
        assert!(output.is_trusted(), "{args}");
    }
    let capped = read_capped(&files, "/a.md", None, None, 2).expect("an oversized read succeeds");
    assert!(capped.is_trusted());
}

#[test]
fn the_char_cap_is_one_hundred_thousand_characters() {
    assert_eq!(CHAR_CAP, 100_000);
}
