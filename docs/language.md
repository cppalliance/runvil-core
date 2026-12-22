# Runvil Prompt Language Reference

A Runvil prompt is a single Markdown file with YAML frontmatter (`---` ... `---`) followed by sections of prose and `lua` fenced blocks.

## Frontmatter

- `name` (required): `[A-Za-z][A-Za-z0-9_-]{0,63}`
- `description` (required): string describing the prompt
- `runvil`: `0` (required to run)
- `uses`: list of Pack ids (`web`, `urls`, `lexical`) or FQNs (`vendor/id`) required by the prompt
- `args`: JSON Schema subset (`type: object`) validating caller input
- `models`: role map (`default`, `strong`, `small`, `fast`, `creative`) with optional `min_context` and `thinking`
- `prompts`: whitelist of linked prompt names callable via `execute`
- `max_tool_iterations`: integer `1..=1000` (default `24`)
- `title`, `annotations`: optional display and MCP metadata

## Sections, Prose, and Lua Fences

- Top-level headings run in file order (fall-through). Child subsections are entered only via `jump`, `call`, `tasks.spawn`, or `tasks.fanout`.
- Each section entry runs in a fresh Lua 5.5 VM; share state across sections through `var` (JSON values) or `store` (in-memory files).
- Use exact column-0 ```` ```lua ```` and ```` ``` ```` fences. Text above a `lua` block is exposed via the `prose` global, which lazily substitutes `{{ path }}` (`args`, `item`, `var.*`, `sys.*`, or globals). Thematic breaks (`---`, `***`, `___`) clear pending prose.
- `return value` ends the current chain immediately (scalars coerce to string; `nil` ends with no text).

## Built-in Lua Globals

- `args` - validated caller input object (read-only)
- `var` - JSON-backed run variables shared across sections
- `store` - per-prompt in-memory virtual files (`read`, `write`, `append`, `list`, `stat`, `rm`, `exists`)
- `prose` - pending Markdown above the current `lua` block with lazy `{{ ... }}` substitution
- `models` - model calls and tool loops (`models.call`, `models.loop`, `models.conversation`)
- `tools` - tool offer/call surface (`tools.offer`, `tools.offer_dynamic`, `tools.call("pack/tool", args_table)`)
- `tasks` - concurrent tasks (`tasks.spawn`, `tasks.fanout`, `tasks.await`, `tasks.receive`)
- `jump(path)`, `call(path)`, `execute(prompt_name, args_table)` - control flow and sub-prompts
- `prompt` - inspect sections of the current prompt (`prompt.section`, `prompt.section_or`)
- `markdown` - CommonMark block parser (`markdown.parse`, `markdown.section`, `markdown.section_or`)
- `json` - JSON helpers (`json.encode`, `json.decode`, `json.array`, `json.null`)
- `sys` - run metadata (`sys.id`, `sys.when`, `sys.section`)
