---
summary: Create a file or replace its entire contents.
---
# Create a file or replace its entire contents

```lua
local result = tools.call("std/write", { path = "/out.txt", contents = "hello\n" })
```

The tool writes without checking the previous contents. Read an existing file first to see what will be lost. Oversized writes fail before reaching the Host. Success returns `Wrote N byte(s).` Errors raise in Lua and return text to a model.
