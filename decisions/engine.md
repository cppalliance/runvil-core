# The Engine: design decisions

## Outside work is data

The Engine steps synchronously. It yields effects rather than performing I/O so a caller can supply recorded answers without reproducing an async runtime, provider transport or Plugin installation. Provider clients decode the wire format. The Engine works with model replies, tool descriptors and preludes, so neither it nor the Plugin contract needs to depend on the other.

Time and randomness are inputs too. The caller supplies the start time and seed; waits are effects rather than clock reads.

The seed is 32 bytes, and the Engine derives from it, with SHA-256, the nonce of the disabled envelope for untrusted text ([Tools and Packs](tools-and-packs.md)) and the seed of the `math.random` generator of each section VM ([The prompt language](prompt-language.md)). A 64-bit seed would cap the nonce's unpredictability at 64 bits.

## Parsing freezes the inputs

Finder names identify sources, even in memory. Keeping the original text beside each name lets a caller record exactly what was parsed after an edit. One flat map breaks cycles: a self-reference or a second path to a prompt reuses that entry. Loading every reachable source and compiling every block up front catches missing prompts and syntax errors before any effect. The snapshot includes indirect dependencies without granting [permission to execute them](prompt-language.md).

### One lookup finds every heading in a visible set, and a hidden heading looks the same as a missing one

A running section may name its siblings and its direct children by heading, and that list is its visible set ([The prompt language](prompt-language.md)). One lookup searches the set for `jump`, `call`, a task spawn, and a `prompt.section` read. Depending on the call, a miss is `nil` or an error. A `prompt` read also takes a path from the top, which names any section, and `require` takes only a path from the top.

A heading outside the set and a heading absent from the file get the same answer, because telling them apart would need the whole document, and a miss would then reveal what the visible-set rule hides.

## The run state machine

### A tool call stays open while its tool asks for files

The `ToolCall` effect stays open until the caller answers it with the tool's result or the run withdraws it. The Engine keeps the file access of the call, so a request is a tool's one way to a file. While the call is open, the tool asks its caller for each file operation it needs, and the caller reports each request with `Run::request_file(call, op)`, where `call` is the id of the `ToolCall` effect. The Engine issues the operation as a `Vfs` effect whose asker is that call, under the task that made the call and with the call's own file access. The Engine ignores a request that names an effect the run has withdrawn, and whose answer the caller still owes, whatever kind that effect is: the Engine forgets the kind of an effect that it withdraws. The Engine ends the run with an `internal` error, as it does for a bad answer, when a request names an id unknown to the run or the id of an effect already answered. It does the same when a request names an effect of another kind than a tool call that the run still waits on. A run whose result is decided keeps that result, and a run that has returned `Step::Done` ignores every request.

The request goes through the Engine so that the run's record holds every file operation of a tool, in order with the rest of the run. The owner's rule: "every VFS operation that's performed by a tool has to turn into an effect in the engine." The call stays open because the tool's result is still to come: the file operation is a step of the call, and the call's one answer is that result.

### `Run::new` always succeeds, and the first `step` checks that the run can start

The first `Run::step` makes the start checks, in this order. The prompt and every prompt it links declare `runvil: 0`. The arguments are one JSON object that matches the prompt's `args:` declaration ([The prompt language](prompt-language.md)): `Run::new` reads the text and keeps a mismatch for this check, which returns it with the code `args_invalid` and its location unset. Each Pack under a `uses:` is `Usable` in the roster when the caller passed one to `RunParams::with_packs`. If the roster explicitly marks a Pack unavailable, its tools cannot appear in the run’s catalog, even when no prompt declares that Pack. Otherwise a direct tool call could bypass the refusal for its Pack. A Pack id that the Engine reserves, such as `adhoc`, in the caller's tool catalog or roster counts as a gap. A fresh run checks each declared role against the requirements of every prompt that names it. A requirements failure has the code `requirements_unmet`, and its message names every gap.

`RunParams::with_models(catalog, selection)` supplies the ordered catalog and role choices. An explicit `default` wins over the selected model. Omitting both leaves `default` unbound. A missing explicit ID fails with `model_absent`. Model reads run synchronously against one snapshot shared by all chains. Between steps, `Run::set_models` validates a replacement before swapping it in. A failed update leaves the snapshot intact. A finished run rejects updates with `InvalidValue`. Replay applies replacements at their recorded checkpoints.

`Run::new` always returns a `Run`, so every failure of a run, a failed start check included, reaches the caller in one place: the `result` of `Step::Done`. The caller handles a failed run there already, and a failure out of `Run::new` would need a second path that records and reports the same thing. A failure inside `Run::step` or `Run::resume` reaches the caller there too. The owner's reason: "having one place for the error is better than two".

The checks cover the linked prompts because a run may execute any of them. The owner's reason: "we want to know up front if the prompt can run or not". Within each kind of gap, the message lists the gaps of the run's own prompt first and then those of each linked prompt in the order of their names. A line about a linked prompt's gap starts with that prompt's name, as in `- review.md: missing required Pack: web`, and a Pack that more than one prompt declares has one line. The failure's location is in the first prompt that caused a gap, on the `uses:` key for a Pack and on the `models:` key for a model.

### Values keep the protocol checkable

Returning events alongside effects lets the caller record a step without a callback into the running Engine. Events report what happened; only effects require answers. Keep protocol enums closed so adding an operation breaks each exhaustive consumer at compile time. Wildcard arms would let an outdated Harness silently mishandle new work.

`VfsAsker`, `VfsOp`, and `VfsOutcome` are closed for the same reason. The asker of a `Vfs` effect settles the answer that the effect takes, so a caller has a rule for each asker. Each place with a rule for every operation or every outcome, such as the code that performs a file operation, records it, or makes its receipt, names every variant, so a variant that the Engine adds fails the build there. With `#[non_exhaustive]`, each such place would need a wildcard arm, and the record of a run would leave out an operation or an outcome that is new to the record code. The owner's words on the attribute: "I would expect that if they are extended, then all call sites should break, no?" The owner's rule: "also VfsAsker, and VfsOp I think should fail to build if a new thing is added and call sites are not updated." And on `VfsOutcome`: "Yeah close VfsOutcome too."

`VfsReceipt` and `VfsError` keep the attribute. Only the crate that defines `VfsReceipt` matches on it, and the attribute asks a wildcard arm of other crates alone. The owner wants an error type that can grow and leave every build intact.

### Prepare only work that needs a live answer

The caller resumes recorded answers directly. For live work, `Run::prepare_live` consumes the original `IssuedEffect` and checks that it belongs to this run and matches its waiting continuation. Preparation leaves the continuation waiting for its answer.

`Effect` and `LiveWork` share `ToolCallRequest` and `VfsRequest` because preparation moves the original arguments and scoped file access unchanged. A timer keeps its duration. Chat and Render need distinct live forms because [the active model can change after issuance](models-and-conversations.md#check-the-request-lua-built).

`LiveWork::Answer` gives the caller an answer to deliver without starting outside work. Lua can catch a Chat refusal. `EffectAnswer::RenderFailed` ends the run because continuing could leave a Pack without required private state.

### Every effect gets exactly one answer, and `Dropped` is an answer

A `Vfs` effect takes `Vfs` when the prompt's Lua asked for it and `VfsReceipt` when a tool call did. A caller that abandons an effect answers it `Dropped`, and the chain that waited resumes with the canceled error. The chain that made a tool call waits on the call itself, so `Dropped` for one of the tool's file requests leaves that chain waiting, and the tool call still needs its own answer. `Run::step` returns `Step::Done` once the caller has answered every issued effect, so a file operation still in progress finishes inside the run's file scope.

These caller mistakes end the run with an `internal` error: an answer of the wrong kind, a `Vfs` answer of the other form, an answer for an unknown id, and a second answer for one effect. The Engine discards an answer for an effect whose chain stopped waiting.

### A step lists the effects it withdraws

`withdrawn` lists the ids of effects whose answers the run will discard: an effect of a canceled or abandoned task, a `models.loop` round that a delivered message replaces, and every outstanding effect in the step that decides the run's result. A step can withdraw an effect it just issued. The caller still owes each effect one answer and sends `Dropped` for work it skips or aborts.

The step names the withdrawn effects in a list, because a shared cancel flag inside each effect would stop effects from being plain recorded data and would hide the withdrawal from logs and tests. A flag would also leave a running call running. The list covers every kind of effect, so the caller can abort a model round of a canceled task and save the cost of a reply that the run would discard.

### The caller cancels a run through the `CancelHandle` in its params

A caller passes a `CancelHandle` to `RunParams::with_cancel` and sets the flag, from any thread, to cancel the run. The Engine polls the flag before each step of a chain, and a hook in every Lua VM polls it every 10,000 instructions. The next `Run::step` ends every chain and lists every outstanding effect in `withdrawn`, and the run ends with the code `canceled` once the caller has answered them.

The polls follow one rule: the Engine honors a cancel while a block runs and while a chain waits on a request.

### A run ends with its final text or with one `Error`

The fields of `Step::Done` are `result`, `events`, and `unread`. `result` is a `Result<String, Error>`: `Ok` is the run's final text, a canceled run ends with the error whose code is `canceled`, and any other error is a failure. `unread` lists the messages still in the main chain's inbox.

A prompt declines its task by returning its reason from Lua, so the run completes and `result` is `Ok` with that text. A prompt that fails a check of its own, such as an `assert` on the range of an argument, raises a Lua error, and the run ends with the code `lua_runtime`, whichever section raised it ([The prompt language](prompt-language.md)). An unmet requirement can surface at startup or when using a replacement model. The code `args_invalid` belongs to the start check of the run's arguments and to an `execute` whose arguments the executed prompt's declaration refuses.

A prompt has the contract of a tool: it takes one JSON object and returns text. A tool reports a failure inside its result, as text with an error flag. The text is the only place where a tool can say that it declined, so a decline is ordinary result text. The run's `Ok` and `Err` are that flag, and the Engine sets `Err` only for a fault that it can identify itself, such as an unmet requirement. MCP states the rule for a tool in its [CallToolResult](https://modelcontextprotocol.io/specification/2026-07-28/schema#calltoolresult) schema: "Any errors that originate from the tool SHOULD be reported inside the result object, with `isError` set to true, not as an MCP protocol-level error response." The owner's reason: "I don't want to innovate here." The owner's goal for a prompt's input and output contracts: "as standard as possible, so they can fit into the existing LLM ecosystem".

### A run where every chain waits ends as `stalled` or as `internal`

A run stalls when every chain that remains waits, all its awaited effects have their answers, and its main chain waits on something other than its inbox. The Engine then ends it. When tasks wait on their inboxes, the error has the code `stalled` and names them. Otherwise the error is `internal`, because only an Engine fault produces that state.

A main chain that waits on its inbox is a different case: `Run::step` returns `Step::Pending` with `waiting_for_input` set. The caller wakes the main chain with `Run::deliver` or a cancel. Other tasks can still advance as the caller answers their effects. The case differs because the main chain's inbox is the only one that code outside the Engine can fill.

## Effects and their records

For a loop round, `frozen_tools` describes the section entry's validated Static Set and Dynamic Set. A `models.infer` round omits it. This lets a caller compare the tool choices available to the prompt separately from the definitions advertised to the model and the provider's wire format.

The binding holds the requested settings. Its `deployment()` can be `None` during replay. The compact record's `effective` settings describe what the local deployment would select, or are null if it is unknown or would refuse. The requested settings distinguish a relative choice such as `highest` from a literal level that happens to resolve the same way.

Every successful `EffectAnswer::Chat` pairs its `InferenceResponse` with the resolved dispatch `ModelDescriptor`. The Engine records that descriptor for the matching round before tool dispatch, so `ToolCallRequest::model` and `ToolCallOrigin::model()` identify the model that answered, including on rebound or replayed rounds. Provider-reported labels stay diagnostic.

### The Engine numbers the model rounds of a run from 0

One counter numbers every model round of a run in issue order, and loop rounds and nested `models.infer` rounds share it. Each `Effect::Chat` has an `InferenceRound` with that `InferenceRoundId` and an `InferenceRoundOrigin`, `Chat` or `Infer`. The Engine writes the same id in the round's thinking, reply, and tool-call events, so a caller that streams partial output matches it to the finished events.

An `InferenceRound` holds only the id and the origin, because a caller needs only a round's id and whether the round is user-facing.

### The record must distinguish operations

A tool request names its open call; Lua names the chain that owns the store. A path alone cannot identify which files changed. See [the VFS](files-and-the-vfs.md) for the distinction between a receipt and evidence of file contents.

### `Effect::record` and `EffectAnswer::record` return JSON for the run log

`Effect::record` returns a compact `serde_json::Value`. A `Timer` record stores seconds, though the effect has a `Duration`. A `Vfs` record omits the access and keeps who asked beside the operation: the id of the store for a `store` call, as in `{"Vfs":{"store":"0","op":{...}}}`, and the effect id of the tool call for a tool's request, as in `{"Vfs":{"call":7,"op":{...}}}`. A write or an append records its bytes as text when they are UTF-8 and as hex otherwise.

`EffectAnswer::record` returns the answer's outcome, and a failure is an object with a `kind`, the tag of its `ErrorCode` or `VfsError`, and a `message`. A `Vfs` answer records the whole outcome, because a replay resumes Lua with it. A `VfsReceipt` answer records the receipt: a size in place of content, the number of bytes of a read or the number of entries of a listing, and the stat of a stat. The tool's own result is in the record as the answer of its `ToolCall`. A receipt describes content by its size alone.

## Inside a step: chains, section VMs, and requests

### Each section entry gets a fresh Lua VM, and one code path builds every entry

The rule is one VM for each section entry, whichever way the chain entered the section: by falling through from the section before, by `jump`, or by `call`. One VM shared across sections would create hidden globals that depend on the path the run took, uncloneable state, and inconsistent section inputs.

One function sets up every entry, the preamble's included. The owner's reason: "What's most important is the code in the engine, that it's uniform." A second function for the start of a prompt would repeat most of the first. The owner's rule: "I don't want to have two different functions that do similar things for the whole section, and then only encode the differences for the H1."

### Set limits and install yielding functions before preludes

Apply the VM memory limit before any prelude runs. Install the yielding functions first so the same rule covers tools and store operations.



### A Lua call that waits yields a request from a coroutine

The Engine starts every Lua block as a coroutine. A call that waits, such as `models.infer`, is a short Lua function that yields a table. The Engine parses the table into a typed request, and answers it at once, or issues an effect and records what the chain waits on. Later it resumes the coroutine with an `(ok, result)` pair. A yield from author code fails the block with the message "scripts may not yield directly". The functions that yield are written in Lua, because a yield across the C boundary fails.

Each block is its own coroutine because the loop over a section's blocks is Rust. The scheduler starts a block, and when the block's coroutine ends, it decides what follows: the section's next block, the end of the chain, or a jump. A coroutine ends when its function returns, so a loop in Rust needs one coroutine for each block. A loop in Lua could run a whole section in one coroutine, and `require` runs a library's blocks that way, because it starts inside a running block, where a call from a Rust function to Lua that yields fails. The section loop stays in Rust. The owner's rule: "key rules we keep in Rust". The owner's view of the Lua loop: "I don't see the point of putting it in Lua". One coroutine for each block was not a choice between the two forms. The owner's words: "It just kind of happened that way."

### The Engine uses mlua's synchronous API on Lua 5.5

The Engine runs Lua 5.5 through the `mlua` crate and calls its synchronous API. The `async` feature of mlua is off, permanently and unconditionally.

Runvil's needs are modest, and for them a small request protocol that the project owns beats a general-purpose mechanism that the project would depend on and that is outside its control. The owner's rule: "I never want async mlua."

### The requests a block can make are one closed set, and every answer variant is a success

Every call that suspends a block is one variant of a single request enum, with typed fields that the parse checks. A leaf request, such as a `models.infer` or a `store` call, becomes an effect. A structural request, such as a `call`, an `execute`, or a task spawn, changes which chains the Engine runs. The enum is closed because it is the audit surface: one file lists everything a script can cause.

The Engine resumes a block with a success or a failure. Every answer variant is a success, and a failure stays outside the variants, because the Lua side reads the variant of an answer only when the answer is a success.

### The rules of `models.loop` run in Rust, and a Lua trampoline performs each action

`models.loop` is a short Lua function over a trampoline. The trampoline calls a Rust step function, performs the one action the step returns, and calls the step again with the outcome. The actions are: yield a request, call a tool handler, raise an error, and return. The Rust side is a state machine.

The trampoline is Lua because a Rust function can yield only with mlua's `async` feature, and its call to a Lua function that yields fails ([Model calls and conversations](models-and-conversations.md)).

Rust owns the message list, including provider replay data hidden from Lua. The trampoline can pass an opaque reply back to Rust without reconstructing it or exposing private fields. This also makes the state machine testable without a VM. By contrast, task waits and library loading operate on values Lua already owns.

### A chain reads everything about its prompt from the prompt it runs

The Engine reads a chain's prompt from the chain. A section lookup, `sys.section_count`, the round cap of `models.loop`, and the file name in an error each come from the prompt that the chain runs. A `call` chain and a task keep the prompt and the store of the chain that started them.

Each prompt has a tool set and a model set of its own because both depend on its front matter. The tool set marks the Packs under that prompt's `uses:` as the declared ones, and the model set has the thinking switch that the prompt's `models:` gives each role. Each is built over the run's one catalog, roster, and role map.

### `execute` starts a `call` chain in another of the run's prompts

An `execute` has a name and optional arguments. The Engine makes its checks in this order: the depth cap, the name against the `prompts:` list of the prompt that the caller runs, and the arguments against the `args:` declaration of the named prompt. A failed check raises its error at the `execute`, before any chain starts. The chain that starts has the named prompt, the checked arguments, and a store of its own, and its parent is the caller. It starts at the first top-level section of the named prompt, with an empty `var`, on the `default` model of that prompt's model set, under the caller's file access and the caller's concurrency limit.

The chain is a `call` chain in all but the prompt it runs, so the Engine has one code path for both. The caller is parked as on a `call`, and the chain's end answers it with the chain's final text, or with nil when the chain ends with a nil result. The finish, the abort of a subtree, a cancel, the depth count, and the admission of tasks work as they do for a `call`, and the events of an `execute` are those of the sections that its chain runs. The owner's reason: "it's not a separate run. The run is somewhat integrated into the whole."

A run that a caller builds over a prompt from another prompt's `Prompt::linked` holds that one prompt. An `execute` of a second prompt fails there with the code `internal`, because a run is built over the prompt that a parse returned.

## Run limits

### Replay positions never repeat

The root reserves a final position to report exhaustion. Reusing a position would give distinct records the same replay key. Even on this failure the caller settles withdrawn work before the run finishes.

### Bound resources across prompt boundaries

An executed prompt shares the run's limits. Giving it a fresh allowance would let recursive execution bypass admission and depth bounds. `RunLimits` can expose plain fields because their types enforce nonzero values. The depth cap stays fixed until a caller needs to vary it.

The default values of the limits are arbitrary, and so is the interval of the cancel hook, 10,000 instructions. The numbers are unmeasured, and the owner did not pick them. The owner's rule is that each resource has a limit, and the value is secondary. The owner's view of the values: "8 sounds good", "64 meg sounds about right", and "10,000 seems alright". A value may change freely, because, in the owner's words, "this thing's not in production yet".

### A Lua block may run any number of instructions, and a hook polls the cancel flag

Each Lua VM has a hook that fires every 10,000 instructions and reads the run's cancel flag, and a set flag aborts the block. An endless loop in a prompt therefore runs until the caller cancels the run. The owner's reason: "If the user codes an infinite loop that's their problem".

The hook runs between two instructions of Lua, so a single Rust callback (such as a JSON or data conversion) finishes its bounded work before the hook runs again; the conversion's size budget and the VM memory limit keep each callback bounded.

`log` shares the task's replay positions with other events and effects. It has no separate quota.

## The one error type

### Every Engine and Harness failure is one `Error` record with an `ErrorCode`

A shared failure record lets callers handle errors without identifying the originating crate. Stable numbers distinguish failures even when the explanation changes. The error types are closed today, but unlike the effect protocol this was incidental. Opening `ErrorCode` would require moving Lua's exhaustive classification into the defining crate or choosing a fallback for unknown codes.

### An error's `message` includes each cause once, and its `prose` is the text a model reads

`message` is the full diagnostic for logs and people, and `Display` prints it. `Error::with_cause` appends the text of each cause and skips text the message contains. The owner's rule: "Keep the full self-contained message in Display".

`prose` is a second text for a model: what failed and what to do next. Each `ErrorCode` has a default prose. When one text serves both audiences, `Error::from_text(code, text)` sets both fields. A caller can then add a diagnostic cause with `Error::with_cause` without changing what the model reads. The field exists because a model may read any string that the system produces.

### One location shape describes a place in a prompt or in Rust source

`at` is an optional `SourceSpan`: a file, a start line and column, and an end line and column. The file is the prompt's name, or for an `internal` failure the Rust source file that built the error, and such a failure names the line that found the fault. The field's name, `file`, is generic, so one shape describes both kinds of place.

`Error::located_message` returns the message followed by the location, as `(at file:line)` for most codes.

### A Lua failure the author caused has the code `lua_runtime`, and a broken Engine rule has `internal`

A failure has the code `lua_runtime` when the prompt author caused it and can fix it in Lua, such as an empty `messages` list. It has the code `internal` when an Engine rule broke, such as a poisoned lock.

The code names the party at fault, and a failure with the wrong one of these codes would blame the wrong party.

## The public surface and the internal crates

The facade exposes operations used outside the Engine. Import shared vocabulary directly from `runvil_types` and conversation and inference contracts from `runvil_context`. Facades can name those items in signatures but cannot re-export them. Each type has one import path even when several facades use it. Keeping private dependencies out of public signatures lets implementation crates change independently.

### An operation reserved for Engine crates is a free function in a module outside the facade

Some operations on a public type are reserved for Engine crates, such as validating prompt arguments or reading a prompt's sections. Each is a free function in a module of the crate that defines the type, and the facade omits that module.

The operations are free functions because a free function in a module outside the facade is invisible on the type's docs page. A hidden trait implemented on a public type can render there as an impl that links into an internal crate.

The owner's goal: "I want as many internal crates as possible and I want maximum internal structure." A crate boundary is what stops `runvil-lua`, for example, from using the scheduler's internals.
