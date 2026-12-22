# `lexical` Native Lua Prelude

Declare `uses: [lexical]` (or `uses: [runvil/lexical]`) in frontmatter to install the read-only global `lexical` table in every section VM.

All 11 functions are pure, synchronous, deterministic, and stateless over UTF-8 strings and 1-based contiguous Lua string sequences. Unknown option keys or wrong types raise a Lua error.

## Shared IR Tokenization Options

The corpus functions (`bm25`, `excerpt`, `similar_pairs`, `cluster`, `dedup`, `keywords`) accept these shared tokenization options (IR defaults: `stopwords = true`, `ascii_fold = true`, `min_len = 2`, `stem = false`):

- `stopwords` (bool): drop common English stopwords.
- `ascii_fold` (bool): fold Latin diacritics to ASCII base letters.
- `min_len` (integer >= 1): minimum token length in Unicode scalar values.
- `stem` (bool): apply Porter English stemming.

## Functions

### `lexical.normalize(text [, opts]) -> string`

Normalizes Unicode text.

- `opts.ascii_punct` (bool, default `true`): convert Unicode dashes, curly quotes, ellipsis, NBSP, and zero-width characters to plain ASCII.
- `opts.ascii_fold` (bool, default `false`): fold Latin diacritics to ASCII base letters.
- `opts.collapse_ws` (bool, default `true`): collapse whitespace runs into a single ASCII space and trim outer whitespace.
- `opts.lowercase` (bool, default `false`): Unicode case-fold to lowercase.

### `lexical.tokenize(text [, opts]) -> string[]`

Splits `text` into word tokens.

- `opts.lowercase` (bool, default `true`)
- `opts.ascii_fold` (bool, default `true`)
- `opts.stopwords` (bool, default `false`)
- `opts.min_len` (integer >= 1, default `1`)
- `opts.stem` (bool, default `false`)

### `lexical.similarity(a, b [, opts]) -> number`

Returns a similarity score in `[0.0, 1.0]`.

- `opts.method` (string, default `"token_dice"`): `"token_dice"`, `"jaccard"`, `"jaro_winkler"`, `"levenshtein"`, or `"char_dice"`.
- Also accepts `ascii_fold`, `stopwords`, `min_len`, `stem`.
- Note: `"levenshtein"` caps inputs at 4,096 Unicode scalar values.

### `lexical.fuzzy_match(query, candidates [, opts]) -> { { index, score }, ... }`

Ranks `candidates` (string[]) against `query` in descending score order (1-based `index`, tie-broken by lower `index`).

- `opts.method` (string, default `"hybrid"`): `"hybrid"` (max of Jaro-Winkler and token-set ratio), `"jaro_winkler"`, `"levenshtein"`, `"token_dice"`, or `"token_set"`.
- `opts.threshold` (number in `[0.0, 1.0]`, default `0.0`): drop hits below threshold.
- `opts.top_k` (integer >= 1, optional): keep at most `top_k` hits.
- `opts.ascii_fold` (bool, default `true`).

### `lexical.chunk(text [, opts]) -> string[]`

Splits `text` into chunks with optional overlap.

- `opts.max_chars` (integer >= 1, default `1200` when neither cap is given): character-budget chunking.
- `opts.max_words` (integer >= 1): word-budget chunking (mutually exclusive with `max_chars`).
- `opts.overlap` (integer >= 0, default `0`, must be `<` chunk limit): overlap in the same unit as the limit.

### `lexical.bm25(query, docs [, opts]) -> { { index, score }, ... }`

Ranks `docs` (string[]) using Okapi BM25 in descending score order (1-based `index`).

- `opts.k1` (number >= 0.0, default `1.5`)
- `opts.b` (number in `[0.0, 1.0]`, default `0.75`)
- `opts.top_k` (integer >= 1, optional)
- `opts.min_score` (number >= 0.0, default `0.0`)
- Plus shared IR tokenization options.

### `lexical.excerpt(query, text_or_docs [, opts]) -> string`

Extracts query-focused excerpts ranked by BM25 and joined in original document order up to `max_chars`. `text_or_docs` may be a single string or a string[].

- `opts.max_chars` (integer >= 1, default `4000`)
- `opts.chunk_chars` (integer >= 1, default `600`)
- `opts.overlap` (integer >= 0, default `0`, must be `< chunk_chars`)
- `opts.separator` (string, default `"\n\n...\n\n"`)
- Plus `k1`, `b`, `min_score`, and shared IR tokenization options.

### `lexical.similar_pairs(docs [, opts]) -> { { i, j, score }, ... }`

Computes unit-normalized TF-IDF cosine similarity for all pairs `i < j` (1-based) meeting `threshold`, sorted by descending `score`.

- `opts.threshold` (number in `[0.0, 1.0]`, default `0.25`)
- `opts.top_k` (integer >= 1, optional)
- Plus shared IR tokenization options.

### `lexical.cluster(docs [, opts]) -> integer[][]`

Agglomeratively clusters `docs` by TF-IDF cosine similarity, returning groups of 1-based document indices.

- `opts.threshold` (number in `[0.0, 1.0]`, default `0.28`)
- `opts.linkage` (string, default `"complete"`): `"complete"`, `"average"`, or `"single"`.
- `opts.include_singletons` (bool, default `false`): include 1-element clusters.
- Plus shared IR tokenization options.

### `lexical.dedup(docs [, opts]) -> string[] | integer[]`

Greedily removes near-duplicate documents whose TF-IDF cosine similarity with an earlier kept document meets `threshold`.

- `opts.threshold` (number in `[0.0, 1.0]`, default `0.85`)
- `opts.return_indices` (bool, default `false`): return 1-based kept indices instead of document strings.
- Plus shared IR tokenization options.

### `lexical.keywords(input [, opts]) -> { { term, score }, ... }`

Extracts top-scoring keywords from a single string or string[].

- `opts.top_k` (integer >= 1, default `10`)
- `opts.bigrams` (bool, default `false`): include two-word bigrams.
- Plus shared IR tokenization options.

## Example

```lua
local chunks = lexical.chunk(var.document, { max_chars = 800, overlap = 100 })
local hits = lexical.bm25(args.query, chunks, { top_k = 3, stem = true })
local top = {}
for _, hit in ipairs(hits) do
  top[#top + 1] = chunks[hit.index]
end
var.context = table.concat(top, "\n\n---\n\n")
```
