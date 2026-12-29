---
summary: Edit matching text without rewriting the rest of a file.
---
# Edit matching text without rewriting the rest of a file

```lua
local result = tools.call("std/replace", {
  path = "/notes.md", old_string = "draft", new_string = "final", replace_all = true
})
```

- `old_string` must be nonempty and differ from `new_string`. The edit preserves the UTF-8 byte order mark and line endings outside matches. Directories and special files fail.
- A replacement reads and rewrites the whole file. Concurrent tasks editing the same file can overwrite each other.
- Success returns `Made N replacement(s).` Errors raise in Lua and return text to a model.
