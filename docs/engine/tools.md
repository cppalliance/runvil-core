# `tools`

Offer Pack and adhoc tools to model rounds, define local adhoc tools, invoke catalog tools directly from Lua, and inspect installed Packs or usage counts.

## Offering Tools to `models.loop`

Tool sets **freeze at round 1 of `models.loop()`** (calling `tools.offer*` after freeze raises; `models.infer` never freezes).

- **`tools.offer([target]) -> nil`:** Adds tools to the Static Set (advertised directly to every round of `models.loop()`). Accepts `"pack/tool"`, `"pack"`, a `Tool` or `Pack` handle, `tools.packs`, or a flat list of targets (up to 100,000 items; empty list or 0 args is a no-op before freeze; `nil` raises). Whole-Pack offers expand at freeze.
- **`tools.offer_dynamic([target]) -> nil`:** Same targets and freeze rule; adds tools to the Dynamic Set, exposing `GetDynamicTools` and `CallDynamicTool` to the model.

## Defining & Calling Tools

- **`tools.adhoc(attrs, handler) -> Tool`:** Defines a section-local Lua tool without offering it (pass the returned handle to `tools.offer(...)`). `attrs`: `name` (`^[A-Za-z][A-Za-z0-9_-]{0,63}$`), `description`, optional `parameters` (full JSON Schema `type = "object"`, OR short map `{ k = "string" | "integer" | "number" | "boolean" }` / `{ k = { "string", "desc" } }`), and optional `stop = true` (loop-ending tool: `return` or `return val` exits `models.loop()` returning `val`; `return nil, "reason"` or `return false, "reason"` rejects and keeps looping). Engine validates arguments against `parameters` before calling `handler`.
- **`tools.call(id_or_tool [, args_table]) -> string | value`:** Calls any catalog or section adhoc tool directly from Lua (ignores offers; `args_table` defaults to `{}`). Returns string, or decoded JSON when `structured_output = true`. Tool failures raise `err.kind = "tool"`.

## Inspection

- `tools.get(id) -> Tool | nil` - Returns frozen Tool handle (`id`, `description`, `parameters`, `pack`, `model_only_call`, `stop`) or `nil`.
- `tools.packs` - Read-only sequence of Pack handles (`name`, `required`, `tools`) plus `tools.packs.get(name)` and `tools.packs.extras()`.
- `tools.stats` - `nil` until the first dispatched tool call in the entry, then `{ packs, tools, total }` call counts.

## Example

```lua
tools.offer("std")
tools.offer_dynamic("web/search")

local done = tools.adhoc({
  name = "finish",
  description = "Submit the final summary",
  parameters = { summary = { "string", "Concise summary" } },
  stop = true,
}, function(a)
  return a.summary
end)
tools.offer(done)

messages:user(prose)
return models.loop()
```
