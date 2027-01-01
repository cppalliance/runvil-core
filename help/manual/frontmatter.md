---
summary: Declare required fields, arguments, Pack dependencies and model requirements.
---
# Frontmatter

Declare frontmatter in an opening `---` ... `---` header, in a trailing `yaml` fence at the very end of the file, or split across both. Open a trailing `yaml` fence with exact column-0 ```` ```yaml ```` and close it with exact column-0 ```` ``` ```` with nothing below it (blank lines only). When both are present, the trailing block appends to the header as one YAML document and duplicate keys fail. To keep a final `yaml` fence as ordinary Markdown rather than frontmatter, place a thematic break (`---`, `***` or `___`) or other content below it. Diagnostics report the actual file line in either block.

- `name` (required): `^[A-Za-z][A-Za-z0-9_-]{0,63}$` (also the prompt tool name)
- `description` (required): string describing the prompt. Use YAML `|` to keep line breaks.
- `runvil`: `0` (required to run on root and every linked `prompts:` file)
- `uses`: list of Pack ids or FQNs (`vendor/id`); bare `<id>` resolves to `runvil/<id>`. Each id must be unique across vendors. The Engine reserves `adhoc`, `dynamic` and `engine`.
- `args`: JSON Schema subset (`type: object`) validating caller input, using only `type`, `properties`, `required`, `additionalProperties`, `items`, `enum`, `description`, and `default`
- `models`: map of declared lowercase role names (`^[a-z][a-z0-9_-]{0,63}$`, plus optional `default`) -> `{ description?: string, min_context?: 1..=4294967295, thinking?: bool, fallback?: <role> }`
- `prompts`: distinct, nonempty names this prompt can call with `execute`. The Engine parses all reachable prompts, but each caller can use only its own list.
- `max_tool_iterations`: integer `1..=1000` (default `24`)
- `title`, `annotations`: optional display title and MCP behavior hints (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`)

Use `models:` to declare the named jobs your prompt graph needs. For example, `models: { writer: { min_context: 65536 }, judge: { thinking: true, fallback: writer }, editor: { description: Produce headlines and takeaways. } }` requires a known window of at least 65536 tokens for `writer`, documents `editor` for callers inspecting the signature with `describe`, and lets an unbound `judge` fall back to `writer` (or `default` via `fallback: default`). `fallback` applies only when a role has no assignment; an invalid explicit assignment fails before section 1 runs. `default` itself cannot declare a `fallback`. Across linked prompts, shared role names take the largest `min_context`, keep the entry prompt's `description` (or the first linked prompt's when omitted on the entry), must agree on `thinking` and `fallback`, and cannot form fallback cycles. Startup checks every declared role and its caller binding options across the prompt graph before Lua runs. Replay uses the saved catalog and role assignments. After a switch, each new use checks the active deployment. Configure per-role defaults in `runvil.toml` (`[models]`) or per-run `roles`, and derive per-call overrides in Lua with `models.get` or `models.use`. See `reference/models`.
