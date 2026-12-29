---
summary: Record a checkpoint in the run without adding a conversation turn.
---
# `log(message)`

Records a structured `Event::Lua` checkpoint in the run trace and journal.

- `message`: any valid UTF-8 string (single argument; no newlines/length restriction enforced beyond valid UTF-8).
- Non-UTF-8 strings or non-string arguments raise `lua_runtime`.

## Example

```lua
log("fetched " .. tostring(#var.urls) .. " candidate URLs")
```
