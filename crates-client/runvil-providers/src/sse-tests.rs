use super::{DONE, SseEvent, SseReader, SseSplitter, data, ends_event, written};
use runvil_types::{ErrorCode, ErrorFact};
use serde_json::json;

fn event(name: Option<&str>, data: Option<&str>) -> SseEvent {
    SseEvent {
        name: name.map(str::to_owned),
        data: data.map(str::to_owned),
    }
}

/// Every event of `pieces`, read in order, then the end.
fn read(pieces: &[&[u8]]) -> Vec<SseEvent> {
    let mut reader = SseReader::default();
    let mut events = Vec::new();
    for piece in pieces {
        events.extend(reader.push(piece).unwrap());
    }
    events.extend(reader.finish().unwrap());
    events
}

const STREAM: &[u8] = b"event: message_start\r\ndata: {\"a\":1}\r\n\r\n: ping comment\n\nevent:  ping \rdata: x\r\rdata: one\ndata:two\ndata:  three\nid: 7\nretry: 5\n\n";

fn expected() -> Vec<SseEvent> {
    vec![
        event(Some("message_start"), Some("{\"a\":1}")),
        event(Some("ping"), Some("x")),
        event(None, Some("one\ntwo\n three")),
    ]
}

#[test]
fn s16_23_line_ends_blank_lines_names_and_joined_data() {
    assert_eq!(read(&[STREAM]), expected());
}

#[test]
fn s16_23_the_same_events_whatever_the_chunking() {
    let bytes: Vec<&[u8]> = STREAM.chunks(1).collect();
    assert_eq!(read(&bytes), expected());
    for at in 0..STREAM.len() {
        let (a, b) = STREAM.split_at(at);
        assert_eq!(read(&[a, b]), expected(), "split at {at}");
    }
}

#[test]
fn s16_23_events_come_out_as_soon_as_their_blank_line_arrives() {
    let mut reader = SseReader::default();
    assert_eq!(reader.push(b"data: 1\r").unwrap(), vec![]);
    assert_eq!(reader.push(b"\n\r").unwrap(), vec![event(None, Some("1"))]);
    // The `\n` after a `\r` is the same line end, not a second blank line.
    assert_eq!(reader.push(b"\ndata: 2\n").unwrap(), vec![]);
    assert_eq!(reader.push(b"\n").unwrap(), vec![event(None, Some("2"))]);
    assert_eq!(reader.finish().unwrap(), vec![]);
}

#[test]
fn s16_23_comments_other_fields_and_empty_blocks_are_not_events() {
    let events = read(&[
        b": hi\n\nid: 1\nretry: 2\nfoo: bar\n\n\n\n\nevent: only-name\n\ndata\n\ndata:\n\n",
    ]);
    assert_eq!(
        events,
        vec![event(Some("only-name"), None), event(None, Some(""))]
    );
}

#[test]
fn s16_23_a_last_block_without_its_blank_line_is_read_at_the_end() {
    let mut reader = SseReader::default();
    assert_eq!(
        reader.push(b"data: 1\n\nevent: e\ndata: 2").unwrap(),
        vec![event(None, Some("1"))]
    );
    assert_eq!(reader.finish().unwrap(), vec![event(Some("e"), Some("2"))]);
    assert_eq!(read(&[b"data: 3\n"]), vec![event(None, Some("3"))]);
    assert_eq!(read(&[b": only a comment"]), vec![]);
}

#[test]
fn s8_9_a_character_split_across_pieces_arrives_whole() {
    let text = "data: caf\u{e9} \u{1F600} \u{4E2D}\n\n";
    let bytes = text.as_bytes();
    for at in 0..bytes.len() {
        let (a, b) = bytes.split_at(at);
        assert_eq!(
            read(&[a, b]),
            vec![event(None, Some("caf\u{e9} \u{1F600} \u{4E2D}"))],
            "split at {at}"
        );
    }
    let pieces: Vec<&[u8]> = bytes.chunks(1).collect();
    assert_eq!(
        read(&pieces),
        vec![event(None, Some("caf\u{e9} \u{1F600} \u{4E2D}"))]
    );
}

#[test]
fn s8_9_bad_bytes_become_the_replacement_character() {
    // A byte invalid in itself, earlier in the piece, does not stop the
    // last bytes waiting for the rest of their character.
    let events = read(&[b"data: a\xFFb\xF0\x9F", b"\x98\x80\n\n"]);
    assert_eq!(events, vec![event(None, Some("a\u{FFFD}b\u{1F600}"))]);
    // A character that never ends: U+FFFD at the end of the stream.
    assert_eq!(
        read(&[b"data: x\xE2\x82"]),
        vec![event(None, Some("x\u{FFFD}"))]
    );
    // A character broken by a byte that cannot continue it.
    assert_eq!(
        read(&[b"data: \xE2\x82", b"z\n\n"]),
        vec![event(None, Some("\u{FFFD}z"))]
    );
}

#[test]
fn s16_23_events_and_the_end_marker_are_written_as_data_lines() {
    assert_eq!(
        written(&json!({"a": [1, "b"]})),
        "data: {\"a\":[1,\"b\"]}\n\n"
    );
    assert_eq!(DONE, "data: [DONE]\n\n");
}

#[test]
fn s16_23_an_empty_event_name_is_no_name() {
    assert_eq!(
        read(&[b"event:\ndata: 1\n\nevent:   \ndata: 2\n\nevent:\n\n"]),
        vec![event(None, Some("1")), event(None, Some("2"))]
    );
}

#[test]
fn sse_splitter_handles_cr_cr_mixed_blank_lines_and_mid_utf8_splits() {
    let raw = "data: caf\u{e9}\r\rdata: \u{1F600}\r\n\r\n: keep-alive\n\ndata: \u{4E2D}\r\r\ndata: last\n\n";
    let bytes = raw.as_bytes();
    let expected_data = [
        Some("caf\u{e9}".to_owned()),
        Some("\u{1F600}".to_owned()),
        None,
        Some("\u{4E2D}".to_owned()),
        Some("last".to_owned()),
    ];

    for at in 0..bytes.len() {
        let (a, b) = bytes.split_at(at);
        let mut splitter = SseSplitter::new();
        let mut frames = Vec::new();
        frames.extend(splitter.push(a).unwrap());
        frames.extend(splitter.push(b).unwrap());
        let tail = splitter.take();
        if !tail.is_empty() {
            frames.push(tail);
        }
        // Zero byte loss on every split point (including mid-CRLF `\r\n\r` | `\n`).
        assert_eq!(frames.concat(), bytes, "byte-preserving at split {at}");
        for frame in &frames {
            assert!(ends_event(frame), "frame at split {at}: {frame:?}");
        }
        let non_empty: Vec<_> = frames.iter().filter_map(|f| data(f)).collect();
        let wanted: Vec<_> = expected_data.iter().filter_map(Option::as_deref).collect();
        assert_eq!(non_empty, wanted, "split at {at}");
    }

    let mut byte_by_byte = SseSplitter::new();
    let mut frames = Vec::new();
    for chunk in bytes.chunks(1) {
        frames.extend(byte_by_byte.push(chunk).unwrap());
    }
    let tail = byte_by_byte.take();
    if !tail.is_empty() {
        frames.push(tail);
    }
    assert_eq!(frames.concat(), bytes);
    let extracted: Vec<_> = frames.iter().filter_map(|f| data(f)).collect();
    assert_eq!(extracted, ["caf\u{e9}", "\u{1F600}", "\u{4E2D}", "last"]);
}

#[test]
fn held_utf8_counts_after_the_completed_event_for_every_partition() {
    // Preload nine bytes so the next piece can both reach the ten-byte cap
    // and include the first bytes of the following event's character.
    let tail = "4\n\ndata:🦀".as_bytes();
    for cuts in 0..(1_usize << (tail.len() - 1)) {
        let mut reader = SseReader::new().with_max_event_bytes(10);
        assert!(reader.push(b"data: 123").unwrap().is_empty());
        let mut events = Vec::new();
        let mut start = 0;
        for end in 1..=tail.len() {
            if end == tail.len() || cuts & (1 << (end - 1)) != 0 {
                events.extend(reader.push(&tail[start..end]).unwrap());
                start = end;
            }
        }
        events.extend(reader.finish().unwrap());
        assert_eq!(
            events,
            [event(None, Some("1234")), event(None, Some("🦀"))],
            "{cuts:b}"
        );
    }

    let mut reader = SseReader::new().with_max_event_bytes(10);
    reader.push(b"data: 1234").unwrap();
    let error = reader.push(&[0xf0]).unwrap_err();
    assert_eq!(error.facts[&ErrorFact::Limit], 10);
    assert_eq!(
        reader.push(b"data: ok\n\n").unwrap(),
        [event(None, Some("ok"))]
    );
}

#[test]
fn sse_splitter_and_reader_enforce_max_event_bytes_cap() {
    let assert_too_large = |err: runvil_types::Error| {
        assert_eq!(err.code, ErrorCode::MalformedResponse);
        assert_eq!(
            err.facts.get(&ErrorFact::Limit),
            Some(&serde_json::json!(32))
        );
    };

    let mut splitter = SseSplitter::new().with_max_event_bytes(32);
    assert!(splitter.push(&[b'x'; 32]).unwrap().is_empty());
    assert_too_large(splitter.push(b"y").unwrap_err());
    assert!(splitter.is_empty());

    // Cap must also reject oversized events that contain a blank-line boundary
    // (both in one chunk and split across two chunks).
    let mut single_chunk = SseSplitter::new().with_max_event_bytes(32);
    let oversized = format!("data: {}\n\n", "z".repeat(40));
    assert_too_large(single_chunk.push(oversized.as_bytes()).unwrap_err());
    let mut two_chunks = SseSplitter::new().with_max_event_bytes(32);
    assert!(two_chunks.push(&[b'a'; 20]).unwrap().is_empty());
    assert_too_large(two_chunks.push(b"bbbbbbbbbbbbbbbbbbbb\n\n").unwrap_err());

    let mut reader = SseReader::new().with_max_event_bytes(32);
    assert!(
        reader
            .push(b"data: 01234567890123456789")
            .unwrap()
            .is_empty()
    );
    assert_too_large(reader.push(b"01234567890123456789").unwrap_err());
    let mut reader_with_nl = SseReader::new().with_max_event_bytes(32);
    assert_too_large(reader_with_nl.push(oversized.as_bytes()).unwrap_err());

    // Extra trailing line breaks on frames still satisfy `ends_event`.
    for ending in [
        &b"data: hi\n\n\n"[..],
        b"data: hi\n\n\r\n",
        b"data: hi\r\r\r\n",
        b"data: hi\n\r\r",
    ] {
        assert!(ends_event(ending), "{ending:?}");
    }
    assert!(!ends_event(b"data: hi\r\n"));
    assert!(!ends_event(b"\r\n"));
}
