---
summary: Save a remote file without extracting article text.
---
# Download a file

Declare `uses: [web]`. Supply a path in the run's writable file system.

```lua
return tools.call("web/download", {url=args.text, path="/page.html"})
```

The tool replaces the destination after reading a complete successful
response. It returns a byte count on success. Inspect the file with
`std/read` for text or export the file for binary use. The Host controls
where writes are allowed. A virtual file stays in the run unless exported.

The same public address, redirect, timeout and 8 MiB body limits apply
as for `web/fetch`. Transfer framing and supported HTTP content compression
are decoded. HTML, arbitrary binary data, original character encodings and
line endings pass through without rendering or character truncation.
A failed request, partial response or oversized body triggers no write.
