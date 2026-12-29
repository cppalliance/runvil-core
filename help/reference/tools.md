---
summary: Call a tool directly, offer it to a model or define a local handler.
---
# `tools`

A Pack can prepare a catalog for one run. A static offer removes the same tool from the Dynamic Set in either offer order. Check the installed Pack help for prelude methods that select related tools.

Use `tools.call` to run a tool from Lua. Use `tools.offer` to let the model decide when to call it.

With `uses: [rag]`, `rag.query("sources", question)` makes one `tools.call("rag/query", {index="sources", query=question})`. Use `tools.offer("rag/query")` before the loop when the model may search freely. For a citation check, query from Lua with a specific document ID and keep the writes private. Inspect `runvil doc rag/query` for the installed schema. The `observe-replay` help flag identifies tools whose Pack receives a completed historical call to rebuild private state.

## Direct calls

`tools.call(id_or_tool [, args_table])` invokes a catalog or section-local tool without an offer. Arguments default to `{}`. Catalog calls return text or decoded JSON for `structured_output = true`. A tool error raises with `err.kind = "tool"`. Check the tool's output format too. For example, `web/fetch` can return an HTTP error as ordinary text.

```lua
local page = tools.call("std/read", { path = "/notes.md" })
```

When `tools.get(id).model_only_call` is true, use `tools.offer(id)` to let the model call the tool. A direct call raises `model_only_tool`.

## Offering tools to a model

Make all offers **before the first round of `models.loop()`**. That round freezes both sets for the section entry. Later offers raise. Start another section to change tools. A standalone `models.infer` leaves offers open.

Packs can adapt the offers to the first loop's model. A later model switch reuses those tools. The Engine checks the rendered tools against the selected settings before inference. Some deployments require thinking off for tools. See `reference/models` for selection and errors.

- `tools.offer([target])` adds tools to the Static Set shown on every round. Whole Packs expand at freeze.
- `tools.offer_dynamic([target])` adds tools to the Dynamic Set. The model discovers and calls them through `GetDynamicTools` and `CallDynamicTool`.

Both return `nil`. Pass a tool ID (`"std/read"`), Pack ID (`"std"`), Tool or Pack handle, `tools.packs`, or a flat list of up to 100,000 targets. No arguments or an empty list do nothing before freeze. Explicit `nil` raises.

## Section-local tools

`tools.adhoc(attrs, handler) -> Tool` defines a tool. Offer the returned handle to make it available to the model. The Engine validates arguments before calling the handler.

- Supply a `name` matching `^[A-Za-z][A-Za-z0-9_-]{0,63}$` and a `description`.
- Optional `parameters` accepts an object JSON Schema or a map like `{ count = "integer", topic = { "string", "Subject" } }`. Short types are `string`, `integer`, `number`, and `boolean`.

Inside an adhoc handler, `tools.call` runs with script caller semantics even when a model called the adhoc tool: `model_only_call` tools stay refused, `pcall` catches tool errors, and script-facing outputs (such as raw JSON or uncapped reads) stay intact. Because the handler's returned string goes straight back to the model on a model call, slice or summarize large results in Lua, or pass `max_chars = 40000` when wrapping `web/fetch` as a pass-through.

## Requiring a result

Offer a tool with `stop = true` to require an accepted call. A plain reply prompts another round. The model may call at most one stop tool per turn, as its last call. Violating either rule rejects the batch before any call runs.

```lua
local finish = tools.adhoc({
  name = "finish",
  description = "Submit the summary",
  parameters = { summary = "string" },
  stop = true,
}, function(a)
  if a.summary == "" then return nil, "Supply a summary" end
  return a.summary
end)

tools.offer(finish)
context:user(prose)
return models.loop()
```

- A string, number or `true` ends the loop with that value. A bare `return` ends it with `nil`. Both exits wait for the batch to commit and leave queued input for the next reader.
- `return nil, reason` or `return false, reason` sends the reason to the model as a tool message and continues the loop. The reason must be a string. Returning `false` alone raises.
- A direct `tools.call` gives the rejection pair back to Lua.

## Inspection

If the caller includes a tool whose Pack the roster marks unavailable, the Engine refuses the run with `requirements_unmet` before Lua starts. This applies even if `uses:` omits that Pack.

- `tools.get(id) -> Tool | nil` returns a frozen handle with `id`, `description`, `parameters`, `pack`, `model_only_call`, and `stop`.
- `tools.packs` is a read-only sequence of Pack handles (`name`, `required`, `tools`) with `tools.packs.get(name)` and `tools.packs.extras()`.
- `tools.stats` is `nil` until the entry's first dispatched call, then holds counts in `packs`, `tools`, and `total`.
