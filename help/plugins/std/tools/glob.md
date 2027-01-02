---
summary: Find files by path pattern rather than content.
---
# Find files by path pattern rather than content

```lua
local paths = tools.call("std/glob", { glob_pattern = "*.rs" })
```

- An omitted or empty `target_directory` starts at `/`. Patterns are case-sensitive.
- The walk visits paths depth first in byte order, sorting directories with a trailing slash. It skips `.git` and names with control characters and never follows links below the root.
- When the Host asks for review, Glob shows the root, recursive scope and pattern before checking the directory. Refusal fails the call for both Lua and models. The Host's access rules always apply.
- Results are absolute paths, one per line, or `No files matched.` A notice marks truncation at 15,000 bytes. Listing errors raise in Lua and return text to a model.

Patterns match at any depth unless anchored with `/` at the filesystem root. `*.rs` searches recursively; `/*.rs` selects root files. Use / between segments. `*` stays in one segment, `**` spans levels, ? matches one byte and [ab] matches a or b. Use `**/*.{rs,toml}` for recursive alternatives and `[*]` for a literal star. Keep braces within a segment.
