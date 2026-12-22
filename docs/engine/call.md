# `call(target [, args]) -> string | nil`

Suspending call into another section chain of the **same** prompt (up to `MAX_CALL_DEPTH = 8`).

- `target`: relative section path (`"Child"`, `"../Sibling"`; escapes `\/`, `\\`, `\[`).
- `args` (optional): string (wrapped as `{ text = s }`), JSON object table (lists rejected; not checked against prompt `args:` schema), or `nil`/omitted to inherit the caller's `args`.
- **State isolation:** Copies `var` (discarded on exit), current model, and initial `tasks.concurrency` (child spawns count against caller's ancestor slots; child changes to `var` or `tasks.concurrency` do not mutate caller). Shares `store`, `sys.taskid`, inbox, cancel flag, and tool VFS.
- **Return:** First scalar returned by the target chain coerced to string, or `nil` when it falls off or returns `nil`.

## Example

```lua
local draft = call("SubSection", { topic = var.topic })
var.summary = draft or ""
```
