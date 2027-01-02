# Models and conversations: design decisions

For authoring see [models](../help/reference/models.md), [messages](../help/reference/messages.md) and [inference](../docs/inference.md).

## Roles express intent, not deployment

Prompts name roles and declare their requirements. The Host supplies assignments and routes. Models resolves each role against the run's catalog, including declared fallbacks.

The optional `models:` key expresses requirements. The owner's reason: thinking "is a property of a model not a model role".

### A recorded choice and a current catalog answer different questions

For a fresh run or zero-record fork the [Harness](harness-and-host.md) reads `broker.catalog()` synchronously. The catalog can list deployments independently of assignments. The server is part of the ID, so two endpoints can serve the same model name.

The Host binds specific roles with `RunSetup::role_models`. An explicit `default` wins over `RunSetup::selected_model`. Omitting both leaves `default` unbound. An explicit ID that fails lookup gives `RequirementsUnmet` with reason `model_absent`.

Replay starts with the archived catalog and selection. Only a recorded replacement changes them during playback. Sections, chains and fanout share the snapshot. A held handle keeps its original metadata and rendered prose keeps its text. Fresh reads through `models.current()`, `models.get(handle)` and the live `sys.model` reflect the active snapshot.

Scalar handles follow reassignment. A saved list member keeps its deployment, original index and caller settings, even in a singleton list. A catalog handle pins the full server and model ID. A missing pinned deployment gives `model_absent` instead of redirecting the request.

### Check the request Lua built

Reading a capability adds no requirement. Two sections can send the same short request to an 8K model even if one logged a 128K window. A declared `min_context: 32768` rules out that model. Lookups are local. Replay checks what Lua did with the result, including log events and requests.

The [Harness releases unanswered work](harness-and-host.md#bind-live-requests-at-dispatch) at a verified checkpoint between Engine steps. An `AfterSection` cut selects history, but one step can already have entered the next section. Waiting for every section to exit could strand a parent waiting for a child that needs a live answer.

The Engine resolves each live request against the active snapshot. It checks the role, requested settings, actual tools and history. Relative effort such as `highest` resolves on the active deployment. If Lua chose a longer prompt based on the saved window, the Engine can check that prompt but cannot infer what Lua would have written for a smaller model.

## Selection belongs to a chain

The chain owns the selection so that one model choice applies across sections and in fanout arms. For one expensive step, pass a handle from `models.get` directly to the operation. The next call still uses the original selection even if the expensive step fails.

Copy the parent selection when dispatching a child or fanout arm. A queued task must not inherit a later model switch. An executed prompt starts on its own default.

A handle describes a choice, not a mutable session. Getting a handle and switching to it must apply the same deployment checks. A prompt can then try a more expensive model for one operation without having to restore a previous choice on every failure path.

## One conversation, one writer

A section starts fresh so that crossing a section boundary cannot silently disclose another section's conversation. Model calls are explicit. A single inference uses a fresh conversation without tools; a loop owns the section's list while running.

Yield each round from Lua so waiting on one model does not stall other fanout arms. Keep the rules in Rust for typed tests.

The Engine refuses nested loops and author appends because their records would interleave with the outer loop's in-flight batch of tool calls.

A stop tool commits its batch before returning. Otherwise the next request could see a call without its result. The prompt owns the surrounding chat loop so it can decide when to wait for more input.

## Finishing a round

### The loop judges each answer in a fixed order

The loop handles provider overflow by compacting. Pending client calls take priority over any text in the same reply. Otherwise, visible text or a provider-executed call finishes the reply, subject to the stop tool and inbox rules.

Calls require a complete turn ending in `stop` or `tool_calls`. Some models finish complete calls with `stop`. A length limit, filter or unknown ending can interrupt a batch even when the arguments already parse, so the entire batch fails.

### An empty reply raises `empty_model_reply`, except after an answered tool call

A reply is empty when its visible text is blank and its list of tool calls is empty, even when it has reasoning text. The loop accepts an empty reply or `EmptyReply` failure when the finish reason is `stop` and this loop call has answered a tool call. It then appends an assistant record with empty content.

A reply with only reasoning text is empty because the client refuses to promote reasoning into the answer. The exception exists because a prompt may ask only for tool calls: the model then does all its work through the calls and legally exits the loop with an empty reply.

### Each tool allows up to 3 consecutive invalid-argument rounds inside `models.loop`

Within a `models.loop` call, the Engine tracks consecutive rounds in which each tool fails argument validation - both adhoc tools failing schema validation and Pack tools returning `tool_invalid_arguments`. Up to 3 consecutive invalid-argument rounds for a tool return the error to the model so it can correct its arguments. On the fourth consecutive round where that tool fails argument validation, `models.loop` aborts with a `tool` error (`tool_invalid_arguments`) naming the tool, the limit, and the latest error, leaving the aborted round uncommitted in `messages`.

Multiple invalid calls to the same tool in a single parallel round count as one invalid-argument round for that tool, so one bad batch never exhausts the retry budget before the model sees the error. A round calling that tool with only valid arguments resets its counter to zero, a round containing both valid and invalid calls to it counts as an invalid round, and a round where that tool is not called leaves its counter unchanged. Each `models.loop` call starts with fresh counters.

Capping consecutive invalid-argument retries per tool stops a stuck model from burning through the full loop iteration budget repeating malformed calls, while giving it enough attempts to recover from ordinary schema mistakes.

### The loop appends queued messages before each request and reads the inbox once more after its final reply

A chain's inbox can receive a message while its loop runs ([Tasks and fanout](tasks-and-fanout.md)). Before each round, the Engine answers the loop with the queued messages, and the loop appends each as a user record under a line such as `This message arrived while you were working:`. After its final reply the loop reads the inbox once more, and a message there starts another round. A loop that has used its last round returns, and the message waits for the chain's next read.

The line marks each message as new input, so that the model reads it as separate from the task it started with. A loop that has used its last round skips the final read, because the read would take the message and the next round would raise `tool_loop_exhausted`. The message would then be out of the inbox and still unanswered.

### A message withdraws a model request that is still unanswered, and the loop sends it again

When the Engine delivers a message to a chain whose loop waits on a model request, it withdraws that request, even while the Host streams the reply. The loop appends the message and issues the request again. The withdrawn request leaves `messages` as it was and is outside the round cap. Tool calls in progress finish first.

The cap skips the withdrawn request because the request ended before it produced a round. The Engine delivers a message the same way every time: it always steers the loop that is running. A stop is a separate signal ([The Harness and the Host API](harness-and-host.md)).

## Context and request boundaries

### A round uses one immutable projection

The Engine and a standalone Host use the same validated snapshot for admission, inference and usage accounting. A suspended round must keep the exact input it checked, even if another message arrives. Cloning a conversation or projection shares unchanged payloads so that retaining a previous send or trying a temporary branch costs less than copying the history.

Only authored fragments can merge. Exact messages and original model output keep their boundaries because private replay data can depend on them. Adding a fragment can change the last projected message even when every earlier record is unchanged. Compare projected messages for prefix reuse.

Compaction plans belong to the snapshot they examined. Applying a stale rewrite would discard intervening input, so the caller must project and plan again. The caller chooses when to run a summary request and how to handle cancellation. This keeps conversation policy usable independently of Lua, an executor or a provider connection.

### Lua appends and the Engine owns history

`context:system(content)`, `context:user(content)` and `context:assistant(content)` each validate exactly one argument before appending and return no values. Only the Engine appends during an active loop, including while adhoc handlers run. Every exit releases the guard. This keeps tool batches and private provider output under Engine control.

The owner's reason: "Because of prefix cache invalidation, changes to the prefix of the messages should be visible and explicit". A list that accepted a system record at any position, and merged the system records at the front for each request, would rewrite the prefix implicitly and discard the provider's prompt cache.

The loop holds the accepted assistant record across the final inbox check. Arrivals keep that record in history and enter once in order. Only the eventual final answer reaches Lua as normalized text, including an accepted empty string. At the cap the loop skips the check.

An accepted stop returns its scalar or `nil` for a bare return after the batch commits, leaving queued input untouched. `nil, reason` and `false, reason` continue with a string reason. `false` alone raises.

### A Chat record logs the messages that are new since the list's previous send

When the Engine issues a round, it compares the request with the list's previous one, including ordered blocks and replay data. The effect's record names the earlier round as `after`, counts the equal leading messages as `keep`, and logs the messages that follow them ([The Engine](engine.md)). This records the request as issued, even if the live model cannot accept it.

A record of the whole list for every round would make the run log grow with the square of the number of turns. The form with `after` and `keep` is less complex than exact deltas, and its price is a little extra log at each compaction.

## Compaction must make progress

`max_tokens` limits generation on each round, including reasoning where the provider counts it. A cap above `max_output` or one that would fill a shared window fails instead of shrinking silently. A shared window reserves the explicit cap or required transport cap once. When the provider chooses the cap, the reserve is an estimate. Independent windows keep the full input allowance. Any separate input ceiling applies after this calculation.

Before issuing a loop round the Engine compares input with the known allowance. Above 85 percent and up to an exact fit, compactable history can trigger early compaction. Only input above the allowance counts as overflow. A `models.infer` request validates its settings but sends input as written. A provider rejection for excessive input then raises `model_failure`.

### When a token count applies to the next round

When a live or recorded reply arrives, the Engine compares the actual server and model ID with the ID saved at issuance. On a mismatch it keeps the reply and its actual attribution but discards that round's measurement. A display label can be the same on two servers.

The issuing chain can reuse a measurement for the same deployment when the next projection starts with the exact previous request and original reply. The Engine estimates the rest, or the whole input if the prefix differs. Reasoning and private replay data count because two replies with identical visible text can occupy different amounts of context. Tool schemas and image token costs fall outside the estimate.

Installing a catalog clears both measured and pending usage, even for the same ID, because the deployment can change in place. A failed replacement preserves both. A handoff to the same snapshot skips installation, so valid playback measurements remain usable.

Context occupancy, rate accounting and journal totals answer different questions. Cached input can reduce the rate charge while still occupying the window. The journal counts each completed call once, subtracting cached input within that call. Adding successive prompt counts would count a shared prefix repeatedly and overstate the space needed for the next round.

### A live loop request must fit as issued

Playback runs the compactor with the saved allowance and reuses recorded summary replies. Rewriting a pending request at handoff would change the input the journal already matched.

`Run::prepare_live` rebinds and validates every live loop request. When the deployment and projection match the issuing chain's pending request, the Engine reuses the fit established at issuance. A successful catalog installation invalidates that decision even if the catalog and selection are identical. The Engine then checks the issued projection against the live input allowance after resolving `max_tokens`. An exact fit or unknown limit passes. If the input exceeds a known limit, the Engine returns `context_exhausted` with reason `precheck` without compacting again or calling the provider.

### The Engine runs deterministic pruning steps first and summarizes through `infer` only when needed

When input is too large or near the limit before issuance, or when the provider rejects a request as too large, the loop takes a snapshot and runs the built-in Rust compactor. It keeps the leading system block and recent history and treats tool calls and their results as one unit. On older completed batches it first elides oversized string arguments while keeping file paths and identifiers, then clips oversized tool results to head and tail excerpts at UTF-8 boundaries. If a step frees at least 15 percent of the usable input budget and brings the estimate to 75 percent or less (or leaves nothing summarizable before the kept tail), the Engine retries without a summary call.

An exchange with provider replay data or opaque blocks stays intact until the compactor summarizes or discards the whole unit. Trimming an argument or result inside it could invalidate a signature.

Deterministic pruning runs first on both small and large models because avoiding a model round preserves exact failure signals, keeps latency low, and avoids rewriting the whole conversation prefix when trimming old tool payloads suffices.

### A compacted list after an overflow must shrink

After compaction, the Engine checks that the projected list's token estimate is below the snapshot's. When nothing in the window can be pruned or summarized, when the summary reply is blank after stripping reasoning tags, or when the compacted list did not shrink, the Engine restores the snapshot and raises an error of kind `context_exhausted` with `reason` set to `precheck` or `provider` (or raises the `infer` failure if the `infer` round failed). An uncaught `context_exhausted` error ends the run with the code `ContextExhausted`.

### A compaction retry is outside the round cap

After a compaction the loop sends the round again and leaves the round count as it was. When the retry overflows as well, the Engine restores the snapshot and raises `context_exhausted`. A retry that fails another way, such as a provider error or a stop, leaves the compacted records in the list.

## Provider boundaries

Deployment capabilities, not a model name alone, determine valid options. Reject an explicit output cap that cannot fit instead of quietly changing the request. Preserve the original signed output when continuing a conversation; visible text cannot reconstruct private replay data.

### Previews are for display, and only a finished reply permits dispatch

An optional callback receives indexed previews while a reply forms. Dropping the future ends callbacks. With or without a callback, the client requires both the provider's completion signal and the end of the HTTP response body. A provider can finish generating text before it reports how many tokens it used. The client checks the whole reply so the timing of network reads cannot change which messages it accepts.

A broken stream fails the turn because even complete-looking arguments may be the start of a longer batch. The client never retries an accepted stream or falls back to a less expressive protocol.

The Anthropic and Gemini stream readers charge a partial UTF-8 character to the unfinished event after processing earlier event boundaries. A network chunk split cannot cause a completed event at the size limit to fail because the next character started in the same chunk.

Reset the receive timeout on each chunk. A deadline for the entire response would cut off long reasoning turns even while data keeps arriving.

Direct brokers in a shared pool use one record per service, port and credential across models. Looking up another identity releases an unused record only after all send restrictions expire. This keeps a busy model or credential on its original budget even when many others run at once.

Apply a throttling response's retry headers before reading its body. Siblings must respect the delay even if the body read fails or the caller cancels. A hard quota takes precedence over a retry hint. Shared pacing keeps a prompt's concurrency choice independent of the provider tier.

### A model failure's prose is a fixed phrase, and provider text is only in the message

A failed round is an `Error` with a model code such as `Overloaded`, `Timeout`, or `ContextOverflow` ([The Engine](engine.md)). Its `prose` field, the text that a model reads, is the code's fixed phrase, with ` (status N)` appended for an HTTP status. The client can append escaped provider text to the error's message. Responses omits upstream inference error details because they can echo private history. Lua receives the prose. In Lua a caught failure has the kind `model_failure`, and a round on a chain that lacks a model has `model_required`.

Lua has these kinds because a single kind, `internal`, would cover unrelated conditions, and a model that reads a caught 503 would see `internal`.
