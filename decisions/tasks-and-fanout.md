# Tasks and fanout: design decisions

## Chain ownership

Inference dominates the wait, so one FIFO scheduler can drive many chains. The tradeoff is cooperative progress: a long Lua loop delays every other chain until it yields. The scheduler owns transitions spanning queues, task records and slots because the order of writes matters. Report a subtree before its owner's terminal event; retain finished records for late status queries.

Tasks belong to a chain, not its current section. This matches the lifetime of `var`: a preamble can start a task and a later section can join it. A jump preserves ownership. A different chain cannot take the result or cancel the task.

### Waiting does not decide failure policy

Lua builds `join` on the Engine's single wait, `join_any`. A reply is consumed once.

The names state the contract: after a join, the task's writes are visible to the caller. Each wait returns a member's failure as data. A `tasks.join` that raised on a member's failure would have to cancel the other members or leak them, and each choice is wrong for half the callers.

### A chain that ends with a running task fails with `tasks_live`

The owner's rule: "subagents spawned by Lua become a hard error on chain termination". A task left running at its owner's end is a bug in the prompt. An idle task is exempt from the error, and the guide states the reason: "It already handed its owner a reply, so an owner may end while it has idle tasks". The end states `abandoned` and `canceled` are separate because a task that lost its owner and a task that someone stopped are different facts for the log and the UI.

### Started tasks report a terminal event while replay positions remain available

If any task exhausts its replay positions, the root reports one run failure and closes the event stream. This failure ends every task still open in the record. No task can report another event with a repeated key.

Admission marks the start, so a task canceled in the queue needs neither a start nor an end event. Preserve the distinction between an absent item and explicit JSON null so replay can recover the seed.

When a run ends as a whole, by a cancel or a fatal answer, the scheduler first abandons every live task. The reason is `run_terminated`, or `owner_aborted` for a task nested under another. If the scheduler skipped this step, `TaskStarted` would be the last event of such a task, and its record would read `running` forever.

## Fanout

### `tasks.fanout` is a Lua function over `spawn`, `join_any`, and `cancel`

Fanout composes ordinary tasks in Lua, keeping admission and cancellation rules in one place. It reads the collection itself, bypassing `__pairs`, and sorts keyed entries in the same order as the default `pairs`. A list ends at the first gap because Lua can choose different lengths for the same sparse table. Otherwise different processes could assign different task ids to the same members. Accepting a heading too would duplicate section lookup and make string arguments ambiguous.

### Each arm is a task that runs its chain with `item` and `sys.index`

An arm's chain starts at the worker section in a fresh Lua VM. The member is the read-only global `item`, and the source of `{{ item }}` and `{{ item.key }}` in prose, its 1-based position is `sys.index`, and `var` is a copy of the caller's. When `item` is a table, each table inside it is a read-only view, by the rule of `args` ([The prompt language](prompt-language.md)). Every section that the task chain enters, by fall-through or by `jump`, keeps the chain's `item` and `sys.index`. A chain started by `call` or `execute` from inside the task starts with `item` nil and with no `sys.index`. The worker section can do what any section does, including `call`, `jump`, and a nested `tasks.fanout`.

An arm is normal flow: its chain follows the rules of every other chain.

### `tasks.fanout` spawns every arm before it waits for any

`tasks.fanout` makes a `spawn` request for every member before its first `join_any`.

Under the rule that every delivery is a join (see Determinism), an arm spawned after a join would be ordered after the arm that the join returned and could read that arm's store files, so its result would depend on timing. With every arm spawned before the first join, the arms are unordered among themselves.

### Results return in collection order, each with `text`, `ok`, `item`, and `exhausted`

`tasks.fanout` returns an array with one result at each member's position. `text` is the arm's final text, `ok` says whether the arm completed, `item` is the member, and `exhausted` says whether the arm ran out of model rounds. Each result is a read-only view: `pairs` walks its fields as it walks a plain table, and an assignment to a result raises an error that reads "tasks.fanout results are read-only".

The caller combines the results itself. `item` lets the caller match each result with its member when the member is a rich value, such as a record.

### The first failing arm cancels the others, and an exhausted arm becomes a stub

When an arm fails, `tasks.fanout` cancels the arms still live and raises that arm's own error at the `tasks.fanout` call. An arm that fails with `tool_loop_exhausted` is the exception: its position gets a stub text, `ok` false, and `exhausted` true, and the other arms continue, so that one stuck arm leaves the evidence of its siblings intact. An empty collection raises an error before any spawn, and the error's text states the reason: "tasks.fanout over an empty collection: no work is likely a bug".

### The model-first form gives every arm the same selection

Temporarily selecting the model while spawning works because each arm copies its selection at spawn. Restoring it before the first wait keeps the caller's next round independent of which arm finishes first.

## Admission and limits

Charge each running task to every ancestor. Per-fanout limits multiply under nesting and leave direct spawns unbounded. Keep the Pack call limit separate so tuning inference concurrency does not also change tool concurrency. The initial concurrency and idle limits of eight were unmeasured choices, not performance targets.

### Queue cheaply and resume first

Assign identity and fork file access at spawn, but allocate the VM only on admission. When the ready queue empties, prioritize resumptions so queued spawns cannot starve a waiting parent. Admit deeper spawns first, breaking ties by spawn order: inner arms can finish and release their parent's VM before more outer arms start. A slot limit bounds admitted work, not the memory of every suspended VM.

### A task that waits on tasks or on its inbox releases its slots

A task that waits on another task in `tasks.join_any` or `tasks.join` releases its slot at its owner and at every ancestor. It takes the slots again to resume with a child result. A task that waits on its inbox does the same. A task that waits on a model call or a tool call still counts against the limit.

The release prevents a deadlock: a full set of outer arms that wait on their own inner arms would otherwise fill every slot.

### A timeout permits immediate recovery, then new work waits for admission

When a timer fires or is dropped, the waiting task can inspect, signal, cancel or join its children, manage timers and return immediately. This lets a task cancel a child even when the child holds the last slot. If a join already received a member's answer, it keeps that answer and checks the timer on its next round.

Before starting inference, a tool call, a `store` operation, `call`, `execute` or `tasks.spawn`, the task takes its slots back with normal resumption priority. A nested `call` or `execute` uses the enclosing task's slots, even if recovery returns to a caller before starting work. The main walk and its calls stay exempt. Cancel a stuck child first: asking for work that needs its slot waits until it releases that slot.

### Limits follow the chain

Clamp a requested concurrency to the parent's allowance rather than rejecting it, so the same prompt works under different budgets. Count calls, executed prompts and fanout arms toward one depth cap. Resetting depth at any of those boundaries would permit unbounded recursion. See [run limits](engine.md).

## Determinism

### Replay matches decisions and answers in each task's order

For a fresh run the Harness draws a seed and reads the clock. Replay restores the saved seed and logical start in `RunParams`. Given the same program and inputs, the Engine also needs answers, messages and tool file requests delivered in the same order at the same steps. With the cancel flag clear, these inputs determine which task `tasks.join_any` returns, whether a timed wait expires and where a message lands in a task's work.

The [Harness](harness-and-host.md) matches requests by task and sequence number. Two tasks can issue the same request and receive different answers. One cutoff applies across tasks. Replay delivers each answer to its own task at the recorded position, even when the second request finished first. If the cutoff includes only one answer, only the unanswered arm needs a live model.

All tasks read one catalog locally. Replay restores its initial state and applies recorded replacements between steps. Suppose two clerks share `fast` and only the first has a recorded answer. If the role changes at handoff, the first keeps its recorded answer and the second can use a different deployment. Each clerk’s tool calls identify the model that actually answered. An exact catalog selection stays tied to its server and model name.

Because of this rule, replay is a job for the Harness: the Engine is deterministic, so the Harness can match a recorded run exactly. The rule covers Lua's table walks too. The Engine's `pairs` and `next` walk a table in sorted order, and refuse a table with a key that only its memory address could place, where the order of stock Lua's walk depends on a hash seed and on such addresses.
The length of a table with a gap in its list is outside the rule: `#t` of such a table can differ between two such runs, and so can what `table.insert`, `table.remove`, `table.concat`, `table.unpack`, and `table.sort` do with it ([The prompt language](prompt-language.md)).
The Engine seeds `math.random` from the run's seed, its `table.sort` orders by the list and the comparison alone, and its `tostring` and `string.format` print a table, function, thread, or userdata by its name, where stock Lua's read the clock or print a memory address ([The prompt language](prompt-language.md)).

### Chain ids, task ids, and `sys.id` are dot-separated paths

A chain's id is its parent's id followed by a number from the parent's own child counter. The main walk is `0`, its first child is `0.0`, and a task's id is the id of its chain. `sys.id` is the chain's id followed by a number from the chain's entry counter, which also starts at 0, so the first section that the main walk enters reads `0.0`. Each counter belongs to one chain, so the ids are the same in every run, whatever order the chains finish in.

An id is a path of numbers, and paths can name any number of arms. The number of a fanout's arms is unbounded, so a packing of the numbers into one fixed-width integer would have an overflow rule to document and test.

### A spawn is a fork, and every delivery is a join

Each task has a file identity, an `ExecId`, under which a store records the task's reads and writes. A spawn orders everything the parent did before it ahead of the child's first step. A delivery orders everything the task did ahead of the owner's next step: `join_any` joins the task it returns, `join` joins each member, and a chain's end joins every task that the chain owns. A store uses this order to decide whether two accesses conflict ([Files and the VFS](files-and-the-vfs.md)).

The result is one rule: after a join, a chain can read what the task wrote to the store. A wait that returned a task unjoined would be a second concept, and a trap: a caller could take a task's result and leave the task unjoined. Determinism here means that a store's decisions on conflicts and the contents of its files depend only on program order and on explicit points of synchronization, and are independent of scheduling. The claims check covers a store alone: two tasks may write one of the Host's files through their tool calls, and the later write is the content.

## Inboxes

### Blocking and nonblocking reads share one task inbox

Both reads take zero arguments and consume the oldest raw string. `tasks.try_receive()` returns `nil` immediately on an empty queue. Explicit reads compete with automatic loop steering, so a message reaches only one reader.

An inbox is a queue of text messages, oldest first. The Engine has one for the main chain, which is the main walk, and one for each task. `tasks.receive()` returns the oldest message, or suspends the chain until a message is queued. A `call` child and an `execute` child read the inbox of the task they run inside. A chain inside `models.loop` reads its messages before its next model request ([Model calls and conversations](models-and-conversations.md)).

The inbox functions are members of `tasks` because `tasks.send` is there, and because `tasks.note` is a member that also acts on the caller's own task.

### The Host queues messages for the main chain, and a task's owner queues messages for the task

`Run::deliver` queues a message for the main chain, and the Harness calls it for each message the Host sends ([The Harness and the Host API](harness-and-host.md)). `tasks.send(task, text)` queues a message for a task that the caller spawned. It returns true, or false when the task has ended, and it raises `task_not_owned` for any other task.

The Host's `RunControl` sends only to the main chain: a sub-agent is a task in the same run, and only a run has a `RunControl`. When every chain that remains waits on a task or on a task's inbox, the run ends with the error `stalled` ([The Engine](engine.md)).

### `tasks.reply` publishes a result, and the task then waits for its owner's next message

`tasks.reply(value)` publishes `value` as the task's latest result and then waits on the task's inbox. The task is then idle: its Lua state and its conversation are intact, `tasks.status` reports `blocked` as `inbox`, and the owner's next `tasks.send` resumes it.

A task can therefore return a result and remain open for follow-ups with its conversation intact, up to the cap on idle tasks in the next entry. `tasks.fanout` cancels each arm after it takes the arm's result, so an arm that replied ends as `canceled`. It cancels the arm whether the arm is live or has ended, since a cancel of an ended task is free and silent.

### Evict idle VMs by age

A conversation cannot reconstruct a suspended Lua VM. Bound retained VMs by closing the longest idle task, preferring one whose children have finished. Keep its latest reply as a successful result: its owner can still collect it. Abandonment means the owner itself ended.
