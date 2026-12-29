---
summary: Share JSON values across sections of a chain and understand what children inherit.
---
# `var`

Guarded JSON-backed state persisted across sections in a single chain (`fall-through` and `jump`). Reading/writing across `call` or `tasks.spawn` copies `var` and discards child writes on exit; `tasks.fanout` gives arms one shared snapshot (discarded); `execute` starts with `{}`.

- **Key & value rules:** Root keys must be valid UTF-8 strings. Values must be JSON-compatible (`string`, `boolean`, finite `number`/`integer`, `json.null`, pure JSON object tables, or contiguous 1-based list tables). Mixed object/list tables, cycles, depth `> 127`, and `> 100,000` held keys are refused. Use `table.remove(list, i)` rather than setting non-last elements to `nil`.
- **Reassignment guard:** Reassigning `_G.var = ...` is rejected on next read-back (`prose`, `call`, `tasks.spawn`, `tasks.fanout`, or section exit).
- **Prose substitution:** Reference fields in pending Markdown with `{{var.key}}` or nested `{{var.a.b}}` (bare `{{var}}` fails with `BadPath`).

## Example

```lua
var.urls = var.urls or json.array()
var.count = #var.urls
```
