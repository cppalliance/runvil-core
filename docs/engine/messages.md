# `messages`

Per-section-entry conversation list passed to `models.loop` and `models.compact`. Empty on every section entry; cannot be reassigned (`messages = ...`) or indexed for mutation (`messages[i] = ...`).

## Builders (return `messages` for chaining)

- `messages:system(content [, meta])`
- `messages:user(content [, meta])`
- `messages:assistant(content [, tool_calls [, meta]])`
- `messages:tool(content, tool_call_id [, meta])`
- `messages:append(record)`

`content` is a string or non-empty list of `{ type = "text", text = "..." }` / `{ type = "image_url", image_url = { url = "..." } }`. `meta` is an optional JSON object up to 8,192 compact bytes (`meta.compact` may be `"pin"` or `"discard"`).

## Inspection & Editing

- `#messages`, `messages[i]`, `pairs(messages)`, `ipairs(messages)` return read-only `RecordView` objects (`role`, `content`, `tool_calls`, `tool_call_id`, `meta`).
- `messages:replace(first, last, ...)` replaces slice `first..=last` atomically (forbidden inside `models.loop` / `models.compact`).
- `messages:prune()` drops `meta.compact = "discard"` units (including leading `"discard"` `system` records; `"pin"` protects a tool batch).
- `messages:clear()` empties messages while preserving frozen tool sets.

## Validation Rules

- All `system` records must appear at the start; consecutive `user` records merge with `"\n\n"`; every assistant `tool_calls` batch must be immediately followed by matching `tool` records once each.

## Example

```lua
messages:system("Answer strictly from sources.", { compact = "pin" })
messages:user(prose)
models.loop()
return messages[#messages].content
```
