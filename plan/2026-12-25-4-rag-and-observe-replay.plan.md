---
name: Run-local RAG and replay observation
overview: Let a Pack rebuild private state from recorded tool calls. Ship a CPU retrieval Plugin with one worker per index, a journaled Lua API and a Briefer evidence workflow.
todos:
  - id: contract
    content: Exercise Lua calls, replay, cancellation and continuation with a small stateful test Pack.
    status: completed
  - id: observe
    content: Implement observe_replay across the catalog, Rust Pack, Plugin contract, SDK, loader and Harness.
    status: completed
  - id: queue
    content: Implement one bounded FIFO worker per named index and the same mutation protocol on live and replay paths.
    status: completed
  - id: retrieval
    content: Implement chunking, hybrid ranking, filtering, provenance and in-process CPU embeddings.
    status: completed
  - id: assets
    content: Pass the cache directory and download policy from each Host and test anonymous and authenticated Hub downloads, offline reuse and isolation.
    status: completed
  - id: agent
    content: Register the linked Plugin, handle continuation policy and ship validated runtime and model assets.
    status: in_progress
  - id: briefer
    content: Use retrieval in Briefer and verify evidence boundaries against the lexical baseline.
    status: in_progress
  - id: help
    content: Embed RAG in the live help system and test Pack discovery, tool schemas and Lua examples.
    status: completed
  - id: guide
    content: Update the runvil-docs language guide and quick reference, then build and verify the published books.
    status: completed
  - id: release
    content: Require both documentation deliverables, run replay and packaging acceptance tests and verify every affected repository.
    status: in_progress
isProject: false
---

# Run-local RAG and replay observation

## Implementation status

The Plugin ships its own in-memory lexical scorer and loads ONNX Runtime in process for hybrid searches. Windows x64 and Linux x64 passed real CPU tests. A network-disabled Debian container used a read-only model cache. On Windows the Agent recorded a hybrid query, resumed at a live query, then replayed the child without a model or runtime. The same document and passage came back each time.

Briefer keeps lexical retrieval by default. Set `retrieval` to `hybrid` to use the new path. The frozen evidence cases passed, including a paraphrase missed by lexical search. Review representative briefs before changing the default. Verify the release archives and signed macOS application before claiming release support.

**Proposed contract.** A run can collect text under a name and search it from any section or task in that run. Each index has one worker. The journal preserves the calls and their answers. Replay feeds completed mutations to fresh workers while returning the saved answers to the prompt. A live query waits its turn in the same queue. No external database, vector journal, Python process or inference service is involved.

## 1. Lua API

Add `rag` to the prompt's `uses` list. The example assumes the caller has a canonical URL, the body of a fetched page and a proposed fact. Create the index once before spawning research tasks.

```yaml
uses: [web, std, urls, lexical, rag]
```

```lua
rag.create("sources", {
  method = "hybrid",
  chunk_chars = 900,
  overlap = 150
})

local receipt = rag.add("sources", page_text, {
  id = "scout-3-page-1",
  url = canonical_url,
  title = page_title
})

-- Verify a citation against one specific fetch.
local hits = rag.query("sources", fact, {
  id = receipt.id,
  top_k = 3
})
for _, hit in ipairs(hits) do
  print(hit.id, hit.url, hit.chunk, hit.score, hit.text)
end

-- Discover evidence across all tracks.
local passages = rag.query("sources", "Who can replace the CEO?", {top_k = 5})

-- Limit a passage extract to the cited URL.
local excerpt = rag.context("sources", fact, {
  url = canonical_url,
  top_k = 3,
  max_chars = 1900
})
```

| Call | Return value and behavior |
|---|---|
| `rag.create(name [, opts])` | `{name = name}`. Defaults to hybrid, 900 Unicode characters per chunk and 150 overlap. Repeating the same configuration is safe. Reject conflicting options. |
| `rag.add(name, text [, meta])` | `{id = "...", queued = true, seq = 1}`. Accept the complete UTF-8 text and optional string fields `id`, `url`, `title`. Assign a run-local ID if omitted and reuse the recorded ID on replay. Supplying the same ID replaces the whole document in FIFO order. |
| `rag.query(name, question [, opts])` | Ranked array of `{id, url?, title?, chunk, start_char, end_char, text, score}`. Chunk numbers and inclusive Unicode character positions start at 1. Optional exact `id` and `url` filters intersect. Default `top_k` is 5. No matches give an empty array. |
| `rag.context(name, question [, opts])` | Lua helper over one `rag.query`. Select passages by rank within `max_chars` (default 4000, including separators). Merge overlapping spans from the same document in source order, keep gaps and documents visibly separate, return `""` for no hits. Use `rag.query` when citations are required. |
| `rag.remove(name, id)` | `{queued = true, seq = n}`. Removing an absent ID is harmless. |
| `rag.clear(name)` | `{queued = true, seq = n}`. Empty that index in order, keeping its configuration and ID counter. |

Each successful add, remove or clear gets the next `seq` for that index, starting at 1. It orders mutations only. `id` identifies a document. Keep generated IDs disjoint from author-supplied IDs. Require explicit creation. Reject unknown keys, invalid names, blank input, nonpositive limits and overlap outside `0 <= overlap < chunk_chars`. Document bounded sizes and report the offending field and limit. Tool failures raise through the existing Lua error path. A receipt means **accepted**, not **embedded**. No polling, flush, sleep or manual close is needed.

Use a sealed Lua source prelude. Its functions call `tools.call` only when invoked from a block, as supported by [the prelude environment](../crates-engine/runvil-lua/src/prelude.rs). Pass ordinary JSON arguments, with the name in `index`, text in `text`, the question in `query` and options flattened. Keep the whole source in the add arguments so a replay never refetches a page. Tell authors that source text and returned passages persist in the journal even after `clear` or run teardown. Reusing a web result in an add can duplicate that text in the journal. Define the schemas once in the catalog and use `structured_output = true`. For example, these calls are equivalent.

```lua
local hits = rag.query("sources", fact, {url = canonical_url, top_k = 3})
local direct_hits = tools.call("rag/query", {
  index = "sources", query = fact, url = canonical_url, top_k = 3
})
```

The prompt controls offers separately. A section can call `tools.offer("rag/query")` before `models.loop()` to give a model search access. In sections with citation restrictions, keep the call in Lua and supply the filter there. Never automatically offer writes. Treat passages, URLs and titles as untrusted data. Use untrusted tool output for model callers and preserve the existing evidence wrappers for script callers.

## 2. Observe replay once, at the recorded answer

The [journal codec](../crates/runvil-journal/src/history_codec.rs) already saves tool identity, arguments, origin and outcome. [History](../crates/runvil-journal/src/session/history.rs) resolves a recorded answer by provenance. [Dispatch](../crates-harness/harness-runner/src/effect_loop.rs) replays nested file operations, waits for the answer's turn and bypasses the live performer. Keep those semantics. A read-only journal inspection loads no Plugin.

| Catalog tool | `observe_replay` | Live work | Recorded work |
|---|---|---|---|
| `rag/create` | true | Establish index and worker | Restore the same configuration |
| `rag/add` | true | Admit the document and return its ID | Enqueue the recorded document with its saved ID |
| `rag/remove`, `rag/clear` | true | Admit the mutation | Enqueue that mutation |
| `rag/query` | false | Enqueue and await the answer | Return saved hits immediately at their recorded turn |

1. Start with a test Pack that accumulates strings and a second Pack that must never be notified. Record add A, query, add B, then fork into a new query. Make the fresh search function return deliberately different results. The historical query must return the original bytes and trust level, and the new query must see A and B.
2. Add `observe_replay: bool`, default false, to [ToolInfo](../crates/runvil-types/src/tool.rs) and its [SDK mirror](../../runvil-plugin-api/crates/runvil-plugin-sdk/src/tool_info.rs). Keep their definitions synchronized. Preserve the flag in the validated catalog, startup manifest, restore, tool inspection and render merge. Consult the winning catalog entry by real tool ID. A rendered alias, model-provided argument or tool from another Pack cannot opt itself in.
3. Give the run's [Pack](../crates-engine/runvil-plugin/src/pack.rs) a separate `observe_replay` method. Pass a borrowed canonical tool ID, validated arguments, origin and saved outcome (success with output and trust, tool error or dropped). It returns only success or a restoration error. Supply no live file desk, credentials, inference broker or way to replace the answer. Keep it synchronous and bounded to validating and admitting local state. An opted-in Pack lacking an observer must fail closed. Never call the live performer to implement observation.
4. Carry this through [runvil-plugin-api](../../runvil-plugin-api/README.md) as a dedicated verb with borrowed, bounded data, safe SDK dispatch and matching test support. Update the raw mirror, C header, layout fixtures, [loader](../crates-harness/harness-plugin-loader/src/pack.rs), linked and dynamically loaded test Plugins. Follow that repository's contract version rules and align all exact pins and consumers together. Leave Core crate and journal format versions alone.
5. In the Harness retain the matched request only for observed replay calls, keyed by effect ID. Deliver once to the owning run's Pack in the serialized answer path after the recorder accepts the matching answer and before Engine resume or polling new live work. Cover recorded stops that reach `Dropped` through the abort path, including queued calls. Exclude unmatched requests, live calls, unobserved tools and failed comparisons. Do not notify from a future that may be polled repeatedly or from a history scan. Clear pending entries on all exits.
6. An observer failure or panic aborts reconstruction with a contextual error before continuation. Keep the saved result intact. A failed or dropped RAG call never mutates the index. Generic observers can inspect these outcomes. Ensure a fork of a fork delivers each observed completion once per fresh run. No extra journal events or embedding payloads.
7. Keep live dispatch behind completion of the final observer. The [journal cursor](../crates/runvil-journal/src/session.rs) advances inside observation, before the [recorder](../crates/runvil-journal/src/recorder.rs) returns to the Harness. Treat `Session::replayed()` as record progress only. Inject an error in the last observer while a live query is queued. Assert that the run fails and the query never starts, including on a fork.

**Ordering invariant.** A successful live write must correspond to exactly one restorable command. The [SDK's finish step](../../runvil-plugin-api/crates/runvil-plugin-sdk/src/entry/tool.rs) can turn an oversized successful output into an error after the Pack returns. Validate the arguments, bound IDs, serialize the complete receipt and check its encoded size before publishing any mutation. Reserve capacity before returning success. Exercise the real SDK and [loader](../crates-harness/harness-plugin-loader/src/call.rs) with rejected output, stop, panic and cancellation injected at completion. Prove no failed or dropped answer can leave a visible write. If final-poll publication cannot meet this invariant, stage the command and publish at the Harness's accepted-answer boundary before Engine resume. Resolve this in the test Pack before building RAG.

Use an index-local monotonic write sequence in successful receipts to preserve admission order if concurrent completions land out of order. Restore in sequence, buffer out-of-order receipts within run limits and reject gaps before serving live work. Never await a missing earlier receipt inside the observer.

## 3. Give each named index one worker

Implement `crates/plugin-rag` as a linked SDK Plugin with one `runvil/rag` Pack per run. Follow [plugin-lexical](../crates/plugin-lexical/src/lib.rs) for registration and help. Keep the registry of names on the run instance. Concurrent runs, forks and Hosts never share documents. Sections and fanout tasks in the same run share a name, so use separate names or filters for deliberate isolation.

```text
Recorded prefix                       Worker for "sources"
  create                              start empty
  add A     -> observe -> enqueue     embed A
  query X   -> return saved hits      continue indexing
  add B     -> observe -> enqueue     embed B
Live suffix
  query Y   -> enqueue and await      search after A and B -> reply
```

- One OS thread per created index owns its documents, vectors and ranking state. Keep registry locks short. The worker reads one FIFO of mutations and queries. A canceled query drops its reply channel and leaves preceding writes intact.
- Batch consecutive chunks within one document using a fixed batch size, padding rule and attention mask. Encode each query separately. In a local CPU test, pairing a passage with unrelated text changed its INT8 embedding, even with equal token counts. [Dynamic quantization](https://onnxruntime.ai/docs/how-to/quantization.html) can make inference sensitive to batch contents. Test that changing worker timing, adjacent documents or the presence of a replayed query leaves a document's batch composition unchanged. This does not guarantee identical floats across machines.
- A live query waits asynchronously on its own reply. The worker processes every earlier accepted command first. It need not wait for later writes or another index. Parallel tasks have no implied source order. Await writes or join fanout before issuing a dependent query. Do not use the file mutation flag to serialize unrelated operations.
- Bound index count, per-document size, total input bytes, command count, chunks, queued queries and result size. Choose explicit Host defaults and publish them with the schemas. Charge a cumulative mutation budget per run so any accepted prefix fits even when replay outruns every worker. Reserve enough queue capacity for that budget, bound query slots separately and reject excess live input before admission. Never silently evict evidence or make replay success depend on CPU speed.
- Share a lazily initialized tokenizer and bounded inference capacity across workers. Start with one session and a fair queue for inference batches. Cap total inference threads across indexes. Measure contention and idle CPU with [ONNX Runtime thread spinning](https://onnxruntime.ai/docs/performance/tune-performance/threading.html) disabled and enabled before duplicating model weights. Workers never call back into Lua. The Harness never joins a thread or runs inference while polling a tool.
- Store the first asynchronous build failure on the index. A live query reports the cause instead of partial results. Fail subsequent live mutations on a failed index. A worker panic or closed channel must wake waiters. Distinguish an invalid replay command (restoration failure) from unavailable inference assets (saved queries still work). Keep logical admission and worker health separate.
- On run cancellation or Pack drop, signal shutdown independently of the FIFO. Wake parked workers, skip queued work, finish or cancel active inference and release documents. Hand worker handles to a Plugin-owned cleanup task outside the effect loop. [Dropping a join handle detaches the thread](https://doc.rust-lang.org/std/thread/struct.JoinHandle.html). Join every worker and the cleanup task before Plugin unload. A new run gets fresh state even when it reuses the same model session.

## 4. Retrieval and CPU inference

**Ranking.** Support `lexical`, `semantic` and `hybrid`, with hybrid as the default for Briefer. Share existing chunking and BM25 code through a small internal Rust library extracted from [lexical](../crates/plugin-lexical/src/corpus.rs). Keep lexical's existing API and behavior tests. Preserve original source slices, document identity and Unicode start/end offsets. Replacements discard all stale chunks. Split again when a chunk would exceed the model's token window including special tokens. Never truncate away evidence silently.

Apply filters before ranking. Use normalized 384-dimensional vectors and an exact dot-product scan. Combine BM25 and cosine ranks with reciprocal rank fusion, summing `1 / (60 + rank)` for each list containing a chunk, starting at rank 1. Break ties by document ID then source position. Report finite rounded scores in the selected method's units. A similarity score measures retrieval relevance, never truth. A contradictory passage can rank first.

**Runtime.** Use Rust `ort` with explicit dynamic loading, Rust `tokenizers` and the quantized English BGE-small-en-v1.5 ONNX artifact tested in the prototype. Specify the model revision, tokenizer, query formatting, attention mask, token type IDs, CLS pooling and L2 normalization in one checked manifest. Include artifact lengths, hashes, licenses and notices. Use the same model and preprocessing for every write and query within a run. Keep runtime-specific types out of the Engine and Harness.

- Bind one approved absolute runtime path before the first session. Coordinate process-wide initialization across Hosts. Never derive executable paths from a prompt, workspace or journal. Ship native libraries with the Host and cache verified model data separately. Use atomic installation and handle concurrent first use, offline installs, corruption and an interrupted download. No runtime compilation.
- Let the Host authorize provisioning for live use. Replay may use already installed assets to start building immediately. Replay alone must never trigger a download or prompt for credentials. With missing assets, admit replayed writes and park the worker. The first live semantic operation needing inference initiates provisioning before waiting on the FIFO. Signal readiness, failure or shutdown separately so a parked add cannot block the query that wakes it. If provisioning is refused, return a clear live error. Lexical indexes require no ONNX assets. Never silently switch a semantic query to lexical.
- Publish the tested platform matrix. Exercise Windows x64, Debian x64 and macOS 14+ arm64 on native CI or equivalent machines. Verify the Windows C++ runtime, Linux glibc and libstdc++ requirements and macOS signing and library validation. Treat Linux arm64 as pending a native test. Do not promise Intel Mac or musl support from the standard archives. See [Microsoft's release assets](https://github.com/microsoft/onnxruntime/releases/expanded_assets/v1.31.1) and [macOS support change](https://github.com/microsoft/onnxruntime/releases/tag/v1.24.1).
- Reproduce the prototype with a portable release build. Compare standalone packages, cold start, warm latency, queue wait, memory, journal growth and a real multi-track replay. The synthetic four-thread medians were about 76 ms on Windows and 75 ms on Linux for eight 900-character passages. These are reference measurements, not release thresholds. Different runtime versions produced different scores. Historical query answers remain authoritative.

### Host settings and model downloads

The Host chooses the absolute embeddings directory and whether to permit downloads. The RAG Plugin implements the download, verification and cache lookup in Rust. The Host supplies the native runtime with the application. Only model data goes in the cache. No document, query, vector or index file belongs there.

Pass settings under the Plugin name `rag` in [HostBuilder::build_selected](../crates-harness/harness-runner/src/host.rs). Read them in [Plugin::attach_with](../../runvil-plugin-api/crates/runvil-plugin-sdk/src/lib.rs) and carry them through the Host attachment to its runs. Proposed settings for one Host follow.

```json
{
  "rag": {
    "embeddings_dir": "/home/alex/.runvil/embeddings",
    "download_policy": "on_demand"
  }
}
```

- Agent defaults to the user's `~/.runvil/embeddings` resolved by Agent, with an application override. The Plugin never looks up a home directory, assumes a working directory or accepts a location or URL from a prompt, workspace manifest or journal. An embedding Host can provide a different absolute path. Empty settings allow help and lexical operations. Without a configured directory, return a configuration error on live semantic use. Never silently choose a fallback.
- Support `on_demand` and `cache_only`. An omitted policy means `cache_only`. Agent selects `on_demand` for normal online use and `cache_only` for offline use. Check, discovery, help and replay never initiate a download, even under an online Host. On a cold live semantic add start asynchronous provisioning so it overlaps research. A live query can also initiate provisioning for parked replay work. Report a missing or invalid offline asset with its model identity and remedy.
- Use the public [Xenova/bge-small-en-v1.5 conversion](https://huggingface.co/Xenova/bge-small-en-v1.5/tree/main) on Hugging Face. Pin a [full commit revision](https://huggingface.co/docs/huggingface_hub/en/guides/download) and both SHA-256 digests in the shipped manifest. Fetch only `onnx/model_quantized.onnx` and `tokenizer.json` with a Rust HTTP client. Never send prompts or indexed text to the Hub.
- Resolve the optional credential and URL through [runvil-keys](../crates-client/runvil-keys/README.md#hugging-face-hub). Use `ResolvedSecrets::huggingface` from the Host's startup snapshot. Supply the approved Hub root and optional bearer token through the trusted Plugin credential channel, never the public attachment settings, journal, prompt or logs. Register secrets with the Host redactor. Every trusted Plugin receiving the startup document can read it. Never have the RAG Plugin consult ambient tokens or pick a fallback destination on an invalid override.
- Allow anonymous public downloads. If a token is configured for the selected Hub, attach it only to requests under that approved root. Preserve mirror path prefixes, require HTTPS except for loopback fixtures, and strip authorization before redirects leave that root. Test anonymous access, a local authenticated mirror, rejected credentials, rate limits, redirection to a separate file server and overrides that must withhold the old token. Verify the same pinned content regardless of origin.
- Under the supplied directory, use `bge-small-en-v1.5-int8/<revision>/` for the verified pair. Coordinate first use across threads and processes, recheck after locking, stream to a temporary directory under the same root, enforce size and digest checks, then publish atomically. Reuse a verified installation without contacting the Hub. Test concurrent first use, interrupted downloads, corrupted files, rate limiting and read-only preinstalled caches. Use a local HTTP fixture for automated download tests.
- Wire the same application policy into [default and workspace Hosts](../../runvil-agent/crates/agent-host/src/runner/workspace.rs) and [other Agent construction paths](../../runvil-agent/crates/agent-host/src/runner/plugin_sets.rs). Preserve the full set of enabled Plugins and existing MCP settings when selecting attachments. Include effective policy and path in Host reuse decisions. Hosts sharing a Plugin instance must not borrow another Host's cache, loaded model or download permission. Keep physical cache locations out of the journal's portable identity.

## 5. Enable continuation in Agent

Register the linked Plugin in [Agent's Plugin sets](../../runvil-agent/crates/agent-host/src/runner/plugin_sets.rs) for every supported launch path. Add Host policy for assets and resource limits. Make help, checking and catalog discovery work without inference. Update [the continuation guard](../../runvil-agent/crates/agent-host/src/runner/live/continuation.rs) and the live tool and render checks together.

Agent currently blocks a whole Plugin slot when a replayed call or render may have left private state behind. Keep RAG out of the stateless list. Initially recognize only the approved linked RAG implementation by winning slot. Its render and query are read-only, every mutation is observed and an incomplete restore blocks live access. Prove this classification against the installed catalog. Do not exempt a shadowing Plugin, an unrelated sibling Pack or every Plugin that sets one flag. Keep existing refusals for other stateful Plugins. Pure inspection must work without loading any Plugin.

## 6. Integrate Briefer without weakening citations

Use [Briefer](../../tools-public/runvil/briefer.md) as the first consumer. Create `sources` in Research before `tasks.fanout`. In `M.offer_web`, index successful fetched page bodies once per fetch, with the canonical returned URL. Keep the returned IDs with that invocation's source records. Do not index fetch errors as evidence or turn a search snippet into a full page.

- In Scout and the editor's `supplement`, keep the existing URL checks and restrict evidence retrieval to the specific source records visible to that caller. Use the saved fetch ID, including for repeated URLs. Preserve the existing page and snippet result shapes, passage boundaries and character budgets. Keep snippets distinct and preserve the lexical path for sources without indexed pages.
- After fanout, let the editor search across tracks for overlooked and contrary evidence. Discovery supplies leads. A lead still passes through the existing evidence registration and audit before citation. Never infer support, independent corroboration or a new citation solely from a hit.
- Compare against frozen pages and reviewed passages, including paraphrases, conflicting dates, exact numbers, similar entities, duplicate sources, redirections and contradictory claims. Record where retrieval helps and where it fails. Keep the existing workflow available until the evidence review passes.

## 7. Ship both documentation updates

Update live help and the `runvil-docs` repository alongside the corresponding behavior changes. Both are required for release. Use the same working example in both places so a reader can follow it from index creation through a query in a later section.

### Live help in Runvil Core and Agent

- Write `docs/plugin-rag.md` for the Lua prelude and embed it through `PackInfo::help` as [lexical does](../crates/plugin-lexical/src/lib.rs). Cover all six Lua functions, defaults, receipts, hit fields, errors and a minimal cross-section example. Identify `rag.context` as a Lua helper over `rag/query`.
- Add authoring notes under `docs/tools/` for the five catalog tools and wire them into their tool definitions. Let [Host help](../crates-harness/harness-runner/src/help.rs) generate schemas from the installed catalog. Update [language help](../docs/language.md) and [tool help](../docs/engine/tools.md) for discovery, script calls and offering only search to a model.
- Test the installed help index, `rag`, `runvil/rag` and each `rag/<tool>` scope through Host and Agent. Check that help works offline before any model download or worker startup. Verify generated schemas against the catalog and execute the Lua examples through the Harness.

### Language guide in runvil-docs

- Hand-edit [Tools](../../runvil-docs/src/language/12-tools.md) to introduce the Pack, add a worked RAG example and explain the difference between `rag.*`, `tools.call` and `tools.offer`. Update the [quick reference](../../runvil-docs/src/language/17-quick-reference.md) with all six signatures, defaults and return shapes.
- Explain the flat, run-wide namespace in [How a prompt runs](../../runvil-docs/src/language/04-how-a-prompt-runs.md). Show a named index shared across sections and linked prompts, isolated between runs and reconstructed independently on resume or fork. Explain which calls use `observe_replay`, which answers come from the journal, and why clearing an index leaves recorded source text in the journal.
- Connect [Web fetch and search](../../runvil-docs/src/language/13-web-fetch-and-search.md) and [Fanout](../../runvil-docs/src/language/14-fanout.md) with a Briefer example. Create before fanout, add fetched pages in Scouts, join before searching across tracks and filter by fetch ID for a citation. Explain queue admission, the live query barrier, asynchronous errors, offline model requirements and the lexical option.
- Follow [the guide's contribution rules](../../runvil-docs/CONTRIBUTING.md). Add the RAG Pack reference to the explicit list in [the site assembler](../../runvil/guide/build.py). From the sibling `runvil` checkout run `python3 -m unittest discover -s guide -v` and `python3 guide/build.py --books-only`. Inspect navigation, cross-links, code fences and rendered examples in the language guide and Pack reference. Keep generated HTML out of `runvil-docs/src`.

Both live help and the language guide must explain Agent's default cache path, the Host override, the optional first-use download (about 35 MB), offline preinstallation and which data persists after a run. Show how to configure a Hub mirror or optional read token with `runvil auth --focus hf`, `HF_TOKEN` and `HF_ENDPOINT`. Include the [credentials console regression test](../../runvil-agent/CONTRIBUTING.md#test-the-credentials-console) whenever the provider catalog changes.

## 8. Acceptance and rollout

| Exercise | Required result |
|---|---|
| Lua and catalog | Run every help example through the Harness. Script, static and dynamic model calls use the same tool identity. A rendered alias cannot change the replay flag. |
| Live help | Host and Agent discover the Pack and all five tools offline. Help matches the installed schemas and describes the Lua-only helper. |
| runvil-docs | The hand-edited language chapters and quick reference ship with the feature. Both books build, the RAG reference is reachable and the shared example produces the same results as live help on the same fixture. |
| Offline replay | Record a query, change the test embedder and remove assets. Replaying the recorded prefix makes no live query, network request or tool call. Returned bytes, errors, trust and parent journal stay unchanged. |
| Replay under load | Pause a test worker behind a latch. Historical answers still advance. The first live query waits. Release the latch and verify exact IDs after add, replace, remove and clear. An independent index remains usable. |
| Missing assets | Resume with an add parked before the first live query. Test authorized provisioning, offline refusal and cancellation independently. Each case finishes without a queue deadlock. Unload with pending work leaves no worker alive. |
| Cutoffs and ordering | Exercise resume, edited fork, fork of a fork, rejected prefix, stop, dropped call, failure, unanswered effect at cutoff and reversed parallel completions. No lost, duplicated, premature or unacknowledged mutation. Preserve nested file replay. |
| Faults and isolation | Inject full budgets, worker panic, invalid receipt, missing library, corrupt model and canceled wait. Verify clear errors, no partial query, bounded memory, no leaked worker and no state across runs. |
| Agent policy | A reconstructed RAG Pack can render and query live. A skipped unrelated stateful Plugin remains blocked. Inspect a journal without Plugins. |
| Deployment and evidence | Run with networking disabled and Python absent after provisioning. Verify source attribution and evidence limits on the Briefer fixtures. Exercise the real signed Mac distribution before claiming support. |

Land the observer with a small test Pack first. Then prove the queue and Lua contract with a controllable fake embedder, integrate real CPU inference, enable Agent continuation, and finally migrate Briefer. Keep the test suite independent of model downloads. Run separate provisioned smoke tests for native artifacts.

Complete both documentation tasks in section 7, plus the affected decisions, journal README, SDK examples, Agent guide and prompt. Regenerate facade listings and run the [Core verification commands](../AGENTS.md#verification), SDK contract and consumer tests, Agent integration tests and prompt checks. Record actual platforms exercised and unresolved release issues before marking the corresponding tasks complete.
