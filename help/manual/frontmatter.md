---
summary: Declare prompt fields, arguments, Pack dependencies and the capabilities each model role needs across linked prompts.
keywords: [vision, images, no-tools, no-text, required_capabilities, model lists]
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

Name each job under `models`. The caller chooses a model for each role. For example, start `grade.md` with this header:

```yaml
---
name: grade
description: Review pictures, draw illustrations and summarize the review.
runvil: 0
models:
  reviewer: { requires: [vision] }
  artist: { requires: [images, no-text] }
  summarizer: { requires: [no-tools] }
---
```

Each role needs text output and tool calls by default. Omitting `requires` or writing `requires: []` keeps both defaults. Use each of these keywords at most once:

- `vision` requires reading images, like the Lua handle's `images` field.
- `images` requires producing images. Declaring this need does not generate an image.
- `no-tools` makes tool calls optional.
- `no-text` makes both text output and tool calls optional. The artist above needs only image output.

Optional means a model may still support the capability. Each prompt applies its own defaults first. Runvil then combines the needs of every reachable prompt, even on branches that never run. If one file declares `reviewer: { requires: [vision, no-tools] }` and another declares `reviewer: {}`, the reviewer needs text output and must be able to call tools while reading images in the same request.

Use `runvil describe grade.md` to see the combined `required_capabilities` for each role. The result can include `text` and `tools` even though those words are invalid in `requires`. See `agent/cli` for the JSON example and assignment syntax.

### Counts, fallback and model settings

```yaml
models:
  writer: { min_context: 65536 }
  judge: { thinking: true, fallback: writer }
  editor: { description: Produce headlines and takeaways. }
  clerks: { multiple: true, min: 0, max: 5 }
```

Roles are scalar unless you set `multiple: true`. Only lists accept `min` and `max`, inclusive counts from 0 to 4294967295. `min` defaults to 1. Set `min: 0` to allow an omitted or empty list. Omit `max` for an unbounded list. `default` is always scalar.

Every declaration of a role must agree on scalar or list shape. Each declaration applies its own defaults before merging. The largest minimum and smallest maximum win. If a linked prompt declares `clerks: { multiple: true }`, the example requires 1 to 5 clerks. A minimum above the maximum fails even across files.

`fallback` connects scalar roles only. An unassigned `judge` uses `writer`. A role can target `default`, but `default` cannot declare a fallback. An invalid explicit assignment fails before section 1. Linked declarations must agree on `fallback` and cannot form cycles.

`min_context` requires a known window of at least the given token count (1 to 4294967295). The largest window requirement wins. Explicit `thinking` booleans must agree. The entry prompt's `description` wins, otherwise the first linked description in filename order wins.

Before Lua runs, Runvil checks the catalog and settings for every declared role, including each list member. A fallback model must meet the requirements of each role it fills. If you omit the `default` declaration, that role stays optional. Listing models with `models.available()` does not assign them.

These checks send no model requests. Unknown capabilities alone pass. A known mismatch, a retired model or a provider redirect stops the run before Lua can write files or call tools. Choose another assignment and retry. Runvil never switches to a suggested replacement automatically.

Replay uses the saved catalog and role assignments. After a switch, each new use checks the active deployment. See `reference/models` for per-call settings and checks on actual tools and pictures.
