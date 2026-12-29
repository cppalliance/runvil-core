//! End-to-end Harness integration tests exercising `runvil/lexical` through
//! real Runvil prompts and Lua 5.5 section VMs.

use std::future::ready;
use std::sync::Arc;
use std::time::Duration;

use plugin_lexical::Lexical;
use runvil_context::OfflineBroker;
use runvil_harness::harness::{FindTextPrompt, MemoryRecorder, Timer};
use runvil_harness::{Harness, Host, PluginSet, RunSetup};
use runvil_types::BoxFuture;

struct InstantTimer;

impl Timer for InstantTimer {
    fn sleep(&self, _duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(ready(()))
    }
}

async fn run_prompt(source: &str) -> String {
    run_with_args(source, "{}").await
}

async fn run_with_args(source: &str, args: &str) -> String {
    let (plugins, reports) = PluginSet::builder()
        .with_plugin(runvil_plugin_sdk::entry::<Lexical>)
        .build();
    assert!(
        reports.iter().all(|r| r.failures().is_empty()),
        "plugin load failed: {reports:?}"
    );
    drop(reports);
    let host = Host::from_plugins(plugins)
        .with_prompts(FindTextPrompt::new("prompt.md", source))
        .build();
    let prompt = match host.parse("prompt.md") {
        Ok(prompt) => prompt,
        Err(err) => panic!("prompt parses: {err}"),
    };
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(OfflineBroker),
        Arc::new(InstantTimer),
    )
    .args(args);
    let report = match Harness::new(Arc::clone(&host), prompt, setup).run().await {
        Ok(report) => report,
        Err(err) => panic!("run finishes: {err}"),
    };
    match report.result {
        Ok(text) => text,
        Err(err) => panic!("run succeeds: {err}"),
    }
}

#[tokio::test]
async fn native_lists_accept_args_and_var_without_copying() {
    let source = r#"---
name: lists
description: Compare native access to string sequences
runvil: 0
uses: [lexical]
args:
  type: object
  properties:
    docs: {type: array, items: {type: string}}
  required: [docs]
---

## Run

```lua
var.docs = args.docs
local docs = {"green", "blue"}
for _, list in ipairs({args.docs, var.docs}) do
  for _, name in ipairs({"bm25", "fuzzy_match", "excerpt"}) do
    local f = lexical[name]
    assert(json.encode(f("green", list)) == json.encode(f("green", docs)), name)
  end
  for _, name in ipairs({"dedup", "similar_pairs", "cluster", "keywords"}) do
    local f = lexical[name]
    assert(json.encode(f(list)) == json.encode(f(docs)), name)
  end
end
return "ok"
```
"#;
    assert_eq!(
        run_with_args(source, r#"{"docs":["green","blue"]}"#).await,
        "ok"
    );
}

#[tokio::test]
async fn lexical_is_absent_unless_declared_under_uses() {
    let source = "\
---
name: no-lexical
description: Verifies lexical is only installed when declared
runvil: 0
---

## Run

```lua
assert(lexical == nil, 'lexical must not be installed without uses: [lexical]')
return 'absent'
```
";
    assert_eq!(run_prompt(source).await, "absent");
}

#[tokio::test]
async fn lexical_table_is_sealed_and_pack_has_no_tools() {
    let source = "\
---
name: sealed-lexical
description: Verifies sealed read-only lexical table and zero catalog tools
runvil: 0
uses: [lexical]
---

## Run

```lua
assert(type(lexical) == 'table')
assert(#tools.packs.get('lexical').tools == 0)
local ok = pcall(function() lexical.extra = 1 end)
assert(not ok, 'lexical table must be sealed')
return 'sealed'
```
";
    assert_eq!(run_prompt(source).await, "sealed");
}

#[tokio::test]
async fn all_eleven_lexical_functions_work_end_to_end() {
    let source = "\
---
name: lexical-full
description: Exercises all eleven lexical prelude functions in Lua 5.5
runvil: 0
uses: [lexical]
---

## Run

```lua
-- 1. normalize
local norm = lexical.normalize('  “The C++ Alliance”\u{2014}René\u{2013}2026\u{2026}  ', { ascii_fold = true })
assert(norm == '\"The C++ Alliance\" - Rene-2026...', norm)

-- 2. tokenize
local toks = lexical.tokenize('IRS Form 990-PF for René in Búzios!', { stopwords = true, min_len = 2 })
assert(json.encode(toks) == '[\"irs\",\"form\",\"990\",\"pf\",\"rene\",\"buzios\"]', json.encode(toks))
local stemmed = lexical.tokenize('organizations funding compilers', { stem = true })
assert(stemmed[1] == 'organ' and stemmed[2] == 'fund' and stemmed[3] == 'compil')

-- 3. similarity
local sim_dice = lexical.similarity('The C++ Alliance, Inc.', 'The C Plus Alliance Inc')
assert(sim_dice > 0.6 and sim_dice < 1.0)
local sim_jw = lexical.similarity('Blomberg', 'Bloomberg', { method = 'jaro_winkler' })
assert(sim_jw > 0.9)
assert(lexical.similarity('', '', { method = 'levenshtein' }) == 1.0)
assert(lexical.similarity('', '', { method = 'token_dice' }) == 0.0)

-- 4. fuzzy_match
local fhits = lexical.fuzzy_match('René F. Rivera', {
  'Harry Bott',
  'René Ferdinand Rivera Morell',
  'Jon Kalb',
  'Rene F. Rivera',
}, { threshold = 0.7, top_k = 2 })
assert(#fhits == 2 and fhits[1].index == 4 and fhits[2].index == 2)

-- 5. chunk
assert(json.encode(lexical.chunk('   ')) == '[]')
local chunks = lexical.chunk('First sentence here. Second sentence here.\\n\\nThird paragraph starts now.', { max_chars = 45 })
assert(#chunks == 2, tostring(#chunks))

-- 6. bm25
local bhits = lexical.bm25('990-PF Louis Tatta compensation', {
  'IRS Form 990-PF reports $5.83 million revenue in FY2025.',
  'IRS Form 990-PF reports $150,771 compensation for Louis Tatta.',
})
assert(#bhits == 2 and bhits[1].index == 2 and bhits[1].score > bhits[2].score)

-- 7. excerpt
local ex = lexical.excerpt('Edison Design Group Apache compiler', {
  'Edison Design Group builds C++ compiler front ends.',
  'Cafeteria lunch menu features soup and salad.',
  'Edison Design Group released its compiler under Apache 2.0 with LLVM exceptions.',
}, { max_chars = 300 })
assert(ex:find('...', 1, true) ~= nil, ex)
assert(ex:find('Cafeteria', 1, true) == nil, ex)

-- 8. similar_pairs & 9. cluster (evidence dedup scenario)
local evidence = {
  'The C++ Alliance (EIN 82-2439331) obtained 501(c)(3) status in September 2019 and files IRS Form 990-PF.',
  'Edison Design Group open-sourced its C++ compiler front end under Apache 2.0 on September 30, 2026 with John Spicer chairing the FSC.',
  'IRS Form 990-PF filings for EIN 82-2439331 show The C++ Alliance files as a private operating foundation since September 2019.',
  'On September 30, 2026 Edison Design Group released its C++ compiler front end under Apache 2.0 naming John Spicer FSC chair.',
  'JetBrains State of C++ 2025 survey ranked Boost first among third-party libraries at 32 percent usage.',
}
local pairs_found = lexical.similar_pairs(evidence, { threshold = 0.25 })
assert(#pairs_found >= 2)
local clusters = lexical.cluster(evidence, { threshold = 0.25, linkage = 'complete' })
assert(json.encode(clusters) == '[[1,3],[2,4]]', json.encode(clusters))

-- 10. dedup
local kept_idx = lexical.dedup({
  'Bloomberg Terminal pricing rose to $28,000 per year.',
  'SEC fined Bloomberg Finance $5 million.',
  'Bloomberg Terminal pricing rose to $28,000 per year!',
}, { threshold = 0.85, return_indices = true })
assert(json.encode(kept_idx) == '[1,2]', json.encode(kept_idx))
local kept_docs = lexical.dedup({ 'alpha beta', 'alpha beta' }, { threshold = 0.9 })
assert(#kept_docs == 1 and kept_docs[1] == 'alpha beta')

-- 11. keywords
local kw = lexical.keywords(evidence, { top_k = 3, bigrams = true })
assert(#kw == 3 and type(kw[1].term) == 'string' and kw[1].score > 0)

return 'all-ok'
```
";
    assert_eq!(run_prompt(source).await, "all-ok");
}

#[tokio::test]
async fn strict_error_contracts_raise_prefixed_lua_errors() {
    let source = "\
---
name: lexical-errors
description: Verifies strict type, option, hole, and numeric validation
runvil: 0
uses: [lexical]
---

## Run

```lua
local function expect_err(fn, prefix)
  local ok, err = pcall(fn)
  assert(not ok, 'expected error for ' .. prefix)
  local msg = tostring(err)
  assert(msg:find(prefix, 1, true) ~= nil, 'expected ' .. prefix .. ', got: ' .. msg)
end

expect_err(function() lexical.normalize(123) end, 'lexical.normalize:')
expect_err(function() lexical.normalize('x', { nope = true }) end, 'lexical.normalize:')
expect_err(function() lexical.tokenize('x', { min_len = 0 }) end, 'lexical.tokenize:')
expect_err(function() lexical.similarity('a', 'b', { method = 'bogus' }) end, 'lexical.similarity:')
expect_err(function() lexical.chunk('x', { max_chars = 10, max_words = 5 }) end, 'lexical.chunk:')
expect_err(function() lexical.chunk('x', { max_chars = 10, overlap = 10 }) end, 'lexical.chunk:')
expect_err(function() lexical.bm25('q', { [1] = 'a', [3] = 'b' }) end, 'lexical.bm25:')
expect_err(function() lexical.bm25('q', { 'a' }, { b = 1.5 }) end, 'lexical.bm25:')
expect_err(function() lexical.bm25('q', { 'a' }, { k1 = 0/0 }) end, 'lexical.bm25:')
expect_err(function() lexical.similar_pairs({ 'a' }, { threshold = 2.0 }) end, 'lexical.similar_pairs:')
expect_err(function() lexical.cluster({ 'a' }, { linkage = 'ward' }) end, 'lexical.cluster:')
expect_err(function() lexical.excerpt('q', 42) end, 'lexical.excerpt:')
expect_err(function() lexical.keywords(false) end, 'lexical.keywords:')

return 'errors-ok'
```
";
    assert_eq!(run_prompt(source).await, "errors-ok");
}
