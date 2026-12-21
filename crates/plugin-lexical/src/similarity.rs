//! String similarity metrics and fuzzy candidate matching.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::normalize::{NormalizeOpts, TokenizeOpts, normalize, tokenize};

/// Maximum Unicode scalar count permitted for quadratic edit-distance metrics.
pub(crate) const MAX_EDIT_CHARS: usize = 4_096;

/// Algorithm for [`similarity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SimilarityMethod {
    /// Sorensen-Dice coefficient over token sets.
    TokenDice,
    /// Jaccard index over token sets.
    Jaccard,
    /// Jaro-Winkler similarity over normalized strings.
    JaroWinkler,
    /// Normalized Optimal String Alignment (Damerau-Levenshtein) similarity.
    Levenshtein,
    /// Sorensen-Dice coefficient over character trigrams.
    CharDice,
}

/// Algorithm for [`fuzzy_match`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FuzzyMethod {
    /// Maximum of Jaro-Winkler and token-set ratio.
    Hybrid,
    /// Jaro-Winkler similarity.
    JaroWinkler,
    /// Normalized Damerau-Levenshtein similarity.
    Levenshtein,
    /// Token-set Sorensen-Dice similarity.
    TokenDice,
    /// RapidFuzz-style token-set ratio.
    TokenSet,
}

/// Options for [`similarity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SimilarityOpts {
    pub(crate) method: SimilarityMethod,
    pub(crate) tok: TokenizeOpts,
}

impl Default for SimilarityOpts {
    fn default() -> Self {
        Self {
            method: SimilarityMethod::TokenDice,
            tok: TokenizeOpts::for_similarity(),
        }
    }
}

/// Options for [`fuzzy_match`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FuzzyOpts {
    pub(crate) method: FuzzyMethod,
    pub(crate) threshold: f64,
    pub(crate) top_k: Option<usize>,
    pub(crate) ascii_fold: bool,
}

impl Default for FuzzyOpts {
    fn default() -> Self {
        Self {
            method: FuzzyMethod::Hybrid,
            threshold: 0.0,
            top_k: None,
            ascii_fold: true,
        }
    }
}

/// One ranked match from [`fuzzy_match`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FuzzyHit {
    /// 1-based index into the input candidates slice.
    pub(crate) index: usize,
    /// Similarity score in `[0.0, 1.0]`.
    pub(crate) score: f64,
}

/// Computes symmetric similarity in `[0.0, 1.0]` between `a` and `b`.
pub(crate) fn similarity(a: &str, b: &str, opts: SimilarityOpts) -> Result<f64, String> {
    match opts.method {
        SimilarityMethod::TokenDice => Ok(token_dice(a, b, opts.tok)),
        SimilarityMethod::Jaccard => Ok(token_jaccard(a, b, opts.tok)),
        SimilarityMethod::JaroWinkler => {
            let na = norm_for_chars(a, opts.tok.ascii_fold);
            let nb = norm_for_chars(b, opts.tok.ascii_fold);
            jaro_winkler(&na, &nb)
        }
        SimilarityMethod::Levenshtein => {
            let na = norm_for_chars(a, opts.tok.ascii_fold);
            let nb = norm_for_chars(b, opts.tok.ascii_fold);
            levenshtein_sim(&na, &nb)
        }
        SimilarityMethod::CharDice => {
            let na = norm_for_chars(a, opts.tok.ascii_fold);
            let nb = norm_for_chars(b, opts.tok.ascii_fold);
            Ok(char_trigram_dice(&na, &nb))
        }
    }
}

/// Ranks `candidates` against `query`, returning hits with `score >= threshold`
/// sorted deterministically by `(score desc, index asc)`.
pub(crate) fn fuzzy_match(
    query: &str,
    candidates: &[String],
    opts: FuzzyOpts,
) -> Result<Vec<FuzzyHit>, String> {
    let tok = TokenizeOpts {
        ascii_fold: opts.ascii_fold,
        ..TokenizeOpts::for_similarity()
    };
    let nq = norm_for_chars(query, opts.ascii_fold);

    let mut hits = Vec::new();
    for (idx, cand) in candidates.iter().enumerate() {
        let score = match opts.method {
            FuzzyMethod::Hybrid => {
                let nc = norm_for_chars(cand, opts.ascii_fold);
                let jw = jaro_winkler(&nq, &nc)?;
                let ts = token_set_ratio(query, cand, tok)?;
                jw.max(ts)
            }
            FuzzyMethod::JaroWinkler => {
                let nc = norm_for_chars(cand, opts.ascii_fold);
                jaro_winkler(&nq, &nc)?
            }
            FuzzyMethod::Levenshtein => {
                let nc = norm_for_chars(cand, opts.ascii_fold);
                levenshtein_sim(&nq, &nc)?
            }
            FuzzyMethod::TokenDice => token_dice(query, cand, tok),
            FuzzyMethod::TokenSet => token_set_ratio(query, cand, tok)?,
        };
        if score >= opts.threshold {
            hits.push(FuzzyHit {
                index: idx + 1,
                score,
            });
        }
    }

    hits.sort_by(|x, y| {
        y.score
            .total_cmp(&x.score)
            .then_with(|| x.index.cmp(&y.index))
    });
    if let Some(k) = opts.top_k {
        hits.truncate(k);
    }
    Ok(hits)
}

fn norm_for_chars(s: &str, ascii_fold: bool) -> String {
    normalize(
        s,
        NormalizeOpts {
            ascii_punct: true,
            ascii_fold,
            collapse_ws: true,
            lowercase: true,
        },
    )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "token and character counts in text similarity fit cleanly in f64 precision"
)]
fn usize_to_f64(n: usize) -> f64 {
    n as f64
}

fn token_sets(a: &str, b: &str, tok: TokenizeOpts) -> (BTreeSet<String>, BTreeSet<String>) {
    let sa: BTreeSet<String> = tokenize(a, tok).into_iter().collect();
    let sb: BTreeSet<String> = tokenize(b, tok).into_iter().collect();
    (sa, sb)
}

fn token_dice(a: &str, b: &str, tok: TokenizeOpts) -> f64 {
    let (sa, sb) = token_sets(a, b, tok);
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count();
    (2.0 * usize_to_f64(inter)) / usize_to_f64(sa.len() + sb.len())
}

fn token_jaccard(a: &str, b: &str, tok: TokenizeOpts) -> f64 {
    let (sa, sb) = token_sets(a, b, tok);
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count();
    let union = sa.len() + sb.len() - inter;
    usize_to_f64(inter) / usize_to_f64(union)
}

fn token_set_ratio(a: &str, b: &str, tok: TokenizeOpts) -> Result<f64, String> {
    let (sa, sb) = token_sets(a, b, tok);
    if sa.is_empty() || sb.is_empty() {
        return Ok(0.0);
    }
    let inter: Vec<&str> = sa.intersection(&sb).map(String::as_str).collect();
    let diff_a: Vec<&str> = sa.difference(&sb).map(String::as_str).collect();
    let diff_b: Vec<&str> = sb.difference(&sa).map(String::as_str).collect();

    let t0 = inter.join(" ");
    let t1 = join_parts(&inter, &diff_a);
    let t2 = join_parts(&inter, &diff_b);

    let s12 = levenshtein_sim(&t1, &t2)?;
    if t0.is_empty() {
        return Ok(s12);
    }
    let s01 = levenshtein_sim(&t0, &t1)?;
    let s02 = levenshtein_sim(&t0, &t2)?;
    Ok(s01.max(s02).max(s12))
}

fn join_parts(prefix: &[&str], rest: &[&str]) -> String {
    let mut out = String::new();
    for &part in prefix.iter().chain(rest.iter()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

fn char_trigram_dice(a: &str, b: &str) -> f64 {
    let ca: Vec<char> = a.chars().collect();
    let cb: Vec<char> = b.chars().collect();
    if ca.is_empty() || cb.is_empty() {
        return 0.0;
    }
    let ga = trigrams(&ca);
    let gb = trigrams(&cb);
    let total_a: usize = ga.values().sum();
    let total_b: usize = gb.values().sum();
    if total_a == 0 || total_b == 0 {
        return 0.0;
    }
    let mut inter = 0_usize;
    for (gram, &cnt_a) in &ga {
        if let Some(&cnt_b) = gb.get(gram) {
            inter += cnt_a.min(cnt_b);
        }
    }
    (2.0 * usize_to_f64(inter)) / usize_to_f64(total_a + total_b)
}

fn trigrams(chars: &[char]) -> BTreeMap<String, usize> {
    let mut map = BTreeMap::new();
    if chars.len() < 3 {
        let s: String = chars.iter().collect();
        *map.entry(s).or_insert(0) += 1;
        return map;
    }
    for win in chars.windows(3) {
        let gram: String = win.iter().collect();
        *map.entry(gram).or_insert(0) += 1;
    }
    map
}

fn jaro_winkler(left: &str, right: &str) -> Result<f64, String> {
    let ca: Vec<char> = left.chars().collect();
    let cb: Vec<char> = right.chars().collect();
    if ca.len() > MAX_EDIT_CHARS || cb.len() > MAX_EDIT_CHARS {
        return Err(format!(
            "string length exceeds maximum {MAX_EDIT_CHARS} characters for edit-distance similarity"
        ));
    }
    if ca.is_empty() && cb.is_empty() {
        return Ok(1.0);
    }
    if ca.is_empty() || cb.is_empty() {
        return Ok(0.0);
    }
    if ca == cb {
        return Ok(1.0);
    }

    let match_dist = (ca.len().max(cb.len()) / 2).saturating_sub(1);
    let mut a_matched = vec![false; ca.len()];
    let mut b_matched = vec![false; cb.len()];
    let mut matches = 0_usize;

    for (i, &ch_a) in ca.iter().enumerate() {
        let lo = i.saturating_sub(match_dist);
        let hi = (i + match_dist + 1).min(cb.len());
        for j in lo..hi {
            if !b_matched[j] && cb[j] == ch_a {
                a_matched[i] = true;
                b_matched[j] = true;
                matches += 1;
                break;
            }
        }
    }

    if matches == 0 {
        return Ok(0.0);
    }

    let mut other_pos = 0_usize;
    let mut transpositions = 0_usize;
    for (i, &matched) in a_matched.iter().enumerate() {
        if !matched {
            continue;
        }
        while other_pos < cb.len() && !b_matched[other_pos] {
            other_pos += 1;
        }
        if other_pos < cb.len() {
            if ca[i] != cb[other_pos] {
                transpositions += 1;
            }
            other_pos += 1;
        }
    }

    let matched_f = usize_to_f64(matches);
    let half_transp = usize_to_f64(transpositions) / 2.0;
    let jaro = (matched_f / usize_to_f64(ca.len())
        + matched_f / usize_to_f64(cb.len())
        + (matched_f - half_transp) / matched_f)
        / 3.0;

    let prefix = ca
        .iter()
        .zip(cb.iter())
        .take(4)
        .take_while(|(x, y)| x == y)
        .count();
    let winkler = jaro + (usize_to_f64(prefix) * 0.1 * (1.0 - jaro));
    Ok(winkler.clamp(0.0, 1.0))
}

fn levenshtein_sim(a: &str, b: &str) -> Result<f64, String> {
    let ca: Vec<char> = a.chars().collect();
    let cb: Vec<char> = b.chars().collect();
    if ca.len() > MAX_EDIT_CHARS || cb.len() > MAX_EDIT_CHARS {
        return Err(format!(
            "string length exceeds maximum {MAX_EDIT_CHARS} characters for edit-distance similarity"
        ));
    }
    if ca.is_empty() && cb.is_empty() {
        return Ok(1.0);
    }
    if ca.is_empty() || cb.is_empty() {
        return Ok(0.0);
    }
    let dist = osa_distance(&ca, &cb);
    let max_len = ca.len().max(cb.len());
    Ok((1.0 - usize_to_f64(dist) / usize_to_f64(max_len)).clamp(0.0, 1.0))
}

/// Optimal String Alignment (restricted Damerau-Levenshtein) distance using
/// `O(min(|a|, |b|))` memory across three DP rows.
fn osa_distance(a: &[char], b: &[char]) -> usize {
    let (s, t) = if a.len() < b.len() { (b, a) } else { (a, b) };
    let cols = t.len() + 1;
    let mut prev2 = vec![0_usize; cols];
    let mut prev1: Vec<usize> = (0..cols).collect();
    let mut curr = vec![0_usize; cols];

    for i in 1..=s.len() {
        curr[0] = i;
        for j in 1..=t.len() {
            let cost = usize::from(s[i - 1] != t[j - 1]);
            let mut best = (prev1[j] + 1).min(curr[j - 1] + 1).min(prev1[j - 1] + cost);
            if i > 1 && j > 1 && s[i - 1] == t[j - 2] && s[i - 2] == t[j - 1] {
                best = best.min(prev2[j - 2] + 1);
            }
            curr[j] = best;
        }
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }
    prev1[t.len()]
}

/// Helper used by callers that sort `f64` scores descending cleanly.
pub(crate) fn cmp_score_desc(a: f64, b: f64) -> Ordering {
    b.total_cmp(&a)
}

#[cfg(test)]
#[path = "similarity-tests.rs"]
mod tests;
