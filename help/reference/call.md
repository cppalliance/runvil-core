---
summary: Run a child section and resume the caller with its result.
---
# `call(target [, args]) -> string | nil`

Suspending call into another section chain of the **same** prompt (up to `MAX_CALL_DEPTH = 8`).

- `target` must be relative to the calling section. From `Main`, use `call("Child")` for its child or `call("../Sibling")` for a sibling. A leading slash, as in `call("/Main/Child")`, raises a runtime error. Path escapes are `\/`, `\\`, and `\[`.
- `args` (optional): string (wrapped as `{ text = s }`), JSON object table (lists rejected; not checked against prompt `args:` schema), or `nil`/omitted to inherit the caller's `args`.
- **State isolation:** Copies `var`, the current model with its settings and initial `tasks.concurrency`. Changes to these, including `models.use`, stay in the child chain. Child spawns count against the caller's ancestor slots. Shares `store`, `sys.taskid`, inbox, cancel flag, and tool VFS.
- **Return:** First scalar returned by the target chain coerced to string, or `nil` when it falls off or returns `nil`.

## Example

```lua
local draft = call("SubSection", { topic = var.topic })
var.summary = draft or ""
```
