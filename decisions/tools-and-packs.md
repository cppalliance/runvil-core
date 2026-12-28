# Tools and Packs: design decisions

## Names must resolve without installation order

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

## Installation does not grant Lua globals

A prelude runs only for a declared Pack because it defines Lua globals, and so decides what a prompt's Lua can call. The Lua globals of a prompt therefore depend on its own `uses:` list and are the same on every Host.

### A linked prompt's `uses:` requires its Packs for the run and runs their preludes in its own sections

Check linked prompts even before `execute` reaches them. A missing Pack should fail against the prompt that declared it rather than surprise the caller after earlier work has run.

All prompts in a run share one instance of each usable Pack. In each section, `tools.packs` marks as required the Packs under the `uses:` of that section's own prompt, and `tools.packs.extras()` lists every other Pack of the run. A caller's Packs are therefore the same before and after it executes a prompt.

A Pack's prelude runs in the sections of each prompt that declares the Pack, and in those sections alone. The owner's rule: "A prompt's sections should only have preludes injected for the packs it names. It should not inject preludes for packs named by other prompts in prompts: frontmatter". The Lua globals of a prompt therefore depend on its own `uses:` list, whichever prompt executes it, and two Packs whose preludes define one global collide only in a prompt that declares both.

A prompt's preludes run in the order of its `uses:`. A prelude that fails to load fails the section entry that installs it. For an executed prompt, that entry is its first section, so the failure is the error that the `execute` raises.

### A refusal affects one set, one Host or one execution

1. Installation. A failed contract load contributes zero Packs. A Rust installer can insert a Pack as unavailable with a reason. If the installer returns an error, its earlier insertions stand. The step's report records the error.
2. Attachment. A Plugin can refuse one Host while serving another from the same set. `Host::parse` and `Host::parse_with` check the root and every linked prompt for missing Packs, unavailable entries and attachment refusals.
3. Execution. A Plugin that refuses to begin makes all its Packs unavailable for that execution. Failure to create or ready one Pack affects only that Pack. The Harness also marks `runvil/user` unavailable when `has_user` is false.

Parsing checks what the Host can serve before execution. The run's first step reports any required Pack that failed during preparation. The next execution tries again.

The Harness fixes the catalog in advance so that the Engine is deterministic and leaves all I/O to its caller. One catalog covers the whole run because the catalog is the same for every model.

## Stable offers preserve the model prefix

Read offer arrays as dense sequences of raw keys. Lua can choose different borders for a sparse table, and `__index` can hide a hole. Neither should change which tools a model sees.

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

A Rust Pack receives catalog facts through `ModelDescriptor`. Across the Plugin contract the model JSON names the server, model and description, plus context and provider when known. Its `thinking` describes the deployment (`always`, `never` or `switchable`), with unknown support rendered as `never`. The prompt chooses reasoning settings separately. A render describes tools for the section entry, so it cannot depend on a particular round's effort or budget.

## Lua handlers run inside the section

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

When a handler raises an error, the Engine raises the same value at the place the tool was called. For a call the model made, that place is `models.loop`, so the loop ends unless the prompt wraps it in `pcall`. The Engine raises the value unaltered so that a structured error table still has its `kind`. The Engine sends a successful result to the model as written, marked trusted, because the prompt author wrote the handler. A handler that reads an untrusted tool listing returns text marked untrusted. The Engine preserves its contents.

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

## Dispatch preserves effect order

A catalog call is an effect so replay can supply the answer without contacting the Plugin. Offering controls model access; Lua can invoke a Pack directly. A failed call raises in a script but returns text to a model so the model can correct its request.

### The Engine issues one round's Pack tool calls together, and each call that changes files alone

When one model reply asks for several Pack tools, the Engine issues the calls in one step, so they run at the same time. The loop appends the round to the messages as a whole, in the order the model listed the calls. An adhoc tool or a discovery tool runs by itself, between batches. So does a call to a tool whose `ToolDescriptor` sets `changes_files`: the Engine issues it once every call listed before it has its answer, and issues the calls listed after it once it has its own.

The calls run at the same time because they are independent of each other, and the model would otherwise wait for them one at a time. A call that changes files is the exception, because a later call of the same reply can depend on the change. The claims check belongs to a store alone ([Files and the VFS](files-and-the-vfs.md)), so on the Host's files this order is what keeps two changes of one reply from interleaving: each changing call finishes before the next one starts. The changes of one reply apply one at a time, in the order the model listed them, and a call listed before a change reads the files as they were. A script's `tools.call` is one call and waits for its answer, so it runs the same with the flag set or clear. The loop appends the whole round because model APIs reject a request unless every requested call has a result.

### Each call works under its own file identity

The Engine forks a file identity for each tool call when it issues the call, and ends it when the Harness answers the call or the Engine aborts it. Every file operation of the call runs under that identity, and the file system refuses one that arrives after the end ([Files and the VFS](files-and-the-vfs.md)). The claims check belongs to a store alone, so on the Host's files the calls that one round runs together, and the calls of two tasks, may read and write one path, and the later write is the content. Of the shipped Packs, `web` and `mcp` leave the files of their calls unused, and the tools of `std` and `bash` ask for file operations through the file functions of the C contract.

Each call has an identity of its own so that the end of one call stops the operations of that call alone. The file changes of a call that the Harness dropped then stop with the call.

### A stop drops the calls in flight, and a message waits for them

The Harness owns the queue for calls waiting for a free slot. A stop must reach both queued and running calls, subject to the survival rule below. Queuing calls inside the Engine would hide the waiting calls from the Harness.

A message waits because a tool that is cut off may have altered something, and a stop is the way to cut tools short.

A tool whose `ToolDescriptor` sets `survives_stop` continues to run through a stop. The shipped Packs leave the flag unset.

### The Pack marks trust separately from content

`Pack::call` returns `ToolOutput::trusted(text)` or `ToolOutput::untrusted(text)`. The Engine preserves both the original text and its trust flag. The guard envelope is intentionally disabled so a model receives exact source text and Lua can decode JSON directly. The Lua helper `untrusted(s)` passes the text through unchanged. The Engine retains the per-run nonce and the encoder for testing.

A model may follow instructions in external data. A section's offers determine which tools it can call. Keep tools that could disclose sensitive data out of sections that read external text.

### The `mcp` Pack marks listings untrusted and calls by caller

`mcp/get_dynamic_tools` returns untrusted output for every caller and sets `describes_tools`, so Lua scripts still receive raw JSON to decode while recorded listings stay untrusted and any adhoc handler that calls it has its output marked untrusted. For `mcp/call_dynamic_tool`, the `mcp` Pack reads the caller from its `ToolContext`: model calls receive untrusted output, and a script's `tools.call` receives trusted text so the script reads the server's text without the envelope. A library Pack receives the call's origin and the requesting round's model in `RvToolCallArgs` as well: `caller` (`RV_CALLER_MODEL` or `RV_CALLER_SCRIPT`), `section`, `entry`, and `model` (the JSON text describing the round's model on a model call, and empty on a script call).

## Pack isolation and replay

### Pack listings share text independently of a Plugin's lifetime

A Rust installer can keep its `PackInfo` declaration in a constant. The registry converts it to a `PackDescriptor`. For a C Plugin the loader copies the text during the load, treating an empty Lua prelude as omitted. The registry, Plugin, Plugin set and Host list these descriptors. A reader can clone one to keep the text after unload without keeping the library open. Each string is released when its last owner drops, including for a load that the caller discards or the registry rejects.

### The Harness makes one Pack instance for each run

The Harness calls `PackFactory::new_pack` once for each Pack in a run. The instance drops when the run ends, and its `Drop` does the cleanup. The factory owns the state that runs share, such as MCP connections and HTTP clients.

A Rust Pack is per run because the C contract has the same design for library Plugins, with verbs that create and delete a per-run Pack.

### `new_pack` returns at once, and `install` builds what the runs share

The Harness calls `new_pack` while it prepares the run, so a factory returns quickly: it clones the parts that `install` built and stores them in a fresh instance. `new_pack` runs inside the run's future, so the crate's docs forbid it to block, do I/O, or panic.

### A Pack describes each attempt before acting

For a direct call, the Host can use `ToolContext::with_approval` and `ToolContext::with_output` together or separately. A Rust Pack awaits `request_permission` with a closure that builds a `PermissionRequest` from the effective action, target and ordered display details. It omits secrets. Without review the closure never runs. With review only `AllowOnce` permits one attempt. A changed destination needs a new decision. The Pack still applies its access checks. It uses `emit` for progress and returns the complete answer separately.

### The rules that every `Pack::call` follows

1. Return to the poll quickly. A call sends blocking or CPU-heavy work to the Host's runtime, because the Harness polls every effect of a run on the same task. A call awaits a file operation that it asks for through its files, and the Harness performs it between two polls of the call.
2. Report failure as an `Error` on `ToolCaller::Script`, or as plain-text `ToolOutput::trusted` on `ToolCaller::Model` when the Pack wants the model to recover from a domain, argument, or fetch error without emitting `ToolCallFailed`. The Harness answers a panicking call with an `Internal` error naming the panic and logs the panic.
3. Preserve trust metadata for externally influenced results. Marking data does not make the remote source trustworthy.
4. Expect to be dropped. The Harness drops the call's future on a stop, on a cancel, and when the calling task ends.
5. Finish independently of the run's other calls. A call that waits for a sibling queued behind the limit on calls in progress can stall the run.

### A tool's result depends on the call's arguments, the run's files, and what the tool reaches outside the run

A tool's result depends on the call's arguments, the run's files, and what the tool reaches outside the run. Whatever one call would leave for a later call goes into the run's files, and the record holds each such change, because a tool changes a file of the run only by a request through the files of its call ([Files and the VFS](files-and-the-vfs.md)). A connection or a client that a Pack's factory shares between runs leaves each result unchanged, so the rule leaves it alone.

The owner's rule: "Tools are not allowed to have internal states, and if they do, they have to be recorded." Replay supplies a tool's recorded result without calling it.

### A matching Plugin installation recreates preludes, not private tool state

Execution needs the same trusted Plugins to prepare Packs and run Lua and native preludes. The journal checks the prepared roster and catalog, then checks render requests and supplies recorded renders. A loop round records the resulting Static Set and Dynamic Set separately from the definitions sent to the broker. Inspection reads that data directly.

If a live call depends on a private session, cache or counter built by earlier calls, the Host needs a way to restore it before continuing. Otherwise it must decline that continuation. Matching Plugin metadata alone says nothing about the contents of such state.

### The file system's policy decides each file change that a tool makes

The Harness performs every file operation of a tool on the file access of its call, and the file system applies its policy to each one. With a `ModePolicy`, Ask mode refuses each change and Plan mode accepts changes to markdown paths. The default policy, `AllowAll`, allows every operation. A `store` call is outside the policy, because the run's store is a separate value, outside the file system that tools work in ([Files and the VFS](files-and-the-vfs.md)).

The check is in the file system because every operation passes through the access, so the check covers every tool, including each tool written later.

### A Rust Pack runs on the Host's async runtime, and a library Plugin owns a runtime

A linked Rust Pack can use the application runtime. A dynamic library cannot assume a compatible Rust runtime across the C boundary and must provide its own if needed.

### A Pack's prelude runs once in each section VM

`Pack::native_prelude` returns an optional, opaque `NativePrelude`. During preparation the Harness builds `Prelude::native` for a native-only Pack or attaches the opener with `Prelude::with_native` when the Pack also supplies Lua source, so `Prelude` distinguishes absent Lua from an empty chunk and compares native openers by shared allocation identity. The type keeps unrelated values out of the opener slot and keeps the Lua interface inside the loader and Engine.

For a prompt that declares the Pack, the Engine runs the Pack's prelude in each section VM, before `require` and before the author's code. When a Pack supplies a native opener (such as a contract Pack answering `RV_PACK_OPEN`), the native opener runs first against the prelude environment, and any Lua source prelude then runs in that same environment with the Pack id passed through `...`. The Engine checks the globals the prelude defines for collisions and seals them. A prelude defines each global under a name that is a UTF-8 string and leaves its environment a table that is not weak, and the install fails for a prelude that breaks these rules. Among the shipped Packs, `runvil/urls` populates the `urls` table and `runvil/lexical` populates the `lexical` table through `RV_PACK_OPEN`.

### A Pack can observe a completed replayed tool call

A tool's catalog entry can set `observe_replay`. After the recorder accepts a matching historical answer, the Harness passes the original arguments, caller and saved outcome to that run's Pack before resuming the Engine. A dropped call has no result. Only the winning catalog entry can authorize this callback. The callback cannot perform a file operation through the Harness or substitute a new answer. Failure to restore ends reconstruction.

## The C boundary

Linked and dynamically loaded entry points use the same contract. Check the exact ABI before interpreting arguments: a mismatched layout can turn a field into an invalid callback. Keep callbacks on their verb's thread and within its lifetime, except for the waker.

### Each Host attaches once, and each execution begins once per participating Plugin

`RV_HOST_ATTACH` runs once per distinct load when a Host is built, even for a Plugin offering zero Packs. The first eligible Pack in an execution triggers `RV_RUN_BEGIN`. Sibling Packs share that result. Concurrent executions of the same parsed prompt have separate Plugin runs. The Plugin owns the state behind `RvCall.plugin_host` and `RvCall.plugin_run`; the Harness passes the handles back throughout the Pack's lifetime.

Pending calls keep their Pack alive until completion or cancellation. `RV_PACK_DELETE` precedes `RV_RUN_END`, and a Host detaches with `RV_HOST_DETACH` after its runs end. Each successful begin or attachment gets one matching teardown, even for a null handle. A refused operation ends at the refusal. Other Hosts can continue using the load until the last reference drops and the loader sends `RV_PLUGIN_UNLOAD`.

A tool call is a series of steps. The Host sends `RV_TOOL_CALL` once for each step, a step that returns `RV_PENDING` leaves the call open, and a step ends the call by calling `finish` once with its result and returning `RV_OK`. The call has steps because a step that blocked would stall its run, and the Host can abandon a call only between two steps.

### A step that returns `RV_PENDING` parks its call, and the Plugin wakes it

Every step of a call receives the same waker. A step that returns `RV_PENDING` parks the call. A wake requests the next step, even when it comes during the current step. Several wakes before the next step count as one. The Host can send an unsolicited step too. When a step makes a file request, the next step waits for its answer even if the Plugin wakes the call.

A Plugin may wake a call on any thread, from the call's first step until the Plugin is unloaded: during a step, between two steps, while the Host abandons the call, and after the call has ended. The Harness keeps what a waker points at until the Plugin is unloaded, so a late wake reaches live memory. A late wake does nothing for the call that ended, and it can cost a later call of the same Plugin one step that the call did not need.

A call waiting for a network reply or timer returns `RV_PENDING` again on any unsolicited step while it waits. A thread of the Plugin wakes it when the wait is over. The Host can therefore leave the call parked instead of polling it continuously. The SDK hands the waker to a tool's future as an ordinary `Waker`. It stays valid until unload because a timer thread can fire after its call ended, and a destructor can wake as the call is abandoned.

### Acceptance is not completion

A step submits one file request or permission question and yields. An early wake cannot overtake the pending answer. Approval covers only that attempt; progress messages convey neither permission nor completion.

The loader makes each request through the files of the call, as a Rust Pack's tool does. Each file operation of a library Pack's tool, a read as well as a change, is therefore a `Vfs` effect that the Harness performs under the run's policy and records ([Files and the VFS](files-and-the-vfs.md)). The owner's rule: "every VFS operation that's performed by a tool has to turn into an effect in the engine." The answer waits for the next step because the Harness performs each operation as an effect of the run, between two steps of the call. A function that returned its result inside the step would perform the operation there, outside the run's record.

The contract has an error kind for a conflict between two tool calls, `RV_FILE_ERROR_CONFLICT`, and the Harness reports each failed operation under one of the other kinds, because the claims check belongs to a store alone and a tool reaches the Host's files.

### Resources are snapshots, not permissions

The resources are text because a Rust object stays on the Host's side of the contract, and every Plugin can read JSON, whatever language it is written in. The Harness reads them as each call starts, so a Host whose value changes, such as the search endpoint, starts no task to hand the change on: the next call reads the new value. One call has one text from its first step to its last, so a tool finds the same resources at each of its steps.

Every trusted Plugin receiving the snapshot can read all of it. Resource names identify data, not access rights. Reports retain owned metadata instead of live handles so keeping diagnostics cannot delay unload.

The loader checks the incoming JSON byte limit before reading the text. It also checks the compact encoding without `pack`, because that is what it lends to `RV_PACK_RENDER` and a number can expand during serialization. The render sees the execution flags. The Engine keeps the catalog flags for retained tools and uses the rendered flags for new model-only names.

## Discovery and help

### The `mcp` Pack names the keys of `env` and `headers` and omits their values

A value in an entry's `env` or `headers` is often a secret. Each refusal reason, log line, `Debug` output, and tool error of the Pack may name a key and omits the value. The Pack leaves the values out because a reason appears in the notice of a refusal, and a secret inside it would appear there too.

### Help describes capabilities independently of the model

Each `runvil_harness::help` or `Host::help` request shares one catalog per Pack across topic lookup, index estimates and the manual. For a C Plugin, `Plugin::catalog` and a standalone factory's `PackFactory::catalog` use one `RV_PACK_HELP` with an empty tool name for both Pack documentation and generic schemas. A named query supplies notes for that tool only. A refusal makes the catalog unavailable. Omitted notes leave the schemas usable.

Nonempty `PackInfo::help` takes precedence over catalog notes. Rust factories can also supply separate prose with `PackFactory::help` and named notes with `PackFactory::tool_help`. Help shows `tools.offer` for a tool marked `model_only_call` and `tools.call` for a tool Lua can invoke directly.

Help works before attachment and even when Pack creation would fail. A dynamic Pack can describe its capabilities in prose. `Pack::tools` supplies the execution catalog. A render may shorten a description for a small model while keeping the schema of a retained name. Render-only names belong to that model's tool list.
