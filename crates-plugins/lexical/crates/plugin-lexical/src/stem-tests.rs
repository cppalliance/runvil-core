//! Unit tests for the pure-Rust Porter English stemmer.

use super::stem_word;

#[test]
fn stems_standard_porter_examples() {
    let cases = [
        ("caresses", "caress"),
        ("ponies", "poni"),
        ("caress", "caress"),
        ("cats", "cat"),
        ("agreed", "agre"),
        ("plastered", "plaster"),
        ("bled", "bled"),
        ("motoring", "motor"),
        ("sing", "sing"),
        ("conflated", "conflat"),
        ("troubled", "troubl"),
        ("sized", "size"),
        ("hopping", "hop"),
        ("falling", "fall"),
        ("happy", "happi"),
        ("sky", "sky"),
        ("relational", "relat"),
        ("conditional", "condit"),
        ("rational", "ration"),
        ("valenci", "valenc"),
        ("digitizer", "digit"),
        ("conformabli", "conform"),
        ("radicalli", "radic"),
        ("differentli", "differ"),
        ("vileli", "vile"),
        ("analogousli", "analog"),
        ("vietnamization", "vietnam"),
        ("predication", "predic"),
        ("operator", "oper"),
        ("feudalism", "feudal"),
        ("decisiveness", "decis"),
        ("hopefulness", "hope"),
        ("callousness", "callous"),
        ("formaliti", "formal"),
        ("sensitiviti", "sensit"),
        ("sensibiliti", "sensibl"),
        ("triplicate", "triplic"),
        ("formative", "form"),
        ("formalize", "formal"),
        ("electriciti", "electr"),
        ("electrical", "electr"),
        ("hopeful", "hope"),
        ("goodness", "good"),
        ("revival", "reviv"),
        ("allowance", "allow"),
        ("inference", "infer"),
        ("airliner", "airlin"),
        ("gyroscopic", "gyroscop"),
        ("adjustable", "adjust"),
        ("defensible", "defens"),
        ("irritant", "irrit"),
        ("replacement", "replac"),
        ("adjustment", "adjust"),
        ("dependent", "depend"),
        ("adoption", "adopt"),
        ("homologou", "homolog"),
        ("communism", "commun"),
        ("activate", "activ"),
        ("angulariti", "angular"),
        ("homologous", "homolog"),
        ("effective", "effect"),
        ("bowdlerize", "bowdler"),
        ("probate", "probat"),
        ("rate", "rate"),
        ("cease", "ceas"),
        ("controll", "control"),
        ("roll", "roll"),
    ];
    for (input, expected) in cases {
        assert_eq!(stem_word(input), expected, "stem_word({input:?})");
    }
}

#[test]
fn leaves_short_numeric_and_non_ascii_words_unchanged() {
    assert_eq!(stem_word(""), "");
    assert_eq!(stem_word("a"), "a");
    assert_eq!(stem_word("is"), "is");
    assert_eq!(stem_word("990"), "990");
    assert_eq!(stem_word("2026"), "2026");
    assert_eq!(stem_word("café"), "café");
}

#[test]
fn unifies_common_research_inflections() {
    assert_eq!(stem_word("funding"), stem_word("funded"));
    assert_eq!(stem_word("organizations"), stem_word("organization"));
    assert_eq!(stem_word("compilers"), stem_word("compiler"));
}

#[test]
fn iterative_is_consonant_matches_recursive_definition_on_y_runs() {
    fn recursive_is_consonant(bytes: &[u8], i: usize) -> bool {
        match bytes.get(i).copied() {
            Some(b'a' | b'e' | b'i' | b'o' | b'u') => false,
            Some(b'y') => i == 0 || !recursive_is_consonant(bytes, i - 1),
            _ => true,
        }
    }

    let words = [
        "", "y", "yy", "yyy", "yyyy", "ay", "ayy", "ayyy", "by", "byy", "byyy", "syzygy", "rhythm",
        "happy", "sky", "toy", "try", "flying", "crybaby",
    ];
    for word in words {
        let bytes = word.as_bytes();
        for i in 0..=bytes.len() {
            assert_eq!(
                super::is_consonant(bytes, i),
                recursive_is_consonant(bytes, i),
                "is_consonant({word:?}, {i})"
            );
        }
    }
}

#[test]
fn stems_long_run_of_y_without_stack_overflow() {
    let long_y = "y".repeat(100_000);
    let stemmed = stem_word(&long_y);
    assert_eq!(stemmed.len(), 100_000);
    assert!(stemmed.ends_with('i'));

    let long_y_ness = format!("{long_y}ness");
    assert_eq!(stem_word(&long_y_ness), long_y);

    let long_y_ed = format!("{long_y}ed");
    assert_eq!(stem_word(&long_y_ed), stemmed);
}
