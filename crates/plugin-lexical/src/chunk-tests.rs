//! Unit tests for paragraph/sentence/word chunking and word-boundary truncation.

use super::{ChunkOpts, ChunkUnit, chunk_text, truncate_word_boundary};

#[test]
fn empty_and_blank_text_return_no_chunks() {
    assert!(chunk_text("", ChunkOpts::default()).is_empty());
    assert!(chunk_text("   \n\n\t  ", ChunkOpts::default()).is_empty());
}

#[test]
fn splits_on_paragraphs_and_sentences_within_max_chars() {
    let text = "First sentence here. Second sentence here.\n\nThird paragraph starts now. Fourth sentence closes it.";
    let chunks = chunk_text(
        text,
        ChunkOpts {
            unit: ChunkUnit::Chars(55),
            overlap: 0,
        },
    );
    assert_eq!(
        chunks,
        vec![
            "First sentence here. Second sentence here.",
            "Third paragraph starts now. Fourth sentence closes it.",
        ]
    );
}

#[test]
fn supports_word_cap_and_word_overlap() {
    let text = "one two three four five six seven eight";
    let chunks = chunk_text(
        text,
        ChunkOpts {
            unit: ChunkUnit::Words(4),
            overlap: 2,
        },
    );
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0], "one two three four");
    assert_eq!(chunks[1], "five six seven eight");

    let sentences = "One two. Three four. Five six.";
    let overlapped = chunk_text(
        sentences,
        ChunkOpts {
            unit: ChunkUnit::Words(4),
            overlap: 2,
        },
    );
    assert_eq!(overlapped[0], "One two. Three four.");
    assert_eq!(overlapped[1], "Three four. Five six.");
}

#[test]
fn splits_unbroken_multibyte_token_safely() {
    let text = "é".repeat(10);
    let chunks = chunk_text(
        &text,
        ChunkOpts {
            unit: ChunkUnit::Chars(4),
            overlap: 0,
        },
    );
    assert_eq!(chunks, vec!["éééé", "éééé", "éé"]);
}

#[test]
fn truncate_word_boundary_prefers_clean_cut() {
    assert_eq!(
        truncate_word_boundary("alpha beta gamma delta", 15),
        "alpha beta"
    );
    assert_eq!(truncate_word_boundary("short", 20), "short");
    assert_eq!(truncate_word_boundary("éééééé", 3), "ééé");
}
