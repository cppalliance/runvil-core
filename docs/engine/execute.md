# `execute(name [, args]) -> string | nil`

Suspending call into a separate prompt file listed in the caller's frontmatter `prompts:` whitelist (up to `MAX_CALL_DEPTH = 8`).

- `name`: exact entry name declared in this prompt's `prompts:` frontmatter list (non-transitive).
- `args` (optional): `nil`/omitted passes `{}`, string wraps as `{ text = s }`, or JSON object table; validated against the child prompt's `args:` schema with defaults (`args_invalid` on mismatch).
- **State isolation:** Starts at the child's first section with **empty `var`**, a **fresh empty `store`**, and the child's own `uses:` preludes, `models:` (`default` role), and `max_tool_iterations`. Copies initial `tasks.concurrency`; shares `sys.taskid`, inbox, cancel flag, and tool VFS.
- **Return:** First scalar returned by the child prompt coerced to string, or `nil` when it falls off or returns `nil`.

## Example

```lua
local out = execute("worker.md", { item = var.current })
```
