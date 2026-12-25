//! Multi-document information retrieval and deduplication: Okapi BM25,
//! query-focused excerpts, TF-IDF cosine pairwise similarity, agglomerative
//! clustering, greedy near-duplicate filtering, and keyword extraction.

use std::collections::{BTreeMap, BTreeSet};

use crate::chunk::{ChunkOpts, ChunkUnit, chunk_text, truncate_word_boundary};
use crate::normalize::{TokenizeOpts, tokenize};
use crate::similarity::cmp_score_desc;

/// Options for [`bm25`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Bm25Opts {
    pub(crate) k1: f64,
    pub(crate) b: f64,
    pub(crate) top_k: Option<usize>,
    pub(crate) min_score: f64,
    pub(crate) tok: TokenizeOpts,
}

impl Default for Bm25Opts {
    fn default() -> Self {
        Self {
            k1: 1.5,
            b: 0.75,
            top_k: None,
            min_score: 0.0,
            tok: TokenizeOpts::for_ir(),
        }
    }
}

/// One ranked document from [`bm25`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Bm25Hit {
    /// 1-based index into `docs`.
    pub(crate) index: usize,
    /// Non-negative Okapi BM25 score.
    pub(crate) score: f64,
}

/// Input accepted by [`excerpt`].
#[derive(Clone, Copy)]
pub(crate) enum ExcerptInput<'a> {
    Text(&'a str),
    Docs(&'a [String]),
}

/// Options for [`excerpt`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExcerptOpts {
    pub(crate) max_chars: usize,
    pub(crate) chunk_chars: usize,
    pub(crate) overlap: usize,
    pub(crate) separator: String,
    pub(crate) bm25: Bm25Opts,
}

impl Default for ExcerptOpts {
    fn default() -> Self {
        Self {
            max_chars: 4_000,
            chunk_chars: 600,
            overlap: 0,
            separator: "\n\n...\n\n".to_owned(),
            bm25: Bm25Opts::default(),
        }
    }
}

/// Options for [`similar_pairs`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SimilarPairsOpts {
    pub(crate) threshold: f64,
    pub(crate) top_k: Option<usize>,
    pub(crate) tok: TokenizeOpts,
}

impl Default for SimilarPairsOpts {
    fn default() -> Self {
        Self {
            threshold: 0.25,
            top_k: None,
            tok: TokenizeOpts::for_ir(),
        }
    }
}

/// One similar document pair from [`similar_pairs`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SimilarPair {
    /// First 1-based document index (`i < j`).
    pub(crate) i: usize,
    /// Second 1-based document index (`i < j`).
    pub(crate) j: usize,
    /// Unit-normalized TF-IDF cosine similarity in `[0.0, 1.0]`.
    pub(crate) score: f64,
}

/// Linkage rule for [`cluster`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Linkage {
    Complete,
    Average,
    Single,
}

/// Options for [`cluster`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ClusterOpts {
    pub(crate) threshold: f64,
    pub(crate) linkage: Linkage,
    pub(crate) include_singletons: bool,
    pub(crate) tok: TokenizeOpts,
}

impl Default for ClusterOpts {
    fn default() -> Self {
        Self {
            threshold: 0.28,
            linkage: Linkage::Complete,
            include_singletons: false,
            tok: TokenizeOpts::for_ir(),
        }
    }
}

/// Options for [`dedup`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DedupOpts {
    pub(crate) threshold: f64,
    pub(crate) return_indices: bool,
    pub(crate) tok: TokenizeOpts,
}

impl Default for DedupOpts {
    fn default() -> Self {
        Self {
            threshold: 0.85,
            return_indices: false,
            tok: TokenizeOpts::for_ir(),
        }
    }
}

/// Input accepted by [`keywords`].
#[derive(Clone, Copy)]
pub(crate) enum KeywordsInput<'a> {
    Text(&'a str),
    Docs(&'a [String]),
}

/// Options for [`keywords`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeywordsOpts {
    pub(crate) top_k: usize,
    pub(crate) bigrams: bool,
    pub(crate) tok: TokenizeOpts,
}

impl Default for KeywordsOpts {
    fn default() -> Self {
        Self {
            top_k: 10,
            bigrams: false,
            tok: TokenizeOpts::for_ir(),
        }
    }
}

/// One extracted keyword from [`keywords`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct KeywordHit {
    pub(crate) term: String,
    pub(crate) score: f64,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "document and token counts in lexical scoring fit cleanly in f64 precision"
)]
fn usize_to_f64(n: usize) -> f64 {
    n as f64
}

/// Ranks `docs` against `query` using Okapi BM25 with Lucene-style non-negative
/// IDF (`ln(1 + (N - df + 0.5) / (df + 0.5))`).
pub(crate) fn bm25(query: &str, docs: &[String], opts: Bm25Opts) -> Vec<Bm25Hit> {
    let n = docs.len();
    if n == 0 {
        return Vec::new();
    }
    let query_terms: BTreeSet<String> = tokenize(query, opts.tok).into_iter().collect();
    if query_terms.is_empty() {
        return Vec::new();
    }

    let mut doc_tfs: Vec<BTreeMap<String, usize>> = Vec::with_capacity(n);
    let mut doc_lens: Vec<usize> = Vec::with_capacity(n);
    let mut df: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_len = 0_usize;

    for doc in docs {
        let tokens = tokenize(doc, opts.tok);
        let dl = tokens.len();
        total_len += dl;
        let mut tf: BTreeMap<String, usize> = BTreeMap::new();
        for tok in tokens {
            *tf.entry(tok).or_insert(0) += 1;
        }
        for term in tf.keys() {
            if query_terms.contains(term) {
                *df.entry(term.clone()).or_insert(0) += 1;
            }
        }
        doc_tfs.push(tf);
        doc_lens.push(dl);
    }

    if total_len == 0 {
        return Vec::new();
    }

    let n_f = usize_to_f64(n);
    let avgdl = usize_to_f64(total_len) / n_f;
    let idfs: BTreeMap<&str, f64> = query_terms
        .iter()
        .map(|term| {
            let doc_freq = usize_to_f64(df.get(term).copied().unwrap_or(0));
            let idf = (((n_f - doc_freq + 0.5) / (doc_freq + 0.5)) + 1.0).ln();
            (term.as_str(), idf)
        })
        .collect();

    let mut hits = Vec::new();
    for (idx, (tf, &dl)) in doc_tfs.iter().zip(doc_lens.iter()).enumerate() {
        if dl == 0 {
            continue;
        }
        let dl_f = usize_to_f64(dl);
        let norm = 1.0 - opts.b + opts.b * (dl_f / avgdl);
        let mut score = 0.0_f64;
        for (term, &idf) in &idfs {
            if let Some(&freq) = tf.get(*term) {
                let f = usize_to_f64(freq);
                let num = f * (opts.k1 + 1.0);
                let den = f + opts.k1 * norm;
                let weight = if num.is_finite() && den.is_finite() {
                    num / den
                } else {
                    // Only a large positive k1 can overflow either product.
                    // Divide both sides by k1 before multiplying.
                    f * (1.0 + 1.0 / opts.k1) / (f / opts.k1 + norm)
                };
                score += idf * weight;
            }
        }
        if score > opts.min_score {
            hits.push(Bm25Hit {
                index: idx + 1,
                score,
            });
        }
    }

    hits.sort_by(|a, b| cmp_score_desc(a.score, b.score).then_with(|| a.index.cmp(&b.index)));
    if let Some(k) = opts.top_k {
        hits.truncate(k);
    }
    hits
}

/// Extracts top BM25-ranked passages fitting within `opts.max_chars`, joined in
/// original document order.
pub(crate) fn excerpt(query: &str, input: ExcerptInput<'_>, opts: &ExcerptOpts) -> String {
    let owned_chunks: Vec<String>;
    let chunks: &[String] = match input {
        ExcerptInput::Text(text) => {
            owned_chunks = chunk_text(
                text,
                ChunkOpts {
                    unit: ChunkUnit::Chars(opts.chunk_chars),
                    overlap: opts.overlap,
                },
            );
            &owned_chunks
        }
        ExcerptInput::Docs(docs) => docs,
    };

    if chunks.is_empty() {
        return String::new();
    }

    let mut rank_opts = opts.bm25;
    rank_opts.top_k = None;
    let hits = bm25(query, chunks, rank_opts);
    if hits.is_empty() {
        return String::new();
    }

    let mut selected: BTreeSet<usize> = BTreeSet::new();
    for hit in hits {
        let idx = hit.index - 1;
        selected.insert(idx);
        let len = joined_excerpt_len(chunks, &selected, &opts.separator);
        if len > opts.max_chars {
            selected.remove(&idx);
            if selected.is_empty() {
                return truncate_word_boundary(&chunks[idx], opts.max_chars);
            }
        }
    }

    join_excerpt(chunks, &selected, &opts.separator)
}

const ADJACENT: &str = "\n\n";

fn excerpt_separator<T>(prev: usize, next: usize, adjacent: T, gap: T) -> T {
    if next == prev + 1 { adjacent } else { gap }
}

fn joined_excerpt_len(chunks: &[String], selected: &BTreeSet<usize>, sep: &str) -> usize {
    let adjacent_len = ADJACENT.chars().count();
    let sep_len = sep.chars().count();
    let mut total = 0_usize;
    let mut prev: Option<usize> = None;
    for &idx in selected {
        if let Some(p) = prev {
            total += excerpt_separator(p, idx, adjacent_len, sep_len);
        }
        total += chunks[idx].chars().count();
        prev = Some(idx);
    }
    total
}

fn join_excerpt(chunks: &[String], selected: &BTreeSet<usize>, sep: &str) -> String {
    let mut out = String::new();
    let mut prev: Option<usize> = None;
    for &idx in selected {
        if let Some(p) = prev {
            out.push_str(excerpt_separator(p, idx, ADJACENT, sep));
        }
        out.push_str(&chunks[idx]);
        prev = Some(idx);
    }
    out
}

/// Computes unit-normalized sublinear TF-IDF vectors using scikit-learn smooth
/// IDF `1.0 + ln((N + 1) / (df + 1))`.
fn tfidf_vectors(docs: &[String], tok: TokenizeOpts) -> Vec<BTreeMap<String, f64>> {
    let n = docs.len();
    if n == 0 {
        return Vec::new();
    }
    let mut tfs: Vec<BTreeMap<String, usize>> = Vec::with_capacity(n);
    let mut df: BTreeMap<String, usize> = BTreeMap::new();

    for doc in docs {
        let mut tf: BTreeMap<String, usize> = BTreeMap::new();
        for token in tokenize(doc, tok) {
            *tf.entry(token).or_insert(0) += 1;
        }
        for term in tf.keys() {
            *df.entry(term.clone()).or_insert(0) += 1;
        }
        tfs.push(tf);
    }

    let n_plus_one = usize_to_f64(n) + 1.0;
    let mut vecs = Vec::with_capacity(n);
    for tf in tfs {
        let mut vec: BTreeMap<String, f64> = BTreeMap::new();
        let mut sum_sq = 0.0_f64;
        for (term, count) in tf {
            let doc_freq = usize_to_f64(df.get(&term).copied().unwrap_or(0));
            let idf = 1.0 + (n_plus_one / (doc_freq + 1.0)).ln();
            let weight = (1.0 + usize_to_f64(count).ln()) * idf;
            if weight > 0.0 {
                sum_sq += weight * weight;
                vec.insert(term, weight);
            }
        }
        if sum_sq > 0.0 {
            let inv = 1.0 / sum_sq.sqrt();
            for val in vec.values_mut() {
                *val *= inv;
            }
        }
        vecs.push(vec);
    }
    vecs
}

fn cosine(a: &BTreeMap<String, f64>, b: &BTreeMap<String, f64>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    // The dot product of a normalized vector with itself can round below one.
    if a == b {
        return 1.0;
    }
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let mut dot = 0.0_f64;
    for (term, &va) in small {
        if let Some(&vb) = large.get(term) {
            dot += va * vb;
        }
    }
    dot.clamp(0.0, 1.0)
}

/// Computes all document pairs `(i, j)` (`1 <= i < j <= docs.len()`) whose
/// TF-IDF cosine similarity is `>= opts.threshold`.
pub(crate) fn similar_pairs(docs: &[String], opts: SimilarPairsOpts) -> Vec<SimilarPair> {
    let n = docs.len();
    if n < 2 {
        return Vec::new();
    }
    let vecs = tfidf_vectors(docs, opts.tok);
    let mut pairs = Vec::new();
    for i in 0..n {
        for j in (i + 1)..n {
            let score = cosine(&vecs[i], &vecs[j]);
            if score >= opts.threshold {
                pairs.push(SimilarPair {
                    i: i + 1,
                    j: j + 1,
                    score,
                });
            }
        }
    }
    pairs.sort_by(|a, b| {
        cmp_score_desc(a.score, b.score)
            .then_with(|| a.i.cmp(&b.i))
            .then_with(|| a.j.cmp(&b.j))
    });
    if let Some(k) = opts.top_k {
        pairs.truncate(k);
    }
    pairs
}

/// Groups near-duplicate documents via deterministic agglomerative clustering
/// over TF-IDF cosine similarities.
pub(crate) fn cluster(docs: &[String], opts: ClusterOpts) -> Vec<Vec<usize>> {
    let n = docs.len();
    if n == 0 {
        return Vec::new();
    }
    let vecs = tfidf_vectors(docs, opts.tok);
    let mut sim = vec![vec![0.0_f64; n]; n];
    for i in 0..n {
        sim[i][i] = 1.0;
        for j in (i + 1)..n {
            let s = cosine(&vecs[i], &vecs[j]);
            sim[i][j] = s;
            sim[j][i] = s;
        }
    }

    let mut groups: Vec<Vec<usize>> = (0..n).map(|i| vec![i]).collect();
    while groups.len() >= 2 {
        let mut best: Option<(f64, usize, usize)> = None;
        for a in 0..groups.len() {
            for b in (a + 1)..groups.len() {
                let s = linkage_score(&groups[a], &groups[b], &sim, opts.linkage);
                if s < opts.threshold {
                    continue;
                }
                let replace = match best {
                    None => true,
                    Some((best_s, best_a, best_b)) => match s.total_cmp(&best_s) {
                        std::cmp::Ordering::Greater => true,
                        std::cmp::Ordering::Less => false,
                        std::cmp::Ordering::Equal => {
                            (groups[a][0], groups[b][0]) < (groups[best_a][0], groups[best_b][0])
                        }
                    },
                };
                if replace {
                    best = Some((s, a, b));
                }
            }
        }
        let Some((_, a, b)) = best else {
            break;
        };
        let moved = groups.remove(b);
        groups[a].extend(moved);
        groups[a].sort_unstable();
    }

    let mut out: Vec<Vec<usize>> = groups
        .into_iter()
        .filter(|g| opts.include_singletons || g.len() >= 2)
        .map(|g| g.into_iter().map(|idx| idx + 1).collect())
        .collect();
    out.sort_by_key(|g| g.first().copied().unwrap_or(0));
    out
}

fn linkage_score(a: &[usize], b: &[usize], sim: &[Vec<f64>], linkage: Linkage) -> f64 {
    match linkage {
        Linkage::Complete => {
            let mut min_s = 1.0_f64;
            for &i in a {
                for &j in b {
                    min_s = min_s.min(sim[i][j]);
                }
            }
            min_s
        }
        Linkage::Single => {
            let mut max_s = 0.0_f64;
            for &i in a {
                for &j in b {
                    max_s = max_s.max(sim[i][j]);
                }
            }
            max_s
        }
        Linkage::Average => {
            let mut sum = 0.0_f64;
            let mut count = 0_usize;
            for &i in a {
                for &j in b {
                    sum += sim[i][j];
                    count += 1;
                }
            }
            if count == 0 {
                0.0
            } else {
                sum / usize_to_f64(count)
            }
        }
    }
}

/// First-seen greedy near-duplicate filter over TF-IDF cosine, returning
/// 1-based kept indices.
pub(crate) fn dedup_indices(docs: &[String], opts: DedupOpts) -> Vec<usize> {
    let n = docs.len();
    if n == 0 {
        return Vec::new();
    }
    let vecs = tfidf_vectors(docs, opts.tok);
    let mut kept: Vec<usize> = Vec::new();
    for i in 0..n {
        let is_dup = kept
            .iter()
            .any(|&k| cosine(&vecs[k], &vecs[i]) >= opts.threshold);
        if !is_dup {
            kept.push(i);
        }
    }
    kept.into_iter().map(|i| i + 1).collect()
}

/// Extracts top distinctive terms (and optional adjacent bigrams) from a
/// single string or a document corpus.
pub(crate) fn keywords(input: KeywordsInput<'_>, opts: KeywordsOpts) -> Vec<KeywordHit> {
    let mut hits: Vec<KeywordHit> = match input {
        KeywordsInput::Text(text) => {
            let terms = extract_terms(text, opts.tok, opts.bigrams);
            let mut tf: BTreeMap<String, usize> = BTreeMap::new();
            for term in terms {
                *tf.entry(term).or_insert(0) += 1;
            }
            tf.into_iter()
                .map(|(term, count)| KeywordHit {
                    term,
                    score: 1.0 + usize_to_f64(count).ln(),
                })
                .collect()
        }
        KeywordsInput::Docs(docs) => {
            let n = docs.len();
            if n == 0 {
                return Vec::new();
            }
            let mut doc_tfs: Vec<BTreeMap<String, usize>> = Vec::with_capacity(n);
            let mut df: BTreeMap<String, usize> = BTreeMap::new();
            for doc in docs {
                let mut tf: BTreeMap<String, usize> = BTreeMap::new();
                for term in extract_terms(doc, opts.tok, opts.bigrams) {
                    *tf.entry(term).or_insert(0) += 1;
                }
                for term in tf.keys() {
                    *df.entry(term.clone()).or_insert(0) += 1;
                }
                doc_tfs.push(tf);
            }
            let n_f = usize_to_f64(n);
            let n_plus_one = n_f + 1.0;
            let mut totals: BTreeMap<String, f64> = BTreeMap::new();
            for tf in doc_tfs {
                for (term, count) in tf {
                    let doc_freq = usize_to_f64(df.get(&term).copied().unwrap_or(0));
                    let idf = 1.0 + (n_plus_one / (doc_freq + 1.0)).ln();
                    let w = (1.0 + usize_to_f64(count).ln()) * idf;
                    *totals.entry(term).or_insert(0.0) += w;
                }
            }
            totals
                .into_iter()
                .map(|(term, total)| KeywordHit {
                    term,
                    score: total / n_f,
                })
                .collect()
        }
    };

    hits.sort_by(|a, b| cmp_score_desc(a.score, b.score).then_with(|| a.term.cmp(&b.term)));
    hits.truncate(opts.top_k);
    hits
}

fn extract_terms(text: &str, tok: TokenizeOpts, bigrams: bool) -> Vec<String> {
    let tokens = tokenize(text, tok);
    if !bigrams || tokens.len() < 2 {
        return tokens;
    }
    let mut terms = Vec::with_capacity(tokens.len() * 2 - 1);
    for win in tokens.windows(2) {
        terms.push(format!("{} {}", win[0], win[1]));
    }
    terms.extend(tokens);
    terms
}

#[cfg(test)]
#[path = "corpus-tests.rs"]
mod tests;
