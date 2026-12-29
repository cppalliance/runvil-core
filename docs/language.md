# Runvil Prompt Language Reference

Each prompt declares the siblings it may execute in `prompts:`. The Host supplies their names and sources. The entry prompt and all linked prompts share model roles. The largest `min_context` declared for each role applies across the whole graph.

A Runvil prompt is a single Markdown file with YAML frontmatter (`---` ... `---`) followed by sections of prose and `lua` fenced blocks.

## Frontmatter

- `name` (required): `^[A-Za-z][A-Za-z0-9_-]{0,63}$` (also the prompt tool name)
- `description` (required): string describing the prompt. Use YAML `|` to keep line breaks.
- `runvil`: `0` (required to run on root and every linked `prompts:` file)
- `uses`: list of Pack ids (`web`, `urls`, `lexical`, `rag`) or FQNs (`vendor/id`); bare `<id>` resolves to `runvil/<id>`. Each id must be unique across vendors. The Engine reserves `adhoc`, `dynamic` and `engine`.
- `args`: JSON Schema subset (`type: object`) validating caller input, using only `type`, `properties`, `required`, `additionalProperties`, `items`, `enum`, `description`, and `default`
- `models`: role map (`default`, `strong`, `small`, `fast`, `creative`) -> `{ min_context?: 1..=4294967295, thinking?: bool }`
- `prompts`: distinct, nonempty names this prompt can call with `execute`. The Engine parses all reachable prompts, but each caller can use only its own list.
- `max_tool_iterations`: integer `1..=1000` (default `24`)
- `title`, `annotations`: optional display title and MCP behavior hints (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`)

Use `models:` for requirements. For example, `models: { strong: { min_context: 16384, thinking: true } }` requires a known window of at least 16384 tokens and thinking on for that role. A fresh run checks configured models before Lua runs. Replay uses recorded choices and answers, then checks the current model for new work. `models.available()` replays recorded lists. New reads use today's local catalog, empty when unavailable. Choose effort, thinking budgets and output caps in Lua with `models.get` or `models.use`. See `engine/models`.

## Sections

If the body starts with an H1 (`# Title`), Runvil ignores it as a title and rejects any further H1 with `structure_invalid`. The preamble (`""`) before the first section runs only if it contains a Lua block.

Top-level sections use the shallowest section headings and run in file order, skipping children. Each child is exactly one level deeper (`###` under `##`). Once entered, a child continues to the next sibling unless it returns or transfers control.

Section names use decoded heading text. In a multiline underlined (Setext) heading, each soft or hard line break becomes one space. For `Alpha` and `Beta` on separate lines above an underline, use `Alpha Beta` in paths. A sibling named `AlphaBeta` is distinct.

- Use `jump`, `call`, `tasks.spawn` or `tasks.fanout` with a relative path such as `"Child"` or `"../Sibling"`.
- Only `require`, `prompt.section` and `prompt.section_or` accept paths starting with `/`.

Each section entry starts a fresh Lua 5.5 VM. Use `var` (JSON) within a chain and `store` (in-memory files) across calls.

## Lua Fences and Prose

Open a Lua block with three backticks followed by lowercase `lua`. Close it with three backticks. Both lines must start in the first column and contain nothing else.

- Runvil rejects any other label beginning with `lua` in any letter case. For example, `Lua` and `lua extra` both raise `fence_invalid`.
- Fences with unrelated labels such as `json` stay in the Markdown the next Lua block reads as `prose`.

To keep a note out of `prose`, follow it with a blank line and a thematic break (`---`, `***` or `___`). Without the blank line, `---` can turn the note into a heading. See `engine/prose` for a computed placeholder example.

A top-level `return` ends the chain. Only the first value counts. Strings, numbers and booleans become text. Tables, functions and userdata raise errors.

A block starts with zero arguments, so `return ...` ends the chain just like a bare `return`. Both give `done` on the main run, as does `return nil`. In a chain started by `call` or `execute`, the caller gets `nil`. Use `return ""` for empty text. To continue to the next block, let execution reach the end of this one.

## Lua 5.5 Sandbox

Runvil loads `string`, `table`, `math` and `utf8`. The sandbox omits `io`, `os`, `package`, `debug` and `coroutine`.

To keep replay deterministic, Runvil changes these Lua functions.

- By default, `pairs` and `next` visit positive integer keys first in ascending order, then booleans, other numbers and strings. A custom `__pairs` overrides the order for `pairs`.
- `table.sort` uses a stable merge sort. Equal elements keep their input order.
- `math.random` starts from the run seed and section entry ID (`sys.id`).
- `tostring` and `string.format` omit memory addresses. The `%p` format raises an error.
- `setmetatable` rejects `__gc` and `__mode`.

## Built-in Globals (`engine/<name>`)

Query `engine/<name>` for full signatures, rules, and examples:

- `engine/args` - validated caller input object
- `engine/call` - suspending in-prompt chain call (`call(target [, args])`)
- `engine/execute` - suspending child prompt call (`execute(name [, args])`)
- `engine/item` - current `tasks.fanout` or `tasks.spawn` item
- `engine/json` - JSON encoding, decoding, JSON Lines, `json.array`, and `json.null`
- `engine/jump` - control-flow transfer (`jump(target)`)
- `engine/log` - structured run checkpoint logging (`log(msg)`)
- `engine/markdown` - CommonMark block parser, section selector, and renderer
- `engine/messages` - append instructions and dialogue with `context`
- `engine/models` - roles, reasoning options, limits, `models.infer`, `models.loop`, compaction and recovery
- `engine/prompt` - read sections or blocks of the running prompt
- `engine/prose` - pending Markdown above the `lua` block with lazy `{{ }}` substitution
- `engine/require` - section library loader (`require('/Lib')`)
- `engine/store` - isolated per-prompt in-memory virtual files
- `engine/sys` - read-only run and entry metadata
- `engine/tasks` - async tasks, fanout, inbox steering, and concurrency control
- `engine/tools` - `tools.offer`, `tools.offer_dynamic`, `tools.adhoc`, `tools.call`, `tools.get`, `tools.packs`, `tools.stats`
- `engine/untrusted` - pass-through text helper (envelope disabled)
- `engine/var` - JSON-backed variables shared across sections in a chain

## Searching evidence across sections

With the RAG Plugin installed, declare `uses: [rag]`. Create a named index once with `rag.create("sources", {method="lexical"})`. Add whole documents with `rag.add("sources", text)` and query in a later section with `rag.query("sources", question)`. All sections and tasks of one run share that name. Join concurrent writers before a search that needs all their documents. A new run starts empty.

See `runvil doc rag` for hybrid and semantic retrieval, the model cache, evidence filters and limits. Source text and query answers remain in the journal. Replay rebuilds private indexes from completed writes and reuses saved search answers.

## Errors & Catchability

- Caught Engine errors are Lua tables `{ kind, code, message, ... }` (`tostring(err)` returns `message`).
- `pcall`/`xpcall` catch plain Lua errors, synchronous Engine callbacks, and suspending Engine errors, **except** run-fatal errors (`canceled`, `determinism`, `stalled`, `stamp_limit_exceeded`), which never catch.
- Each task has 4,294,967,295 replay positions for events and effects combined. The next request stops the entire run with `stamp_limit_exceeded` so replay keys stay unique.
