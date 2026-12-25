# Tools and Packs: design decisions

A dynamic Pack may wait for discovery before publishing tools. The Harness waits for required Packs and lets optional Packs use already available tools. A journal records public catalog metadata with the tools so restoration can reconstruct the same prelude without contacting servers. A static Pack publishes its catalog at creation.

This page covers tools, Packs, Plugins, the Plugin C contract, and the Packs that ship with Runvil. A Plugin installs Packs, a Pack installs tools, and a section's Lua offers tools to its model. The Engine asks for each tool call as an effect, and the Harness runs it.

## 1. Plugins, Packs, and names

### "Pack" names the set of tools, and "Plugin" names the entry point that installs it

A Pack installs tools, and a Rust Pack can also set a Lua prelude. A Plugin is an entry point that installs Packs. A Plugin that follows the C contract reports a name and a version, which the Host lists. A Rust `install` function inserts its Packs and reports only success or an error.

"Plugin" is the usual word for what a loadable crate or library provides, and the names of the Plugin crates, such as `plugin-std` and `plugin-web`, fit it.

### A Pack id is the second segment of the Pack's name

A Pack's fully qualified name joins a vendor segment and a name segment, as in `runvil/web`. The name segment is the Pack id, and every tool id in the Pack starts with it, as in `web/fetch`.

For a C Plugin, `RunHandle::new_pack` and `Plugin::catalog` take the full name the Plugin offered. The loader derives the same id from that name for execution and help. A standalone factory keeps the offered name even if its Rust caller supplies another id.

### A registry holds one Pack for each Pack id

`PackRegistry` refuses a Pack whose id it already holds, whatever the vendor of either Pack. The first Pack that a Plugin inserts keeps the id, and the second insert fails with the reason `pack_id_taken` and a message that names the holder, as in ``Pack `acme/web` cannot take the Pack id web, which `runvil/web` holds``. A Pack that a Plugin inserted as unavailable holds its id too. The owner's rule: "runvil/web and acme/web cannot both be in the host's PackRegistry".

Every Host has the built-in Packs `subagents` and `user`, which the Harness makes itself, so a registry starts empty and holds only what Plugins inserted. The registry still keeps the id of each built-in: it refuses a Pack that takes one of them with the same reason, `pack_id_taken`, and the message names the built-in, as in ``Pack `acme/user` cannot take the Pack id user, which the built-in Pack `runvil/user` holds``. The Harness makes the built-ins because no Plugin delivers them and no Host can leave them out.

The rule follows from the tool id. A tool id starts with the Pack id and leaves the vendor out, and the Harness finds the Pack for a tool call from that first segment. With one Pack for each id, `web/fetch` names one tool on a Host, and a prompt reaches every Pack of a run by its bare Pack id.

### Lua uses a tool's id, and the model uses its wire name

Lua code uses the id, such as `web/search`. The model sees the wire name, which by default is the id with `_` in place of each `/` and `.`. A Pack may set a different wire name, and the model sees `std/read` as `Read`.

The tool objects that Lua reads omit wire names, because the Engine may rename them, and prompt prose that names them would then be stale.

### A bare name under `uses:` means the `runvil` vendor

`uses: [web]` means `runvil/web`. A prompt writes another vendor's Pack with both segments, as `acme/web`. Lua reaches each available Pack by its Pack id, whatever the vendor.

Under this rule each name has one meaning. If a bare name could mean a third-party Pack, a `runvil` Pack of the same name that ships later would silently take its place in an existing prompt.

An entry must name the vendor that the Host installed the Pack from. On a Host that has `acme/poop`, the entry `poop` is refused with `poop means runvil/poop, which is not installed; write acme/poop to use that Pack`, and on a Host that has `runvil/web`, the entry `acme/web` is refused with `acme/web is not installed`. The Harness leaves the installed Pack of that id out of such a run, because the run's roster lists the id as unavailable, and the run's first step refuses the run.

The Engine reserves the Pack ids `adhoc`, `dynamic`, and `engine` for its own tools and help topics. A tool that a prompt defines in Lua gets an id under `adhoc`, the discovery tools get ids under `dynamic`, and built-in Engine help topics live under `engine`.

### A Pack is for a feature that works on something outside the run

The Engine provides `store`, `var`, `log`, and `models` in every section. A Pack provides a feature that works on something outside the run, such as the web or an MCP server.

The test for a feature is whether it works on something outside the run. The store is part of the language because it is how a prompt moves data between sections and handles fanout. A Pack for budget, compaction, request shaping, or model routing would duplicate work that the Engine, the prompt's Lua, the provider client, or the Harness owns, in that order.

## 2. Requiring Packs with `uses:`

### A `uses:` entry requires a Pack and runs its prelude

A prompt names Packs under `uses:` in its front matter. For each entry, `Host::parse` checks that the Host has the Pack and refuses the prompt when the Pack is missing. The Engine then runs the Pack's prelude in every section of the prompt. A Rust Pack sets its Lua source prelude in its `PackInfo`, and a contract Pack can set `lua_prelude` in `RvPackInfo` and answer `RV_PACK_OPEN` to populate the prelude environment through `RvLua`. Among the shipped Packs, `runvil/urls` installs the `urls` table and `runvil/lexical` installs the `lexical` table through `RV_PACK_OPEN`, while `std`, `bash`, `web`, and `mcp` ship tools without a prelude.

A prelude runs only for a declared Pack because it defines Lua globals, and so decides what a prompt's Lua can call. The Lua globals of a prompt therefore depend on its own `uses:` list and are the same on every Host.

Every entry is required. A prompt that treats a Pack as optional tests `tools.packs.get('name')`, which returns the Pack object when the run has the Pack.

### A run considers every installed Pack, and a section opts in to the undeclared ones

A run considers every Pack in the Host's `PluginSet`, including the built-ins. A `uses:` entry requires the named Pack and runs its prelude. An unavailable extra leaves the run free to proceed, while an unavailable requirement prevents it from starting. The owner's rule: "Packs are determined by the host, not the prompts. The frontmatter just indicates which packs are *required*."

The guide calls the undeclared Packs extras. A section offers them with `tools.offer(tools.packs.extras())`, as the built-in chat prompt does. The owner's rule: "extras should be a per-section setting. Disabled by default, and opt-in".

The Host selects the set. Each execution determines which of those Packs are usable.

### A linked prompt's `uses:` requires its Packs for the run and runs their preludes in its own sections

A prompt may list other prompts under `prompts:`, and a run of it holds each of them for `execute` ([The prompt language](prompt-language.md)). `Host::parse` and the run's first step read the `uses:` of every one of those prompts. A Pack that a linked prompt declares is required for the run, so the parse refuses the prompt, or the first step refuses the run, when the Host lacks the Pack or the Pack is unavailable (see the entry on where a declared Pack can be refused). Each refusal names the linked prompt. The parse writes each one in the form `- review.md: web is unavailable: runvil/web is not installed`, and the first step writes the same form with its own reason, or `- review.md: missing required Pack: web` for a bare entry whose Pack id is absent from the registry. A Pack that more than one prompt declares counts once.

All prompts in a run share one instance of each usable Pack. In each section, `tools.packs` marks as required the Packs under the `uses:` of that section's own prompt, and `tools.packs.extras()` lists every other Pack of the run. A caller's Packs are therefore the same before and after it executes a prompt.

A Pack's prelude runs in the sections of each prompt that declares the Pack, and in those sections alone. The owner's rule: "A prompt's sections should only have preludes injected for the packs it names. It should not inject preludes for packs named by other prompts in prompts: frontmatter". The Lua globals of a prompt therefore depend on its own `uses:` list, whichever prompt executes it, and two Packs whose preludes define one global collide only in a prompt that declares both.

A prompt's preludes run in the order of its `uses:`. A prelude that fails to load fails the section entry that installs it. For an executed prompt, that entry is its first section, so the failure is the error that the `execute` raises.

### A refusal affects one set, one Host or one execution

1. Installation. A failed contract load contributes zero Packs. A Rust installer can insert a Pack as unavailable with a reason. If the installer returns an error, its earlier insertions stand. The step's report records the error.
2. Attachment. A Plugin can refuse one Host while serving another from the same set. `Host::parse` and `Host::parse_with` check the root and every linked prompt for missing Packs, unavailable entries and attachment refusals.
3. Execution. A Plugin that refuses to begin makes all its Packs unavailable for that execution. Failure to create or ready one Pack affects only that Pack. The Harness also marks `runvil/user` unavailable when `has_user` is false.

Parsing checks what the Host can serve before execution. The run's first step reports any required Pack that failed during preparation. The next execution tries again.

### The Harness reads each Pack's tools once, when the run starts

The Harness makes the run's instance of each installed Pack, waits for each `ready`, and reads each tool list. The run uses that catalog until it ends. A run waits for every Pack, declared or undeclared, because the tools of an undeclared Pack are in its catalog too. `Pack::ready` resolves within a bound that the Pack owns, so a Pack that cannot start fails its `ready` within that bound, and the Pack is unavailable to that run. An error from `ready` is temporary. A Pack that recovers is available to the runs that start afterward.

### Lua reads one catalog for the whole run, and the Engine builds the model's tool list once for each section entry

The run's catalog lists every Pack tool's `ToolInfo` (its `name`, `pack`, `wire_name`, `title`, `description`, `input_schema`, `output_schema`, behavior hints, and execution flags) by `ToolId`. `tools.get`, `tools.call`, and `tools.offer` look ids up in it. The Harness builds it before any Lua runs, so each lookup returns the same answer for the whole run. For each section entry, which is one execution of a section, the Engine builds what a model sees: the wire names, the Static Set, and the Dynamic Set.

The Harness fixes the catalog in advance so that the Engine is deterministic and leaves all I/O to its caller. One catalog covers the whole run because the catalog is the same for every model.

## 3. Offering tools to a model

### A section's Lua offers tools to its model

`tools.offer("web")` offers every tool of the `web` Pack. `tools.offer("web/fetch")` offers one tool. The model's tool list for the section contains the offered tools.

Each entry into a section starts a fresh Lua VM with an empty offer list. A prompt that wants the same offers in several sections puts them in one section and loads that section with `require`.

Offers are per section for isolation: a section's model sees only the tools that the section offered. The rule also stops a prompt with many tools from sending every schema to the model of every section.

### `tools.offer` takes tools and Packs, as ids or as objects

Its single argument is a tool, a Pack, or an array of both, and each item is an id string or an object. A string that contains a slash is a tool id, and any other string is a Pack id. The owner's rule: "I think there should only be one api to offer tools".
An array is the entries from index 1 to the first that the table itself lacks, or as many as its `__len` metamethod gives, up to the first that no read gives, and a key outside them raises an error.
An entry that a `__len` counts and the table lacks is read through the `__index` of the table.
An entry that a `__len` counts and that no read gives raises an error too, after the error for a key outside the entries: a key that the table holds past that entry is such a key, though the `__len` counts it.
A `__len` that is no function raises an error.
An array that is a view, such as a table global of a Pack prelude, is the table that the view stands for: its entries are the ones that table itself holds, and no `__len` and no `__index` are asked.

The array does not end at `#t`, because the length that Lua gives a table with a gap differs between two runs ([The prompt language](prompt-language.md)), and an `__index` metamethod that gave a value at the gap would let one run accept a table that another refused.
The `__len` of a view gives `#t` of the table behind it, so an array that asked it would end where that length ends.

### The first `models.loop` round builds the tool list, and later rounds reuse it

Each `tools.offer` call checks its argument and records the offer. The section's first `models.loop` round builds the tool list, and every later round of that section sends the same bytes. A call to `tools.offer` after that round raises an error that says "the section's tool list is fixed at its first models.loop round".

The reason is the provider's prompt cache. A tool list rebuilt every round can alter the request prefix in the middle of a conversation, and the provider then discards its cache.

### `tools.offer_dynamic` builds the Dynamic Set, which the model uses through discovery tools

The Static Set is the list of tools offered with `tools.offer`, and every round sends it. The Dynamic Set is the list of tools offered with `tools.offer_dynamic`. When the Dynamic Set has members, the Engine appends its own discovery tools to the Static Set. `GetDynamicTools` lists and searches the Dynamic Set, and `CallDynamicTool` calls one of its tools.

The names and parameters copy Cursor's discovery tools, and the search pattern is a regex because models that know Cursor send regexes. The Engine answers a mistake in a discovery call with text that tells the model what to do next. The `mcp` Pack has its own tool that lists servers' tools and its own tool that calls one.

### Offer order sets list order, and a shared wire name fails the round

Tools appear in the list in the order of the offers. The tools of one Pack form one block, at the place of the section's first offer from that Pack, and an adhoc tool keeps its own place. The position of each offer line decides, because a hash order would vary from process to process, which would break prompt-cache hits, replay, and tests.

Two tools that share a wire name across the Static Set and the Dynamic Set fail the section's model call, with an error that names both. The exception is an adhoc tool: the Engine drops a Pack tool that shares its wire name in the same set. The clash fails the call so that a Pack bug or a name clash shows up as a clear error.

### `Pack::render` lets a Pack shape its tools for each model

At the first loop round, the Harness calls `render` on each Pack the section offered from. The Pack receives the offered tools and the round's model, and returns the tools the model will see. It may rename a tool, rewrite its description, drop it, or add tools only the model sees. Each shipped Pack uses the default, which returns the tools unchanged. A Pack that cannot render for a model returns an error, and the Harness logs it and drops the render, so the round that asked for it ends as canceled, the same as when a render panics. A library Pack renders through the contract's render verb: the loader sends the verb with the offered tools and the model as JSON text, and the Pack lists what the model is shown. A Plugin that does not render answers that the verb is unsupported, and the model is shown the offered tools as they are. A Plugin that declines, misuses the render functions, or answers with another status fails the render the way a failing Rust render does.

A tool the section offered keeps its parameters, so one catalog name always means one parameter schema. A render that lists an offered tool with other parameters fails the round, the same way a render that lists a tool the section did not offer does. A model that needs other parameters gets a tool only the model sees, under a name of its own, such as a patch tool in place of a replace tool. Lua can call a catalog tool by its id, and it cannot name a tool only the model sees.

One hook covers every Pack, so the Engine treats all tools the same way. The Engine requests the render as an effect: the Harness performs it, so the Engine is still pure, and the run log records it.

A Rust Pack receives catalog facts through `ModelInfo`. Across the Plugin contract the model JSON names the server, model and description, plus context and provider when known. Its `thinking` describes the deployment (`always`, `never` or `switchable`), with unknown support rendered as `never`. The prompt chooses reasoning settings separately. A render describes tools for the section entry, so it cannot depend on a particular round's effort or budget.

### Prompt prose describes tools by what they do

The model sees wire names, and a render can alter them. Prose that tells the model to call `web/search` leads to a failed call when the tool list names the tool `web_search`. The shipped research prompt therefore describes each tool by its job, and its prose is true under any render.

## 4. Tools written in Lua

### `tools.adhoc` defines a tool in Lua, and `tools.offer` offers it

`tools.adhoc(attrs, f)` takes a name, a description, optional parameters, an optional boolean `stop` (`false` by default), and a function, and returns a tool object whose read-only fields include `stop` (`false` on catalog tools). The tool's wire name is the name as written, and its id is `adhoc/<name>` with the name in lower case. The prompt passes that object to `tools.offer`, or calls the tool itself with `tools.call`.
The parameters are a JSON Schema object, or a short form: a table that maps each parameter's name to its type, or to an array of its type and its description.
The attributes and the parameters may each be a view, such as a table that a block reads from `var` or `args`, and the Engine reads the table that the view stands for, so a tool defined from stored data gets the name and the parameters that the data has.
A name in the short form is a string, and a number in its place raises an error.
The type and the description are strings that the Engine reads from the table itself, so an `__index` metamethod of an array in the short form stays uncalled.
The names, the types, and the descriptions of one short form may add up to as many bytes as the VM's memory limit, which is 64 MiB by default, and a description that several parameters share counts once for each.
One short form may have as many parameters as one eighth of that limit, which is 8,388,608 at the default, and each view that the Engine reads through counts as one value.
A short form past either limit raises an error that reads `tools.adhoc: parameters are too large to convert`, whatever else is wrong with it.
An error that quotes a key, a name, or a type shows at most its first 64 bytes, and the length of a longer one.

Defining a tool is separate from offering it, so every tool has one offer path, and a prompt can define a helper tool that only Lua calls.
A number is refused as a parameter's name because Lua converts it to a string on request, so the keys `1` and `'1'` of one table would name one parameter with two types.
The Engine reads the parameters in the order of Lua's own walk, which differs between two runs with the same inputs, and a metamethod that ran at each read could act on that order.
The schema holds a copy of each description outside the VM's memory, so without the limits a small table could make the Engine hold many times the memory that the run allows.

### An adhoc handler runs inside the Engine, as section Lua

The handler runs in the coroutine of the Lua block that called it, and the Engine answers the call itself. A `tools.call`, a `store` call, or a `models.infer` inside a handler is an ordinary effect, and the Engine counts it as a script call.

A handler that Rust called outside any coroutine would fail at every `store` call. Inside the block's coroutine, the handler's calls yield the same way as the block's own calls, and a chain needs only one coroutine.

### The Engine validates adhoc tool arguments against the tool's parameter schema before running the handler

Before invoking an adhoc handler, the Engine checks the call's JSON arguments against the tool's parameter schema. Standard JSON Schema rules apply: types (including union type arrays and exact whole-float integer matching), `nullable`, `properties`, `required`, `additionalProperties` when declared, `items`, `enum`, `const`, numeric bounds, string length and pattern bounds, array item bounds, `anyOf`, `oneOf`, and a nesting depth cap. Because short-form and omitted parameter definitions leave `additionalProperties` unset, extra fields are accepted unless a full JSON Schema explicitly sets `additionalProperties: false` or a sub-schema.

On a script `tools.call`, invalid arguments raise a `tool` error (`tool_invalid_arguments`) immediately without invoking the handler. On a model call, whether direct or through `CallDynamicTool`, invalid arguments skip the handler and return a trusted correction message naming the tool and the field errors so the model can fix its arguments, while valid sibling calls in the same round still run.

Checking arguments in the Engine keeps malformed model calls from triggering raw Lua runtime errors inside prompt handlers and lets the model self-correct within the loop's invalid-argument retry cap ([Model calls and conversations](models-and-conversations.md)), while preserving immediate failure for script calls that the prompt author wrote.

### A failing adhoc handler raises at `models.loop`

When a handler raises an error, the Engine raises the same value at the place the tool was called. For a call the model made, that place is `models.loop`, so the loop ends unless the prompt wraps it in `pcall`. The Engine raises the value unaltered so that a structured error table still has its `kind`. The Engine sends a successful result to the model as written, marked trusted, because the prompt author wrote the handler. The exception is a handler whose own `tools.call` read an untrusted tool listing: the Engine wraps that handler's result and marks it untrusted. `mcp/get_dynamic_tools` is flagged `describes_tools` and returns untrusted output for all callers, so Lua scripts still read raw JSON while any adhoc handler that calls it has its return text wrapped in the untrusted envelope (see Trust of tool output).

The Engine raises because a handler is the author's own Lua, so its failure is a bug in the prompt. A prompt that wants the model to read a handler's failure calls `pcall` inside the handler and returns the text.

### An adhoc handler's first return value is the tool's result, a table fails the call, and `(nil, reason)` or `(false, reason)` rejects a `stop = true` call

The Engine uses the handler's first return value as the tool's result: `nil` becomes the empty string, and a string, a number, or a boolean becomes its text. A table fails the call with the error "cannot return a table as a result". On a `stop = true` tool, returning `nil, reason` or `false, reason` with a string `reason` records `reason` as the tool's result without ending `models.loop` (and returns `(nil, reason)` or `(false, reason)` to a script `tools.call`), whereas returning nothing (`nil`) or a non-nil, non-`false` scalar ends `models.loop` once the batch commits and returns that scalar (or `nil` on a bare `return`).

A block's `return` turns its value into text the same way and refuses a table with the same error. The two differ for `nil`: a handler's `nil` is the empty string on the wire, and a block's `return` of `nil` ends its chain with a nil result ([The prompt language](prompt-language.md)).

### `jump` raises inside an adhoc handler

A prompt calls `jump` from the block, after the tool call returns. Inside a handler `jump` raises an error.

With a jump inside a handler, `models.loop` would need rules for reporting a batch that the jump abandons partway.

### An adhoc handler makes a model call with `models.infer`, a `stop = true` tool ends the loop, and a `models.loop` inside a handler raises

A handler uses `models.infer` for a side model call, and an adhoc tool declared with `stop = true` ends the enclosing `models.loop` once its tool-call batch finishes and commits ([Model calls and conversations](models-and-conversations.md)). A `models.loop` that a handler starts while the section's loop runs raises an error.

The records of a loop started inside a handler would precede the outer batch's, whereas a `stop = true` tool runs as the final call of its batch and commits the batch as a whole before returning from `models.loop`.

## 5. Tool calls

### The Engine emits a `ToolCall` effect, and the Harness calls the Pack

The Engine has each Pack tool's id, schema, and description, and the Pack has the code. When a run needs a Pack tool, `Run::step` returns a `ToolCall` effect and that part of the run waits. The Harness finds the Pack from the first segment of the tool id, calls `Pack::call`, and resumes the run with one answer: the output, the tool's error, or `Dropped`. The effect names the section, the caller, the section entry that made the call, and, for a model's call, the model whose round asked for it.

This split defines the Engine and the Harness. The Engine returns the work it needs, and its caller performs that work. The Engine is therefore independent of any async runtime, and it is a deterministic function of its inputs.

`ToolCallOrigin::caller()` distinguishes script calls from model calls even when the model name is unknown. `ToolCallOrigin::with_model` and deserialization reject a script origin that names a model. `ToolContext::with_model` accepts model information only for a model call and checks the name when the origin supplies one. A Pack can therefore apply caller-specific policy without guessing from a name.

In a `ToolResult` event, `tool_call_id` is empty for a script and identifies the provider's call within the turn for a model. The Engine reports `runvil` as the vendor of its discovery tools in both requests and results, even when the caller supplies no roster.

### The model calls offered tools, and Lua calls any Pack tool

The model calls the tools in its section's Static Set and Dynamic Set, by wire name. Lua calls any tool in the run's catalog by id with `tools.call`. A Pack can flag a tool `model_only_call`, and a script's call of such a tool raises an error of kind `model_only_tool`. The flag is part of the catalog entry because Lua must be able to name the tool when it offers it.

### A Pack tool's failure returns to the model as text and raises in a script

On `Caller::Model`, the shipped Packs (`std`, `bash`, `web`) return domain, argument, and fetch errors as plain-text `ToolOutput::trusted` so the model can read the message and recover without emitting `ToolCallFailed`, while on `Caller::Script` they return structured `ToolError` values that raise at the call site with kind `tool`. When a Pack does return a `ToolError` for a model call, the Engine converts that failure into the call's result, wrapped as untrusted text, and the loop continues so the model can still recover when a backend fails outside the prompt author's control.

Some failures raise at `models.loop` itself. A model call to a name outside the Static Set and the Dynamic Set fails the whole round with `out_of_scope_tool`. A call that the Harness drops, after a stop or a cancel, raises the canceled error.

### The Engine issues one round's Pack tool calls together, and each call that changes files alone

When one model reply asks for several Pack tools, the Engine issues the calls in one step, so they run at the same time. The loop appends the round to the messages as a whole, in the order the model listed the calls. An adhoc tool or a discovery tool runs by itself, between batches. So does a call to a tool whose `ToolInfo` sets `changes_files`: the Engine issues it once every call listed before it has its answer, and issues the calls listed after it once it has its own.

The calls run at the same time because they are independent of each other, and the model would otherwise wait for them one at a time. A call that changes files is the exception, because a later call of the same reply can depend on the change. The claims check belongs to a store alone ([Files and the VFS](files-and-the-vfs.md)), so on the Host's files this order is what keeps two changes of one reply from interleaving: each changing call finishes before the next one starts. The changes of one reply apply one at a time, in the order the model listed them, and a call listed before a change reads the files as they were. A script's `tools.call` is one call and waits for its answer, so it runs the same with the flag set or clear. The loop appends the whole round because model APIs reject a request unless every requested call has a result.

### Each call works under its own file identity

The Engine forks a file identity for each tool call when it issues the call, and ends it when the Harness answers the call or the Engine aborts it. Every file operation of the call runs under that identity, and the file system refuses one that arrives after the end ([Files and the VFS](files-and-the-vfs.md)). The claims check belongs to a store alone, so on the Host's files the calls that one round runs together, and the calls of two tasks, may read and write one path, and the later write is the content. Of the shipped Packs, `web` and `mcp` leave the files of their calls unused, and the tools of `std` and `bash` ask for file operations through the file functions of the C contract.

Each call has an identity of its own so that the end of one call stops the operations of that call alone. The file changes of a call that the Harness dropped then stop with the call.

### The Harness runs at most 10 calls at once by default and starts waiting calls oldest first

By default a run has at most 10 Pack tool calls in progress, and a Host sets the limit through `RunSetup::max_tool_calls_in_flight`. The Harness queues the rest and starts the call with the lowest effect id when a slot frees.

The default follows comparable systems, which cluster at 8 to 10: Claude Code 10, Mastra 10, and CrewAI 8. The Harness owns the queue because a stop has to drop waiting calls as well. A queue in the Engine would hide waiting calls from the Harness, and a stop would miss them. Waiting calls start oldest first. The owner's reason: "If we get a batch, then we want to finish that batch."

### A stop drops the calls in flight, and a message waits for them

A stop drops every tool call in progress or waiting and leaves the run's cancel flag clear. Each dropped call raises the canceled error at its call site, so the run continues when the prompt catches that error with `pcall`, as the built-in chat prompt does. A cancel drops every call and ends the run. A message sent while tool calls run waits: the tool calls finish, and the loop appends the message before its next model request. A message sent while a model request is unanswered withdraws that request, and the loop sends it again with the message appended.

A message waits because a tool that is cut off may have altered something, and a stop is the way to cut tools short.

A tool whose `ToolInfo` sets `survives_stop` continues to run through a stop. The shipped Packs leave the flag unset.

### A loop runs up to 24 rounds by default, and the Host sets a ceiling

`models.loop` runs up to 24 model rounds by default. A prompt declares its own limit with `max_tool_iterations`, because the budget belongs with the prompt that needs it. The Host's ceiling, 1000 by default, caps the declared value.

## 6. Trust of tool output

### The Pack marks each output, and the Engine wraps untrusted text

`Pack::call` returns `ToolOutput::trusted(text)` or `ToolOutput::untrusted(text)`. A library Plugin ends a call with the result kind `RV_RESULT_TRUSTED` or `RV_RESULT_UNTRUSTED`, and the loader builds the same `ToolOutput` from it. Marking output as untrusted is optional in the API, available for Hosts and Packs that opt in to wrapping text that embeds attacker-influenced data. When a Pack returns untrusted text, the Engine wraps it in a guard-nonce envelope before the model or the script receives it. The exception is a script's call of a tool flagged `describes_tools`: the script receives the untrusted listing as written. The code's docs describe the envelope as "defense in depth, not a security boundary".

### The envelope is a tag named with a per-run nonce

The envelope is an XML-style tag whose name includes a nonce. A sentence at its top tells the model that the enclosed text is data. A run has one nonce, derived from the run's seed with SHA-256.

Each result includes the sentence because a rule stated next to the data aids compliance. The nonce is the same across a run because a fresh nonce for each call would break the byte-identical envelopes that prompt caching needs. The hash is one-way because a reversible derivation would let a reader of one nonce compute the seed.

### The Engine escapes `<`, control markup, and the nonce inside wrapped text

The Engine writes each `<` in wrapped text as `&lt;`, so a fake closing tag inside a page is plain text, and the data block ends only at the real tag. It puts a space after the first character of each chat-template delimiter in a fixed list, so `[INST]` becomes `[ INST]`. It breaks each copy of the run's nonce the same way, because mimicry of the delimiter is the documented counter-attack against nonce envelopes.

The list of delimiters is closed on purpose. The `AGENTS.md` of the `runvil-types` crate states the rule: "The control-markup inventory is closed: add table entries, each with a family rationale, and never generalize the matcher."

### The envelope lowers the risk of injection, and a section's offers decide which tools a misled model can call

A model can still follow an instruction inside the envelope. The envelope only lowers the probability that it does. The checks of `web/fetch` stop a request to an internal address. They leave the query string of a public URL as written, so a model that follows an instruction in a fetched page can put run data into it. The URL check accepts such a request because the destination is public and the payload looks the same as an ordinary query.

The control that works is the prompt author's, applied with `tools.offer`: the author leaves the tools that could exfiltrate text out of each section that reads untrusted text.

### Lua reads metadata and decoded JSON as plain text

Lua reads `tool.description`, `tool.parameters`, and a Pack's `name` and `tools` as the declared text, outside the envelope. The owner's rule: "when Lua asks for tool descriptions and such, it should never arrive in the untrusted envelope". Strings from `json.decode` are plain Lua strings as well, and an author who sends them to a model wraps them with `untrusted(s)`.

### The shipped Packs (`std`, `bash`, `web`) return trusted output

The guard-nonce envelope is optional in the API, and the shipped library Packs (`std`, `bash`, `web`) currently do not use it: they return `ToolOutput::trusted` for their outputs so tool text reaches the model verbatim without `<` escaping or tag noise while section-level `tools.offer` scoping remains the control that keeps exfiltration tools away from sensitive sections. On `Caller::Model`, they also return domain, argument, and fetch errors as plain-text `ToolOutput::trusted` so the model can recover without emitting `ToolCallFailed`, while on `Caller::Script` they return structured `ToolError` values. A discovery listing is untrusted because Packs and their servers write the descriptions. `tasks.receive()` returns the operator's messages as plain text, because a wrapped answer would hide the operator's own words from the script.

### The `mcp` Pack marks listings untrusted and calls by caller

`mcp/get_dynamic_tools` returns untrusted output for every caller and sets `describes_tools`, so Lua scripts still receive raw JSON to decode while recorded listings stay untrusted and any adhoc handler that calls it has its output wrapped in the untrusted envelope. For `mcp/call_dynamic_tool`, the `mcp` Pack reads the caller from its `ToolContext`: model calls receive untrusted output, and a script's `tools.call` receives trusted text so the script reads the server's text without the envelope. A library Pack receives the call's origin and the requesting round's model in `RvToolCallArgs` as well: `caller` (`RV_CALLER_MODEL` or `RV_CALLER_SCRIPT`), `section`, `entry`, and `model` (the JSON text describing the round's model on a model call, and empty on a script call).

## 7. Writing a Pack

### A library Plugin is written against `runvil-plugin-sdk`, and a Rust Plugin against `runvil-plugin`

A Pack author writes against `runvil-plugin-sdk` or `runvil-plugin`, and each shipped Plugin uses one of them. `std`, `bashkit`, `web`, `urls`, and `lexical` are written against `runvil-plugin-sdk`, the safe layer over the C contract. The author implements the SDK's traits for a Plugin and a Pack, and the SDK's macro exports the entry point. Each of them depends on that crate and on libraries outside the Engine and the Harness (`web` also depends on `runvil-client` with `default-features = false`), so it builds independently of the Harness. `plugin-mcp` is written against `runvil-plugin`, which defines the `Pack` trait, `PackFactory`, `PackInfo`, `PackRegistry`, and `ToolContext`, and re-exports the Engine and file-system types an author needs. The `## Invariants` section of that crate's docs is the rule list for its Pack authors. A Host imports the same items from `runvil::plugin`.

The two crates are separate APIs over one design. The Rust API has abilities that the contract lacks, and the move of `plugin-mcp` onto the contract is planned work. The rest of this section describes the Rust API, and the section on the C contract describes the contract.

### A Rust Plugin is a function named `install`, and its arguments are its own

`PluginSetBuilder::with_rust_plugin` queues a function that receives the set's `PackRegistry` at installation. The function passes the registry and any other arguments to `install`. For example, `plugin_mcp::install` takes the list of MCP servers and a tokio runtime handle. For each Pack the installer calls `PackRegistry::insert` with `PackInfo` and a factory, or `PackRegistry::insert_unavailable` with a reason.

When setup starts work, `PackRegistry::insert_with` checks the name and id first. A refusal skips setup. Once the registry accepts the name, it runs setup once and keeps either the shared factory or the reason the Pack is unavailable. Both outcomes reserve the id.

Rust checks the installer's arguments at compile time. `PluginSetBuilder::build` calls each queued installer once and freezes the accepted entries, so every Host sharing the set uses the same Rust factories.

### Pack listings share text independently of a Plugin's lifetime

A Rust installer can keep its `PackInfo` declaration in a constant. The registry converts it to a `PackDescriptor`. For a C Plugin the loader copies the text during the load, treating an empty Lua prelude as omitted. The registry, Plugin, Plugin set and Host list these descriptors. A reader can clone one to keep the text after unload without keeping the library open. Each string is released when its last owner drops, including for a load that the caller discards or the registry rejects.

### The Harness makes one Pack instance for each run

The Harness calls `PackFactory::new_pack` once for each Pack in a run. The instance drops when the run ends, and its `Drop` does the cleanup. The factory owns the state that runs share, such as MCP connections and HTTP clients.

A Rust Pack is per run because the C contract has the same design for library Plugins, with verbs that create and delete a per-run Pack.

### `new_pack` returns at once, and `install` builds what the runs share

The Harness calls `new_pack` while it prepares the run, so a factory returns quickly: it clones the parts that `install` built and stores them in a fresh instance. `new_pack` runs inside the run's future, so the crate's docs forbid it to block, do I/O, or panic.

### The `Pack` trait lists the tools, performs a call, reports readiness, and renders

`Pack::tools` returns the Pack's tool list, which the Harness reads once per run. `Pack::call` performs one tool call. `Pack::ready` resolves when the tool list is complete. `Pack::render` shapes the offered tools for a model.

### `ToolContext` lends each call the tool id, its files, the call's origin, and the requesting round's model

`ToolContext::tool` returns the id of the called tool. `ToolContext::files` returns the call's files, a `ToolFiles`: the call asks for one operation of the `VfsOp` list with `request` and awaits its `VfsOutcome`. A request works under the call's own identity, on paths rooted at `/` of the file system that the Host gave the run. Each store is a separate value outside that file system, so a file that `store.write` wrote stays out of a tool's reach ([Files and the VFS](files-and-the-vfs.md)). The Engine keeps the file access of the call, so a request is the call's one way to the run's files. `ToolContext::origin` says which section and which caller made the call, and `ToolContext::model` returns the `ModelInfo` of the round that asked for the call, or `None` for a script call. The context lends each of them only until the call ends, so the Rust compiler rejects a Pack that stores the files.

The owner's rule: "The tool can't keep the access. ... it has to give it up, after the call is done". What a Rust Pack needs for longer than one call, its Plugin takes as an argument of `install` and stores in the Pack's factory.

### The rules that every `Pack::call` follows

1. Return to the poll quickly. A call sends blocking or CPU-heavy work to the Host's runtime, because the Harness polls every effect of a run on the same task. A call awaits a file operation that it asks for through its files, and the Harness performs it between two polls of the call.
2. Report failure as an `Error` on `Caller::Script`, or as plain-text `ToolOutput::trusted` on `Caller::Model` when the Pack wants the model to recover from a domain, argument, or fetch error without emitting `ToolCallFailed`. The Harness answers a panicking call as `Dropped` and logs the panic.
3. Use `ToolOutput::untrusted` if the Pack opts into guard-nonce marking for attacker-influenced data; the guard-nonce envelope is optional in the API and currently unused by the shipped Packs (`std`, `bash`, `web`), which return `ToolOutput::trusted`.
4. Expect to be dropped. The Harness drops the call's future on a stop, on a cancel, and when the calling task ends.
5. Finish independently of the run's other calls. A call that waits for a sibling queued behind the limit on calls in progress can stall the run.

### A tool's result depends on the call's arguments, the run's files, and what the tool reaches outside the run

A tool's result depends on the call's arguments, the run's files, and what the tool reaches outside the run. Whatever one call would leave for a later call goes into the run's files, and the record holds each such change, because a tool changes a file of the run only by a request through the files of its call ([Files and the VFS](files-and-the-vfs.md)). A connection or a client that a Pack's factory shares between runs leaves each result unchanged, so the rule leaves it alone.

The owner's rule: "Tools are not allowed to have internal states, and if they do, they have to be recorded." Replay supplies a tool's recorded result without calling it. The `bash` Pack uses a fresh shell per call, so a later call depends on files rather than variables from an earlier shell.

### A matching Plugin installation recreates preludes, not private tool state

Execution needs the same trusted Plugins to prepare Packs and run Lua and native preludes. The journal checks the prepared roster and catalog, then checks render requests and supplies recorded renders. A loop round records the resulting Static Set and Dynamic Set separately from the definitions sent to the broker. Inspection reads that data directly.

If a live call depends on a private session, cache or counter built by earlier calls, the Host needs a way to restore it before continuing. Otherwise it must decline that continuation. Matching Plugin metadata alone says nothing about the contents of such state.

### A tool asks for a file operation, and the Harness performs and records it

A tool asks for a file operation and waits for the outcome. A Rust Pack's tool asks through the files of its `ToolContext` and awaits the outcome. A library Pack's tool asks through a file function of the C contract, and the loader makes the same request for it through the files of the call (see The C contract). The Harness reports the request to the Engine, which issues it as a `Vfs` effect that names the call. The Harness performs the operation, records it and its answer, and wakes the call with the outcome ([The Harness and the Host API](harness-and-host.md)). The call stays in progress the whole time, and its one answer is still the tool's result. A request is made when the call first polls it, and it goes out when the Harness takes it, between two polls of the call, so a request that the call drops before then stays unsent. The Harness performs the requests of one call in the order the call made them, and it drops what a call that has ended still asks for. The owner's rule: "every VFS operation that's performed by a tool has to turn into an effect in the engine."

A tool that changes files sets `changes_files` in its `ToolInfo`, and the Engine then runs each of its calls alone, in the order the model listed them (see Tool calls).

The operation itself is synchronous, because the storage underneath is synchronous ([Files and the VFS](files-and-the-vfs.md)): the Harness performs it with one blocking call. The Harness is also independent of any particular async runtime, so each part of the context has to be independent of tokio. A request is a future that the Harness itself wakes, so a tool awaits it on any runtime.

The shipped Rust Pack, `mcp`, leaves the files of its calls unused. The shipped tools that touch files are in the library Plugins `std` and `bashkit`, and they ask through the file functions of the contract, so the record holds each of their file operations.

A long file job yields so that the Harness can cancel it. Grep, in the `std` library, ends its step after every 32 files or directories, so a stop or a cancel drops a long search between two steps.

### The file system's policy decides each file change that a tool makes

The Harness performs every file operation of a tool on the file access of its call, and the file system applies its policy to each one. With a `ModePolicy`, Ask mode refuses each change and Plan mode accepts changes to markdown paths. The default policy, `AllowAll`, allows every operation. A `store` call is outside the policy, because the run's store is a separate value, outside the file system that tools work in ([Files and the VFS](files-and-the-vfs.md)).

The check is in the file system because every operation passes through the access, so the check covers every tool, including each tool written later.

### A Rust Pack runs on the Host's async runtime, and a library Plugin owns a runtime

A Rust Pack that needs an async runtime uses the Host's. Its Plugin takes the handle of that runtime as an argument of `install`, and the Pack's factory keeps the handle. The `mcp` Pack spawns the connection to each server, and each call of a server's tool, on it. A library Plugin links a copy of tokio of its own, so the Host's handle is of no use to it, and a Rust object stays on the Host's side of the contract. A library Plugin that needs a runtime therefore owns one, as the bashkit Plugin and the web Plugin do. What the Host hands a library Plugin is its resources, which are JSON values that each of the Plugin's tool calls is lent (see The C contract).

### A Pack's prelude runs once in each section VM

`Pack::native_prelude` returns an optional, opaque `NativePrelude`. The Harness attaches the opener to the declared Pack's Lua source during preparation. The type keeps unrelated values out of the opener slot and keeps the Lua interface inside the loader and Engine.

For a prompt that declares the Pack, the Engine runs the Pack's prelude in each section VM, before `require` and before the author's code. When a Pack supplies a native opener (such as a contract Pack answering `RV_PACK_OPEN`), the native opener runs first against the prelude environment, and any Lua source prelude then runs in that same environment with the Pack id passed through `...`. The Engine checks the globals the prelude defines for collisions and seals them. A prelude defines each global under a name that is a UTF-8 string and leaves its environment a table that is not weak, and the install fails for a prelude that breaks these rules. Among the shipped Packs, `runvil/urls` populates the `urls` table and `runvil/lexical` populates the `lexical` table through `RV_PACK_OPEN`.

## 8. The C contract

### A Plugin exports one function, and each call to it names a verb

A dynamic library exports `runvil_plugin`. Each `RvCall` names a verb. `RV_PLUGIN_LOAD` describes the Plugin and its Packs. `RV_PACK_HELP` queries that load directly. During execution, `RV_PACK_NEW` creates a Pack and lists its tools, `RV_PACK_RENDER` shapes the offered tools for a model, and `RV_PACK_OPEN` opens the native Lua prelude through `RvLua`. `RV_TOOL_CALL` advances a call one step, and `RV_TOOL_CANCEL` frees the state of an abandoned call.

A single function means one exported symbol, and a later version of the contract adds verbs.

### The contract has its own repository, and each 0.x version is a separate contract

`runvil-plugin-api` contains the C header, the Rust mirror `runvil-plugin-sys`, and a safe SDK, `runvil-plugin-sdk`. The Harness uses contract 0.12. A Plugin checks the call size and the version in `RvHost` before reading the scope fields. A version mismatch at `RV_PLUGIN_LOAD` returns `RV_ERR_UNSUPPORTED`.

The contract has a repository of its own so that a Plugin depends on that repository only.

### Each Host attaches once, and each execution begins once per participating Plugin

`RV_HOST_ATTACH` runs once per distinct load when a Host is built, even for a Plugin offering zero Packs. The first eligible Pack in an execution triggers `RV_RUN_BEGIN`. Sibling Packs share that result. Concurrent executions of the same parsed prompt have separate Plugin runs. The Plugin owns the state behind `RvCall.plugin_host` and `RvCall.plugin_run`; the Harness passes the handles back throughout the Pack's lifetime.

Pending calls keep their Pack alive until completion or cancellation. `RV_PACK_DELETE` precedes `RV_RUN_END`, and a Host detaches with `RV_HOST_DETACH` after its runs end. Each successful begin or attachment gets one matching teardown, even for a null handle. A refused operation ends at the refusal. Other Hosts can continue using the load until the last reference drops and the loader sends `RV_PLUGIN_UNLOAD`.

### Each callback belongs to one verb and takes a `ctx`

The functions a Plugin may call back are fields of a verb's arguments struct. For a load, `RvLoadArgs` has `ctx`, `refuse`, `describe_plugin`, and `insert_pack`. `RvPackNewArgs` has `refuse` and `add_tool`, and `RvToolCallArgs` has `caller`, `finish`, the file functions, `answer`, the answer to the file request of the call's last step, `resources`, the Host's resources as text, `waker`, the call's waker, `section`, `entry`, and `model`, the JSON text of the requesting round's model on a model call. Each function takes the `ctx` first and answers only while its call runs, on that call's thread. A callback belongs to one verb because each verb has its own lifetime and thread rules. The exception is the `wake` of a call's waker, which takes the waker's own `ctx` and answers on any thread until the Plugin is unloaded (see the entry on a parked call).

A tool call is a series of steps. The Host sends `RV_TOOL_CALL` once for each step, a step that returns `RV_PENDING` leaves the call open, and a step ends the call by calling `finish` once with its result and returning `RV_OK`. The call has steps because a step that blocked would stall its run, and the Host can abandon a call only between two steps.

### A step that returns `RV_PENDING` parks its call, and the Plugin wakes it

Every step of a call receives the same waker. A step that returns `RV_PENDING` parks the call. A wake requests the next step, even when it comes during the current step. Several wakes before the next step count as one. The Host can send an unsolicited step too. When a step makes a file request, the next step waits for its answer even if the Plugin wakes the call.

A Plugin may wake a call on any thread, from the call's first step until the Plugin is unloaded: during a step, between two steps, while the Host abandons the call, and after the call has ended. The Harness keeps what a waker points at until the Plugin is unloaded, so a late wake reaches live memory. A late wake does nothing for the call that ended, and it can cost a later call of the same Plugin one step that the call did not need.

A call waiting for a network reply or timer returns `RV_PENDING` again on any unsolicited step while it waits. A thread of the Plugin wakes it when the wait is over. The Host can therefore leave the call parked instead of polling it continuously. The SDK hands the waker to a tool's future as an ordinary `Waker`. It stays valid until unload because a timer thread can fire after its call ended, and a destructor can wake as the call is abandoned.

### A file function takes a request, and the call's next step receives the answer

A step reaches the run's files through the file functions of its arguments: `file_stat`, `file_list`, and `file_read` read, and `file_write`, `file_append`, `file_mkdir`, `file_remove`, `file_rename`, and `file_copy` change the files. A file function takes one request and returns only whether the Host took it. The step returns `RV_PENDING`, the Harness performs the operation, and the call's next step receives the answer: what the request asked for, a status alone for a change, or the error of an operation that failed. The Host sends that step when the answer is ready, and no step before then, even when the Plugin wakes the call. A call has one request outstanding, so a second request in one step is a misuse, and so is a request in a step that calls `finish`. An operation that fails leaves the call running, and the tool decides what its result says. A write or an append takes at most 16 MiB, and a tool writes a longer file as one write and then one append for each further part. The contract leaves out a function that asks whether a path exists, because a stat answers that.

The loader makes each request through the files of the call, as a Rust Pack's tool does (see Writing a Pack). Each file operation of a library Pack's tool, a read as well as a change, is therefore a `Vfs` effect that the Harness performs under the run's policy and records ([Files and the VFS](files-and-the-vfs.md)). The owner's rule: "every VFS operation that's performed by a tool has to turn into an effect in the engine." The answer waits for the next step because the Harness performs each operation as an effect of the run, between two steps of the call. A function that returned its result inside the step would perform the operation there, outside the run's record.

The contract has an error kind for a conflict between two tool calls, `RV_FILE_ERROR_CONFLICT`, and the Harness reports each failed operation under one of the other kinds, because the claims check belongs to a store alone and a tool reaches the Host's files.

A tool whose calls change files sets `"changes_files": true` in its `RvToolInfo` JSON when its Pack instance adds it. The loader preserves `changes_files` in the tool's `ToolInfo`, and the Engine runs each call of the tool alone and in order (see Tool calls).

### Every tool call is lent the Host's resources as JSON text

A Host offers the Plugins of the contract its resources: JSON values under names that join a vendor and a name, such as `runvil/web-search`. Every step of a tool call is handed them as `resources`, the JSON text of one object with a key for each resource, and `{}` when the Host offers none. The text holds the resources as they were when the call started, and every step of one call gets the same text. What a resource holds is between the Host and the Plugins that read it. A Plugin parses the text with a JSON library of its own, and a Plugin with no use for the resources ignores them.

`HostBuilder::with_resources` supplies the defaults. `RunSetup::resources` replaces them for one execution, even with an empty set. `HostResources::provide` registers a reader for each resource. The Harness calls each reader as the tool call starts and includes the values the readers supply.

The resources are text because a Rust object stays on the Host's side of the contract, and every Plugin can read JSON, whatever language it is written in. The Harness reads them as each call starts, so a Host whose value changes, such as the search endpoint, starts no task to hand the change on: the next call reads the new value. One call has one text from its first step to its last, so a tool finds the same resources at each of its steps.

### A library Plugin and a C entry point compiled into the Host receive the same calls

`PluginSetBuilder` loads libraries with `with_plugin_dir` or `with_plugin_file` and linked C entry points with `with_plugin`. Both follow the same contract. `with_loaded_plugin` reuses a live load in another set. That set applies its own registration order and duplicate checks, so the same Pack id may belong to different Plugins in different sets.

`std`, `bashkit`, `web`, and `urls` are library Plugins. `plugin-mcp` uses a Rust `install` function written against `runvil-plugin`. Its installer supplies shared arguments at build time. Library and linked C Plugins receive the execution's resources at the start of each live tool call.

A Pack from the contract passes each tool through `RvToolInfo` as the JSON text of a unified `ToolInfo` object: required `name`, `description`, and `input_schema`, plus optional `pack`, `wire_name` (starting with an ASCII letter, followed by ASCII letters, digits, `_`, and `-`), `title`, `output_schema`, the four MCP behavior hints (`read_only_hint`, `destructive_hint`, `idempotent_hint`, `open_world_hint`), and the five execution flags (`structured_output`, `survives_stop`, `describes_tools`, `model_only_call`, `changes_files`). A Pack may also shape its tools for a model: the contract's render verb lends it the section entry, the model as JSON text, and the tools the section offered as `RvToolInfo` JSON, and it lists the tools the model is shown. A Pack may also supply a Lua source prelude in `RvPackInfo.lua_prelude` and a native opener via `RV_PACK_OPEN` using `RvLua`. `ready`, a configuration at `install`, and a Pack inserted as unavailable exist in the Rust API alone. The contract is still to gain the ones that a shipped Pack uses.

The loader checks the incoming JSON byte limit before reading the text. It also checks the compact encoding without `pack`, because that is what it lends to `RV_PACK_RENDER` and a number can expand during serialization. The render sees the execution flags. The Engine keeps the catalog flags for retained tools and uses the rendered flags for new model-only names.

`PluginSet::plugins()` exposes the live handles. Each step's `PluginReport` contains only owned metadata and errors. A rejected Pack appears beside its Plugin's successful load metadata, and retaining the report never delays unload. Both standalone registration and a Plugin set report `PluginLoadFailed` with reason `pack`, the full Pack name, the registry's explanation and, for a library, its path. Registration continues with the next Pack from that load.

Loading happens in the Harness, and the Engine receives data: the tool catalog, the roster of the run's Packs, and the prelude text. The reason is that the Engine is pure: tool calls are effects that the Harness performs, and a replay can feed recorded results back to the Engine in place of calls to the Plugins.

## 9. The Packs that ship with Runvil

### `std` copies Cursor's file tools

`std` is a library Plugin. Its code is in the `runvil-plugin-std` repository, written against `runvil-plugin-sdk`. `std/read` (including PDF-to-Markdown conversion via `pdfmd`), `std/dir`, `std/glob`, `std/grep`, `std/write`, `std/replace`, and `std/rm` work over the run's files. The model sees Cursor's names, such as `Read`, `Glob`, `Grep`, and `StrReplace`. The tool definitions are Cursor's with a recorded list of edits, except ListDir's, which is the crate's own.

Write, StrReplace, and Delete change the run's files, and each sets `changes_files`, so the Engine runs each of their calls alone, in the order the model listed them (see Tool calls). Write makes a file, or replaces the whole content of one, with one write, and the Host makes each absent directory on the way to the file. It refuses contents over 16 MiB, the most that one write of the contract takes. StrReplace reads a file and writes it back with one text in place of another. It refuses a directory, a special file such as a pipe or a device, and a file over 16 MiB, as Read does, the file must hold UTF-8 text, and the text to replace must occur exactly once unless the call sets `replace_all`. When the text occurs zero times, or more than once in a call that needs exactly one occurrence, the failure states how many times it occurs. The count takes the occurrences one after another from the start of the file, each starting at or after the end of the one before it, and a call with `replace_all` replaces those. A text occurs exactly once when it starts at exactly one place, and two places that overlap are two places, as `ana` starts at two places in `banana`. When a text starts at more than one place and its count is one, a call that needs exactly one occurrence is refused with a sentence that says so, in place of the count. StrReplace refuses an edit that would leave the file over 16 MiB, the most that one write takes, and it refuses before it builds the edited text, because a call with `replace_all` could otherwise ask for far more memory than the file and its arguments hold. The edit is a stat, a read, and then a write, because the contract lacks a function that replaces text in one step, so it can lose a change that another task makes to the file between the read and the write ([Files and the VFS](files-and-the-vfs.md), [runvil-plugin-std issue 4](https://github.com/cppalliance/runvil-plugin-std/issues/4)). Delete removes a file or a link, leaves what a link leads to in place, and refuses a directory. It asks what the path names before it asks for the removal, because the removal of the contract also takes an empty directory. The two are requests of their own, so an empty directory that another task puts at the path between them is removed. A directory with entries always stays. A removal in the contract that takes a file only would close that gap ([runvil-plugin-std issue 3](https://github.com/cppalliance/runvil-plugin-std/issues/3)).

The Pack copies Cursor's text because the model was trained against that exact text, and a stored copy can be diffed against Cursor's. Walks skip `.git` and list the other dotfiles, because a model often needs to edit `.gitignore` and similar files. A walk leaves out a name that contains a control character and counts it, because a line feed in a name would forge a line of the answer. The shell is in a Pack of its own, `bash`, so a run that wants a shell declares it.

### `bash` runs a shell inside the run, and the shell reads and changes the run's files

`bash` is the Pack of a library Plugin. The bashkit Plugin has a repository of its own, `runvil-plugin-bashkit`, and is written against `runvil-plugin-sdk`. It reports the name `bashkit` and inserts the Pack `runvil/bash`. The Pack's tool is `bash/shell`, and the model sees it as `Shell`, which is Cursor's name for its shell tool. The definition is Cursor's, with a recorded list of edits. A prompt that uses this Pack declares `bash` under `uses:`.

The shell is a bash interpreter from the `bashkit` crate, and it runs inside the run. Every command is built into bashkit and runs in the Host's process, and the bashkit features that reach the network are off. Each call builds a shell of its own, which starts at the root of the run's files and goes when the call ends. The working directory, variables, and functions of one call end with it, so the run's files, as the earlier calls left them, are all that a call finds of an earlier call. A tool's result depends on the call's arguments, the run's files, and what the tool reaches outside the run (see Writing a Pack), and a shell for each call is how the shell follows that rule. The owner's reason: "Its the easiest to implement and doesn't expand the API surface." A command ends after 30 seconds, or after the `block_until_ms` of its call when that is less. The answer is the exit code and the output, returned as `ToolOutput::trusted` (like `std` and `web`, `bash` currently does not use the optional guard-nonce envelope; on `Caller::Model`, domain and argument errors also return plain-text `ToolOutput::trusted`, while `Caller::Script` receives structured `ToolError`).

The shell's files are the run's files. The call that runs a script performs each file operation of the shell, a read or a change, through the contract's file functions, so every operation goes through the Host: the run's policy applies to it, and the run's record holds it. Redirects, `tee`, `sed -i`, `cp -r`, `mv`, `rm -r`, `mkdir -p`, `touch`, and `mktemp` work. The tool sets `changes_files`, so the Engine runs the Shell calls of one reply one after another, in the order the model listed them (see Tool calls). Each operation that goes to the Host ends a step of the call, so the Host can abandon a script between two operations, and a change that reached the Host before then has happened.

The contract reports what a path names and how long a file is, and it lacks a function for a mode, a time, a link, or a named pipe. The shell answers those itself, each with a fixed answer: a directory shows mode 755 and every other path 644, `chmod` to another mode fails, a time that a command sets is discarded, and `ln` and `mkfifo` fail. Every file's execute bit is clear, so a script runs as `bash script.sh`. The shell reads at most 16 MiB of one file and writes at most 16 MiB at a time, and a longer write or append fails and leaves the run's files as they were. On every platform it refuses a write or an append to a path under `/dev/`, because bashkit on Windows sends a redirect to `/dev/stdout` or `/dev/stderr` to its file system ([bashkit issue 2933](https://github.com/everruns/bashkit/issues/2933)), where the write would make a file of that name among the run's files. A redirect to `/dev/null` discards its output all the same, because bashkit answers that one itself. A copy, a move, a new directory, and a removal under `/dev/` go to the Host as under any other path. `mktemp` makes its file under `/tmp` among the run's files, and makes that directory when it is absent.

### `web` searches through Brave Search and fetches pages itself

`web` is the Pack of a library Plugin. The web Plugin has a repository of its own, `runvil-plugin-web`, written against `runvil-plugin-sdk` and `runvil-client` (`default-features = false`). It inserts the Pack `runvil/web`, which has the tools `web/search` and `web/fetch`. The Plugin owns a tokio runtime, because a library links its own copy of tokio, so the Host's runtime is out of its reach. Each search and each fetch runs on that runtime, and its call is parked until the request ends (see The C contract).

`web/search` reads the Host's `runvil/web-search` entry at the start of each call. Version 1 requires `provider: "brave"` and `api_key`, with optional `base_url` and `max_rps`. The Web Plugin shares its search client and one rate limit per key across runs. The client cleans and deduplicates result URLs. If the Host omits the entry, the search fails before sending and `web/fetch` still works.

A fetch reports a failure of the target, such as a 404 or a timeout, as text the model can act on. The text states the status and the URL, and the Pack drops the error page's body, because the body is untrusted HTML and unhelpful for recovery.

### `web/fetch` connects to public addresses, and checks each address when it connects

The model supplies the URL, so `web/fetch` checks it before the request and again when the client connects. Before a request, it refuses a URL that uses plain `http`, contains a user name or password, names a port other than 80 or 443, or names an IP address in place of a domain name. When the client connects, a resolver of its own drops each DNS answer in a blocked range, such as a private or loopback address. Each check runs again on each redirect, up to 5 redirects. The client omits cookies and credentials.

The check at connect time exists because a check that reads only the URL string is defeated by a name that resolves to an internal address and by DNS rebinding.

### A fetch returns a page's text under a header

`web/fetch` takes a `url` and the optional arguments `raw`, which renders the whole page, and `max_chars`, which lowers the limit of 40,000 characters. The tool extracts the main article of an HTML page as markdown, returns JSON, XML, and plain text as written, and refuses every other type and a response that omits `Content-Type`. It reads up to 8 MiB of a body, counted after decompression, so a gzip bomb hits the same cap.

The result starts with the lines `url:`, `truncated:`, and `extraction:`. Outbound `GET` requests send the caller's query string unchanged, while the post-redirect final URL is cleaned with `runvil_client::clean_web_url` (stripping `#fragment`, default `http:80` and `https:443` ports, and tracking query parameters, and normalizing an empty root path to `/`) for both the `url:` provenance line and relative-link resolution, so citations name the cleaned address that returned the bytes.

### `urls` installs a native Lua prelude for RFC 3986 URLs

`urls` is the Pack of a library Plugin in `runvil-plugin-urls`, written against `runvil-plugin-sdk` and `fluent-uri`. It inserts the Pack `runvil/urls`, which contributes zero catalog tools and answers `RV_PACK_OPEN` to install the sealed read-only `urls` table in prompts that declare `uses: [urls]`. The table provides pure in-memory functions: `urls.parse` and `urls.serialize` (plain Lua URL tables with automatic `./` and `/./` path shielding), `urls.validate` and `urls.is_public_web` (pure-syntax public `http`/`https` admission rejecting userinfo, ports outside 80 and 443, IP literals including WHATWG octal/hex/decimal/shorthand IPv4 forms after unreserved percent-decoding, and reserved or internal domains), `urls.normalize` (lossless RFC 3986 section 6.2.2 normalization), `urls.canonical` (stripping `#fragment`, default `http:80` and `https:443` ports, and `utm_*` plus common click-tracking parameters such as `fbclid`, `gclid`, `srsltid`, and `msclkid`, and normalizing an empty `http`/`https` root path to `/`), `urls.dedup` (first-seen order deduplication with `canonicalize`, `drop_invalid`, and `public_only` options), and `urls.resolve` (RFC 3986 section 5.2 relative-reference resolution). Wrong argument types and invalid `urls.serialize` tables raise Lua errors, while malformed or non-public URL strings return `(nil, err)` or `(false, err)` so prompt Lua and `tools.adhoc` handlers inspect untrusted URLs without `pcall`.

### `lexical` installs a native Lua prelude for deterministic text processing and retrieval

`lexical` is the Pack of a library Plugin written against `runvil-plugin-sdk` with no external libraries beyond the SDK. It inserts the Pack `runvil/lexical`, which contributes zero catalog tools and answers `RV_PACK_OPEN` to install the sealed read-only `lexical` table in prompts that declare `uses: [lexical]`. Native functions can read sequences directly from `args` and `var` because raw lookup, length and iteration use the same backing table without invoking user metamethods. The table provides pure, synchronous, deterministic in-memory functions over UTF-8 strings and contiguous string sequences: Unicode punctuation and Latin diacritic cleanup (`lexical.normalize`), Unicode word tokenization with optional stopword filtering and Porter English stemming (`lexical.tokenize`), pairwise string similarity and hybrid fuzzy candidate matching (`lexical.similarity`, `lexical.fuzzy_match`), paragraph/sentence/word chunking (`lexical.chunk`), non-negative Lucene-IDF Okapi BM25 ranking and query-focused passage extraction (`lexical.bm25`, `lexical.excerpt`), and smooth-IDF TF-IDF cosine pairwise similarity, complete/average/single-linkage agglomerative clustering, first-seen near-duplicate filtering, and keyword extraction (`lexical.similar_pairs`, `lexical.cluster`, `lexical.dedup`, `lexical.keywords`). Wrong argument types, sequence holes, unknown option keys, and out-of-range numeric options raise Lua errors prefixed with the function name.

Equal nonempty document vectors score exactly one so identical documents match even at the highest threshold. Empty vectors score zero because they provide no evidence of overlap. BM25 keeps scores finite even for very large finite `k1` values so matching passages keep their place in the ranking.

Jaro-Winkler and edit distance compare at most 4,096 Unicode scalar values per string to bound quadratic work. The limit applies after normalization or, for token-set ratio, after joining the distinct tokens. Hybrid matching uses both comparisons.

### A Pack can observe a completed replayed tool call

A tool's catalog entry can set `observe_replay`. After the recorder accepts a matching historical answer, the Harness passes the original arguments, caller and saved outcome to that run's Pack before resuming the Engine. A dropped call has no result. Only the winning catalog entry can authorize this callback. The callback cannot perform a file operation through the Harness or substitute a new answer. Failure to restore ends reconstruction.

The linked `runvil/rag` Pack observes creates, adds, removes and clears. A successful write is a queue receipt. Each index rebuilds in its own worker, and the next live query waits for earlier writes. A replayed query returns the recorded passages. The journal already stores the source arguments, receipts and query results. The Host chooses the model cache and download policy.

### `mcp` is a Pack with static tools for remote servers

The Plugin's `install` takes the whole `mcpServers` object as its list of servers, beside the handle of the Host's tokio runtime. The registry checks the Pack's name and id before the Plugin parses entries, logs warnings or starts connections. It offers `mcp/get_dynamic_tools`, which lists the servers and their tools, and `mcp/call_dynamic_tool`, which calls one. The listing shows each server as `ready`, `loading`, or `error`. The owner's rule: "there should just be 2 static tools that the mcp pack offers".

Namespaces appear in name order. Each namespace keeps the server's tool order across pages. A tool name must be unique within that namespace because a call identifies its target by namespace and exact name. A duplicate fails the entire listing for that server before any of its tools become available. Other namespaces continue independently.

Each attempt has two minutes to complete the handshake and list all pages. After a failure or timeout the namespace shows `error` until a retry succeeds. The first retry waits one second and each subsequent wait doubles up to one minute. Entry validation and HTTP client construction happen once per installation, so failures there require reinstallation.

The client speaks Streamable HTTP through the `rmcp` SDK and returns results as text. An entry for a local server, one started with a `command`, shows as `error`. Local servers are still to be built, because each one needs a launcher program (`npx`, `uvx`), a job object or process group so that the server exits with the Host, and handling for Windows `.cmd` shims.

### A server entry has the format of Cursor's `mcp.json`

A remote entry has a `url` and optional `headers`. The Pack expands `${env:NAME}` and `${userHome}` in an entry's strings, refuses an entry that names an unset variable, and leaves every other `${...}` form as written, as Cursor does. It ignores unknown fields because the format is defined outside this repository.

The Pack refuses the legacy `sse` type and `headers` that set `accept`, `Mcp-Session-Id`, or `Last-Event-Id`. The `rmcp` SDK sets those headers, and the Pack refuses them at install, since `rmcp` would refuse such an entry only on the first request. A refused entry shows as `error` in the listing, with the reason, and the other servers still connect.

### The `mcp` Pack names the keys of `env` and `headers` and omits their values

A value in an entry's `env` or `headers` is often a secret. Each refusal reason, log line, `Debug` output, and tool error of the Pack may name a key and omits the value. The Pack leaves the values out because a reason appears in the notice of a refusal, and a secret inside it would appear there too.

The Pack wraps `rmcp`'s Streamable HTTP transport with a no-redirect `reqwest::Client` adapter that strips request URLs from `reqwest` errors before they reach `rmcp`'s logs. A timeout or cancellation during the handshake closes pending HTTP requests and SSE streams. Once the handshake succeeds the service manages its streams.

### `user` marks a prompt that needs a person

`runvil/user` is a Pack of every Host, and the Harness makes it itself. A prompt that needs a person declares `uses: [user]` and reads the person's messages with `tasks.receive()`. When `RunSetup::has_user` is false, the Harness marks the Pack unavailable, and the run's first step refuses a prompt that declares it. The Pack's tool list is empty. A model asks the person a question in its reply: the reply ends `models.loop`, and the prompt then returns to `tasks.receive()`.

### `subagents` reserves a name

`runvil/subagents` is a Pack of every Host, and the Harness makes it itself. It reserves its name for subagent tools that the Engine will provide. It is a Pack so that a prompt can name it under `uses:`. `tasks` is a language feature, because an option to leave the `tasks` table out of a run would be useless.

### Help describes capabilities independently of the model

Each `PluginSet::help` request shares one catalog per Pack across topic lookup, index estimates and the manual. For a C Plugin, `Plugin::catalog` and a standalone factory's `PackFactory::catalog` use one `RV_PACK_HELP` with an empty tool name for both Pack documentation and generic schemas. A named query supplies notes for that tool only. A refusal makes the catalog unavailable. Omitted notes leave the schemas usable.

Nonempty `PackInfo::help` takes precedence over catalog notes. Rust factories can also supply separate prose with `PackFactory::help` and named notes with `PackFactory::tool_help`. Help shows `tools.offer` for a tool marked `model_only_call` and `tools.call` for a tool Lua can invoke directly.

Help works before attachment and even when Pack creation would fail. A dynamic Pack can describe its capabilities in prose. `Pack::tools` supplies the execution catalog. A render may shorten a description for a small model while keeping the schema of a retained name. Render-only names belong to that model's tool list.

## 10. Planned work

Each of these items is still to be built.

- **One Plugin API.** `plugin-mcp` written against the C contract and named with `with_plugin`, so that a Pack compiled into the Host goes through the same contract as a Pack from a library and the `install` function, which is what the Plugin is, goes away. The contract first needs what the Pack uses and the contract lacks: a configuration for its list of servers, the Host's runtime handle, a Pack inserted as unavailable with a reason, and error causes. The Plugin is compiled into the Host, and its `install` takes the list of servers and the Host's runtime handle as arguments.
- **Approval by a person.** The step that asks the operator to approve a file change. When the run's policy answers `Ask`, the file system refuses the operation with `VfsError::ApprovalRequired` and a reason, which a library Pack's tool receives as a denied file error with the same reason.
- **Ignore files.** Applying `.gitignore`, so that Grep skips a folder such as `target/` and spends its budget of 100,000 files elsewhere. Walks skip `.git` and names that contain a control character.
- **Shell state that lasts across calls.** A shell that saves its state to a file of the run and loads it at its next call. Each `bash/shell` call builds a new shell, so the working directory, variables, and functions of one call end with it.
- **Subagent tools.** The tools of `runvil/subagents`, and the wrapping of text that one model writes for another. The Pack only reserves its name.
- **MCP in the Dynamic Set.** The `mcp` Pack rendering its servers' tools into the Dynamic Set, which retires its own tools, along with local servers and OAuth. The Pack offers its own tools, for remote servers.
- **Filters.** An offer narrowed by a hint such as read-only for a future Ask mode. An offer names each tool or Pack, while `ToolInfo` already carries the four MCP behavior hints alongside the five execution flags (`structured_output`, `survives_stop`, `describes_tools`, `model_only_call`, and `changes_files`).
- **Partial rounds.** Saving the finished results when a stop cuts a round short. The loop discards the whole round.
- **Fetch settings.** A way for a Host to set the fetch limits. The fetch policy has a setter for each limit, and the contract hands a Plugin no configuration, so each Host runs the defaults.
