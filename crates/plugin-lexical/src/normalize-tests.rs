//! Unit tests for normalization, Latin folding, and tokenization.

use super::{NormalizeOpts, STOPWORDS, TokenizeOpts, normalize, tokenize};

#[test]
fn stopwords_list_is_sorted_and_unique() {
    for pair in STOPWORDS.windows(2) {
        assert!(
            pair[0] < pair[1],
            "STOPWORDS out of order: {:?} >= {:?}",
            pair[0],
            pair[1]
        );
    }
}

#[test]
fn normalize_cleans_dashes_quotes_ellipsis_and_whitespace() {
    let raw =
        "  “The C++ Alliance”\u{2014}founded\u{00A0}2017\u{2013}2026\u{2026}\n\t‘ok’\u{200B}  ";
    let clean = normalize(raw, NormalizeOpts::default());
    assert_eq!(clean, "\"The C++ Alliance\" - founded 2017-2026... 'ok'");
}

#[test]
fn normalize_folds_latin_diacritics_and_combining_marks() {
    let opts = NormalizeOpts {
        ascii_fold: true,
        ..NormalizeOpts::default()
    };
    assert_eq!(
        normalize("René F. Rivera, Joaquín Muñoz, Búzios, e\u{0301}lite", opts),
        "Rene F. Rivera, Joaquin Munoz, Buzios, elite"
    );
}

#[test]
fn normalize_respects_all_toggles() {
    let opts = NormalizeOpts {
        ascii_punct: false,
        ascii_fold: false,
        collapse_ws: false,
        lowercase: true,
    };
    assert_eq!(normalize("  A\u{2014}B  ", opts), "  a\u{2014}b  ");
}

#[test]
fn tokenize_preserves_numbers_and_folds_accents() {
    let tokens = tokenize(
        "IRS Form 990-PF (EIN 82-2439331) for René in Búzios!",
        TokenizeOpts::for_tokenize(),
    );
    assert_eq!(
        tokens,
        vec![
            "irs", "form", "990", "pf", "ein", "82", "2439331", "for", "rene", "in", "buzios"
        ]
    );
}

#[test]
fn tokenize_filters_stopwords_min_len_and_stems() {
    let opts = TokenizeOpts {
        lowercase: true,
        ascii_fold: true,
        stopwords: true,
        min_len: 2,
        stem: true,
    };
    let tokens = tokenize("The organizations are funding a compiler in 2026.", opts);
    assert_eq!(tokens, vec!["organ", "fund", "compil", "2026"]);
}
