# `untrusted(text) -> string`

Mark external content as data when you add it to a model request. Keep the original for later processing. The wrapper helps distinguish data from instructions, but a model can still follow instructions in the text. Validate its answer before using it to publish content or perform an action.

```lua
local html = args.text
var.summary = models.infer("Summarize the article in plain text.\n" .. untrusted(html))
```

The returned string starts with a warning and encloses the content in matching `<untrusted_input_...>` tags with a per-run nonce. It escapes `<` as `&lt;`, separates chat delimiters such as `[INST]` into `[ INST]`, and breaks occurrences of the nonce. The original string stays unchanged.

Accepts UTF-8 strings and numbers. Other values and invalid UTF-8 raise `lua_runtime`.
