//! Unit tests for string similarity metrics and fuzzy candidate matching.

use super::{
    FuzzyMethod, FuzzyOpts, MAX_EDIT_CHARS, SimilarityMethod, SimilarityOpts, fuzzy_match,
    similarity,
};

#[test]
fn token_dice_and_jaccard_handle_overlap_and_empty_inputs() {
    let s = similarity(
        "The C++ Alliance, Inc.",
        "The C Plus Alliance Inc",
        SimilarityOpts::default(),
    )
    .expect("token_dice succeeds");
    assert!(
        s > 0.6 && s < 1.0,
        "expected moderate-high overlap, got {s}"
    );

    let j = similarity(
        "alpha beta gamma",
        "beta gamma delta",
        SimilarityOpts {
            method: SimilarityMethod::Jaccard,
            ..SimilarityOpts::default()
        },
    )
    .expect("jaccard succeeds");
    assert!((j - 0.5).abs() < 1e-9, "expected 2/4 = 0.5, got {j}");

    assert_eq!(
        similarity("", "", SimilarityOpts::default()).expect("empty token_dice"),
        0.0
    );
}

#[test]
fn jaro_winkler_and_levenshtein_handle_typos_and_empty_strings() {
    let jw_opts = SimilarityOpts {
        method: SimilarityMethod::JaroWinkler,
        ..SimilarityOpts::default()
    };
    assert_eq!(similarity("", "", jw_opts).expect("empty eq"), 1.0);
    assert_eq!(similarity("", "abc", jw_opts).expect("empty ne"), 0.0);
    let typo = similarity("Blomberg", "Bloomberg", jw_opts).expect("jw typo");
    assert!(typo > 0.9, "expected > 0.9, got {typo}");

    let lev_opts = SimilarityOpts {
        method: SimilarityMethod::Levenshtein,
        ..SimilarityOpts::default()
    };
    assert_eq!(similarity("", "", lev_opts).expect("empty eq"), 1.0);
    // Adjacent transposition counts as 1 edit under OSA Damerau-Levenshtein.
    let transp = similarity("ab", "ba", lev_opts).expect("transposition");
    assert!((transp - 0.5).abs() < 1e-9, "expected 0.5, got {transp}");
}

#[test]
fn char_dice_scores_similar_substrings() {
    let opts = SimilarityOpts {
        method: SimilarityMethod::CharDice,
        ..SimilarityOpts::default()
    };
    let s = similarity("Bloomberg L.P.", "Bloomberg LP", opts).expect("char_dice");
    assert!(s > 0.7, "expected > 0.7, got {s}");
    assert_eq!(similarity("", "abc", opts).expect("empty"), 0.0);
}

#[test]
fn similarity_limits_normalized_character_comparisons_by_unicode_scalars() {
    let fits = "界".repeat(4096);
    let over = format!("{fits}界");
    for method in [SimilarityMethod::JaroWinkler, SimilarityMethod::Levenshtein] {
        let opts = SimilarityOpts {
            method,
            ..SimilarityOpts::default()
        };
        similarity(&fits, "猫", opts).expect("4096 scalars fit");
        similarity(&format!("  {fits}  "), "猫", opts).expect("normalization precedes the limit");
        let error = similarity("猫", &over, opts).expect_err("4097 scalars exceed the limit");
        assert!(error.contains("4096"), "{error}");
    }
    for method in [
        SimilarityMethod::TokenDice,
        SimilarityMethod::Jaccard,
        SimilarityMethod::CharDice,
    ] {
        let opts = SimilarityOpts {
            method,
            ..SimilarityOpts::default()
        };
        similarity(&over, "猫", opts).expect("this method does not use edit distance");
    }
}

#[test]
fn fuzzy_limits_apply_to_each_comparison_component() {
    let fits = "界".repeat(4096);
    let over = format!("{fits}界");
    for method in [
        FuzzyMethod::JaroWinkler,
        FuzzyMethod::Levenshtein,
        FuzzyMethod::TokenSet,
        FuzzyMethod::Hybrid,
    ] {
        let opts = FuzzyOpts {
            method,
            ..FuzzyOpts::default()
        };
        fuzzy_match("猫", std::slice::from_ref(&fits), opts).expect("4096 scalars fit");
        let error = fuzzy_match("猫", std::slice::from_ref(&over), opts)
            .expect_err("4097 scalars exceed the limit");
        assert!(error.contains("4096"), "{error}");
    }
    let repeated = ["界 ".repeat(2050)];
    let token_set = FuzzyOpts {
        method: FuzzyMethod::TokenSet,
        ..FuzzyOpts::default()
    };
    fuzzy_match("猫", &repeated, token_set).expect("one distinct token fits");
    fuzzy_match("猫", &repeated, FuzzyOpts::default())
        .expect_err("hybrid also compares normalized text");
    let dice = FuzzyOpts {
        method: FuzzyMethod::TokenDice,
        ..FuzzyOpts::default()
    };
    fuzzy_match("猫", &[over], dice).expect("token Dice skips both limited comparisons");
}

#[test]
fn edit_distance_rejects_oversized_strings() {
    let big = "a".repeat(MAX_EDIT_CHARS + 1);
    let err = similarity(
        &big,
        "a",
        SimilarityOpts {
            method: SimilarityMethod::Levenshtein,
            ..SimilarityOpts::default()
        },
    )
    .expect_err("oversized string must fail");
    assert!(err.contains("4096"), "{err}");
}

#[test]
fn fuzzy_match_hybrid_catches_accents_typos_and_full_names() {
    let candidates = vec![
        "Harry Bott".to_owned(),
        "René Ferdinand Rivera Morell".to_owned(),
        "Jon Kalb".to_owned(),
        "Rene F. Rivera".to_owned(),
    ];
    let hits = fuzzy_match(
        "René F. Rivera",
        &candidates,
        FuzzyOpts {
            method: FuzzyMethod::Hybrid,
            threshold: 0.7,
            top_k: Some(2),
            ascii_fold: true,
        },
    )
    .expect("fuzzy_match succeeds");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].index, 4);
    assert!((hits[0].score - 1.0).abs() < 1e-9);
    assert_eq!(hits[1].index, 2);
    assert!(
        hits[1].score > 0.8,
        "full name variant should score > 0.8, got {}",
        hits[1].score
    );
}
