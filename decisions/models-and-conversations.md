# Model calls and conversations: design decisions

This page covers how a prompt calls a model and what a conversation is: the `models` API, model roles, the model loop, replies, limits on a round, messages, compaction, and the client that sends a model request. A prompt names a model role, and the Host decides which model fills each role. Lua starts every model request: `models.infer` sends one prompt, `models.loop` runs rounds of model replies and tool calls over `messages`, the one conversation of a section entry, and `models.compact` compacts `messages` on demand. An adhoc tool declared with `stop = true` ends an active `models.loop` once its tool turn commits and returns its accepted scalar value. When `messages` exceeds the model's context window, the Engine compacts the conversation in Rust. The Engine asks for each round as an effect, and the Host's broker sends it. The standard broker uses the Gateway client.

## 1. Model roles and the models that fill them

### Every prompt has a fixed set of model roles, and the Host maps each role to a model

The roles are `default`, `strong`, `small`, `fast`, and `creative`, the variants of `ModelRole`. A prompt names a role, and the Host decides which model fills it, so one prompt file runs on any Host's models.

The names are fixed because a label that a prompt declared for itself would be an empty formality: the Host would bind every such label to the same model.

### The `models:` key is optional and states requirements

Under `models:` in the front matter, a prompt maps a role name to optional requirements: `min_context`, a token count, and `thinking`, true or false. A prompt that omits the key runs on the Host's `default` model. The parser refuses a role outside the fixed set, any other field, a repeated role, and `min_context: 0`.

The key is optional so that a typical prompt leaves it out, and a prompt with a requirement can still state it. `thinking` is a requirement on a role's model. The owner's reason: thinking "is a property of a model not a model role".

### The Engine's caller passes one map from role to model, and `default` fills each role that the map omits

The caller passes a map from `ModelRole` to `ModelInfo` to `RunParams::with_models`. Before any Lua runs, the Engine builds a `ModelBinding`, one model with its request settings, for each role, and uses the `default` entry for a role that the map omits. An empty map tells the Engine that the Host lacks a model. Every role is then empty, and `models.infer` and `models.loop` raise an error of kind `model_required`.

### The run's first step checks each declared requirement against the model that fills the role

A role's `min_context` fails on a model with a smaller context window. `thinking: true` fails on a model whose mode is `Never`, and `thinking: false` fails on one whose mode is `Always`. A `Switchable` model passes both, and each round on the role sends the switch as the request field `chat_template_kwargs.enable_thinking`. A failed check, or a map that has entries and lacks `default`, ends the run at its first step with the code `requirements_unmet`.

A `Switchable` model passes `thinking: false` because it can honor the requirement: the role's binding asks for thinking off.

### The Harness resolves the run's role map and catalog from `broker.models()`

The Harness asks the Host's broker for its model list ([The Harness and the Host API](harness-and-host.md)), resolves every `(role, model_id)` in `RunSetup.role_models`, and fills `default` when `role_models` omits it from `RunSetup.selected_model` (or the first listed model when `selected_model` is `None`). The Harness passes both the resolved role map and the fetched `ModelCatalog` to `RunParams`, so prompts can route roles to distinct models and inspect `models.available()`. A model id has a namespace and a name, as in `gateway/fast`, and a request names the model by the name part.

## 2. Choosing a model in Lua

### A chain owns its current model, and `models.use` switches it for the rest of the chain

A chain is the scheduler's record of one sequence of section entries ([The Engine](engine.md)): the main walk through the sections, a `call` child, or a task. A round that names a handle runs on that handle, and every other round runs on the chain's current model. `models.use('strong')` switches the chain for the current section and for every section it enters afterward, and `models.current()` returns a handle for the current model.

The chain owns the selection so that one model choice applies across sections and in fanout arms. The lasting switch can raise a run's cost by accident, so an author who wants one expensive step saves `models.current()` first and passes that handle back to `models.use`.

### A `call` child, a task, and a fanout arm start on a copy of the parent's current model, and an executed prompt starts on `default`

A `call` child, a `tasks.spawn` task, and each fanout arm copy the parent chain's current model when the Engine dispatches the call or the spawn. A later `models.use` in the child changes only the child. A prompt that an `execute` runs starts on the `default` role of its own model set, whatever model its caller is on, and a `models.use` in it leaves the caller's model as it is ([The prompt language](prompt-language.md)). The main walk starts on the `default` role. The preamble, the Lua before a prompt's first heading, is the first section of that walk ([The prompt language](prompt-language.md)), so a `models.use` there is still in effect in the sections after it.

The Engine copies at dispatch because a spawned task can wait in a queue before it starts, and a copy taken at the task's start would include a later switch in the parent. [Tasks and fanout](tasks-and-fanout.md) describes the model-first form of `tasks.fanout`.

### `models.use` takes a role name or a handle, and sampling options

`models.use('strong', { temperature = 0, max_tokens = 4096 })` selects the role and sets the options on the selection. `temperature` is a number from 0.0 to 2.0, `max_tokens` is a positive integer, and any other key raises an error. A handle saved from `models.current()` restores an earlier selection with its options.

The options are arguments of `models.use` because a prompt needs to set `max_tokens` section by section. The value is also arguably outside the prompt's contract, which the front matter states. A second call with a role name replaces the options, because a merge across calls would make a section's settings depend on its call history. The client sends a temperature as declared, and a provider's refusal of the value fails that round.

### A model handle is a value with fields only, and a `models` function takes it as its first argument

`models.use`, `models.get`, `models.current`, and `models.available` return model handles, userdata values over frozen `ModelBinding`s. Lua reads `name`, `label`, `model_id`, `description`, `context`, `max_output`, `provider`, `kind`, `images`, `voices`, `thinking`, `temperature`, and `max_tokens`. `provider`, `max_output`, and `kind` are the provider id, maximum output token limit, and workload kind that the Host's catalog names, or nil; `images` is a boolean and `voices` is an array table of voice names. A prompt writes a call on a handle as `models.infer(model, prompt)`, `models.loop(model)`, or `models.compact(model)`.

A handle has only its fields, so the `models` functions are the one way to run a model. The owner's reason: "Simpler implementation. Simpler mental model for authors. This is best for AI because only one way to do things."

### `models.get` returns a role's handle and leaves the current model as it is

`models.get('fast')` returns the handle of the `fast` role. A role name is a string that Lua passes as an argument. A name outside the roles raises an error that lists them.

A prompt names a model by its role, and the Host chooses the model that fills each role ([The Harness and the Host API](harness-and-host.md)).

## 3. `models.infer` and `models.loop`

### A model request starts from a Lua call

The Engine sends a request to a model when Lua calls `models.infer` or `models.loop`. A prose block sets the `prose` global, and Lua decides what to do with the text, as in `models.infer(prose)`.

Every request is an explicit call because a loop that the Engine started implicitly would hide model execution.

### `models.infer` sends one prompt as one round, on a fresh conversation with an empty tool list

`models.infer(prompt)` runs on the chain's current model, and `models.infer(model, prompt)` runs on a handle. The Engine issues one `Effect::Chat` with a single user message and returns the reply text. The call leaves `messages` untouched, so it works inside a tool handler. A reply with tool calls fails with the code `MalformedResponse`, which a Host may retry.

### `models.loop` runs model rounds over the section's `messages` and returns nil or a stop tool's value

`models.loop()` sends the section's `messages` to the chain's current model, and `models.loop(model)` sends every round to the model handle's binding. When the model asks for tools, the loop runs the calls ([Tools and Packs](tools-and-packs.md)), appends an assistant record and the tool results, and sends the next round. When no `stop = true` tool sits in the section's Static Set and the model replies with text, the loop appends one assistant record and returns nil, so the caller reads the reply as `messages[#messages].content`. When the Static Set includes an adhoc tool with `stop = true`, `models.loop` exits only through an accepted call to a `stop = true` tool and returns that handler's scalar return value (or nil on a bare `return`).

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

The loop reads a round's answer in this order. For an overflow, the loop runs the built-in compactor. For tool calls, it starts a batch of calls. For a text reply, it appends an assistant record and returns. For an empty reply that finished with `stop`, after this call answered a tool call, it returns as well. For any other answer, it raises an error of kind `empty_model_reply`.

A reply with tool calls starts a tool round whatever its finish reason, because llama.cpp and vLLM routinely finish a tool-call round with `stop`.

### An empty reply raises `empty_model_reply`, except after an answered tool call

A reply is empty when its text is blank and its list of tool calls is empty, even when it has reasoning text. The Gateway client fails such a round with the code `EmptyReply` and adds the provider's finish reason. The loop accepts the round as its normal end when the finish reason is `stop` and this loop call has answered a tool call. It then appends an assistant record with empty content.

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

`#messages` is the record count. `messages[i]`, `pairs`, and `ipairs` return each record as a view, a userdata with the fields `role`, `content`, `tool_calls`, `tool_call_id`, and `meta`. A write to a view raises an error. A view converts to the record's JSON form when Lua appends it or passes it to a tool.

The view is a userdata because a proxy table in its place would convert to JSON as an empty table.

### System records form the leading block of the list

The list refuses an edit that would put a system record after a record with another role. A list may start with several system records, and the projection, the step that converts the records into the request's messages, composes them into one system message for the request.

The owner's reason: "Because of prefix cache invalidation, changes to the prefix of the messages should be visible and explicit". A list that accepted a system record at any position, and merged the system records at the front for each request, would rewrite the prefix implicitly and discard the provider's prompt cache.

### The list checks a record when Lua adds it, and the projection checks the whole list before each request

At the builder call, the list checks one record's role, content, and tool fields, and drops any field outside a record's own fields. It refuses a record whose data nests more than 127 arrays and objects deep, with the record's own object and the arrays and objects around a field's value counted, so a `meta` nests at most 126 deep and the arguments of a tool call at most 124. It refuses a record whose data holds more values than one conversion to data may hold, which is one eighth of the VM's memory limit, with the record's own object and its `role` counted. It refuses a record whose data holds more bytes of text than one conversion may hold, which is the VM's memory limit in bytes, with the keys of its objects counted. Before each request, the projection checks the rules that span records: every tool call id is unique, and one result for each call follows an assistant record's tool calls directly. When a model repeats a tool call id from an earlier round, the loop stores the repeated call and its result under a numeric suffix (`_2`, `_3`, and so on) so the list keeps unique ids while the run events keep the id the provider sent. It then builds the request's messages. It joins consecutive user records into one message, and it joins consecutive assistant records that hold text alone into one message. A text-only assistant record also joins the assistant record with tool calls that follows it.

The first check runs at the builder call so that a malformed record fails there, before `models.loop` runs. The depth rule is for the whole record because a view converts to the record's data, and data nests at most 127 deep ([The prompt language](prompt-language.md)): a deeper record would be one that Lua reads and cannot append again. The size rules are for the whole record for the same reason: a builder converts each field by itself, so each field can be within a limit and the record past it. The loop appends the tool calls of a model as the model gave them, with no such check, so a record of the loop can nest deeper, hold more values, or hold more text, and a view of that record does not convert. The projection enforces the pairing because OpenAI-shaped models reject unanswered tool calls.

### A record can have `meta`, which Lua reads and the projection omits

`meta` is any JSON value of at most 8192 bytes as compact JSON. Lua sets it as the last argument of a builder or as a field of an appended record, and reads it from a view. When `meta` is an object with a `compact` field, the list checks at the builder call that `meta.compact` is `"pin"` or `"discard"` (or `null`). The projection sends `role`, `content`, `tool_call_id`, and `tool_calls` to the model. The records that the loop appends have plain text content and omit `meta`.

The field exists so that a prompt can attach metadata and compaction hints (`meta.compact`) that survive in the list, while each read of a record returns a new view.

### A Chat record logs the messages that are new since the list's previous send

When the Engine issues a round, it compares the request with the list's previous one. The effect's record names the earlier round as `after`, counts the equal leading messages as `keep`, and logs the messages that follow them ([The Engine](engine.md)). The Engine does this after the check against the context window passes, so the log contains only rounds that passed that check.

A record of the whole list for every round would make the run log grow with the square of the number of turns. The form with `after` and `keep` is less complex than exact deltas, and its price is a little extra log at each compaction.

## 6. The context window and compaction

### The Engine checks before each round of `models.loop` that the conversation fits the model's context window, and a `models.infer` request goes out unchecked

This check is the precheck. It estimates four characters per token plus four tokens for each message, adds a reserve for the reply, and compares the sum with the model's context window. When the binding sets `max_tokens`, the reserve is `max_tokens` clamped to the model's catalog `max_output` limit when one is known. When the binding omits `max_tokens`, the reserve is the model's catalog `max_output` capped at 20,000 tokens (and at one quarter of the window down to 8192 tokens), or one eighth of the window up to 8192 tokens when `max_output` is unknown, and at most half the window in every case. When the chain's previous round reported token usage and the request extends that round, the count starts from the provider's numbers. Before hitting the hard window limit, a request past 85 percent of the usable input budget (`context` minus the output reserve) that holds compactable history also triggers compaction before dispatch, while a request with nothing older to compact passes through until the hard precheck limit. A `models.infer` request skips the precheck and goes to the provider as written, and when the provider refuses it as too large, the call raises an error of kind `model_failure`.

The estimate omits tool schemas and image parts. A count for both is planned work.

### The Engine runs deterministic pruning steps first and summarizes through `infer` only when needed

When the precheck or the near-limit gate triggers, or when the provider rejects a request as too large, the loop takes a snapshot of the records and runs the built-in Rust compactor over `messages`. The compactor keeps the leading `system` block in place and groups each `assistant` tool-call record with its `tool` result records as an atomic unit. It climbs a deterministic pruning ladder before calling the model: first dropping any record or unit outside the leading `system` block marked `meta.compact = "discard"` (unless a member of the unit is marked `meta.compact = "pin"`), then eliding oversized string argument leaves on completed tool calls outside the recent tool batches while keeping file path and identifier keys, and finally clipping oversized `tool` result texts on those older batches to head and tail excerpts on UTF-8 character boundaries. Whenever a deterministic step frees at least 15 percent of the usable input budget and brings the estimated conversation to or below 75 percent of that budget (or leaves nothing summarizable before the kept tail), the Engine rewrites `messages` in place and retries the round without issuing an `infer` call.

Deterministic pruning runs first on both small and large models because avoiding a model round preserves exact failure signals, keeps latency low, and avoids rewriting the whole conversation prefix when trimming old tool payloads suffices.

### When deterministic pruning is not enough, the Engine summarizes older turns using a window-tiered handover prompt

When the conversation still needs summarization, the compactor selects a cut point that keeps recent turns intact (or cuts before the recent atomic tool-call batches when a single user prompt is followed by many tool rounds), preserves any record or unit in the earlier window marked `meta.compact = "pin"` in order, and summarizes the remaining records in that window through an `infer` round into one `user` record prefixed with `Summary of the earlier conversation: ` and marked `meta = { summary = true }`. When the non-summarizable records alone already exceed the usable input window, or when the window holds only an existing summary record with no newer turns beside it, the compactor skips the `infer` call. On small context windows, the summarization prompt scales its byte budget to the model's window, carries forward standing user instructions, degrades older tool outputs progressively before dropping the oldest turns, and requests a concise handover; on large windows, it merges any prior summary record, lists read and modified file paths from summarized tool calls, and requests a structured handover within a 48,000-byte total prompt budget. Before building the summary record, the Engine strips `<think>` and `<analysis>` blocks from the reply.

### A compacted list after an overflow must shrink

After compaction, the Engine checks that the projected list's token estimate is below the snapshot's. When nothing in the window can be pruned or summarized, when the summary reply is blank after stripping reasoning tags, or when the compacted list did not shrink, the Engine restores the snapshot and raises an error of kind `context_exhausted` with `reason` set to `precheck` or `provider` (or raises the `infer` failure if the `infer` round failed). An uncaught `context_exhausted` error ends the run with the code `ContextExhausted`.

### An overflowed round compacts once, and its retry is outside the round cap

After a compaction the loop sends the round again and leaves the round count as it was. When the retry overflows as well, the Engine restores the snapshot and raises `context_exhausted`. A retry that fails another way, such as a provider error or a stop, leaves the compacted records in the list.

### `models.compact` runs the built-in compactor on demand, and `messages:prune` drops discardable records synchronously

`models.compact()` and `models.compact(model)` run the built-in compactor once over `messages` outside a loop, using the chain's current model or the given model handle for the budget and any summary `infer` round, and return nil. When nothing before the kept tail can be pruned or summarized, `models.compact` leaves `messages` as it is and returns nil. The call raises an error while a loop or a compaction runs in the section. For synchronous cleanup with no model call, `messages:prune()` drops every record and tool-call batch marked `meta.compact = "discard"` across the list.

## 7. The broker and the Gateway client

### The Gateway client always asks for a stream, and a Host that sets `RunSetup::streaming` receives the pieces as they form

The Gateway client sends every request with `stream` set to true and calls a callback with each piece of text or reasoning. The standard broker uses the Gateway client, and its `chat` hands each piece to the callback the Harness gives the round. A Host that shows a reply as it forms sets `RunSetup::streaming`, and the Harness hands that callback each piece of a section's own round ([The Harness and the Host API](harness-and-host.md)). The Harness asks the Host's `InferenceBroker` for the finished reply either way, and the record holds it.

The client has one transport path, the stream, because two paths would diverge.

### A Host swaps models during a run by sending a round to another model

The broker sets another model name on a round's options with `CompletionOptions::with_model`, and Workshop's broker reads the model dropdown's pick for each round. The Engine's binding is the one from the run's start, so the precheck uses the first model's window. Reply events and the answer record name the model that the broker sent the round to, and the effect record names the role.

The swap happens inside the run because a separate run for each pick would cost the conversation.

### `gateway-types` defines the shared model vocabulary, and `gateway-client` sends the HTTP requests

`gateway-types` defines `Message`, `ToolInfo`, `Completion`, `ModelBinding`, `InferenceBroker`, `Error`, `CallMetrics`, and the model error phrases. `gateway-client`, in the same repository, contains the HTTP and the wire parsing: `GatewayClient` (also exported as `GatewayBroker`), the fetch of the model list, and `InferenceBroker` implementation. `harness-gateway-client` re-exports `GatewayBroker`, `GatewayClient`, `GatewayEndpoint`, and `SecretString`, and adds `provide_gateway_resources` and `TokioTimer`. The Engine's projection also writes wire format: it writes each tool call of an assistant record in the OpenAI function-call shape. Any program, another broker included, can use `gateway-types` and `gateway-client` for the wire.

The client is a repository of its own because the Host supplies inference and the Harness excludes tokio, so the Harness leaves HTTP to the Host, and a Host that uses the Gateway still needs a standard Gateway client. The client has no type of the Engine, so a program that does not use the Harness can depend on it alone.

### The client sends tools in the OpenAI function-calling format

The client writes each tool as an object of type `function` with a name, a description, and JSON Schema parameters, and sets `tool_choice` to `auto`. A reply is text or a list of tool calls: `CompletionResult::Text` or `CompletionResult::ToolCalls`. One function builds the request body, and the client's `AGENTS.md` makes that function "the only place the chat-completions body is shaped". A model with another tool format is the Gateway's concern.

### One function normalizes every reply, and reasoning text is separate from the answer

One function in the client reads the assembled reply and returns text or tool calls, the finish reason, and reasoning text. It reads reasoning from the first non-empty field among `reasoning_content`, `reasoning`, and `thinking`.

The function's module concentrates the wire quirks so that the rest of Runvil works the same across models. A new special case belongs in this module. Its growth is acceptable, and scattered special cases are the risk.

### The Engine's constructors check every reply, whichever broker built it

`ToolCall::from_parts` and `Completion::from_result` refuse a blank call id, a blank name, arguments of any JSON type other than an object, and two calls with one id. Checks of the wire format are in the client: the `[DONE]` sentinel, the byte cap, and a batch of tool calls cut off by a `length` or `content_filter` finish.

The checks that are independent of the wire format are in the Engine so that they run for every broker. The client fails a cut-off batch so that only calls with complete JSON arguments run.

### The receive timeout restarts with each chunk, and the client owns the request limits

The client waits at most 120 seconds for the response headers and then for each next chunk, and it accepts at most 16 MiB for one reply. A stream that continues to send data completes, and a silent stream fails with the code `Timeout`. The client sets the limits together, and the standard broker uses the defaults.

The timeout restarts with each chunk because a cap of 120 seconds on the whole reply would end a long thinking turn.

### The client paces concurrent rounds against provider rate limits and retries transient throttling

Clones of a client share one adaptive rate-limit pacer per model. When a provider reports remaining token or request budgets and reset times on a reply, or rejects a request with a transient rate-limit or overload status within a 65-second wait horizon, the client holds sibling requests behind a shared cooldown with staggered wake jitter, tracks a rolling 60-second prompt-token window reconciled from reported usage, and retries transient failures up to three times before surfacing an error. Requests whose estimated tokens exceed a learned per-minute limit wait only for active tokens in the window to age out before trying.

Pacing in the client lets a prompt keep one concurrency setting across provider tiers instead of stampeding an endpoint that is already throttling.

### A model failure's prose is a fixed phrase, and provider text is only in the message

A failed round is an `Error` with a model code such as `Overloaded`, `Timeout`, or `ContextOverflow` ([The Engine](engine.md)). Its `prose` field, the text that a model reads, is the code's fixed phrase, with ` (status N)` appended for an HTTP status. The client appends the provider's escaped text to the error's message, and Lua receives the prose. In Lua a caught failure has the kind `model_failure`, and a round on a chain that lacks a model has `model_required`.

Lua has these kinds because a single kind, `internal`, would cover unrelated conditions, and a model that reads a caught 503 would see `internal`.

### The client redacts its key and builds a keyless client for a loopback Gateway

The client stores the Gateway's bearer key as a secret value and prints `<redacted>` in its debug output. It cuts a backend's error body and escapes the control characters, and the code's docs say why: "The escaping stops a backend body from forging log lines". For a chat request it reads the body up to the reply cap, 16 MiB by default, and keeps the first 2000 characters. For the model list it stops reading at 2000 bytes. The client's constructor from the environment reads `RUNVIL_GATEWAY_URL` and `RUNVIL_GATEWAY_API_KEY`, and builds a keyless client when the URL names a loopback address and the key is absent.

The client has the Gateway's key, and the Gateway has the model provider's key. A Gateway can admit a loopback caller that omits the key, and the keyless client is for that case. The keyless form exists for the chat client alone. The standard broker, the fetch of the model list, and `provide_gateway_resources` each require a key, so a Host that uses them needs the Gateway's key for a run, on a loopback Gateway too.

Beside its own requests, the client hands the key out only through the entry that `provide_gateway_resources` offers the Plugins of the C contract. That entry holds it as plain text, because such a Plugin presents the key to the Gateway itself ([The Harness and the Host API](harness-and-host.md)).

## 8. Planned work

- **A model for each role.** A model that the Host selects for each role. `RunSetup` has a `selected_model`, and the Harness passes that model as `default`, so it fills every role.
- **A model swap that the Engine knows about.** A swap that also changes the Engine's binding for the role. After a swap by the broker, the Engine's precheck, `sys.model`, and the request's thinking switch and token cap describe the first model.
- **A scoped model switch.** A Lua form that switches the model for one block of work and restores it afterward. `models.use` switches the model for the rest of the chain, and a prompt restores the earlier model with a handle saved from `models.current()`.
- **A role for compaction.** A role beside the fixed set that names the model for compaction. Compaction runs its summary `infer` round on the loop's model or on the handle passed to `models.compact`, and the item waits for evidence of what compaction needs.
- **Tool schemas and images in the precheck.** A token count for tool schemas and image parts. The estimate omits both, and the item waits until retries overflow at the provider or image summaries fail the shrink rule.
- **Tool ids in records.** A record whose tool call names the tool by its id, such as `web/fetch`, as Lua does. The record has the wire name, such as `web_fetch`.
- **A log entry for a compaction.** An entry in the run log for each compaction. The log omits compactions, and the item waits for a debugger.
