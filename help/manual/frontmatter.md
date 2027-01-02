---
summary: Declare prompt fields, arguments, Pack dependencies and scalar or ordered model roles.
---
# Frontmatter

Declare frontmatter in an opening `---` ... `---` header, in a trailing `yaml` fence at the very end of the file, or split across both. Open a trailing `yaml` fence with exact column-0 ```` ```yaml ```` and close it with exact column-0 ```` ``` ```` with nothing below it (blank lines only). When both are present, the trailing block appends to the header as one YAML document and duplicate keys fail. To keep a final `yaml` fence as ordinary Markdown rather than frontmatter, place a thematic break (`---`, `***` or `___`) or other content below it. Diagnostics report the actual file line in either block.

- `name` (required): `^[A-Za-z][A-Za-z0-9_-]{0,63}$` (also the prompt tool name)
- `description` (required): string describing the prompt. Use YAML `|` to keep line breaks.
- `runvil`: `0` (required to run on root and every linked `prompts:` file)
- `uses`: list of Pack ids or FQNs (`vendor/id`); bare `<id>` resolves to `runvil/<id>`. Each id must be unique across vendors. The Engine reserves `adhoc`, `dynamic` and `engine`.
- `args`: JSON Schema subset (`type: object`) validating caller input, using only `type`, `properties`, `required`, `additionalProperties`, `items`, `enum`, `description`, and `default`
- `models`: map of lowercase role names (`^[a-z][a-z0-9_-]{0,63}$`) to the requirements below
- `prompts`: distinct, nonempty names this prompt can call with `execute`. The Engine parses all reachable prompts, but each caller can use only its own list.
- `max_tool_iterations`: integer `1..=1000` (default `24`)
- `title`, `annotations`: optional display title and MCP behavior hints (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`)

## Model roles

```yaml
models:
  writer: { min_context: 65536 }
  judge: { thinking: true, fallback: writer }
  editor: { description: Produce headlines and takeaways. }
  clerks: { multiple: true, min: 0, max: 5 }
```

`describe` reports the merged signature. This version can inspect ordered lists but cannot run prompts that declare them.

Roles are scalar unless you set `multiple: true`. Only lists accept `min` and `max`, inclusive counts from 0 to 4294967295. `min` defaults to 1. Set `min: 0` to allow an omitted or empty list. Omit `max` for an unbounded list. `default` is always scalar.

Every declaration of a role must agree on scalar or list shape. Each declaration applies its own defaults before merging. The largest minimum and smallest maximum win. If a linked prompt declares `clerks: { multiple: true }`, the example requires 1 to 5 clerks. A minimum above the maximum fails even across files.

`fallback` connects scalar roles only. An unassigned `judge` uses `writer`. A role can target `default`, but `default` cannot declare a fallback. An invalid explicit assignment fails before section 1. Linked declarations must agree on `fallback` and cannot form cycles.

`min_context` requires a known window of at least the given token count (1 to 4294967295). The largest window requirement wins. Explicit `thinking` booleans must agree. The entry prompt's `description` wins, otherwise the first linked description in filename order wins.

Startup checks every declared role and its caller binding options across the prompt graph before Lua runs. Replay uses the saved catalog and role assignments. After a switch, each new use checks the active deployment. Configure per-role defaults in `runvil.toml` (`[models]`) or per-run `roles`, and derive per-call overrides in Lua with `models.get` or `models.use`. See `reference/models`.
