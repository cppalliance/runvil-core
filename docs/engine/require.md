# `require(path) -> value`

Loads and runs a library section of the current prompt inside the calling block's coroutine (suspending calls allowed). Standard Lua `package` is absent; `require` never reads filesystem paths or native libraries.

- `path`: from-top section path only (for example `require("/Lib")` or `require("/Helpers/Parse")`).
- **Execution:** Runs the target section's `lua` blocks in order under a guarded `_ENV` inheriting `_G` via `__index`/`__newindex`. Top-level globals assigned during load land on the caller's `_G`. Unqualified `call`, `prompt`, `tasks.spawn`, and `tasks.fanout` resolve from the library's section; `jump` raises while a library is loading.
- **Caching & returns:** Returns the first `return` value (or `true` if `nil`/none/ran off). Cached per section VM by resolved section identity (cycles raise `lua_runtime`; failed loads are not cached).
- **Layout tip:** Place top-level `require` libraries after a `return` or as child subsections (`### Lib`) so fall-through walks skip them.

## Example

```lua
local helpers = require("/Lib/Format")
var.formatted = helpers.clean(var.raw)
```
