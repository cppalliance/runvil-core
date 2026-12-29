//! Native Lua prelude bindings installing the sealed `lexical` table
//! (`normalize`, `tokenize`, `similarity`, `fuzzy_match`, `chunk`, `bm25`,
//! `excerpt`, `similar_pairs`, `cluster`, `dedup`, `keywords`) via
//! [`LuaPrelude`].

use runvil_plugin_sdk::{LuaError, LuaKind, LuaPrelude, LuaValue};

use crate::chunk::{ChunkOpts, ChunkUnit, chunk_text};
use crate::corpus::{
    Bm25Opts, ClusterOpts, DedupOpts, ExcerptInput, ExcerptOpts, KeywordsInput, KeywordsOpts,
    Linkage, SimilarPairsOpts, bm25, cluster, dedup_indices, excerpt, keywords, similar_pairs,
};
use crate::normalize::{NormalizeOpts, TokenizeOpts, normalize, tokenize};
use crate::similarity::{
    FuzzyMethod, FuzzyOpts, SimilarityMethod, SimilarityOpts, fuzzy_match, similarity,
};

/// Installs the `lexical` global table onto the Pack's prelude environment `env`.
///
/// # Errors
/// Returns [`LuaError`] if creating the table or any of its functions fails.
pub(crate) fn install<'a>(lua: &LuaPrelude<'a>, env: LuaValue<'a>) -> Result<(), LuaError> {
    let table = lua.new_table(0, 11, false)?;
    lua.set_field(
        table,
        "normalize",
        lua.new_function("lexical.normalize", lua_normalize)?,
    )?;
    lua.set_field(
        table,
        "tokenize",
        lua.new_function("lexical.tokenize", lua_tokenize)?,
    )?;
    lua.set_field(
        table,
        "similarity",
        lua.new_function("lexical.similarity", lua_similarity)?,
    )?;
    lua.set_field(
        table,
        "fuzzy_match",
        lua.new_function("lexical.fuzzy_match", lua_fuzzy_match)?,
    )?;
    lua.set_field(
        table,
        "chunk",
        lua.new_function("lexical.chunk", lua_chunk)?,
    )?;
    lua.set_field(table, "bm25", lua.new_function("lexical.bm25", lua_bm25)?)?;
    lua.set_field(
        table,
        "excerpt",
        lua.new_function("lexical.excerpt", lua_excerpt)?,
    )?;
    lua.set_field(
        table,
        "similar_pairs",
        lua.new_function("lexical.similar_pairs", lua_similar_pairs)?,
    )?;
    lua.set_field(
        table,
        "cluster",
        lua.new_function("lexical.cluster", lua_cluster)?,
    )?;
    lua.set_field(
        table,
        "dedup",
        lua.new_function("lexical.dedup", lua_dedup)?,
    )?;
    lua.set_field(
        table,
        "keywords",
        lua.new_function("lexical.keywords", lua_keywords)?,
    )?;
    lua.set_field(env, "lexical", table)
}

/// `lexical.normalize(text [, opts]) -> string`
fn lua_normalize<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    const WHO: &str = "lexical.normalize";
    let text = expect_arg_string(lua, args, 0, WHO, "text")?;
    let mut opts = NormalizeOpts::default();
    for_each_opt(lua, args.get(1).copied(), WHO, |key, val| {
        match key {
            "ascii_punct" => opts.ascii_punct = expect_bool(val, WHO, "opts.ascii_punct")?,
            "ascii_fold" => opts.ascii_fold = expect_bool(val, WHO, "opts.ascii_fold")?,
            "collapse_ws" => opts.collapse_ws = expect_bool(val, WHO, "opts.collapse_ws")?,
            "lowercase" => opts.lowercase = expect_bool(val, WHO, "opts.lowercase")?,
            other => return Err(unknown_opt(WHO, other)),
        }
        Ok(())
    })?;
    Ok(vec![lua.new_string(normalize(&text, opts))?])
}

/// `lexical.tokenize(text [, opts]) -> string[]`
fn lua_tokenize<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    const WHO: &str = "lexical.tokenize";
    let text = expect_arg_string(lua, args, 0, WHO, "text")?;
    let mut opts = TokenizeOpts::for_tokenize();
    for_each_opt(lua, args.get(1).copied(), WHO, |key, val| {
        match key {
            "lowercase" => opts.lowercase = expect_bool(val, WHO, "opts.lowercase")?,
            "ascii_fold" => opts.ascii_fold = expect_bool(val, WHO, "opts.ascii_fold")?,
            "stopwords" => opts.stopwords = expect_bool(val, WHO, "opts.stopwords")?,
            "min_len" => opts.min_len = expect_usize_ge(val, 1, WHO, "opts.min_len")?,
            "stem" => opts.stem = expect_bool(val, WHO, "opts.stem")?,
            other => return Err(unknown_opt(WHO, other)),
        }
        Ok(())
    })?;
    let tokens = tokenize(&text, opts);
    Ok(vec![make_string_list(lua, &tokens)?])
}

/// `lexical.similarity(a, b [, opts]) -> number`
fn lua_similarity<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    const WHO: &str = "lexical.similarity";
    let a = expect_arg_string(lua, args, 0, WHO, "a")?;
    let b = expect_arg_string(lua, args, 1, WHO, "b")?;
    let mut opts = SimilarityOpts::default();
    for_each_opt(lua, args.get(2).copied(), WHO, |key, val| {
        match key {
            "method" => {
                let s = expect_string(lua, val, WHO, "opts.method")?;
                opts.method = match s.as_str() {
                    "token_dice" => SimilarityMethod::TokenDice,
                    "jaccard" => SimilarityMethod::Jaccard,
                    "jaro_winkler" => SimilarityMethod::JaroWinkler,
                    "levenshtein" => SimilarityMethod::Levenshtein,
                    "char_dice" => SimilarityMethod::CharDice,
                    other => {
                        return Err(LuaError::new(format!(
                            "{WHO}: unknown method {other:?} (expected token_dice, jaccard, jaro_winkler, levenshtein, or char_dice)"
                        )));
                    }
                };
            }
            "ascii_fold" => opts.tok.ascii_fold = expect_bool(val, WHO, "opts.ascii_fold")?,
            "stopwords" => opts.tok.stopwords = expect_bool(val, WHO, "opts.stopwords")?,
            "min_len" => opts.tok.min_len = expect_usize_ge(val, 1, WHO, "opts.min_len")?,
            "stem" => opts.tok.stem = expect_bool(val, WHO, "opts.stem")?,
            other => return Err(unknown_opt(WHO, other)),
        }
        Ok(())
    })?;
    let score = match similarity(&a, &b, opts) {
        Ok(score) => score,
        Err(msg) => return Err(LuaError::new(format!("{WHO}: {msg}"))),
    };
    Ok(vec![LuaValue::number(score)])
}

/// `lexical.fuzzy_match(query, candidates [, opts]) -> { { index, score }, ... }`
fn lua_fuzzy_match<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    const WHO: &str = "lexical.fuzzy_match";
    let query = expect_arg_string(lua, args, 0, WHO, "query")?;
    let candidates = read_string_sequence(
        lua,
        args.get(1).copied().unwrap_or_else(LuaValue::nil),
        WHO,
        "candidates",
    )?;
    let mut opts = FuzzyOpts::default();
    for_each_opt(lua, args.get(2).copied(), WHO, |key, val| {
        match key {
            "method" => {
                let s = expect_string(lua, val, WHO, "opts.method")?;
                opts.method = match s.as_str() {
                    "hybrid" => FuzzyMethod::Hybrid,
                    "jaro_winkler" => FuzzyMethod::JaroWinkler,
                    "levenshtein" => FuzzyMethod::Levenshtein,
                    "token_dice" => FuzzyMethod::TokenDice,
                    "token_set" => FuzzyMethod::TokenSet,
                    other => {
                        return Err(LuaError::new(format!(
                            "{WHO}: unknown method {other:?} (expected hybrid, jaro_winkler, levenshtein, token_dice, or token_set)"
                        )));
                    }
                };
            }
            "threshold" => {
                opts.threshold = expect_f64_range(val, 0.0, 1.0, WHO, "opts.threshold")?;
            }
            "top_k" => opts.top_k = Some(expect_usize_ge(val, 1, WHO, "opts.top_k")?),
            "ascii_fold" => opts.ascii_fold = expect_bool(val, WHO, "opts.ascii_fold")?,
            other => return Err(unknown_opt(WHO, other)),
        }
        Ok(())
    })?;
    let hits = match fuzzy_match(&query, &candidates, opts) {
        Ok(hits) => hits,
        Err(msg) => return Err(LuaError::new(format!("{WHO}: {msg}"))),
    };
    let list = lua.new_table(u32::try_from(hits.len()).unwrap_or(u32::MAX), 0, true)?;
    for (idx, hit) in hits.iter().enumerate() {
        let entry = lua.new_table(0, 2, false)?;
        lua.set_field(
            entry,
            "index",
            LuaValue::integer(usize_to_i64(hit.index, WHO)?),
        )?;
        lua.set_field(entry, "score", LuaValue::number(hit.score))?;
        lua.set(list, LuaValue::integer(usize_to_i64(idx + 1, WHO)?), entry)?;
    }
    Ok(vec![list])
}

/// `lexical.chunk(text [, opts]) -> string[]`
fn lua_chunk<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    const WHO: &str = "lexical.chunk";
    let text = expect_arg_string(lua, args, 0, WHO, "text")?;
    let mut max_chars: Option<usize> = None;
    let mut max_words: Option<usize> = None;
    let mut overlap: usize = 0;
    for_each_opt(lua, args.get(1).copied(), WHO, |key, val| {
        match key {
            "max_chars" => max_chars = Some(expect_usize_ge(val, 1, WHO, "opts.max_chars")?),
            "max_words" => max_words = Some(expect_usize_ge(val, 1, WHO, "opts.max_words")?),
            "overlap" => overlap = expect_usize_ge(val, 0, WHO, "opts.overlap")?,
            other => return Err(unknown_opt(WHO, other)),
        }
        Ok(())
    })?;

    if max_chars.is_some() && max_words.is_some() {
        return Err(LuaError::new(format!(
            "{WHO}: cannot specify both max_chars and max_words"
        )));
    }
    let unit = match (max_chars, max_words) {
        (Some(c), None) => ChunkUnit::Chars(c),
        (None, Some(w)) => ChunkUnit::Words(w),
        (None, None) => ChunkUnit::Chars(1_200),
        (Some(_), Some(_)) => unreachable!(),
    };
    let cap = match unit {
        ChunkUnit::Chars(c) | ChunkUnit::Words(c) => c,
    };
    if overlap >= cap {
        return Err(LuaError::new(format!(
            "{WHO}: opts.overlap ({overlap}) must be less than chunk limit ({cap})"
        )));
    }
    let chunks = chunk_text(&text, ChunkOpts { unit, overlap });
    Ok(vec![make_string_list(lua, &chunks)?])
}

/// `lexical.bm25(query, docs [, opts]) -> { { index, score }, ... }`
fn lua_bm25<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    const WHO: &str = "lexical.bm25";
    let query = expect_arg_string(lua, args, 0, WHO, "query")?;
    let docs = read_string_sequence(
        lua,
        args.get(1).copied().unwrap_or_else(LuaValue::nil),
        WHO,
        "docs",
    )?;
    let mut opts = Bm25Opts::default();
    for_each_opt(lua, args.get(2).copied(), WHO, |key, val| {
        match key {
            "k1" => opts.k1 = expect_f64_min(val, 0.0, WHO, "opts.k1")?,
            "b" => opts.b = expect_f64_range(val, 0.0, 1.0, WHO, "opts.b")?,
            "top_k" => opts.top_k = Some(expect_usize_ge(val, 1, WHO, "opts.top_k")?),
            "min_score" => opts.min_score = expect_f64_min(val, 0.0, WHO, "opts.min_score")?,
            other => apply_ir_tok_opt(other, val, &mut opts.tok, WHO)?,
        }
        Ok(())
    })?;
    let hits = bm25(&query, &docs, opts);
    let list = lua.new_table(u32::try_from(hits.len()).unwrap_or(u32::MAX), 0, true)?;
    for (idx, hit) in hits.iter().enumerate() {
        let entry = lua.new_table(0, 2, false)?;
        lua.set_field(
            entry,
            "index",
            LuaValue::integer(usize_to_i64(hit.index, WHO)?),
        )?;
        lua.set_field(entry, "score", LuaValue::number(hit.score))?;
        lua.set(list, LuaValue::integer(usize_to_i64(idx + 1, WHO)?), entry)?;
    }
    Ok(vec![list])
}

/// `lexical.excerpt(query, text_or_docs [, opts]) -> string`
fn lua_excerpt<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    const WHO: &str = "lexical.excerpt";
    let query = expect_arg_string(lua, args, 0, WHO, "query")?;
    let second = args.get(1).copied().unwrap_or_else(LuaValue::nil);
    let owned_text: Option<String>;
    let owned_docs: Option<Vec<String>>;
    match second.kind() {
        LuaKind::String => {
            owned_text = Some(expect_string(lua, second, WHO, "text_or_docs")?);
            owned_docs = None;
        }
        LuaKind::Table => {
            owned_text = None;
            owned_docs = Some(read_string_sequence(lua, second, WHO, "text_or_docs")?);
        }
        other => {
            return Err(LuaError::new(format!(
                "{WHO}: expected string or string[] for text_or_docs, got {}",
                other.type_name()
            )));
        }
    }

    let mut opts = ExcerptOpts::default();
    for_each_opt(lua, args.get(2).copied(), WHO, |key, val| {
        match key {
            "max_chars" => opts.max_chars = expect_usize_ge(val, 1, WHO, "opts.max_chars")?,
            "chunk_chars" => opts.chunk_chars = expect_usize_ge(val, 1, WHO, "opts.chunk_chars")?,
            "overlap" => opts.overlap = expect_usize_ge(val, 0, WHO, "opts.overlap")?,
            "separator" => opts.separator = expect_string(lua, val, WHO, "opts.separator")?,
            "k1" => opts.bm25.k1 = expect_f64_min(val, 0.0, WHO, "opts.k1")?,
            "b" => opts.bm25.b = expect_f64_range(val, 0.0, 1.0, WHO, "opts.b")?,
            "min_score" => {
                opts.bm25.min_score = expect_f64_min(val, 0.0, WHO, "opts.min_score")?;
            }
            other => apply_ir_tok_opt(other, val, &mut opts.bm25.tok, WHO)?,
        }
        Ok(())
    })?;
    if opts.overlap >= opts.chunk_chars {
        return Err(LuaError::new(format!(
            "{WHO}: opts.overlap ({}) must be less than opts.chunk_chars ({})",
            opts.overlap, opts.chunk_chars
        )));
    }

    let input = match (&owned_text, &owned_docs) {
        (Some(t), None) => ExcerptInput::Text(t),
        (None, Some(d)) => ExcerptInput::Docs(d),
        _ => unreachable!(),
    };
    let out = excerpt(&query, input, &opts);
    Ok(vec![lua.new_string(&out)?])
}

/// `lexical.similar_pairs(docs [, opts]) -> { { i, j, score }, ... }`
fn lua_similar_pairs<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    const WHO: &str = "lexical.similar_pairs";
    let docs = read_string_sequence(
        lua,
        args.first().copied().unwrap_or_else(LuaValue::nil),
        WHO,
        "docs",
    )?;
    let mut opts = SimilarPairsOpts::default();
    for_each_opt(lua, args.get(1).copied(), WHO, |key, val| {
        match key {
            "threshold" => {
                opts.threshold = expect_f64_range(val, 0.0, 1.0, WHO, "opts.threshold")?;
            }
            "top_k" => opts.top_k = Some(expect_usize_ge(val, 1, WHO, "opts.top_k")?),
            other => apply_ir_tok_opt(other, val, &mut opts.tok, WHO)?,
        }
        Ok(())
    })?;
    let pairs = similar_pairs(&docs, opts);
    let list = lua.new_table(u32::try_from(pairs.len()).unwrap_or(u32::MAX), 0, true)?;
    for (idx, p) in pairs.iter().enumerate() {
        let entry = lua.new_table(0, 3, false)?;
        lua.set_field(entry, "i", LuaValue::integer(usize_to_i64(p.i, WHO)?))?;
        lua.set_field(entry, "j", LuaValue::integer(usize_to_i64(p.j, WHO)?))?;
        lua.set_field(entry, "score", LuaValue::number(p.score))?;
        lua.set(list, LuaValue::integer(usize_to_i64(idx + 1, WHO)?), entry)?;
    }
    Ok(vec![list])
}

/// `lexical.cluster(docs [, opts]) -> integer[][]`
fn lua_cluster<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    const WHO: &str = "lexical.cluster";
    let docs = read_string_sequence(
        lua,
        args.first().copied().unwrap_or_else(LuaValue::nil),
        WHO,
        "docs",
    )?;
    let mut opts = ClusterOpts::default();
    for_each_opt(lua, args.get(1).copied(), WHO, |key, val| {
        match key {
            "threshold" => {
                opts.threshold = expect_f64_range(val, 0.0, 1.0, WHO, "opts.threshold")?;
            }
            "linkage" => {
                let s = expect_string(lua, val, WHO, "opts.linkage")?;
                opts.linkage = match s.as_str() {
                    "complete" => Linkage::Complete,
                    "average" => Linkage::Average,
                    "single" => Linkage::Single,
                    other => {
                        return Err(LuaError::new(format!(
                            "{WHO}: unknown linkage {other:?} (expected complete, average, or single)"
                        )));
                    }
                };
            }
            "include_singletons" => {
                opts.include_singletons = expect_bool(val, WHO, "opts.include_singletons")?;
            }
            other => apply_ir_tok_opt(other, val, &mut opts.tok, WHO)?,
        }
        Ok(())
    })?;
    let groups = cluster(&docs, opts);
    let outer = lua.new_table(u32::try_from(groups.len()).unwrap_or(u32::MAX), 0, true)?;
    for (g_idx, group) in groups.iter().enumerate() {
        let inner = lua.new_table(u32::try_from(group.len()).unwrap_or(u32::MAX), 0, true)?;
        for (m_idx, &doc_id) in group.iter().enumerate() {
            lua.set(
                inner,
                LuaValue::integer(usize_to_i64(m_idx + 1, WHO)?),
                LuaValue::integer(usize_to_i64(doc_id, WHO)?),
            )?;
        }
        lua.set(
            outer,
            LuaValue::integer(usize_to_i64(g_idx + 1, WHO)?),
            inner,
        )?;
    }
    Ok(vec![outer])
}

/// `lexical.dedup(docs [, opts]) -> string[] | integer[]`
fn lua_dedup<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    const WHO: &str = "lexical.dedup";
    let docs = read_string_sequence(
        lua,
        args.first().copied().unwrap_or_else(LuaValue::nil),
        WHO,
        "docs",
    )?;
    let mut opts = DedupOpts::default();
    for_each_opt(lua, args.get(1).copied(), WHO, |key, val| {
        match key {
            "threshold" => {
                opts.threshold = expect_f64_range(val, 0.0, 1.0, WHO, "opts.threshold")?;
            }
            "return_indices" => {
                opts.return_indices = expect_bool(val, WHO, "opts.return_indices")?;
            }
            other => apply_ir_tok_opt(other, val, &mut opts.tok, WHO)?,
        }
        Ok(())
    })?;
    let kept = dedup_indices(&docs, opts);
    let out = lua.new_table(u32::try_from(kept.len()).unwrap_or(u32::MAX), 0, true)?;
    if opts.return_indices {
        for (pos, &doc_id) in kept.iter().enumerate() {
            lua.set(
                out,
                LuaValue::integer(usize_to_i64(pos + 1, WHO)?),
                LuaValue::integer(usize_to_i64(doc_id, WHO)?),
            )?;
        }
    } else {
        for (pos, &doc_id) in kept.iter().enumerate() {
            let s = lua.new_string(&docs[doc_id - 1])?;
            lua.set(out, LuaValue::integer(usize_to_i64(pos + 1, WHO)?), s)?;
        }
    }
    Ok(vec![out])
}

/// `lexical.keywords(input [, opts]) -> { { term, score }, ... }`
fn lua_keywords<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
) -> Result<Vec<LuaValue<'a>>, LuaError> {
    const WHO: &str = "lexical.keywords";
    let first = args.first().copied().unwrap_or_else(LuaValue::nil);
    let owned_text: Option<String>;
    let owned_docs: Option<Vec<String>>;
    match first.kind() {
        LuaKind::String => {
            owned_text = Some(expect_string(lua, first, WHO, "input")?);
            owned_docs = None;
        }
        LuaKind::Table => {
            owned_text = None;
            owned_docs = Some(read_string_sequence(lua, first, WHO, "input")?);
        }
        other => {
            return Err(LuaError::new(format!(
                "{WHO}: expected string or string[] for input, got {}",
                other.type_name()
            )));
        }
    }

    let mut opts = KeywordsOpts::default();
    for_each_opt(lua, args.get(1).copied(), WHO, |key, val| {
        match key {
            "top_k" => opts.top_k = expect_usize_ge(val, 1, WHO, "opts.top_k")?,
            "bigrams" => opts.bigrams = expect_bool(val, WHO, "opts.bigrams")?,
            other => apply_ir_tok_opt(other, val, &mut opts.tok, WHO)?,
        }
        Ok(())
    })?;

    let input = match (&owned_text, &owned_docs) {
        (Some(t), None) => KeywordsInput::Text(t),
        (None, Some(d)) => KeywordsInput::Docs(d),
        _ => unreachable!(),
    };
    let hits = keywords(input, opts);
    let list = lua.new_table(u32::try_from(hits.len()).unwrap_or(u32::MAX), 0, true)?;
    for (idx, hit) in hits.iter().enumerate() {
        let entry = lua.new_table(0, 2, false)?;
        let term = lua.new_string(&hit.term)?;
        lua.set_field(entry, "term", term)?;
        lua.set_field(entry, "score", LuaValue::number(hit.score))?;
        lua.set(list, LuaValue::integer(usize_to_i64(idx + 1, WHO)?), entry)?;
    }
    Ok(vec![list])
}

fn apply_ir_tok_opt(
    key: &str,
    val: LuaValue<'_>,
    tok: &mut TokenizeOpts,
    who: &str,
) -> Result<(), LuaError> {
    match key {
        "stopwords" => tok.stopwords = expect_bool(val, who, "opts.stopwords")?,
        "ascii_fold" => tok.ascii_fold = expect_bool(val, who, "opts.ascii_fold")?,
        "min_len" => tok.min_len = expect_usize_ge(val, 1, who, "opts.min_len")?,
        "stem" => tok.stem = expect_bool(val, who, "opts.stem")?,
        other => return Err(unknown_opt(who, other)),
    }
    Ok(())
}

fn for_each_opt<'a>(
    lua: &LuaPrelude<'a>,
    opt_val: Option<LuaValue<'a>>,
    who: &str,
    mut handle: impl FnMut(&str, LuaValue<'a>) -> Result<(), LuaError>,
) -> Result<(), LuaError> {
    let Some(val) = opt_val else {
        return Ok(());
    };
    match val.kind() {
        LuaKind::Nil => Ok(()),
        LuaKind::Table => {
            let iter = lua.iter_begin(val)?;
            while let Some((key, field_val)) = lua.iter_next(iter)? {
                if key.kind() != LuaKind::String {
                    return Err(LuaError::new(format!(
                        "{who}: opts keys must be strings, got {}",
                        key.kind().type_name()
                    )));
                }
                let name = match lua.string_str(key) {
                    Ok(name) => name,
                    Err(err) => return Err(LuaError::new(format!("{who}: {err}"))),
                };
                handle(&name, field_val)?;
            }
            Ok(())
        }
        other => Err(LuaError::new(format!(
            "{who}: expected table for opts, got {}",
            other.type_name()
        ))),
    }
}

fn unknown_opt(who: &str, key: &str) -> LuaError {
    LuaError::new(format!("{who}: unknown option {key:?}"))
}

fn expect_arg_string<'a>(
    lua: &LuaPrelude<'a>,
    args: &[LuaValue<'a>],
    pos: usize,
    who: &str,
    name: &str,
) -> Result<String, LuaError> {
    let val = args.get(pos).copied().unwrap_or_else(LuaValue::nil);
    expect_string(lua, val, who, name)
}

fn expect_string<'a>(
    lua: &LuaPrelude<'a>,
    val: LuaValue<'a>,
    who: &str,
    name: &str,
) -> Result<String, LuaError> {
    if val.kind() != LuaKind::String {
        return Err(LuaError::new(format!(
            "{who}: expected string for {name}, got {}",
            val.kind().type_name()
        )));
    }
    match lua.string_str(val) {
        Ok(s) => Ok(s),
        Err(err) => Err(LuaError::new(format!("{who}: {name}: {err}"))),
    }
}

fn expect_bool(val: LuaValue<'_>, who: &str, name: &str) -> Result<bool, LuaError> {
    val.as_boolean().ok_or_else(|| {
        LuaError::new(format!(
            "{who}: expected boolean for {name}, got {}",
            val.kind().type_name()
        ))
    })
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Lua integer option values such as 0 or 1 convert cleanly to f64"
)]
fn expect_f64(val: LuaValue<'_>, who: &str, name: &str) -> Result<f64, LuaError> {
    let num = match val.kind() {
        LuaKind::Number => val.as_number().unwrap_or(f64::NAN),
        LuaKind::Integer => val.as_integer().unwrap_or(0) as f64,
        other => {
            return Err(LuaError::new(format!(
                "{who}: expected number for {name}, got {}",
                other.type_name()
            )));
        }
    };
    if !num.is_finite() {
        return Err(LuaError::new(format!("{who}: {name} must be finite")));
    }
    Ok(num)
}

fn expect_f64_min(val: LuaValue<'_>, min: f64, who: &str, name: &str) -> Result<f64, LuaError> {
    let n = expect_f64(val, who, name)?;
    if n < min {
        return Err(LuaError::new(format!("{who}: {name} must be >= {min}")));
    }
    Ok(n)
}

fn expect_f64_range(
    val: LuaValue<'_>,
    min: f64,
    max: f64,
    who: &str,
    name: &str,
) -> Result<f64, LuaError> {
    let n = expect_f64(val, who, name)?;
    if !(min..=max).contains(&n) {
        return Err(LuaError::new(format!(
            "{who}: {name} must be in [{min}, {max}], got {n}"
        )));
    }
    Ok(n)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "whole non-negative finite Lua floats within i64 range are explicitly validated before cast"
)]
fn expect_usize_ge(
    val: LuaValue<'_>,
    min: usize,
    who: &str,
    name: &str,
) -> Result<usize, LuaError> {
    let parsed: usize = match val.kind() {
        LuaKind::Integer => {
            let i = val.as_integer().unwrap_or(-1);
            usize::try_from(i)
                .map_err(|_| LuaError::new(format!("{who}: {name} must be >= {min}")))?
        }
        LuaKind::Number => {
            let n = val.as_number().unwrap_or(f64::NAN);
            if !n.is_finite() || n.fract() != 0.0 || n < 0.0 || n >= (i64::MAX as f64) {
                return Err(LuaError::new(format!(
                    "{who}: {name} must be a whole integer >= {min}"
                )));
            }
            usize::try_from(n as i64)
                .map_err(|_| LuaError::new(format!("{who}: {name} is out of range")))?
        }
        other => {
            return Err(LuaError::new(format!(
                "{who}: expected integer for {name}, got {}",
                other.type_name()
            )));
        }
    };
    if parsed < min {
        return Err(LuaError::new(format!("{who}: {name} must be >= {min}")));
    }
    Ok(parsed)
}

fn read_string_sequence<'a>(
    lua: &LuaPrelude<'a>,
    value: LuaValue<'a>,
    who: &str,
    field: &str,
) -> Result<Vec<String>, LuaError> {
    if value.kind() != LuaKind::Table {
        return Err(LuaError::new(format!(
            "{who}: expected table for {field}, got {}",
            value.kind().type_name()
        )));
    }
    let len = lua.raw_len(value)?;
    let count = usize::try_from(len)
        .map_err(|_| LuaError::new(format!("{who}: {field} length is negative")))?;

    let mut seen = 0_usize;
    let iter = lua.iter_begin(value)?;
    while let Some((k, _)) = lua.iter_next(iter)? {
        let Some(idx) = k.as_integer() else {
            return Err(LuaError::new(format!(
                "{who}: {field} must be a sequence with integer keys"
            )));
        };
        if idx < 1 || idx > len {
            return Err(LuaError::new(format!(
                "{who}: {field} key {idx} is out of sequence range 1..={len}"
            )));
        }
        seen += 1;
    }
    if seen != count {
        return Err(LuaError::new(format!("{who}: {field} must not have holes")));
    }

    let elem_label = format!("{field} element");
    let mut out = Vec::with_capacity(count);
    for idx in 1..=len {
        let item = lua.raw_get(value, LuaValue::integer(idx))?;
        out.push(expect_string(lua, item, who, &elem_label)?);
    }
    Ok(out)
}

fn make_string_list<'a>(lua: &LuaPrelude<'a>, items: &[String]) -> Result<LuaValue<'a>, LuaError> {
    let list = lua.new_table(u32::try_from(items.len()).unwrap_or(u32::MAX), 0, true)?;
    for (idx, item) in items.iter().enumerate() {
        let s = lua.new_string(item)?;
        lua.set(
            list,
            LuaValue::integer(usize_to_i64(idx + 1, "lexical")?),
            s,
        )?;
    }
    Ok(list)
}

fn usize_to_i64(n: usize, who: &str) -> Result<i64, LuaError> {
    i64::try_from(n).map_err(|_| LuaError::new(format!("{who}: index out of integer range")))
}
