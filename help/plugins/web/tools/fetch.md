---
summary: Extract readable article text from a known URL.
---
# Fetch an article from Lua

For articles over 40,000 characters, call `web.fetch_to_store(path, url)`
to save the complete extraction privately. It uses a Lua-only `full=true`
request without a character override. Model calls retain the normal ceiling.
Wiki edit controls and navigation boxes are removed before rendering.

Declare `uses: [web]` and pass the URL as `args.text`. A successful `pcall` can still contain an HTTP error. Check the header lines (`url:`, `truncated:`, `extraction:`, and optional `title:`) and blank line before using the body.

```lua
local ok, page = pcall(function()
  return tools.call("web/fetch", {url = args.text, max_chars = 12000})
end)
if not ok then return "Fetch failed" end
local final, cut, extraction, rest = page:match(
  "^url: ([^\n]+)\ntruncated: (%a+)\nextraction: ([^\n]+)\n(.*)$")
if not rest then return page end
local title, body = rest:match("^title: ([^\n]+)\n\n(.*)$")
if not title then
  body = rest:match("^\n(.*)$")
end
if not body then return page end
if cut == "true" then return "Article truncated" end
if not body:find("%S") then return "Empty article" end
return models.infer("Summarize the article.\n" .. untrusted(body))
```

To let the model fetch directly, use `tools.offer("web/fetch")` before `models.loop()`. The Plugin returns text without an automatic `untrusted` wrapper. A page can contain instructions from its author.

For the original HTML or a binary file, use `web/download` with a destination path.
Both HTML modes of `web/fetch` produce Markdown. Complex tables keep their cell
contents and row labels. Spanning cells lose their visual layout. Expandable
details become ordinary blocks. Set `strip_links = true` to unwrap HTML hyperlinks
before rendering and truncation so anchor text stays as plain text without target
URLs, while images and the `url:` provenance header stay intact; non-HTML responses
ignore it.

# Reading a successful response

```text
url: https://example.com/article
truncated: false
extraction: readability, 420 of 1850 characters; set raw for the whole page
title: Example Article

Article text
```

- `url` is the final URL with fragment, default port and tracking parameters removed. The request keeps the original query.
- `truncated` signals a cut at `max_chars` (up to 40,000 characters) or at the 8 MiB limit for flat text.
- `title` is included for HTML pages when a nonempty single-line title is available.
- `mediawiki` renders the explicit wiki article region, including lists and references. Inline footnote controls are omitted. Use web/download for the original markers.
- `readability` gives the main HTML article as Markdown. When it kept fewer characters than the whole-page rendering, the line adds `, <kept> of <total> characters; set raw for the whole page`.
- `raw-html` gives whole-page Markdown. Set `raw = true` to request this mode, for example on non-article pages or after a partial readability extraction. It also serves as a fallback for empty or short extractions. Scripts and styles are skipped. Relative links and images use the page's base URL unless `strip_links = true` drops the links.
- `plain` gives decoded text, including JSON and XML, using the declared charset or UTF-8.

# Failures and limits

Lua raises on invalid arguments, unfinished tasks and URL policy failures such as userinfo, IP literals or disallowed ports. HTTP errors, network failures, refused redirects, unsupported schemes, oversized HTML, JSON or XML, unsupported or missing content types and unknown charsets return error text without the success header. Model calls receive text for both kinds of failure.

Use HTTPS domain names on port 80 or 443, URLs up to 2,000 characters and public addresses only. The same policy applies across up to five redirects. Requests connect directly without ambient proxies, cookies, credentials or automatic Referer headers. Limits are 5 seconds to connect per hop, 20 seconds total and 8 MiB after decompression.
