---
summary: Rank or deduplicate strings in one call without building a reusable index.
keywords: [fuzzy matching, near duplicates, text similarity]
---
# `lexical` Native Lua Prelude

Declare `uses: [lexical]` or `uses: [runvil/lexical]`. The read-only global works on UTF-8 strings and contiguous 1-based lists of strings. All functions are synchronous and deterministic. Options go in a final table. Unknown keys and wrong types raise.

Use `fuzzy_match` to find a short label, `bm25` to rank documents and `excerpt` to assemble context. To keep the original document numbers through deduplication, map each hit back through the retained indices.

Declare `docs` as an array of strings and `query` as a string. Pass lists from `args` or `var` directly.

```lua
local docs = args.docs
local kept = lexical.dedup(docs, {return_indices = true})
local unique = {}
for i, index in ipairs(kept) do unique[i] = docs[index] end
local hits = lexical.bm25(args.query, unique, {top_k = 3})
local ids = json.array()
for i, hit in ipairs(hits) do ids[i] = kept[hit.index] end
return json.encode(ids)
```

## Prepare text

- `lexical.normalize(text [, opts])` returns a string. By default `ascii_punct = true` simplifies Unicode punctuation and special spaces and `collapse_ws = true` trims and collapses whitespace. Set `ascii_fold = true` to fold Latin accents or `lowercase = true` for Unicode lowercase.
- `lexical.tokenize(text [, opts])` returns words. Defaults are `lowercase = true`, `ascii_fold = true`, `stopwords = false`, `min_len = 1` and `stem = false`. Length counts Unicode scalar values. Set `stem = true` for English Porter stemming.
- `lexical.chunk(text [, opts])` returns a list of strings. Set one positive integer limit, `max_chars` (default 1200) or `max_words`. Integer `overlap` uses the same unit, starts at zero and must be smaller than the limit.

## Compare short strings

`lexical.similarity(a, b [, opts])` returns a score from 0 to 1. Choose `method` from `"token_dice"` (default), `"jaccard"`, `"jaro_winkler"`, `"levenshtein"` and `"char_dice"`. Also accepts `ascii_fold`, `stopwords`, `min_len` and `stem`.

`lexical.fuzzy_match(query, candidates [, opts])` returns hits with `index` and `score`, highest score first, lower index first on ties. The default `"hybrid"` takes the greater of Jaro-Winkler and token-set ratio. Other methods are `"jaro_winkler"`, `"levenshtein"`, `"token_dice"` and `"token_set"`. Defaults are `ascii_fold = true` and `threshold = 0`. Optional `top_k` limits the hits.

Both functions limit `"jaro_winkler"` and `"levenshtein"` to 4,096 Unicode scalar values per normalized string. A longer comparison raises an error. For `"token_set"` the same limit applies to the strings built by joining distinct tokens with spaces. `"hybrid"` runs both the normalized Jaro-Winkler and token-set comparisons, so both limits apply. `"token_dice"`, `"jaccard"` and `"char_dice"` skip these comparisons.

## Rank and group documents

The following six functions lowercase tokens and accept `ascii_fold` (true), `stem` (false), `stopwords` (true) and `min_len` (2). Unlike standalone tokenization, these defaults drop common English words such as "the" and single letters. For short codes use `{min_len = 1, stopwords = false}`. Thresholds range from 0 to 1 inclusive. Counts and minimum lengths must be positive integers.

### `lexical.bm25(query, docs [, opts])`

Returns hits with `index` and `score` in descending score order, lower index first on ties. Only scores **above** `min_score` (default 0) qualify. No matching tokens means an empty list. Set `top_k` to cap results. BM25 tuning options are `k1` (finite and nonnegative, default 1.5) and `b` (0 to 1, default 0.75).

### `lexical.excerpt(query, text_or_docs [, opts])`

Splits a string into passages (`chunk_chars = 600`, `overlap = 0`) or uses each list item as one passage. Ranks with BM25 (`k1`, `b`, `min_score`), fits passages into `max_chars` (4000 Unicode scalar values, including separators), and joins them in source order. Adjacent passages use `"\n\n"`. Gaps use `separator` (default `"\n\n...\n\n"`). No hits gives `""`.

### Similarity across a collection

These three functions compare TF-IDF vectors by cosine similarity. Equal nonempty vectors score exactly 1, so they match at `threshold = 1`. A document with no surviving tokens scores zero even against an identical copy. At the default thresholds both copies survive deduplication.

- `lexical.similar_pairs(docs [, opts])` returns pairs with `i < j` and `score` at least `threshold` (0.25), highest first. Optional `top_k` limits the list.
- `lexical.cluster(docs [, opts])` returns groups of indices. Defaults are `threshold = 0.28`, `linkage = "complete"` (also `"average"` or `"single"`) and `include_singletons = false`.
- `lexical.dedup(docs [, opts])` keeps each string unless it scores at least `threshold` (0.85) against a previously kept string. Set `return_indices = true` to get original positions.

### `lexical.keywords(input [, opts])`

Returns entries with `term` and `score` for a string or list of strings. Defaults are `top_k = 10` and `bigrams = false`. Enable bigrams for two-word phrases.
