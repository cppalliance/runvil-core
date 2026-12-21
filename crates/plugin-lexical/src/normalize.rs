//! Unicode text normalization, Latin diacritic folding, English stopword
//! filtering, and Unicode word tokenization.

use crate::stem::stem_word;

/// Options for [`normalize`].
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the four independent boolean option keys of lexical.normalize"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NormalizeOpts {
    /// Convert Unicode dashes, curly quotes, ellipsis, NBSP, and zero-width
    /// characters into plain ASCII equivalents.
    pub(crate) ascii_punct: bool,
    /// Fold Latin accented characters to ASCII base letters and strip
    /// combining diacritical marks.
    pub(crate) ascii_fold: bool,
    /// Collapse runs of whitespace into a single ASCII space and trim outer
    /// whitespace.
    pub(crate) collapse_ws: bool,
    /// Lowercase the resulting text using Unicode case folding.
    pub(crate) lowercase: bool,
}

impl Default for NormalizeOpts {
    fn default() -> Self {
        Self {
            ascii_punct: true,
            ascii_fold: false,
            collapse_ws: true,
            lowercase: false,
        }
    }
}

/// Options for [`tokenize`].
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the independent boolean option keys of lexical.tokenize"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TokenizeOpts {
    /// Lowercase tokens (default `true`).
    pub(crate) lowercase: bool,
    /// Fold Latin diacritics to ASCII base letters (default `true`).
    pub(crate) ascii_fold: bool,
    /// Filter common English stopwords (default `false` in `lexical.tokenize`,
    /// `true` in IR functions).
    pub(crate) stopwords: bool,
    /// Minimum token length in Unicode scalar values (default `1` in
    /// `lexical.tokenize`, `2` in IR functions).
    pub(crate) min_len: usize,
    /// Apply Porter English stemming after lowercasing and stopword removal
    /// (default `false`).
    pub(crate) stem: bool,
}

impl TokenizeOpts {
    /// Defaults for `lexical.tokenize`.
    pub(crate) const fn for_tokenize() -> Self {
        Self {
            lowercase: true,
            ascii_fold: true,
            stopwords: false,
            min_len: 1,
            stem: false,
        }
    }

    /// Defaults for corpus IR functions (`bm25`, `similar_pairs`, `cluster`,
    /// `dedup`, `keywords`, `excerpt`).
    pub(crate) const fn for_ir() -> Self {
        Self {
            lowercase: true,
            ascii_fold: true,
            stopwords: true,
            min_len: 2,
            stem: false,
        }
    }

    /// Defaults for `lexical.similarity`.
    pub(crate) const fn for_similarity() -> Self {
        Self {
            lowercase: true,
            ascii_fold: true,
            stopwords: false,
            min_len: 1,
            stem: false,
        }
    }
}

/// Sorted ASCII English stopword list searched with binary search.
const STOPWORDS: [&str; 124] = [
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "all",
    "also",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "could",
    "did",
    "do",
    "does",
    "doing",
    "down",
    "during",
    "each",
    "few",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "me",
    "more",
    "most",
    "my",
    "myself",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "on",
    "once",
    "only",
    "or",
    "other",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "per",
    "same",
    "she",
    "should",
    "so",
    "some",
    "such",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "too",
    "under",
    "until",
    "up",
    "very",
    "via",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "why",
    "will",
    "with",
    "you",
];

/// Returns `true` when `token` (compared ASCII-lowercased) is an English stopword.
pub(crate) fn is_stopword(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    STOPWORDS.binary_search(&lower.as_str()).is_ok()
}

/// Normalizes `input` according to `opts`.
pub(crate) fn normalize(input: &str, opts: NormalizeOpts) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if opts.ascii_punct {
            match ch {
                '\u{2014}' => {
                    out.push_str(" - ");
                    continue;
                }
                '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2015}' | '\u{2212}' => {
                    out.push('-');
                    continue;
                }
                '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => {
                    out.push('\'');
                    continue;
                }
                '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => {
                    out.push('"');
                    continue;
                }
                '\u{2026}' => {
                    out.push_str("...");
                    continue;
                }
                '\u{00A0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200A}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}' => {
                    out.push(' ');
                    continue;
                }
                '\u{00AD}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}' => {
                    continue;
                }
                _ => {}
            }
        }
        if opts.ascii_fold {
            if is_combining_mark(ch) {
                continue;
            }
            if let Some(folded) = fold_latin(ch) {
                out.push_str(folded);
                continue;
            }
        }
        out.push(ch);
    }

    let cased = if opts.lowercase {
        out.to_lowercase()
    } else {
        out
    };

    if opts.collapse_ws {
        collapse_whitespace(&cased)
    } else {
        cased
    }
}

/// Tokenizes `input` into Unicode alphanumeric words according to `opts`.
pub(crate) fn tokenize(input: &str, opts: TokenizeOpts) -> Vec<String> {
    let mut folded = String::with_capacity(input.len());
    for ch in input.chars() {
        if opts.ascii_fold {
            if is_combining_mark(ch) {
                continue;
            }
            if let Some(rep) = fold_latin(ch) {
                folded.push_str(rep);
                continue;
            }
        }
        folded.push(ch);
    }

    let text = if opts.lowercase {
        folded.to_lowercase()
    } else {
        folded
    };

    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            push_token(&text[s..idx], opts, &mut tokens);
        }
    }
    if let Some(s) = start {
        push_token(&text[s..], opts, &mut tokens);
    }
    tokens
}

fn push_token(raw: &str, opts: TokenizeOpts, out: &mut Vec<String>) {
    if raw.chars().count() < opts.min_len {
        return;
    }
    if opts.stopwords && is_stopword(raw) {
        return;
    }
    let token = if opts.stem {
        let lowered = if opts.lowercase {
            raw.to_owned()
        } else {
            raw.to_lowercase()
        };
        stem_word(&lowered)
    } else {
        raw.to_owned()
    };
    if token.chars().count() >= opts.min_len {
        out.push(token);
    }
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Whether `ch` is a Unicode combining diacritical mark.
pub(crate) const fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

/// Maps common Latin-1 Supplement and Latin Extended-A/B accented letters to
/// their ASCII base letters, preserving uppercase vs lowercase.
pub(crate) const fn fold_latin(ch: char) -> Option<&'static str> {
    match ch {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' | 'Ă' | 'Ą' => Some("A"),
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => Some("a"),
        'Æ' => Some("AE"),
        'æ' => Some("ae"),
        'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => Some("C"),
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => Some("c"),
        'Ð' | 'Ď' | 'Đ' => Some("D"),
        'ð' | 'ď' | 'đ' => Some("d"),
        'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => Some("E"),
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => Some("e"),
        'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' => Some("G"),
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => Some("g"),
        'Ĥ' | 'Ħ' => Some("H"),
        'ĥ' | 'ħ' => Some("h"),
        'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ' | 'Ī' | 'Ĭ' | 'Į' | 'İ' => Some("I"),
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => Some("i"),
        'Ĵ' => Some("J"),
        'ĵ' => Some("j"),
        'Ķ' => Some("K"),
        'ķ' => Some("k"),
        'Ĺ' | 'Ļ' | 'Ľ' | 'Ŀ' | 'Ł' => Some("L"),
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => Some("l"),
        'Ñ' | 'Ń' | 'Ņ' | 'Ň' => Some("N"),
        'ñ' | 'ń' | 'ņ' | 'ň' => Some("n"),
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Ō' | 'Ŏ' | 'Ő' => Some("O"),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => Some("o"),
        'Œ' => Some("OE"),
        'œ' => Some("oe"),
        'Ŕ' | 'Ŗ' | 'Ř' => Some("R"),
        'ŕ' | 'ŗ' | 'ř' => Some("r"),
        'Ś' | 'Ŝ' | 'Ş' | 'Š' | 'Ș' => Some("S"),
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => Some("s"),
        'ß' => Some("ss"),
        'ẞ' => Some("SS"),
        'Ţ' | 'Ť' | 'Ŧ' | 'Ț' => Some("T"),
        'ţ' | 'ť' | 'ŧ' | 'ț' => Some("t"),
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => Some("U"),
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => Some("u"),
        'Ŵ' => Some("W"),
        'ŵ' => Some("w"),
        'Ý' | 'Ŷ' | 'Ÿ' => Some("Y"),
        'ý' | 'ÿ' | 'ŷ' => Some("y"),
        'Ź' | 'Ż' | 'Ž' => Some("Z"),
        'ź' | 'ż' | 'ž' => Some("z"),
        _ => None,
    }
}

#[cfg(test)]
#[path = "normalize-tests.rs"]
mod tests;
