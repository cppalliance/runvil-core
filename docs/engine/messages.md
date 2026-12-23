# `messages`

Each section entry starts with an empty conversation for `models.loop` and `models.compact`. Use the methods below to change it. Assigning to `messages` or `messages[i]` raises.

## Build a conversation

These methods return `messages` for chaining.

- `messages:system(content [, meta])`
- `messages:user(content [, meta])`
- `messages:assistant(content [, tool_calls [, meta]])`
- `messages:tool(content, tool_call_id [, meta])`
- `messages:append(record)`

Pass a string or a nonempty list of parts such as `{type="text", text="..."}` or `{type="image_url", image_url={url="..."}}`. Optional `meta` is a JSON object up to 8,192 compact bytes.

## Inspect and edit local history

`#messages` counts local records. Indexing and iteration with `pairs` or `ipairs` expose read-only records with `role`, `content`, `tool_calls`, `tool_call_id` and `meta`.

- `messages:replace(first, last, ...)` replaces an inclusive range atomically. Omit replacement records to delete. Forbidden during a loop or compaction.
- `messages:prune()` drops units marked `meta.compact = "discard"`, including leading system records. `"pin"` protects a tool batch.
- `messages:clear()` empties the conversation and leaves frozen tool sets intact.

## What the model sees

The Engine combines leading system records, joins consecutive user texts with `"\n\n"`, concatenates adjacent text-only assistant replies and omits metadata when sending a request. These changes leave local indices intact.

```lua
messages:user("Summarize the report.")
messages:user("Use two lines.")
messages:replace(2, 2, {role = "user", content = "Use one line."})
-- Two local records become one user message in the request.
models.loop()
return messages[#messages].content
```

Put system records first. Each assistant tool batch must be followed immediately by one tool result per call. Call IDs must be unique across the conversation.
