---
summary: Read the input assigned to one spawned task or fanout worker.
---
# `item`

Read-only global seeded in sections started by `tasks.fanout` or `tasks.spawn(..., { item = ... })`.

- **Presence:** `nil` on the main walk (`0`) and inside `call`/`execute` chains; persists across all sections of the seeded task chain (`fall-through` and `jump`).
- **Shape:** Deeply read-only proxy for tables (supports `#`, `pairs`, `ipairs`, `next`, `json.encode`) or a scalar/boolean/`json.null` value.
- **Prose substitution:** Use `{{item}}` (renders whole value, or `"null"` for `json.null`) or `{{item.field}}` (object keys only) in pending Markdown; raises `NilItem` if `item` is `nil`.

## Example

```lua
local name = type(item) == "table" and item.name or tostring(item)
return "processed: " .. name
```
