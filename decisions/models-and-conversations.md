# Model calls and conversations: design decisions

If `fast` changes models, replay still returns the saved `fast` replies offline. The next live `fast` request uses the current model. It must meet the largest minimum context specified for that role anywhere in the linked prompts, even on a branch the run never takes.

This page covers how a prompt calls a model and what a conversation is: the `models` API, model roles, the model loop, replies, limits on a round, messages, compaction, and the client that sends a model request. A prompt names a model role, and the Host decides which model fills each role. Lua starts every model request: `models.infer` sends one prompt, `models.loop` runs rounds of model replies and tool calls over `messages`, the one conversation of a section entry, and `models.compact` compacts `messages` on demand. An adhoc tool declared with `stop = true` ends an active `models.loop` once its tool turn commits and returns its accepted scalar value. When `messages` exceeds the model's context window, the Engine compacts the conversation in Rust. The Engine asks for each round as an effect. The Harness supplies a recorded answer or calls the Host's broker for a live reply.

## 1. Model roles and the models that fill them

### Every prompt has a fixed set of model roles, and the Host maps each role to a model

The roles are `default`, `strong`, `small`, `fast`, and `creative`, the variants of `ModelRole`. A prompt names a role, and the Host decides which model fills it, so one prompt file runs on any Host's models.

The names are fixed because a label that a prompt declared for itself would be an empty formality: the Host would bind every such label to the same model.

### The `models:` key is optional and states requirements

Under `models:` in the front matter, a prompt maps a role name to optional requirements: `min_context`, a token count, and `thinking`, true or false. A prompt that omits the key runs on the Host's `default` model. The parser refuses a role outside the fixed set, any other field, a repeated role, and `min_context: 0`.

The key is optional so that a typical prompt leaves it out, and a prompt with a requirement can still state it. `thinking` is a requirement on a role's model. The owner's reason: thinking "is a property of a model not a model role".

### The Engine's caller supplies role bindings separately from the catalog

The caller passes a map from `ModelRole` to `ModelDescriptor` to `RunParams::with_models` and the catalog for `models.available()` to `RunParams::with_catalog`. The Engine builds a `ModelBinding` for each role, using the `default` entry for an omitted role. On a fresh run an empty map skips the model checks and `models.infer` and `models.loop` raise an error of kind `model_required`.

During replay the map can be partial or empty. A role without a local deployment keeps its name, requirements and requested settings so the Engine can reproduce a recorded request. The caller binds the role to a current deployment before performing new work.

### A fresh run checks requirements at the first step, a replay when binding new work

A role's `min_context` requires a known deployment window at least that large. A reply reserve changes how much input fits, not the window that satisfies the requirement. Estimates cannot establish a minimum. `thinking: true` requires a working on mode, including any necessary default level or budget. `thinking: false` requires actual off. Unknown support fails either check. On a fresh run a failed check, or a map that has entries and lacks `default`, ends the run at its first step with the code `requirements_unmet`.

The minimum window applies across the prompt graph. Each prompt sets its own thinking requirement for the role, even when several roles share one model. This lets a prompt require thinking for review while leaving routine calls on provider defaults.

### A recorded choice and a current catalog answer different questions

For a fresh run or zero-record fork the [Harness](harness-and-host.md) asks `broker.models()` for the catalog. A `Model` lists its configured model under `ModelId::new(endpoint.id(), model)?`. A `Broker` lists the models selected for the run and its roles. The server is part of the ID, so two endpoints can serve the same model name.

The Host binds specific roles with `RunSetup::role_models`. An explicit `default` wins. Otherwise the Harness uses `RunSetup::selected_model`, falling back to the first listed model only when the Host omitted both choices. An explicit ID that fails lookup gives `RequirementsUnmet` with reason `model_absent`.

For replay, the Engine replays recorded `models.available`, handle capability reads, and `sys.model` observations up to each task's cutoff through `ModelDecisions`, so a recorded section sees the same catalog and handle facts it originally saw even when today's local catalog changed or emptied. New reads after the cutoff inspect the current local catalog (empty when unavailable). A catalog handle keeps the exact deployment Lua picked from the list it saw for live work. A role instead follows the current assignment when the Harness binds a live render or round.

`RunParams::with_model_decisions` lets the Engine record and replay the checks that determine which request comes next. The journal matches the operation, role when present, requirements and requested settings in each task's order. For example, if `pcall(models.use, "fast", { effort = "high" })` caught a refusal, replay raises the same error and leaves the previous selection in place even if today's model accepts `high`. A different attempt stops replay before live work. This matters because the next recorded answer can belong to the fallback model.

Only after the prefix and its stops match can the Harness perform new work, including an unanswered request at the cutoff. It resolves relative choices such as `highest` against the current deployment. If a recorded model decision cannot be decoded, the Engine reports it to `ModelDecisions::invalid_outcome` first and then interrupts only the affected run through its private child cancel handle, so Lua `pcall` cannot swallow the corruption and sibling runs sharing a parent cancel handle continue unaffected. A model error that ends the prompt appears in `RunReport.result`. A history mismatch or recorder refusal returns `RecorderFailed` from `Harness::run` itself.

## 2. Choosing a model in Lua

### A chain owns its current model, and `models.use` switches it for the rest of the chain

A chain is the scheduler's record of one sequence of section entries ([The Engine](engine.md)): the main walk through the sections, a `call` child, or a task. A round that names a handle runs on that handle, and every other round runs on the chain's current model. `models.use('strong')` switches the chain for the current section and for every section it enters afterward, and `models.current()` returns a handle for the current model.

The chain owns the selection so that one model choice applies across sections and in fanout arms. For one expensive step, pass a handle from `models.get` directly to the operation. The next call still uses the original selection even if the expensive step fails.

### A `call` child, a task, and a fanout arm start on a copy of the parent's current model, and an executed prompt starts on `default`

A `call` child, a `tasks.spawn` task, and each fanout arm copy the parent chain's current model when the Engine dispatches the call or the spawn. A later `models.use` in the child changes only the child. A prompt that an `execute` runs starts on the `default` role of its own model set, whatever model its caller is on, and a `models.use` in it leaves the caller's model as it is ([The prompt language](prompt-language.md)). The main walk starts on the `default` role. The preamble, the Lua before a prompt's first heading, is the first section of that walk ([The prompt language](prompt-language.md)), so a `models.use` there is still in effect in the sections after it.

The Engine copies at dispatch because a spawned task can wait in a queue before it starts, and a copy taken at the task's start would include a later switch in the parent. [Tasks and fanout](tasks-and-fanout.md) describes the model-first form of `tasks.fanout`.

### `models.get` and `models.use` build the same handle

`models.get('strong', { effort = 'highest', max_tokens = 4096 })` returns a configured handle. `models.use` also makes it current. A role name starts from the role binding, so repeated calls by name give the same result regardless of past switches. A handle starts from its own settings, so an author can adjust just the output cap or temperature. Omitted and nil options keep the starting values.

`thinking`, `effort` and `thinking_budget` form one choice. Supplying any replaces the group because inheriting an old budget alongside a new level could request an incompatible combination. `thinking = 'default'` as the sole reasoning setting clears that choice. A role's requirements still bind the result.

### The deployment determines which choices work

Effort names are literal, including `max`. `lowest` and `highest` select the ends of the deployment's ordered active levels. A low level can still reason. A numeric budget asks for reasoning tokens on a deployment that supports that control. It neither predicts actual use nor sets a price. A conversion between effort and tokens would promise a relationship the provider may never honor.

Effort and a budget normally request thinking on. A deployment can support both together or allow independent response effort while thinking is off. For a new choice with a known deployment the Engine checks these combinations, sampling restrictions and the output cap before returning a handle. It checks tool compatibility once the rendered tools are known. A role awaiting a deployment defers deployment checks until binding. The loop keeps its selected role or catalog handle and requested options at entry, including for retries and summaries, so a handler's switch affects later work.

An invalid option leaves the current handle untouched. Lua can catch `kind = "lua"`, `code = "invalid_value"` and distinguish `unsupported_setting`, `unknown_capability`, `conflicting_settings`, `requirement_conflict` and `invalid_value` by `reason`. Only `reason = "unsupported_setting"` with `name = "effort"` means the deployment offers active levels but lacks the requested literal level. Rust callers use `Error::is_unsupported_effort()` for the same check. This lets the caller choose an acceptable substitute without retrying when the deployment lacks thinking, named levels or another control.

### A model handle is a value with fields only, and a `models` function takes it as its first argument

`models.current()` returns the chain's selection. `models.available()` lists the catalog's deployments independently of role settings. Each handle exposes read-only facts about its current deployment. `thinking_mode`, `effort_levels`, `default_effort` and `budget_range` describe capabilities. `context`, `context_kind` and `max_output` describe limits.

`thinking`, `effort` and `thinking_budget` report effective choices for a known deployment. Leaving effort to the provider reads as nil even when the catalog advertises a default. For an unresolved role, `model_id`, `provider`, `description` and `context` read as nil and the handle retains requested settings such as `highest`. `temperature` and `max_tokens` report the prompt's settings, so a required transport default remains distinct from a cap the prompt chose. A prompt runs the handle with `models.infer(model, prompt)`, `models.loop(model)` or `models.compact(model)`.

A handle has only its fields, so the `models` functions are the one way to run a model. The owner's reason: "Simpler implementation. Simpler mental model for authors. This is best for AI because only one way to do things."

## 3. `models.infer` and `models.loop`

### A model request starts from a Lua call

The Engine sends a request to a model when Lua calls `models.infer` or `models.loop`. A prose block sets the `prose` global, and Lua decides what to do with the text, as in `models.infer(prose)`.

Every request is an explicit call because a loop that the Engine started implicitly would hide model execution.

### `models.infer` sends one prompt as one round, on a fresh conversation with an empty tool list

`models.infer(prompt)` runs on the chain's current model, and `models.infer(model, prompt)` runs on a handle. The Engine issues one `Effect::Chat` with a single user message and returns the visible text. The call leaves `messages` untouched, so it works inside a tool handler. A request for the caller to run a tool fails with `MalformedResponse` because this round offered none.

### `models.loop` runs model rounds over the section's `messages` and returns nil or a stop tool's value

`models.loop()` sends the section's `messages` to the chain's current model, and `models.loop(model)` sends every round to the model handle's binding. A reply can mix visible text, reasoning and calls. The Engine checks the whole batch of client calls against the section's frozen tools before running any handler ([Tools and Packs](tools-and-packs.md)). It commits the complete assistant turn and its results together in call order, then continues. Provider-executed calls stay in the reply because the provider already performed them.

An ordinary final reply appends one assistant record and returns nil, so the caller reads the reply as `messages[#messages].content`. When the Static Set includes an adhoc tool with `stop = true`, `models.loop` exits only through an accepted call to a `stop = true` tool and returns that handler's scalar return value (or nil on a bare `return`).

The call leaves the list implicit because a section has exactly one, so a list argument would have one legal value.

### Each round of a loop is a coroutine yield, so loops in fanout arms take turns

The loop yields each model request and each tool request from the block's coroutine. The scheduler runs other chains while a round waits, so several fanout arms can each run a loop and advance round by round. The rules of the loop are a Rust state machine that a Lua function steps ([The Engine](engine.md)).

The yields are in Lua because a loop written as async Rust on the scheduler's thread would make every other arm wait while one arm's loop waited on a model. The rules are in Rust so that typed tests can check them.

### A section runs one loop or one compaction at a time

A `models.loop` or `models.compact` call that starts while a loop or a compaction runs in the same section raises an error of kind `lua`. For `models.loop`, the text includes "ask a side question with models.infer(prompt)". Such a call can start from the handler of an adhoc tool ([Tools and Packs](tools-and-packs.md)), where `models.infer` and `tools.call` work.

The Engine refuses the nested loop or compaction because its records would interleave with the outer loop's in-flight batch of tool calls.

### Adhoc tools with `stop = true` end `models.loop` once their tool-call batch commits

`tools.adhoc(attrs, f)` accepts `stop = true` (`false` by default, exposed as `tool.stop` on every tool object). When a model turn calls a `stop = true` adhoc tool and its handler returns normally without rejecting - either returning nothing (`nil`, recorded as `""` in `messages` and returning `nil` from `models.loop`) or returning a non-nil, non-`false` scalar value `val` (recorded as text in `messages` and returned as `val` from `models.loop`) - the loop commits the assistant tool-call record and all tool results to `messages` atomically, then returns immediately without starting another model round or re-reading the inbox. When a `stop = true` handler returns `nil, reason` or `false, reason` with a string `reason`, the Engine records `reason` as the tool result in `messages` and continues to the next model round so the model can finish prerequisites first.

Three structural rules govern `stop = true` tools inside `models.loop`. First, at most one `stop = true` tool call may appear in a turn and it must be the final tool call of that turn; if a turn calls two `stop = true` tools or places a `stop = true` call before a later tool call, the Engine executes none of the turn's handlers, records a batch-conflict error on each call, counts one invalid-argument turn on the offending stop tools, and continues to the next round (aborting with `tool_invalid_arguments` on the fourth consecutive broken turn). Second, if an earlier sibling call in the same turn failed argument validation - either an adhoc tool failing schema validation or a Pack tool returning `tool_invalid_arguments` - the Engine skips running the `stop = true` handler for that turn with a trusted skip notice so the model repairs the broken sibling first. Third, whenever at least one `stop = true` tool sits in the section's frozen Static Set, a plain-text reply or post-tool empty `"stop"` reply appends a user reminder naming the `stop = true` tool(s) and continues to the next round up to `max_tool_iterations`, guaranteeing that every normal return from `models.loop` ran and accepted a `stop = true` tool.

Ending the loop declaratively through `stop = true` lets structured extraction, verdict, and multi-item intake sections finish in one model round without a throwaway confirmation turn or manual post-loop assertions, while keeping `messages` valid for any follow-up `models.loop` call in the same section.

### A prompt writes its own chat loop from `tasks.receive` and `models.loop`

A conversation with a person is a Lua loop in one section: `messages:user(tasks.receive())`, then `models.loop()`. The built-in chat prompt is that loop. A task that waits for follow-up messages loops over `models.loop()` and `tasks.reply` ([Tasks and fanout](tasks-and-fanout.md)).

## 4. Rounds, replies, and limits

### The loop judges each answer in a fixed order

The loop handles overflow by compacting. Pending client calls take priority over any text in the same reply. Otherwise, visible text or a provider-executed call finishes the reply, subject to the stop tool and inbox rules.

Calls require a complete turn ending in `stop` or `tool_calls`. Some models finish complete calls with `stop`. A length limit, filter or unknown ending can interrupt a batch even when the arguments already parse, so the entire batch fails.

### An empty reply raises `empty_model_reply`, except after an answered tool call

A reply is empty when its visible text is blank and its list of tool calls is empty, even when it has reasoning text. The loop accepts an empty reply or `EmptyReply` failure when the finish reason is `stop` and this loop call has answered a tool call. It then appends an assistant record with empty content.

A reply with only reasoning text is empty because the client refuses to promote reasoning into the answer. The exception exists because a prompt may ask only for tool calls: the model then does all its work through the calls and legally exits the loop with an empty reply.

### One `models.loop` call runs at most 24 rounds by default

The cap counts the rounds that one call starts, the final text round included. After the tool results of the last allowed round, the loop raises an error of kind `tool_loop_exhausted`, unless a `stop = true` tool handler in that round accepted and ended the loop. A `models.infer` round, the retry after a compaction, and a request sent again for a message are outside the count. A prompt sets its own cap with `max_tool_iterations`, from 1 to 1000, under the Host's ceiling ([Tools and Packs](tools-and-packs.md)).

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

## 5. Messages and the section's conversation

### The Engine creates one message list with each section VM and names it `messages`

`messages` is a Rust list that Lua reads as a userdata. A section VM has exactly one, and every `models.loop` call in the section runs over it. The `_G` guard, the Engine's metatable on the Lua globals table ([The prompt language](prompt-language.md)), returns that list on each read of `messages` and raises an error on an assignment. The list also stores the section's tool list from its first loop round ([Tools and Packs](tools-and-packs.md)).

Rust owns the list so that the Engine sees every append and every compaction. A section has one list because several lists would make it unclear which list owns the tool list, and whether a tool offer between two loops is a change.

### Every section entry starts with an empty conversation

Each entry into a section builds a fresh VM, so `messages` starts empty in a section that the walk enters, a `jump` target, a `call` child, a task, and a fanout arm. The preamble is a section entry too, so the section after it starts with an empty list. A library loaded with `require` uses the list of the section that loaded it. A prompt passes data between sections through `var` and the store ([The prompt language](prompt-language.md)).

The owner's rule: "the whole point of Runvil is that sections clear the history! if someone wants history preserved, they stay in the section".

### A section appends records and rewrites them with `replace`, `prune`, and `clear` outside a running loop

The methods `system`, `user`, `assistant`, `tool`, and `append` add one record at the end of the list and return the list. `messages:replace(first, last, records...)` swaps a range of records for other records and checks the cross-record structural rules before committing the edit. `messages:prune()` removes every record and tool-call batch marked `meta.compact = "discard"`, and `messages:clear()` removes every record while keeping the last send and the frozen tool sets. While `models.loop` or `models.compact` is running in the section, `replace`, `prune`, and `clear` raise an error, and an assignment such as `messages[2] = x` always raises an error.

`replace`, `prune`, and `clear` are refused while a loop runs so that an adhoc tool handler cannot mutate the conversation underneath an in-flight batch of tool calls.

### Lua reads a record as a read-only view

`#messages` is the record count. `messages[i]`, `pairs`, and `ipairs` return each record as a view, a userdata with the fields `role`, `content`, `tool_calls`, `tool_call_id`, and `meta`. A write to a view raises an error. A model turn exposes visible text and client calls. Copying the view directly within `messages` preserves the private output. Converting it to JSON exposes only the Lua fields, so a tool cannot read or forge provider replay data.

The view is a userdata because a proxy table in its place would convert to JSON as an empty table.

### System records form the leading block of the list

The list refuses an edit that would put a system record after a record with another role. A list may start with several system records, and the projection, the step that converts the records into the request's messages, composes them into one system message for the request.

The owner's reason: "Because of prefix cache invalidation, changes to the prefix of the messages should be visible and explicit". A list that accepted a system record at any position, and merged the system records at the front for each request, would rewrite the prefix implicitly and discard the provider's prompt cache.

### The list checks a record when Lua adds it, and the projection checks the whole list before each request

At the builder call, the list checks one record's role, content, and tool fields, and drops any field outside a record's own fields. It refuses a record whose data nests more than 127 arrays and objects deep, with the record's own object and the arrays and objects around a field's value counted, so a `meta` nests at most 126 deep and the arguments of a tool call at most 124. It refuses a record whose data holds more values than one conversion to data may hold, which is one eighth of the VM's memory limit, with the record's own object and its `role` counted. It refuses a record whose data holds more bytes of text than one conversion may hold, which is the VM's memory limit in bytes, with the keys of its objects counted.

An authored call needs a nonblank string for both its id and its name. The builder reports the record and call positions before changing the list, so Lua can correct the entry in place.

Before each request, the Engine checks that local call ids are unique and that one result for each client call follows its batch directly. A model must support tools even when only the history contains a tool exchange, because the request still sends that exchange. When a model reuses an earlier id, the loop adds a numeric suffix (`_2`, `_3`, and so on) to the local call and result. Run events and the next request use the provider's original id. The Engine can join consecutive user records or combine Lua-authored assistant text with the following assistant record. It preserves model output item by item, including tool error status and signatures, so the next request reproduces the exchange.

The first check runs at the builder call so that a malformed record fails there, before `models.loop` runs. The depth rule is for the whole record because a view converts to the record's data, and data nests at most 127 deep ([The prompt language](prompt-language.md)): a deeper record would be one that Lua reads and cannot append again. The size rules are for the whole record for the same reason: a builder converts each field by itself, so each field can be within a limit and the record past it. The loop appends the tool calls of a model as the model gave them, with no such check, so a record of the loop can nest deeper, hold more values, or hold more text, and a view of that record does not convert. The projection enforces the pairing because OpenAI-shaped models reject unanswered tool calls.

### A record can have `meta`, which Lua reads and the projection omits

`meta` is any JSON value of at most 8192 bytes as compact JSON. JSON null counts as absent. Lua sets it as the last argument of a builder or as a field of an appended record, and reads it from a view. When `meta` is an object with a `compact` field, the list checks at the builder call that `meta.compact` is `"pin"` or `"discard"` (or `null`). The field stays local to Lua. Model replies retain their own replay data separately.

The field exists so that a prompt can attach metadata and compaction hints (`meta.compact`) that survive in the list, while each read of a record returns a new view. Although the provider never sees `meta`, replay checks it because it can change which messages survive compaction.

### A Chat record logs the messages that are new since the list's previous send

When the Engine issues a round, it compares the request with the list's previous one, including ordered blocks and replay data. The effect's record names the earlier round as `after`, counts the equal leading messages as `keep`, and logs the messages that follow them ([The Engine](engine.md)). The Engine does this after the check against the context window passes, so the log contains only rounds that passed that check.

A record of the whole list for every round would make the run log grow with the square of the number of turns. The form with `after` and `keep` is less complex than exact deltas, and its price is a little extra log at each compaction.

## 6. The context window and compaction

### The loop and compactor share one input allowance

`max_tokens` limits generation on each round, including reasoning where the provider counts it. A cap above `max_output` or one that would fill a shared window fails instead of shrinking silently. A shared window reserves the explicit cap or required transport cap once. When the provider chooses the cap, the reserve is an estimate. Independent windows keep the full input allowance. Any separate input ceiling applies after this calculation.

Before each loop round the Engine compares estimated input with the known allowance. Above 85 percent and up to an exact fit, compactable history can trigger early compaction. Only an estimate above the allowance counts as a failed turn at this check. A request with nothing older to compact passes up to and including the limit. A `models.infer` request validates its settings but skips the conversation precheck. A provider rejection for excessive input then raises `model_failure`.

The estimate includes reasoning and private replay data. Cached input still counts. Reusing a previous token count requires the same model and an exact prefix including the original output, because two replies with the same visible text can take different amounts of context. Tool schemas and image token costs fall outside the estimate.

### Replay checks the exact input before reusing a compaction budget

The journal records whether a loop round fit, needed early compaction or exceeded the allowance. It checks the original records and tool definitions before replaying that decision. For automatic and explicit compaction it matches the trigger and a digest of the full records, including metadata, tool ids, result status and private output. This checks the input without saving another copy of the conversation at every round.

The Engine runs the same compactor with the saved input allowance. It can reproduce pruning alone or build the same summary prompt and splice in the saved summary reply, even when today's window would fit the whole conversation. A new round in the same loop uses current limits and ignores usage from replayed replies. A loop request already issued at the cutoff must fit the current deployment as issued. If it exceeds the known allowance, the Harness returns `context_exhausted` before sending it.

### The Engine runs deterministic pruning steps first and summarizes through `infer` only when needed

When the precheck or the near-limit gate triggers, or when the provider rejects a request as too large, the loop takes a snapshot of the records and runs the built-in Rust compactor over `messages`. The compactor keeps the leading `system` block in place and groups each `assistant` tool-call record with its `tool` result records as an atomic unit. It climbs a deterministic pruning ladder before calling the model: first dropping any record or unit outside the leading `system` block marked `meta.compact = "discard"` (unless a member of the unit is marked `meta.compact = "pin"`), then eliding oversized string argument leaves on completed tool calls outside the recent tool batches while keeping file path and identifier keys, and finally clipping oversized `tool` result texts on those older batches to head and tail excerpts on UTF-8 character boundaries. Whenever a deterministic step frees at least 15 percent of the usable input budget and brings the estimated conversation to or below 75 percent of that budget (or leaves nothing summarizable before the kept tail), the Engine rewrites `messages` in place and retries the round without issuing an `infer` call.

An exchange with provider replay data or opaque blocks stays intact until the compactor summarizes or discards the whole unit. Trimming an argument or result inside it could invalidate a signature.

Deterministic pruning runs first on both small and large models because avoiding a model round preserves exact failure signals, keeps latency low, and avoids rewriting the whole conversation prefix when trimming old tool payloads suffices.

### When deterministic pruning is not enough, the Engine summarizes older turns using a window-tiered handover prompt

When the conversation still needs summarization, the compactor selects a cut point that keeps recent turns intact (or cuts before the recent atomic tool-call batches when a single user prompt is followed by many tool rounds), preserves any record or unit in the earlier window marked `meta.compact = "pin"` in order, and summarizes the remaining records in that window through an `infer` round into one `user` record prefixed with `Summary of the earlier conversation: ` and marked `meta = { summary = true }`. When the non-summarizable records alone already exceed the usable input window, or when the window holds only an existing summary record with no newer turns beside it, the compactor skips the `infer` call. On small context windows, the summarization prompt scales its byte budget to the model's window, carries forward standing user instructions, degrades older tool outputs progressively before dropping the oldest turns, and requests a concise handover; on large windows, it merges any prior summary record, lists read and modified file paths from summarized tool calls, and requests a structured handover within a 48,000-byte total prompt budget. Before building the summary record, the Engine strips `<think>` and `<analysis>` blocks from the reply.

### A compacted list after an overflow must shrink

After compaction, the Engine checks that the projected list's token estimate is below the snapshot's. When nothing in the window can be pruned or summarized, when the summary reply is blank after stripping reasoning tags, or when the compacted list did not shrink, the Engine restores the snapshot and raises an error of kind `context_exhausted` with `reason` set to `precheck` or `provider` (or raises the `infer` failure if the `infer` round failed). An uncaught `context_exhausted` error ends the run with the code `ContextExhausted`.

### An overflowed round compacts once, and its retry is outside the round cap

After a compaction the loop sends the round again and leaves the round count as it was. When the retry overflows as well, the Engine restores the snapshot and raises `context_exhausted`. A retry that fails another way, such as a provider error or a stop, leaves the compacted records in the list.

### `models.compact` runs the built-in compactor on demand, and `messages:prune` drops discardable records synchronously

`models.compact()` and `models.compact(model)` run the built-in compactor once over `messages` outside a loop, using the chain's current model or the given model handle for the budget and any summary `infer` round, and return nil. When nothing before the kept tail can be pruned or summarized, `models.compact` leaves `messages` as it is and returns nil. The call raises an error while a loop or a compaction runs in the section. For synchronous cleanup with no model call, `messages:prune()` drops every record and tool-call batch marked `meta.compact = "discard"` across the list.

## 7. Inference clients and the broker contract

### A configured client is the broker

For one model, the Host builds `Client::new(endpoint)?.model(model)?` or `Model::resolve(&endpoints, selector)?`. For multiple models or roles it builds a `Broker` with `Broker::builder()` from selector strings, configured `Model` handles, or both, and can retrieve a configured handle with `broker.model(&id)?`. The Host configures request limits before putting the client or broker in an `Arc` and passes a clone to each `RunSetup::new` or `Session::setup`.

Import `InferenceBroker`, `OfflineBroker` and the shared request and reply types directly from `runvil_types`. `Model` and `Broker` implement the trait in `runvil_host::client`. A Host can implement the same trait once for custom routing across ordinary and journaled runs.

### A direct model's capabilities describe its deployment

Direct startup uses local facts for the selected provider, protocol and model. A Host can supply verified facts for a specific endpoint and apply local limits last. A model loaded with a smaller window uses that window even if the weights support more. The endpoint matters because two servers accepting the same request format can honor different controls. Plain inference remains available for an unrecognized deployment, while an explicit reasoning choice requires verified support.

The endpoint uses those same facts when deciding whether to send a reasoning switch or rely on an active default. Anthropic Messages requires an output cap, so the endpoint bounds the default by the deployment's output limit before it checks the reasoning budget and shared window. An explicit cap above the limit fails because lowering it would change the caller's choice.

### One request selects one model

The built-in OpenAI credential serves both `openai` for Chat Completions and `openai-responses` for Responses. The Host selects the route explicitly because the protocols differ in reasoning and tool support. Both use the same configured API root.

Responses sends the selected local history each round with provider storage disabled. A private item can travel only to its original endpoint ID and API root. Switching models on that endpoint is allowed. Editing the prefix, changing models or compacting history can cause the provider to discard reasoning. A truncated turn never authorizes tool calls.

`InferenceBroker::infer(request, on_event)` runs one turn. `InferenceRequest::prompt(model, text)` asks a question. `InferenceRequest::new` accepts the full conversation, tool definitions and options. A tool advertises its effective wire name, description and input schema. The caller decides which tools it will run.

The Gemini route removes `$defs` from tool schemas. It rejects a local reference into those definitions before sending the request because the provider would receive a reference without its target. A property name or example that looks like a reference remains data.

The request's `ModelId` is the only selection. The options describe how to run it, so a second model name cannot override the binding. A direct client targets an endpoint and upstream model. A new request can send earlier conversation content to the current provider. The client checks that the route can preserve the original signed blocks and private data before sending.

Model names must contain a non-whitespace character and be free of control characters, so the reply can name the same model verbatim. An exact effort must name an active level. Serialization rejects an exact `highest` or `lowest` because decoding would turn it into a relative choice.

`InferenceOptions::resolve_for` checks standalone choices against the same deployment facts as a Lua handle. `InferenceRequest::resolve_for` freezes the selection for a request. Keeping the requested options alongside the effective ones explains which concrete level a relative choice selected without asking the caller to implement level ordering.

### Previews are for display, and only a finished reply permits dispatch

An optional callback receives indexed previews while a reply forms. Dropping the future ends callbacks. With or without a callback, the client requires both the provider's completion signal and the end of the HTTP response body. A provider can finish generating text before it reports how many tokens it used. The client checks the whole reply so the timing of network reads cannot change which messages it accepts.

A broken stream fails the turn because even complete-looking arguments may be the start of a longer batch. The client never retries an accepted stream or falls back to a less expressive protocol.

The Anthropic and Gemini stream readers charge a partial UTF-8 character to the unfinished event after processing earlier event boundaries. A network chunk split cannot cause a completed event at the size limit to fail because the next character started in the same chunk.

### The original output is the conversation

`InferenceResponse` keeps the ordered assistant messages. `visible_text()` joins text and refusals, `reasoning_content()` reports reasoning separately, and `pending_calls()` lists only work for the caller. Construction and decoding enforce the same rules: call ids and names must be nonblank, arguments must be objects and ids must be unique within the turn.

The direct client keeps signed blocks and the other provider data needed to continue a conversation in their original positions. Network request and response bodies serve only to send and decode the turn. Keeping them alongside the answer would repeat the conversation on every round.

`model()` is a local label, often the requested model. `reported_model` preserves a nonblank name supplied by the provider, even if `with_model` replaces the label. The journal records the configured provider, requested model and optional reported name with the answer for inspection. Replay checks the output and stop reason independently of those labels.

`reply.exchange(results)` checks one result per pending call and returns the original output followed by the results in call order. The caller appends that exchange and sends the full history next time. Rebuilding a turn from its text and calls would lose their positions, provider work and signatures on otherwise empty blocks.

### The receive timeout restarts with each chunk, and the client owns the request limits

By default `Client` and `Model` wait at most 120 seconds for the response headers and then for each next chunk, and accept at most 16 MiB for one reply. A stream that continues to send data completes, and a silent stream fails with the code `Timeout`. The Host can set both limits with `with_request_limits(receive_timeout, max_response_bytes)`. `Client` uses its limits for model discovery and as defaults for new `Model` handles; overrides on a `Model` affect only that handle.

The timeout restarts with each chunk because a cap of 120 seconds on the whole reply would end a long thinking turn.

On inference timeouts the message and `ErrorFact::Reason` distinguish waiting for the server to respond (`inference_headers`), reading its rejection (`inference_error_body`) and receiving an accepted reply (`inference_reply_body`). This explains the interruption. Even while the caller waits for headers the provider may already have acted on the request.

### The client paces concurrent rounds against provider rate limits and retries transient throttling

Direct brokers in a shared pool use one record per service, port and credential across models. Looking up another identity releases an unused record only after all send restrictions expire. This keeps a busy model or credential on its original budget even when many others run at once.

The client tracks remaining token and request budgets, reset times and a rolling 60-second prompt-token window reconciled from reported usage. Requests whose estimated tokens exceed a learned per-minute limit wait only for active tokens in the window to age out before trying.

On a 429, 503 or 529, the client applies the retry delay from the headers before reading the body. Sibling requests still wait if the read fails or the caller cancels it. The client caps the shared cooldown at 65 seconds and retries transient failures up to three times.

For a 429, a hard quota such as a zero limit takes precedence over a retry hint. Otherwise the client reads the whole delay in phrases such as “retry in 5 minutes 1 second”. A delay above five minutes rules out treating a quota message as transient. The shorter wait limit for a model request still applies, so a rate-limit error can reach the caller without a retry.

Pacing in the client lets a prompt keep one concurrency setting across provider tiers instead of stampeding an endpoint that is already throttling.

### A model failure's prose is a fixed phrase, and provider text is only in the message

A failed round is an `Error` with a model code such as `Overloaded`, `Timeout`, or `ContextOverflow` ([The Engine](engine.md)). Its `prose` field, the text that a model reads, is the code's fixed phrase, with ` (status N)` appended for an HTTP status. The client can append escaped provider text to the error's message. Responses omits upstream inference error details because they can echo private history. Lua receives the prose. In Lua a caught failure has the kind `model_failure`, and a round on a chain that lacks a model has `model_required`.

Lua has these kinds because a single kind, `internal`, would cover unrelated conditions, and a model that reads a caught 503 would see `internal`.

### The endpoint supplies credentials for discovery and inference

`Client` uses the endpoint's `SecretString` for both model discovery and inference. It sends a bearer token for Chat Completions, `x-api-key` for Anthropic and `x-goog-api-key` for Gemini. A keyless endpoint sends requests without authentication. The client redacts the key in debug output.

The Host can offer Brave Search to trusted Plugins through `provide_web_search` independently of the selected model ([The Harness and the Host API](harness-and-host.md)).

## 8. Planned work

- **A scoped model switch.** A Lua form that switches the model for one block of work and restores it afterward. `models.use` switches the model for the rest of the chain, and a prompt restores the earlier model with a handle saved from `models.current()`.
- **A role for compaction.** A role beside the fixed set that names the model for compaction. Compaction runs its summary `infer` round on the loop's model or on the handle passed to `models.compact`, and the item waits for evidence of what compaction needs.
- **Tool schemas and images in the precheck.** A token count for tool schemas and image parts. The estimate omits both, and the item waits until retries overflow at the provider or image summaries fail the shrink rule.
- **Tool ids in records.** A record whose tool call names the tool by its id, such as `web/fetch`, as Lua does. The record has the wire name, such as `web_fetch`.
