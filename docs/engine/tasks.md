# `tasks`

Structured concurrency, parallel fanout, inbox steering, and admission control. Child tasks share `store` and copy `var` (discarded on exit) and current model (3-arg `tasks.fanout` overrides it for arms).

## Fanout

- **`tasks.fanout(worker, col)` / `tasks.fanout(handle, worker, col) -> results[]`:** Spawns one task per item of non-empty table `col` on relative section `worker`, giving each arm `item` and 1-based `sys.index`. Returns a mutable list of read-only results `{ ok, text, item, exhausted }` (`tostring(r) == r.text`). Arms that hit `max_tool_iterations` yield `ok = false, exhausted = true`; other arm failures cancel siblings and re-raise.

## Task Management (Task Args Accept `{ task = id }` or Bare `id`)

- `tasks.spawn(target [, { args?, item?, index? }]) -> { task = id }` - Spawns async relative chain (`MAX_CALL_DEPTH = 8`).
- `tasks.join(set [, { timeout? }]) -> results, timed_out` - Waits for all distinct tasks; returns marked array `{ task, ok, result }` (`nil` entry when unfinished at timeout) + `timed_out` bool.
- `tasks.join_any(set [, { timeout? }]) -> handle, ok, result` - Delivers first ready task in `set` order, or `nil` on timeout.
- `tasks.cancel(task) -> nil` - Owner-only idempotent cancellation.
- `tasks.status(task) -> table` - `{ target, state, section, blocked, ok, turns, tasks, depth, note }`.
- `tasks.ready(task) -> bool` - `true` when ended/canceled or holding an undelivered `tasks.reply`.
- `tasks.note(text) -> nil` - Sets enclosing task's `status.note`.
- `tasks.pending() -> { { task = id }, ... }` - Live owned tasks in spawn order.
- `tasks.send(task, text) -> bool` - Queues message into `task`'s inbox (wakes `receive`/`reply` or steers in-flight `models.loop`).
- `tasks.receive() -> string` - Pops oldest inbox message or parks (reads operator messages on main chain, owner `tasks.send` on child tasks; rejects arguments).
- `tasks.reply([value]) -> string` - Task-only: publishes scalar reply (snapshot `store` clock), then waits for next inbox message or idles.
- `tasks.concurrency([limit]) -> integer` - Reads or sets max concurrent admissions clamped to enclosing chain limit (default `8`).

## Example

```lua
local results = tasks.fanout("../Worker", args.urls)
for _, r in ipairs(results) do
  if not r.exhausted then
    log(r.text)
  end
end
```
