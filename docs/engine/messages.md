# `messages`

Each section entry starts with an empty conversation for `models.loop` and `models.compact`. Use the methods below to change it. Assigning to `messages` or `messages[i]` raises.

## Build a conversation

These methods return `messages` for chaining.

- `messages:system(content [, meta])`
- `messages:user(content [, meta])`
- `messages:assistant(content [, tool_calls [, meta]])`
- `messages:tool(content, tool_call_id [, meta])`
- `messages:append(record)`

Pass a string or a nonempty list of parts such as `{type="text", text="..."}` or `{type="image_url", image_url={url="..."}}`. Optional `meta` accepts any JSON value up to 8,192 bytes as compact JSON. `json.null` means absent.

Each authored `tool_calls` entry needs nonblank strings for `id` and `name`. Supply an object for `arguments` or omit it for `{}`. A blank field raises an error naming the record and call positions before the list changes.

## Inspect and edit local history

`#messages` counts local records. Indexing and iteration with `pairs` or `ipairs` expose read-only records with `role`, `content`, `tool_calls`, `tool_call_id` and `meta`.

For a model reply, `content` joins visible text and refusals. `tool_calls` lists the calls for local tools, even when the same reply includes text. Reasoning, signatures and provider work stay private. Pass the record view itself to `append` or `replace` to preserve the original output. A JSON copy contains only the visible fields.

- `messages:replace(first, last, ...)` replaces an inclusive range atomically. Omit replacement records to delete. Forbidden during a loop or compaction.
- `messages:prune()` drops units marked `meta.compact = "discard"`, including leading system records. `"pin"` protects a tool batch.
- `messages:clear()` empties the conversation and leaves frozen tool sets intact.

## Fit a conversation

`models.loop` estimates input before each round. Cached tokens still count. On a shared window it reserves the full output cap once, estimating a reserve only when the provider chooses the cap. Independent windows keep their input allowance. Any separate input limit also applies.

Above 85% of the allowance, the loop can prune or summarize older history even when the request fits. An exact fit passes the hard limit check. A signed exchange stays together. On overflow the loop tries compaction once, then raises `context_exhausted` if the conversation still cannot fit. Use `models.compact(handle)` before `models.loop(handle)` to compact early with the same settings. `models.infer` sends a separate prompt and skips this conversation check. See `engine/models`.

Replay checks the exact records, including `meta`, tool results and private output, before reusing a saved compaction decision and input allowance. It reproduces pruning even when that took no model call, and reuses any saved summary reply. A new round in the same loop uses current limits. A loop request already issued at the cutoff must fit as written or it fails before sending.

## What the model sees

The Engine combines leading system records, joins consecutive user texts with `"\n\n"` and combines adjacent assistant text you wrote in Lua. `meta` stays local. The next round sends model output in its original order, including signed empty blocks, followed by the matching tool results and their error status. These changes leave local indices intact.

```lua
messages:user("Summarize the report.")
messages:user("Use two lines.")
messages:replace(2, 2, {role = "user", content = "Use one line."})
-- Two local records become one user message in the request.
models.loop()
return messages[#messages].content
```

Put system records first. Follow each local tool batch immediately with one result per call. Local call IDs must be unique across the conversation. If the model reuses an earlier ID, the loop adds a suffix such as `_2` to the local call and result and uses the original ID in the next request.
