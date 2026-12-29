---
summary: Read a file or a selected range of lines.
---
# Read a file or a selected range of lines

```lua
local page = tools.call("std/read", { path = "/notes.md", offset = 10, limit = 3 })
```

- When the Host asks for review, Read shows the path and selected lines before checking the file. It may scan the whole file. Refusal fails the call for both Lua and models. The Host's access rules always apply.
- In the CLI, `--workdir .` mounts the current directory at `/`. Without a mount the run starts with an in-memory filesystem.
- **Pagination counts empty lines.** A final newline adds an empty line, so `offset = -1` selects that line. A page keeps the original line numbers. For example, the first line above has the prefix `    10|`. Omitted lines have separate markers. An offset past the end or a limit below 1 fails.
- For text over 16 MiB, pass `limit` or `offset`. For example, `limit = 1` reads the first line. The tool scans in blocks to count omitted lines. Negative offsets can require two passes.
- In Lua, `pcall` succeeds even when the selection exceeds the character cap. The tool returns a size message before formatting. Retry with a smaller range. Missing paths, unsupported binary files, and oversized whole files or PDFs raise in Lua and return error text to a model.
- Encrypted or image-only PDFs without extractable text fail. UTF-16 BOM decoding and lossy UTF-8 conversion append a note.
