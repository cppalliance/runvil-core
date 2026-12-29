---
summary: Transfer control to another section without returning here.
---
# `jump(target)`

Non-suspending control-flow transfer to another section in the current prompt.

- `target`: relative section path (`"NextSection"`, `"../Sibling"`; escapes `\/`, `\\`, `\[`). Forbidden inside `tools.adhoc` handlers and while a `require` library is loading.
- **Deferred exit rule:** `jump` records the target and raises an internal jump marker. Even if caught with `pcall`, the jump executes when the `lua` block exits, discarding block return values or errors (a later valid `jump` in the same block overwrites the target).
- **Walk behavior:** Jumping to a sibling replaces the current walk position; jumping into a child pushes the jumper and resumes at the jumper's next sibling once the child slice ends. Target lookup runs after block teardown (`var` save), so invalid jump targets fail outside the block. Does not increment call depth.

## Example

```lua
if not var.ready then
  jump("../Retry")
end
```
