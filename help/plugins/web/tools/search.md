---
summary: Find candidate URLs from a search query before fetching a page.
---
# Search from Lua

Declare `uses: [web]`. The tool returns JSON text. Decode it before reading fields. An empty list is a successful search.

```lua
local ok, raw = pcall(function()
  return tools.call("web/search", {query = args.text, count = 5})
end)
if not ok then return "Search failed" end
local results = json.decode(raw).results
if #results == 0 then return "No matches" end
local titles = {}
for i, result in ipairs(results) do
  titles[i] = result.title
end
return models.infer("Group these titles by topic.\n" .. untrusted(json.encode(titles)))
```

To let the model search directly, use `tools.offer("web/search")` before `models.loop()`. URL filters select which results to keep. Treat titles and snippets as external content. The Plugin sends them without an automatic `untrusted` wrapper.

The Plugin skips direct PDF links and common PDF download parameters before counting results. If you ask for one result and Brave returns two PDFs followed by an article from the same site, you get the article from that response. A URL without a file hint can still redirect or respond with a PDF. Use another result if `web/fetch` reports an unsupported content type. For a known file URL, `web/download` can save the original bytes.

# Reading results

The response includes the normalized query and a list of results. Each result has a title, URL and description.

```json
{
  "query": "rust async runtime",
  "results": [
    {
      "title": "Tokio",
      "url": "https://tokio.rs/",
      "description": "An asynchronous runtime for Rust."
    }
  ]
}
```

Check for `age`, `site_name` and `extra_snippets` before using these optional fields. Search removes fragments, default ports and tracking parameters, strips inline numeric footnote brackets, applies domain and PDF filters, then merges duplicate URLs and keeps up to two results per site, grouping `www` with the bare domain. Titles and descriptions are capped at 512 characters and extra snippets at 480 characters with clean boundary truncation. Overlapping snippets are deduplicated within each result and against `description` (which can be `""` when a kept snippet covers it), and `site_name` is omitted when it matches the domain, its first label or a title suffix. By default, results 1 through 3 keep up to 2 extra snippets, results 4 through 6 keep up to 1, and later results keep none. Pass `max_snippets` as 0 for title and description discovery without requesting extra snippets, or 1 through 3 to override that cap for every result. The list can be shorter than requested if too few candidates in the response qualify.

# Configuration and errors

The Host configures Brave Web Search with a version 1 `runvil/web-search` resource. It must set `provider` to `"brave"` and supply `api_key`. The optional `base_url` defaults to `https://api.search.brave.com/res/v1` and `max_rps` defaults to one request per second. Search honors system proxies. A missing or invalid resource fails before the Plugin sends a request.

Every Plugin that receives the resource can read the Brave key. The Host must share it only with trusted Plugins.

- With a nonempty startup settings object, the Plugin uses its `runvil/web-search` entry until unload. If the object contains only unrelated settings, search stays unavailable. Per-call resources cannot add, change or remove the startup entry.
- With an empty startup object (`{}`), each search reads the Host's resources for that call. A key change or removal takes effect on the next call.

Agent resolves settings at application startup. Restart the Agent daemon to pick up a key change or removal. Starting another run in the same daemon keeps the original settings.

The loaded Web Plugin's client uses one limiter per Brave key across Hosts, prompts and Packs. Each request that sends the key, including a retry or a same-origin redirect, respects that key's spacing and cooldown. Brave can specify `Retry-After` in seconds or as an HTTP date. Changing `base_url` or `max_rps` preserves an existing wait. A new key can proceed independently. Switching back to the first key resumes its remaining wait.

The initial wait happens before the 30-second timeout for the HTTP exchange, which includes retries. Cancelling a queued search leaves the next opportunity to send available to other callers. A cooldown can outlast the call that triggered it.

Invalid arguments, missing configuration, request failures and malformed replies raise a tool error in Lua. Model calls receive error text. An omitted `web` or `web.results` section or an empty `results` array means a successful empty search. If present, `web` must be an object and `results` must be an array. A null or wrongly typed section fails as a backend error. Search skips unusable entries within an array and rejects Brave responses larger than 8 MiB.
