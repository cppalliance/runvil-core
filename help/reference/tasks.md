---
summary: Spawn, steer and join workers or fan out over a collection in input order.
keywords: [parallelism, concurrency, fanout]
---
# `tasks`

Use `fanout` to collect one result per item. Use `spawn` for individual tasks or an ongoing exchange. Both take relative section paths. Children share `store` and copy `var` and the current model settings at dispatch. A child's `models.use` affects only its chain.

## Fanout

`tasks.fanout([handle,] worker, collection)` runs a worker per item in a nonempty table. Each worker gets `item` and a 1-based `sys.index`. Pass a model handle first to configure just the workers. See `reference/models` for options.

```lua
local worker = models.get("summarizer", { max_tokens = 2048 })
local results = tasks.fanout(worker, "Worker", args.urls)
for _, r in ipairs(results) do
  if r.ok then log(r.text) end
end
```

The mutable list holds read-only results in collection order. Each has `ok`, `text`, `item`, and `exhausted`. `tostring(r)` returns `r.text`. A worker's first reply or return finishes its work. Hitting the tool round limit gives `ok = false, exhausted = true`. Other failures cancel the remaining workers and raise.

To grade the same nonempty list of criteria with every assigned clerk, pass one handle per call. Each fanout finishes before the next clerk starts. `grades[i][j]` is clerk i's result for criterion j.

```lua
local grades = {}
for i, clerk in ipairs(models.get_all("clerks")) do
    grades[i] = tasks.fanout(clerk, "GradeDirect", args.criteria)
end
```

## Starting and joining tasks

`tasks.spawn(target [, { args?, item?, index? }])` starts a child and returns a handle `{ task = id }` (maximum call depth 8). Task arguments accept handles or ID strings.

Both waits take a nonempty list of owned tasks. Optional `timeout` is in **seconds** (finite, nonnegative, fractions allowed). A timeout leaves unfinished tasks running. Wait again for those tasks only.

- `tasks.join(list [, opts]) -> results, timed_out` collects a reply or final result per distinct task. Each input position gets `{ task, ok, result }`, including duplicates. One timeout covers the whole wait. If it expires, `timed_out` is true and unfinished positions are `nil`.
- `tasks.join_any(list [, opts]) -> handle, ok, result` delivers one ready task, breaking ties in list order. A timeout returns `nil`.
- A failed child delivers `ok = false` and its error as `result`. Joining makes the child's preceding store writes visible. Joining a consumed final result raises `task_consumed`.

After a timeout, you can immediately inspect, message, cancel or join children and return. A task needs its slot back before it can start a model request, tool call, `store` operation, `call`, `execute` or `tasks.spawn`. If a stuck child holds the last slot, **cancel it first** with `tasks.cancel(child)`. Otherwise the next request waits for that child to free the slot.

## Exchanging messages

The Host sends text to the main task through `RunControl::send` or `Run::deliver`. Declare `uses: [user]` when a human is required. Each task has one inbox across section changes. Explicit reads and automatic `models.loop` steering consume the same queue. Use `context:user(tasks.receive())` to add a message you read explicitly.

`call` and `execute` suspend the caller and share its task inbox with the child, which starts with fresh history. Pass initial input as arguments. For an independent inbox, use `tasks.spawn` with `args` and send later instructions to the returned handle.

`tasks.reply(value)` gives the owner an intermediate result and waits for a message. The owner can join again for the next reply or final return.

````markdown
## Parent

```lua
local child = tasks.spawn("Worker")
local ready, ok, status = tasks.join_any({ child }, { timeout = 0.5 })
assert(ready and ok and status == "ready")
tasks.send(child, "hello")
local results = tasks.join({ child })
assert(results[1].ok)
return results[1].result
```

### Worker

```lua
local message = tasks.reply("ready")
return message:upper()
```
````

- `tasks.send(task, text) -> bool` queues text, wakes a waiting child, or steers a running model loop. Success confirms queuing or delivery. Use a reply or final return to confirm processing.
- `tasks.receive() -> string` takes the oldest message or waits. The main chain receives operator messages. Pass no arguments.
- `tasks.try_receive() -> string | nil` takes the oldest raw string immediately or returns `nil` if the inbox is empty. It never waits and takes no arguments.
- `tasks.reply([value]) -> string` publishes a scalar (omitted or nil becomes empty text) and returns the next message. Only child tasks can reply.

## Managing work

- `tasks.concurrency([limit]) -> integer` reads or sets the admission limit (default 8). A positive integer is capped by the enclosing limit and affects future admissions.
- `tasks.pending()` lists live owned handles in spawn order. `tasks.cancel(task)` is owner-only and idempotent.
- `tasks.ready(task) -> bool` reports completion, cancellation or an undelivered reply.
- `tasks.note(text)` sets the current task's progress note. `tasks.status(task)` returns `{ target, state, section, blocked, ok, turns, tasks, depth, note }`.
