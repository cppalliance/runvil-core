---
summary: Find pages or retrieve remote content when local URL processing is insufficient.
---
# Save an article in the run store

With `uses: [web]`, call `web.fetch_to_store(path, url)` from Lua.
It writes the complete extracted Markdown or plain text to the run store.
The receipt contains the path, final URL, extraction mode, character count,
byte count, and page title when present. Only the receipt needs to reach the model.

```lua
local saved, problem = web.fetch_to_store("article.md", args.url)
assert(saved, problem)
return json.encode(saved)
```

Use `store.read(saved.path)` in Lua to divide the article for workers.
The full response can appear in a recorded journal. The input limit is
8 MiB and the Plugin result limit is 16 MiB including headers.
An empty, truncated or refused response returns nil and a diagnostic.
Tool and store errors propagate. Failed fetches leave prior contents intact.
