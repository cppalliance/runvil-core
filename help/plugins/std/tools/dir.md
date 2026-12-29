---
summary: List a directory tree with exclusions.
---
# List a directory tree with exclusions

```lua
local tree = tools.call("std/dir", {
  target_directory = "/src", ignore_globs = { "target", "*.log" }
})
```

When the Host asks for review, ListDir shows the root, recursive scope and each ignore pattern before checking the directory. Refusal fails the call for both Lua and models. The Host's access rules always apply.

The walk collects entries breadth first and prints the tree depth first. Empty directories show `... no children found ...`. Ignore patterns are case-sensitive and prune matching directories. The byte cap excludes notes. Listing errors raise in Lua and return text to a model.
