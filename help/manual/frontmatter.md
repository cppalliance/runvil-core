---
summary: Declare required fields, arguments, Pack dependencies and model requirements.
---
# Frontmatter

- `name` (required): `^[A-Za-z][A-Za-z0-9_-]{0,63}$` (also the prompt tool name)
- `description` (required): string describing the prompt. Use YAML `|` to keep line breaks.
- `runvil`: `0` (required to run on root and every linked `prompts:` file)
- `uses`: list of Pack ids or FQNs (`vendor/id`); bare `<id>` resolves to `runvil/<id>`. Each id must be unique across vendors. The Engine reserves `adhoc`, `dynamic` and `engine`.
- `args`: JSON Schema subset (`type: object`) validating caller input, using only `type`, `properties`, `required`, `additionalProperties`, `items`, `enum`, `description`, and `default`
- `models`: role map (`default`, `strong`, `small`, `fast`, `creative`) -> `{ min_context?: 1..=4294967295, thinking?: bool }`
- `prompts`: distinct, nonempty names this prompt can call with `execute`. The Engine parses all reachable prompts, but each caller can use only its own list.
- `max_tool_iterations`: integer `1..=1000` (default `24`)
- `title`, `annotations`: optional display title and MCP behavior hints (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`)

Use `models:` for requirements. For example, `models: { strong: { min_context: 16384, thinking: true } }` requires a known window of at least 16384 tokens and thinking on for that role. A fresh run checks configured models before Lua runs. Replay uses recorded choices and answers, then checks the current model for new work. `models.available()` replays recorded lists. New reads use today's local catalog, empty when unavailable. Choose effort, thinking budgets and output caps in Lua with `models.get` or `models.use`. See `reference/models`.
