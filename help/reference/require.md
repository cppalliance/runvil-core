---
summary: Load a section as a reusable Lua library in this VM.
---
# `require(path) -> value`

Loads and runs a library section of the current prompt inside the calling block's coroutine (suspending calls allowed). Standard Lua `package` is absent; `require` never reads filesystem paths or native libraries.

- `path`: from-top section path only (for example `require("/Lib")` or `require("/Helpers/Parse")`).
- **Execution:** Runs the target section's `lua` blocks in order under a guarded `_ENV` inheriting `_G` via `__index`/`__newindex`. Top-level globals assigned during load land on the caller's `_G`. Unqualified `call`, `prompt`, `tasks.spawn`, and `tasks.fanout` resolve from the library's section; `jump` raises while a library is loading.
- **Returns:** Only a block that reaches its end without executing a top-level `return` lets the next block run. The first `return` ends the load with its first value. A bare `return`, `return ...` (zero arguments) and `return nil` all give `true`, as does reaching the end of the last block.
- **Caching:** Each section VM caches the result by resolved section identity. Cycles raise `lua_runtime`. A failed load can be retried.
- **Layout tip:** Place top-level `require` libraries after a `return` or as child subsections (`### Lib`) so fall-through walks skip them.

## Example

```lua
local helpers = require("/Lib/Format")
var.formatted = helpers.clean(var.raw)
```
