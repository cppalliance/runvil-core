---
summary: Remove a file by path.
---
# Remove a file by path

```lua
local result = tools.call("std/rm", { path = "/tmp.txt" })
```

The tool checks the path and removes it in separate Host requests. An empty directory put there between requests can also be removed. Success returns `Deleted the file.` or `Deleted the link. What it leads to stays.` Errors raise in Lua and return text to a model.
