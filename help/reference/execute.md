---
summary: Run a linked prompt with its own arguments and return to this prompt.
---
# `execute(name [, args]) -> string | nil`

Run a linked prompt and wait for its result. For a sibling file `worker.md`, add `prompts: [worker.md]` to the caller's frontmatter. The maximum call depth is 8.

- `name` must match a declared entry exactly. Each prompt declares its own links.
- `args` (optional): `nil`/omitted passes `{}`, string wraps as `{ text = s }`, or JSON object table; validated against the child prompt's `args:` schema with defaults (`args_invalid` on mismatch).
- **State isolation:** Starts at the child's first section with **empty `var`**, a **fresh empty `store`**, and the child's own `uses:` preludes and `max_tool_iterations`. Copies initial `tasks.concurrency`; shares `sys.taskid`, inbox, cancel flag, and tool VFS.
- **Model:** Resets the child chain to the run's `default` selection (when bound), while sharing the prompt graph's merged `models:` roles. The caller's `models.use` settings stay in the caller. Use `call` within one prompt to inherit them.
- **Return:** First scalar returned by the child prompt coerced to string, or `nil` when it falls off or returns `nil`.

## Example

```lua
return execute("worker.md", { item = var.current })
```
