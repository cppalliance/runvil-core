//! Unit tests for BM25, excerpts, TF-IDF cosine pairs, clustering, dedup, and keywords.

use super::{
    Bm25Opts, ClusterOpts, DedupOpts, ExcerptInput, ExcerptOpts, KeywordsInput, KeywordsOpts,
    Linkage, SimilarPairsOpts, bm25, cluster, dedup_indices, excerpt, keywords, similar_pairs,
};

#[test]
fn bm25_ranks_relevant_doc_first_even_in_two_doc_corpus() {
    let docs = vec![
        "IRS Form 990-PF filing reports $5.83 million revenue in FY2025.".to_owned(),
        "IRS Form 990-PF filing reports $150,771 compensation for Louis Tatta.".to_owned(),
    ];
    let hits = bm25(
        "990-PF Louis Tatta compensation",
        &docs,
        Bm25Opts::default(),
    );
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].index, 2);
    assert!(hits[0].score > hits[1].score);
    assert!(hits[1].score > 0.0, "Lucene IDF must stay positive");
}

#[test]
fn excerpt_joins_adjacent_and_non_adjacent_chunks_in_order() {
    let docs = vec![
        "Intro paragraph about Edison Design Group compiler front end.".to_owned(),
        "Unrelated filler about office furniture and cafeteria lunches.".to_owned(),
        "Edison Design Group released its compiler under Apache 2.0 with LLVM exceptions."
            .to_owned(),
    ];
    let out = excerpt(
        "Edison Design Group Apache compiler",
        ExcerptInput::Docs(&docs),
        &ExcerptOpts {
            max_chars: 300,
            ..ExcerptOpts::default()
        },
    );
    assert_eq!(out, format!("{}\n\n...\n\n{}", docs[0], docs[2]));
}

#[test]
fn excerpt_truncates_oversized_top_chunk_instead_of_returning_empty() {
    let text = "Edison Design Group compiler front end released on September 30 2026.";
    let out = excerpt(
        "Edison compiler",
        ExcerptInput::Text(text),
        &ExcerptOpts {
            max_chars: 25,
            chunk_chars: 200,
            ..ExcerptOpts::default()
        },
    );
    assert!(!out.is_empty());
    assert!(out.chars().count() <= 25);
    assert!(out.starts_with("Edison"));
}

#[test]
fn similar_pairs_scores_identical_two_doc_corpus_at_one() {
    let docs = vec!["alpha beta gamma".to_owned(), "alpha beta gamma".to_owned()];
    let pairs = similar_pairs(&docs, SimilarPairsOpts::default());
    assert_eq!(pairs.len(), 1);
    assert_eq!((pairs[0].i, pairs[0].j), (1, 2));
    assert!((pairs[0].score - 1.0).abs() < 1e-9);
}

#[test]
fn cluster_complete_linkage_prevents_chaining() {
    // Doc 1 shares {alpha, beta} with Doc 2; Doc 2 shares {gamma, delta} with Doc 3;
    // Doc 1 and Doc 3 share nothing.
    let docs = vec![
        "alpha beta one two".to_owned(),
        "alpha beta gamma delta".to_owned(),
        "gamma delta three four".to_owned(),
    ];
    let complete = cluster(
        &docs,
        ClusterOpts {
            threshold: 0.35,
            linkage: Linkage::Complete,
            include_singletons: false,
            ..ClusterOpts::default()
        },
    );
    // Complete linkage refuses merging all three because sim(1, 3) == 0.
    assert!(complete.iter().all(|g| g.len() < 3), "{complete:?}");

    let single = cluster(
        &docs,
        ClusterOpts {
            threshold: 0.35,
            linkage: Linkage::Single,
            include_singletons: false,
            ..ClusterOpts::default()
        },
    );
    assert_eq!(single, vec![vec![1, 2, 3]]);
}

#[test]
fn dedup_keeps_first_seen_order() {
    let docs = vec![
        "Bloomberg Terminal pricing rose to $28,000 per year in 2024.".to_owned(),
        "SEC fined Bloomberg Finance $5 million for disclosure violations.".to_owned(),
        "Bloomberg Terminal pricing rose to $28,000 per year in 2024!".to_owned(),
    ];
    let kept = dedup_indices(&docs, DedupOpts::default());
    assert_eq!(kept, vec![1, 2]);
}

#[test]
fn keywords_extracts_distinctive_terms_and_bigrams() {
    let docs = vec![
        "Edison Design Group released its compiler front end.".to_owned(),
        "IRS Form 990-PF reports private foundation revenue.".to_owned(),
    ];
    let kw = keywords(
        KeywordsInput::Docs(&docs),
        KeywordsOpts {
            top_k: 5,
            bigrams: true,
            ..KeywordsOpts::default()
        },
    );
    assert_eq!(kw.len(), 5);
    assert!(kw.iter().all(|h| h.score > 0.0));

    let single = keywords(
        KeywordsInput::Text("compiler compiler compiler parser"),
        KeywordsOpts {
            top_k: 2,
            bigrams: false,
            ..KeywordsOpts::default()
        },
    );
    assert_eq!(single[0].term, "compiler");
    assert_eq!(single[1].term, "parser");
}
