---
summary: Search file contents for a pattern and return matches or counts.
---
# Search file contents for a pattern and return matches or counts

```lua
local counts = tools.call("std/grep", {
  pattern = "log.info", literal = true, ["-i"] = true,
  path = "/src", glob = "*.lua", output_mode = "count"
})
```

- **Count mode counts matching lines per file.** Two hits on one line count once. In Lua, quote flags with punctuation as shown above.
- In `content` mode, each absolute path heads a group of matches (`  N:text`) and context lines (`  N-text`). Line numbers are always on. The compatibility option `-n` accepts only `true` or `null`.
- Each page searches from the start. Use `offset` and `head_limit` together. The body cap excludes notes. Search also stops after reading 1 GiB.
- When the Host asks for review, Grep shows the root, pattern, filters and output options before checking the path. A named file is searched even if it fails the directory filters. Refusal fails the call for both Lua and models. The Host's access rules always apply.
- After every 32 files considered or subdirectories listed, Grep reports the cumulative number of files searched to the Host. Filtered and skipped files do not count. The Host can ignore updates without changing the result.
- An unreadable root or invalid arguments raise in Lua and return error text to a model. Skipped entries include names with control characters, conflicts and policy denials.

Patterns match at any depth unless anchored with `/` at the filesystem root. `*.rs` searches recursively; `/*.rs` selects root files. Use / between segments. `*` stays in one segment, `**` spans levels, ? matches one byte and [ab] matches a or b. Use `**/*.{rs,toml}` for recursive alternatives and `[*]` for a literal star. Keep braces within a segment.
