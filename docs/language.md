# Runvil Prompt Language Reference

A Runvil prompt is a single Markdown file with YAML frontmatter (`---` ... `---`) followed by sections of prose and `lua` fenced blocks.

## Frontmatter

- `name` (required): `^[A-Za-z][A-Za-z0-9_-]{0,63}$` (also the prompt tool name)
- `description` (required): string describing the prompt
- `runvil`: `0` (required to run on root and every linked `prompts:` file)
- `uses`: list of Pack ids (`web`, `urls`, `lexical`) or FQNs (`vendor/id`); bare `<id>` resolves to `runvil/<id>`. Reserved ids (`adhoc`, `dynamic`, `engine`) cannot appear in `uses:`.
- `args`: JSON Schema subset (`type: object`) validating caller input, using only `type`, `properties`, `required`, `additionalProperties`, `items`, `enum`, `description`, and `default`
- `models`: role map (`default`, `strong`, `small`, `fast`, `creative`) -> `{ min_context?: 1..=4294967295, thinking?: bool }`
- `prompts`: non-transitive whitelist of linked prompt names callable via `execute`
- `max_tool_iterations`: integer `1..=1000` (default `24`)
- `title`, `annotations`: optional display title and MCP behavior hints (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`)

## Sections, Prose, and Lua Fences

- An optional leading H1 heading after frontmatter is ignored as the document title; any later H1 fails `structure_invalid`.
- Top-level sections (`##`) run in file order, skipping their children. Enter a child (`###`) with `jump`, `call`, `tasks.spawn`, or `tasks.fanout`. It falls through to following siblings unless it returns or transfers control.
- These four operations require relative paths. Use `"Child"` for a child and `"../Sibling"` for a sibling. Only `require`, `prompt.section`, and `prompt.section_or` accept paths starting with `/`.
- Text before the first section heading is the preamble (`""`), included only if it contains at least one `lua` fence.
- Each section entry runs in a fresh Lua 5.5 VM; pass state across sections via `var` (JSON) or `store` (in-memory files).
- Exact column-0 ```` ```lua ```` opener and ```` ``` ```` closer fences are required; non-`lua` fences are prose. Thematic breaks (`---`, `***`, `___`) clear pending prose above them (put a blank line before `---` or CommonMark parses a setext H2).
- `return value` ends the current chain immediately using its first value (`string`, `integer`, `number`, `boolean` coerce to string; `nil` or no value ends with no text; tables/functions/userdata raise).

## Lua 5.5 Sandbox

- Standard libraries loaded: `string`, `table`, `math`, `utf8` (no `io`, `os`, `package`, or `debug`).
- Deterministic stdlib replacements: `pairs`/`next` walk keys in fixed sorted order; `math.random` seeds from run seed + `sys.id`; `table.sort` is a stable merge sort; `tostring` and `string.format` strip pointer addresses (`%p` raises); `setmetatable` refuses `__gc` and `__mode`.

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
- `engine/messages` - section conversation list and editing methods
- `engine/models` - model selection, `models.infer`, `models.loop`, and compaction
- `engine/prompt` - read sections or blocks of the running prompt
- `engine/prose` - pending Markdown above the `lua` block with lazy `{{ }}` substitution
- `engine/require` - section library loader (`require('/Lib')`)
- `engine/store` - isolated per-prompt in-memory virtual files
- `engine/sys` - read-only run and entry metadata
- `engine/tasks` - async tasks, fanout, inbox steering, and concurrency control
- `engine/tools` - `tools.offer`, `tools.offer_dynamic`, `tools.adhoc`, `tools.call`, `tools.get`, `tools.packs`, `tools.stats`
- `engine/untrusted` - nonce-wrapped untrusted text helper
- `engine/var` - JSON-backed variables shared across sections in a chain

## Errors & Catchability

- Caught Engine errors are Lua tables `{ kind, code, message, ... }` (`tostring(err)` returns `message`).
- `pcall`/`xpcall` catch plain Lua errors, synchronous Engine callbacks, and suspending Engine errors, **except** run-fatal errors (`canceled`, `determinism`, `stalled`), which never catch.
