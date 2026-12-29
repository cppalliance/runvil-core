---
name: Share Runvil Conversation Context
overview: Give the engine and standalone Rust hosts one conversation representation, borrowed inference views and the full compaction system. Remove history payload copies from the shared inference path and verify Assistant compatibility from core.
todos:
  - id: boundary
    content: Capture behavior and copy baselines, document the runvil-types scope and inventory all context responsibilities.
    status: pending
  - id: migrate-types
    content: Move all context-owned behavior from runvil-types into runvil-context with its callers, tests and documentation.
    status: pending
  - id: records
    content: Build shared records, snapshot ownership and a single validated projection.
    status: pending
  - id: context
    content: Extract admission, usage anchors and automatic compaction from the append-only engine.
    status: pending
  - id: economics
    content: Centralize model token budgets, usage accounting, tool reply allowances, pacing estimates and journal totals.
    status: pending
  - id: transport
    content: Write all four provider JSON formats directly from borrowed views for broker and direct calls.
    status: pending
  - id: buffers
    content: Recycle one idle request buffer per endpoint client and expire it after 30 seconds.
    status: pending
  - id: engine
    content: Back the existing Lua context, scheduler, harness and prefix logging with shared snapshots.
    status: pending
  - id: standalone
    content: Exercise Assistant turn, checkpoint and recovery semantics in a standalone Rust host.
    status: pending
  - id: verify
    content: Verify wire parity, payload sharing and fresh database round trips.
    status: pending
isProject: false
---

# One conversation for Runvil

## Starting point
Checked against runvil-core at 14cab95b. The Lua simplification and Lean pause landed in 51ee8a89. Tool discovery now lives in `runvil-tools`. This refactor changes the Rust implementation behind the [existing Lua contract](runvil-core/docs/engine/messages.md).

```lua
context:system("Answer concisely.")
context:user(prose)
return models.loop()
```

Preserve the three append methods, including `context:assistant(content)`. Each accepts exactly one argument, returns no values and fails atomically. System instructions precede dialogue. During the loop only the engine can append, including when an adhoc handler runs. Restore author access on return or caught failure. A new section resets history but preserves the task inbox. Keep final visible answers, stop-tool behavior and independent `models.infer` calls unchanged.

**Clean break for Rust and storage.** Replace the owned `Message` API throughout core. Migrate callers directly rather than adding adapters, aliases or parallel entry points. Design persisted records for the new representation. Use fresh databases and journals; skip migrations, old-format readers and historical replay support. Existing databases are left untouched. Preserve the current Lua contract and provider wire behavior. Keep frozen tools, Lua guards and task lifecycle outside the context crate.

## What a host writes
Today [Assistant](runvil-assistant/crates/assistant-chat/src/turn.rs) copies `messages[..sent].to_vec()` for the anchor. The [engine](runvil-core/crates-engine/runvil-runtime/src/execute/scheduler/chat.rs) builds `list.project()`, clones it for the anchor and copies it again for the previous send. Instead, prepare one immutable snapshot and reuse it for admission, inference and follow-up. Example host code, with the host supplying tool review, deployment identity and summary inference:

```rust
let mut turn = committed.clone();
turn.push(Record::user(question))?;
let sent = turn.project()?;
let budget = TokenBudget::new(info, options.max_tokens);
sent.precheck(&deployment, budget, None)?;
let response = model.infer(&sent).tools(offers).await?;
let anchor = sent.anchor(&deployment, &response);
let per_reply = budget.tool_reply_bytes(&sent, &response);
let replies = review_and_run(response.pending_calls(), per_reply).await?;
turn.append_exchange(&response, replies)?;
let next = turn.project()?;
let admission = next.admission(&deployment, budget, anchor.as_ref());
```

For proactive compaction, input overflow or a provider rejection, the host can reduce the same snapshot. Only the summary branch needs inference:

```rust
let rewrite = match next.compact(budget) {
    Compaction::Unchanged => return handle_no_progress(admission),
    Compaction::Rewrite(rewrite) => rewrite,
    Compaction::Summarize(plan) => {
        let text = summarize(plan.prompt()).await?;
        plan.finish(&text)?
    }
};
turn.apply(rewrite)?;
```

## Ownership and copy contract
- Combine the [Codex envelope and snapshot](codex/codex-rs/core/src/context_manager/history.rs) with [Runvil's shared records](runvil-core/crates-engine/runvil-lua/src/messages.rs). Privately store `Arc<Vec<Record>>` where each `Record` is a small immutable shared handle. Snapshot and projection clones share the root. Editing a shared root copies handles only; an unshared append stays in place. Never detach the root for read-only normalization.
- Each record has one authoritative inference payload. Store authored fragments, exact input items or original model output as alternatives. Derive visible content and calls by borrowing. Keep local call aliases and the generated summary marker separate from provider replay data. The [summary planner](runvil-core/crates-engine/runvil-lua/src/compactors/prompt.rs) reads `meta.summary` today. Use a typed internal marker for this purpose rather than offering a general metadata setter.
- Decode provider replies directly into immutable shared items. Use those same items in response records, anchors and history. A `Projection` owns a cheap snapshot and validation indexes. Each traversal borrows from it. Effects own the snapshot across suspension; iterators never borrow a live Lua list.
- **Invariant:** appending, projecting, measuring, anchoring, comparing, dispatching, retrying and compacting must never deep-copy unchanged inference payloads on the shared path. Allow handle arrays, indexes, genuinely changed content, bounded summary prompts, the final Lua return string, explicitly requested exports, checkpoint bytes and final wire bytes. An edited field does not justify copying its siblings.
- Make ordinary cloning shallow by construction. Keep payload owners private and non-`Clone`; implement `Clone` on handles only. Move owned protocol values in once. Never apply `Arc::make_mut` to a payload or an array of owned messages. For partial rewrites share unchanged blocks and argument subtrees or represent a sparse edit over immutable data. Check when replaced data can be released so compaction does not retain an entire obsolete conversation.
- Give readers opaque borrowed views. Serialize exports directly from those views. A Rust caller can always copy visible bytes intentionally; the enforceable guarantee is that the shared representation and normal operations cannot implicitly duplicate the payload.

## Proposed public Rust declarations
Key signatures, with opaque types and standard derives abbreviated. `Conversation`, `Projection` and `Record` clone by sharing. The public inspection split is read-only; construction validates the fields that belong together. Use the existing `runvil_types::Error` directly for record, exchange and projection errors.

```rust
use std::num::NonZeroU32;
use runvil_types::{Error, MessageRole, ModelDescriptor, ModelId, TokenUsage, ToolReply};

// SharedItem and InferenceResponse are defined here in runvil-context.

#[derive(Clone, Copy, Debug)]
pub struct TokenBudget { /* private */ }

impl TokenBudget {
    pub fn new(model: &ModelDescriptor, max_tokens: Option<NonZeroU32>) -> Self;
    pub fn output_reserve(self) -> u32;
    pub fn input_limit(self) -> Option<u32>;
    pub fn remaining(self, used: u64) -> Option<u64>;
    pub fn tool_reply_bytes(self, sent: &Projection, reply: &InferenceResponse) -> usize;
}

pub fn estimate_wire_tokens(body_bytes: usize) -> u64;
pub fn uncached_prompt_tokens(usage: &TokenUsage) -> u32;

#[derive(Default, Debug)]
pub struct TokenTotals { /* counters with read-only accessors */ }

impl TokenTotals {
    pub fn record(&mut self, usage: &TokenUsage);
    pub fn cached_percent(&self) -> f64;
}

impl Conversation {
    pub fn records(&self) -> &[Record];
    pub fn push(&mut self, record: Record) -> Result<(), Error>;
    pub fn append_exchange(&mut self, response: &InferenceResponse,
                           replies: Vec<ToolReply>) -> Result<(), Error>;
    pub fn project(&self) -> Result<Projection, Error>;
    pub fn apply(&mut self, rewrite: Rewrite) -> Result<(), StaleRewrite>;
}

impl Record {
    pub fn user(text: impl Into<String>) -> Self;
    pub fn exact(item: SharedItem) -> Result<Self, Error>;
    pub fn authored(fragment: Authored) -> Result<Self, Error>;
    pub fn inference(&self) -> InferenceRef<'_>;
    pub fn is_summary(&self) -> bool;
}

pub enum Authored {
    System(MessageContent),
    User(MessageContent),
    Assistant(MessageContent),
}

pub enum InferenceRef<'a> {
    Authored(FragmentView<'a>),
    Exact(MessageView<'a>),
    Output(OutputView<'a>),
}

impl<'a> MessageView<'a> {
    pub fn role(&self) -> MessageRole;
    pub fn blocks(&self) -> impl Iterator<Item = BlockView<'a>> + '_;
    pub fn replay(&self) -> Option<ReplayView<'a>>;
}

impl<'a> BlockView<'a> {
    pub fn kind(&self) -> BlockKindView<'a>;
    pub fn replay(&self) -> Option<ReplayView<'a>>;
}

impl<'a> TextView<'a> {
    pub fn fragments(&self) -> impl Iterator<Item = &'a str> + '_;
}

impl Projection {
    pub fn messages(&self) -> impl Iterator<Item = MessageView<'_>> + '_;
    pub fn estimate_tokens(&self) -> u64;
    pub fn anchor(&self, deployment: &ModelId,
                  response: &InferenceResponse) -> Option<UsageAnchor>;
    pub fn precheck(&self, deployment: &ModelId, budget: TokenBudget,
                    anchor: Option<&UsageAnchor>) -> Result<(), OverflowReason>;
    pub fn admission(&self, deployment: &ModelId, budget: TokenBudget,
                     anchor: Option<&UsageAnchor>) -> ContextAdmission;
    pub fn compact(&self, budget: TokenBudget) -> Compaction;
}

pub enum ContextAdmission { Fit, Soft, Hard }
pub enum OverflowReason { Precheck, Provider }
pub enum Compaction { Unchanged, Rewrite(Rewrite), Summarize(SummaryPlan) }

impl SummaryPlan {
    pub fn prompt(&self) -> &str;
    pub fn finish(self, summary: &str) -> Result<Rewrite, InvalidSummary>;
}
```

`OutputView` iterates original message views. Text-bearing block variants expose `TextView` so a logical string can span records. Keep citations, refusal, reasoning, tool executor, result status, media and opaque data distinguishable. Message and block replay belong to inference, unlike local record metadata. Every traversal starts independently and borrows from the immutable snapshot.

## Caller and recovery contract
- `push` rejects a late system entry before changing history. `append_exchange` handles both final responses with an empty reply list and complete tool batches. Validate pairing before committing. The call consumes replies even on failure. Recover results from host activity records rather than executing tools again.
- The input limit already reserves output. Estimate projected messages, not advertised tool schemas. `precheck` permits an exact fit. `Fit` sends, `Soft` fits but the engine compacts before dispatch without reporting a failed turn, and `Hard` reports overflow. Keep the existing early threshold and compactability gate.
- `SummaryPlan` owns a snapshot. Cancellation or an invalid summary leaves the input intact. Reproject and replan if steering changed the source. After a rewrite check the new projection. On overflow without progress, report `context_exhausted` rather than looping.

## Token budgets and economics
`runvil-context` owns all model-token arithmetic and budgeting policies across core. Keep the calculations deterministic, independent of clocks, databases, Lua and HTTP. Treat the following as distinct quantities, not interchangeable estimates:

- **Capacity.** Construct `TokenBudget` once from the resolved deployment and output settings. Centralize output reserve, input ceiling, remaining capacity, summary room, thresholds, retained batches and compaction savings. `None` means unknown; `Some(0)` means exhausted. Use saturating subtraction. For journal replay reconstruct the budget internally from the recorded usable allowance, without applying today's reserve. Route the [harness cutoff check](runvil-core/crates-harness/harness-runner/src/models.rs) through the same calculation.
- **Projected usage.** Count cached prompt tokens toward context occupancy. Subtract reported reasoning from completion only when the reply does not replay reasoning blocks. A missing or inapplicable anchor falls back to projection estimation. Preserve the provider's reported total separately.
- **Tool results.** Port [Assistant's budgeting rule](runvil-assistant/crates/assistant-chat/src/budget.rs) into `tool_reply_bytes` for standalone hosts. Return zero without pending calls and 10,000 bytes per result for unknown limits. Otherwise use positive reported total usage or estimate sent input plus original output. At four bytes per token, cap each result at one eighth of input and split half the remaining space across pending calls, then clamp to 256 through 40,000 bytes. The minimum allows a notice, not a guarantee the next request fits. Recheck after appending results. Hosts own presentation, truncation and execution limits.
- **Rate accounting.** Move the [pacer's](runvil-core/crates-host/host-client/src/pacer.rs) serialized-byte estimate and uncached prompt calculation into context. Preserve the minimum one-token estimate. Missing or zero prompt usage retains the reservation estimate; fully cached positive usage reconciles to zero. The host still owns permits, quota windows, headers, cooldowns, concurrency and cancellation.
- **Reporting.** Move [journal inspection](runvil-core/crates-harness/runvil-harness-journal/src/inspect.rs) token sums, per-call saturating cache subtraction and bounded cache percentage into `TokenTotals`. Keep provider totals, prompt, cached, uncached, completion and reasoning distinct. Sum each completed call once for usage reporting; never sum successive prompts to estimate current occupancy. Preserve missing-usage and zero-denominator behavior. Keep grouping, timing and failures in the journal. Update its specific dependency allowlist in `product.rs`.
- **Boundary.** Providers decode native usage into shared `TokenUsage` facts and enforce wire constraints. Keep model capability selection independent of context; audit [options.rs](runvil-core/crates/runvil-types/src/inference/options.rs) for overlapping budget arithmetic. Use context for capacity decisions, including shared-window headroom. Keep non-token budgets such as timeouts, Lua memory and tool counts with their owners. Do not invent monetary pricing from token counts.

## Crate ownership and migration
Create [runvil-types/AGENTS.md](runvil-core/crates/runvil-types/AGENTS.md) with exactly this one sentence:

> Keep `runvil-types` limited to shared vocabulary, constructors, accessors, serialization and intrinsic validation; put policies and algorithms in the facilities that use them.

Audit every module and export in [runvil-types](runvil-core/crates/runvil-types/src/lib.rs) by responsibility, including private helpers, trait implementations and tests. Move all conversation and context behavior as part of the steps below. Replace obsolete implementations directly. Avoid a temporary second implementation or compatibility facade.

- **Records and projection (steps 2 and 3).** From [message.rs](runvil-core/crates/runvil-types/src/message.rs), move message construction, block ordering, role and replay placement checks, visible text and call traversal to the shared item and views. Keep standalone protocol vocabulary and validation of a single value in `runvil-types`. In [exchange.rs](runvil-core/crates/runvil-types/src/inference/exchange.rs), consolidate history validation, pending-call selection, tool presence detection, reply pairing, ordering and continuation into the snapshot and exchange operations. Keep validation of individual tool values in [protocol.rs](runvil-core/crates/runvil-types/src/tool/protocol.rs).
- **Budgeting (step 4).** Move `ModelDescriptor::output_reserve` and `ModelDescriptor::input_limit` from [catalog.rs](runvil-core/crates/runvil-types/src/model/catalog.rs) together with the Lua compactor's budget helpers into one context calculation. Keep model limits and `ContextWindowLayout` as facts on the descriptor. Migrate all core call sites. Test shared and independent windows, explicit and default output caps, unknown limits, separate input ceilings and zero remaining input. Subtract the reserve exactly once.
- **Inference boundary (step 5).** Move the request, response, history-dependent checks, request-level offer validation, broker contract and offline stub together. Keep independent model selection, settings resolution, provider failure classification, streaming vocabulary, metrics and errors outside this extraction. Check private dependencies such as `same_route`, `validate_tools`, `setting_error` and tool validation before moving callers. Reuse or expose narrow operations on the owning types instead of duplicating rules or making internals public wholesale.
- **Completion gate.** Update all core imports, crate-root examples, rustdoc links, API listings and dependency rules. Move behavior tests with their implementations and retain intrinsic validation tests in the leaf. Check that `runvil-types` builds independently and neither imports nor re-exports `runvil-context`. Review the remaining modules for context logic, including methods on retained types. Record the disposition of any ambiguous helper in the implementation report.

## Implementation and data flow
1. **Establish fixtures first.** Capture projected messages, estimates, provider bodies, log deltas and compaction results from the current append-only engine. Register `crates/runvil-context` in [Cargo.toml](runvil-core/Cargo.toml). Follow the `runvil-tools` contract-crate rules in [product.rs](runvil-core/crates/build-xtask/src/product.rs), including dependency tests and public API listings. Its only workspace dependency is `runvil-types`. Allow engine, harness and host consumers. Keep Lua, tool discovery, networking and async execution outside it.
2. **Store each payload once.** Define `SharedItem` in `runvil-context` as an opaque, immutable shared handle. Move `InferenceResponse` and history validation from [exchange.rs](runvil-core/crates/runvil-types/src/inference/exchange.rs) alongside it. Share output between response, record and anchor. Extract content validation from [record.rs](runvil-core/crates-engine/runvil-lua/src/protocol/record.rs). Keep Lua conversion, walk budgets and error locations in the adapter. Replace both `reply.output().to_vec()` and the `exchange()` then `split_off` path in [models_loop.rs](runvil-core/crates-engine/runvil-lua/src/models_loop.rs) with `append_exchange`. Move replies, retain error flags and allocate unique local IDs for reused provider IDs. Commit the entire batch or leave history unchanged. Preserve the engine's single-text local result restriction at its boundary and permit standalone multipart replies.
3. **Use one traversal.** Extend the borrowed groups in [projection.rs](runvil-core/crates-engine/runvil-lua/src/projection.rs) down to block and text-fragment views. `project()` validates ordering, globally unique local IDs and complete tool batches once. `messages()` is repeatable and infallible. Only authored fragments merge; `Record::user` creates an exact standalone item. Expand original provider output item by item and restore provider IDs for replies. Emit separators, empty fragments, multimodal parts and replay data once for measurement, equality, persistence and serialization. Keep local metadata out of encoders.
4. **Move the complete context algorithm.** Extract [accounting and planning](runvil-core/crates-engine/runvil-lua/src/compactors.rs), [pruning](runvil-core/crates-engine/runvil-lua/src/compactors/prune.rs) and [summary construction](runvil-core/crates-engine/runvil-lua/src/compactors/prompt.rs). Delete the separate fragment arithmetic in `projected_tokens`. Preserve the existing invalid-record fallback for internal planning, while rejecting invalid dispatch. Use one measured count for fit, soft and hard; reuse a soft decision's computed plan on the same snapshot and budget. Preserve exact fits, output reserves, cached input, reasoning adjustments and both window tiers.
   - An anchor shares the exact sent projection plus original output. Match only within the same deployment, then compare projected items by value, including private replay. Shared identity is a shortcut only for complete, unchanged groups. Recheck the last group when appending could merge fragments. A changed prefix triggers full estimation; metadata alone never invalidates a match. Keep Assistant's server and model replay guard separate from token reuse.
   - Elide oversized completed tool arguments, clip older tool results, then summarize if needed. Preserve `RecordUnit::can_trim`: never trim inside a batch containing message replay, block replay or opaque content. Preserve leading systems, the previous summary and recent tail according to each tier's rules. Reuse unchanged payloads even inside partially rewritten output. Sanitize summary text. A rewrite retains its source snapshot; `apply` rejects a stale root atomically.
5. **Make projection the native request input.** Move `InferenceRequest` and the [InferenceBroker contract and offline stub](runvil-core/crates/runvil-types/src/inference/broker.rs) into `runvil-context` with `InferenceResponse`, since the trait names both types. Migrate imports, docs and tests together. Preserve the one-way dependency on `runvil-types` for model settings, protocol vocabulary, metrics and errors. Keep transport and execution in the host. Change [Model::infer](runvil-core/crates-host/host-client/src/direct.rs) to accept `&Projection` for history. Route single prompts through the same pipeline. [Broker dispatch](runvil-core/crates-host/host-client/src/broker.rs) owns a cheap snapshot handle. Preserve model, tool and settings validation. Use one [encoder](runvil-core/crates-host/host-providers/src/translate.rs) per dialect for both paths.
6. **Use one engine dispatch path.** Back the [section handle](runvil-core/crates-engine/runvil-lua/src/messages.rs) with `Conversation` and use `Projection` for `last_send`. Take the snapshot under the lock, then validate and traverse outside it. Change [Effect::Chat](runvil-core/crates-engine/runvil-runtime/src/execute/run.rs) directly to own `Projection`. Pass the same snapshot through [admission and dispatch](runvil-core/crates-engine/runvil-runtime/src/execute/scheduler/chat.rs), `anchor.sending`, `commit` and [harness execution](runvil-core/crates-harness/harness-runner/src/effect_loop.rs) via `Run::step`. Migrate all core consumers, examples, tests and API listings in place.
   - Distinguish three comparisons: journal `keep` counts equal projected items; live usage anchors match the actual deployment and sent prefix plus reply; replay decisions digest the entire record input and, for admission, the offered tools separately. Preserve local IDs, summary identity, result status and private output in record digests. Replayed usage cannot anchor the first live round.
   - Keep loop orchestration and journal budget decisions in [models_loop.rs](runvil-core/crates-engine/runvil-lua/src/models_loop.rs). Restore only history, preserving the section's loop guard, last send and frozen `RenderedTools`. Include arrivals in rollback snapshots. Require strict shrink after overflow, retry once, restore on repeated overflow and retain the rewrite on unrelated retry failure.
7. **Prove standalone use in core.** Put the fake host in `crates/runvil-context/examples/standalone.rs` and direct-client integration tests in `host-client` to preserve the dependency boundary. Mirror [Assistant's conversation](runvil-assistant/crates/assistant-chat/src/conversation.rs), [inference](runvil-assistant/crates/assistant-chat/src/inference.rs) and [budget](runvil-assistant/crates/assistant-chat/src/budget.rs). Fork the committed snapshot, insert temporary workspace and instructions, append exchanges then steering, and commit only persistent records after checkpoint acknowledgment. Exercise compaction separately from Assistant's current precheck-only policy. Leave Assistant's repository, dependency pins, per-result limits and checkpoint format unchanged.

## Step 5 detail: direct JSON and buffer lifetime
**One internal JSON writer in `host-providers`.** Implement the request shapes explicitly in each dialect, writing into a caller-supplied byte destination. Keep HTTP ownership in `host-client`. The normal path must bypass `json!` body construction, `Value` trees, joined content strings and the second serialization in [finish_prepare](runvil-core/crates-host/host-client/src/direct.rs). Preserve existing JSON-returning helpers at explicit inspection boundaries. Keep response parsing separate.

- Give the writer scoped object, array and field operations that own delimiters and commas. Write escaped string fragments between a single pair of quotes. Reuse tested escaping and number formatting primitives. Stream existing borrowed JSON values directly, including schemas and opaque blocks. For JSON embedded in a string, pipe the inner encoding through an escaping destination. Never insert unvalidated raw JSON.
- Reuse the same traversal for byte counting and emission where required. Avoid `to_string()` for size checks in [replay validation](runvil-core/crates-host/host-providers/src/replay.rs), cache placement and digest preparation. Validate replay on ingestion or against borrowed fields, including after edits. Do not send a partial body on any failure.
- [Anthropic Messages](runvil-core/crates-host/host-providers/src/anthropic.rs): precompute cache targets over effective role groups, including system content, the penultimate turn and leading blocks of the final turn. Preserve thinking signatures, server tools and multipart results. Emit cache fields without mutating history.
- [Gemini](runvil-core/crates-host/host-providers/src/gemini.rs): preserve system extraction, synthetic cache turns, thought signatures and optional IDs. Track call names by borrowed ID and keep parallel results together even across the cache threshold.
- [OpenAI Chat Completions](runvil-core/crates-host/host-providers/src/openai.rs): inspect same-role groups before choosing text or multipart form. Preserve separators, ordered compatible-provider thinking chunks, escaped function arguments, error strings and separate tool results.
- [OpenAI Responses](runvil-core/crates-host/host-providers/src/responses.rs): preserve item boundaries, endpoint ownership, IDs, status, annotations, encrypted reasoning and original argument spelling. Validate original argument text against the current structured arguments without cloning the object or reparsing it into a second owned tree on every send. Reject stale or foreign replay.

**One idle buffer per endpoint client.** Share the slot across clones and model handles in [direct.rs](runvil-core/crates-host/host-client/src/direct.rs). Give a changed endpoint a fresh slot. The [quota registry](runvil-core/crates-host/host-client/src/pool.rs) can group distinct endpoints, so it cannot identify a buffer owner.

1. Take the idle `Vec<u8>` under a short lock or allocate when busy. Release the lock before encoding or awaiting. Concurrent requests never wait for another upload to finish.
2. Transfer the completed allocation to `Bytes::from_owner` with a drop guard and a weak reference to the slot. Share immutable bytes across retries. Return the cleared allocation only after the last transport reference drops, including cancellation and error paths. Recycle an abandoned encode safely. Never send stale bytes.
3. Keep at most one idle allocation. Arm an active 30-second expiry from the last return, independent of later requests. Check the slot generation or deadline before eviction so an old timer cannot discard a newer return. Timers must not keep clients alive. If scheduling is unavailable, release the allocation.

Steps 1 to 3 establish the shared contract. Accounting and encoding can then proceed in parallel. Buffer ownership can proceed alongside the writer once the destination interface is fixed. Engine and standalone integrations consume both; each has its own fixtures.

## Acceptance checks
- Compare engine, standalone and replay budgets for the same facts. Exercise missing usage, exact fit, exhausted and unknown windows, cached counts above prompt counts, fully cached requests, replayed reasoning, parallel tool results, byte clamps and per-call versus aggregate subtraction. Verify pacing reconciliation and journal totals against existing fixtures. Audit remaining core consumers for duplicate model-token calculations.
- Compare old and new projected items, token counts and encoded bodies on identical fixtures. Include adjacent exact versus authored user items, merging at the anchor boundary, multipart separators, tool ID reuse, reordered results, failures, private reasoning and images. Assert local metadata is absent from provider bytes. Malformed batches fail before transport.
- Retain [append tests](runvil-core/crates-engine/runvil-lua/src/messages-tests-list.rs) and [loop guard tests](runvil-core/crates-engine/runvil-lua/src/messages-tests-records.rs). Test early compaction without a failed-turn event, repeat summarization, intact signed batches, live resumption and unchanged tool discovery across rollback.
- Run focused native debug tests for anchor resend, admission, compaction tiers, stale summaries, interruption, rollback with arrivals and direct versus broker parity. Create a fresh database, record, reopen, replay and resume. Exercise Assistant-style model switching, steering, temporary context and lost checkpoint acknowledgment. Compile migrated callers and check the product dependency rules.
- Add compile-time checks for private non-cloneable storage and borrowed-only access. Test backing identity across append, snapshots, response ingestion, anchors and partially edited records. Check both inference paths for accidental materialization. Use allocation instrumentation, not just a counting writer: compare fixed record counts with growing text, media, argument and replay payloads using a preallocated output buffer. Report peak temporary allocation and retained bytes after dropping snapshots separately from handle-copy costs.
- Compare all four dialects with captured request fixtures. Parse emitted JSON independently, and check exact string content for nested arguments, escaping, Unicode, controls, empty fragments and replay whitespace. Cover cache thresholds on both sides, malformed replay and unsupported blocks. Assert no network send on encoding failure.
- Use a controlled clock to test warm reuse, overlapping requests, retry clones, cancellation, shorter requests after longer ones, endpoint isolation and expiry without another call. Verify the slot survives a stale timer, releases capacity at 30 seconds idle and shuts down with its client.

**Design choice:** high confidence in immutable snapshots with borrowed traversal because engine effects must own their input while Assistant needs temporary branches. Keep storage layout private. If handle-array detachment becomes measurable, optimize it behind the same API.