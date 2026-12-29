-- The `tasks` namespace shims for a section VM: spawn, the
-- waits, the non-blocking checks, the progress note, the inbox read and
-- send, the reply, cancel, and the admission limit.
--
-- The Engine installs this after the coroutine prelude (`__impl_coro.lua`)
-- and installs the returned table as the `tasks` global. The chunk also
-- returns `spawn_from`, which makes the `tasks.spawn` of a library. The chunk
-- arguments are privileged captures, never globals: `yield` wraps
-- coroutine.yield, `var_snapshot` is the Engine helper returning the hidden
-- `var` data table as a plain deep copy, and `helpers` is the prelude's
-- shared trio - `raise(kind, fields)` builds and raises the structured
-- error table, `fail(result)` raises an envelope's failure value, and
-- `engine_type(value)` names a value's type as Lua's `type()` does, with
-- an integer named "integer". `new_array()` builds an empty table marked
-- with Lua's array metatable so `json.encode` serializes it as `[]`.
--
-- A Task handle is a plain methodless table `{ task = id }`: every
-- operation here is a namespace function that accepts the handle or the
-- bare id string, so a handle stored in `var` survives the serde boundary
-- unchanged, and a `join` result entry (which includes `task`) is
-- itself a handle.
local yield, var_snapshot, helpers, new_array = ...

local raise, fail, engine_type = helpers.raise, helpers.fail, helpers.engine_type
local pairs, format = pairs, string.format
local find, gsub = string.find, string.gsub
local remove = table.remove
-- Captured here, so that a global of these names that a block replaces
-- runs none of the author's code inside a function of this chunk.
local ipairs, select, tostring, type = ipairs, select, tostring, type

-- Refuses a key of `opts` that `call` does not take, so a misspelled
-- option fails where it is written. `accepted` holds the keys the call
-- takes, and `listed` names them for the message.
local function check_keys(opts, call, accepted, listed)
  for key in pairs(opts) do
    if not accepted[key] then
      local shown = type(key) == "string" and format("%q", key) or tostring(key)
      raise("lua", { message = call .. ": unknown key " .. shown .. "; " .. listed })
    end
  end
end

local SPAWN_KEYS = { args = true, item = true, index = true }
local WAIT_KEYS = { timeout = true }

-- tasks.spawn(target, opts?): start a chain over `target` and return at
-- once with a Task handle. `opts.args` is the chain's arguments, a table
-- of named fields or a string, and with none the chain reads the caller's
-- `args`; `opts.item` becomes its `item` global, `opts.index` its
-- `sys.index`; the caller's `var` seeds the chain. Any other key of
-- `opts` is refused.
--
-- `spawn_from(from)` makes the function for the code it is installed for:
-- `from` is nil for a section's own code and a library's identity for that
-- library's code, and the driver resolves the target's path from there.
local function spawn_from(from)
  return function(target, opts)
    local args, item, index
    if type(opts) == "table" then
      check_keys(opts, "tasks.spawn", SPAWN_KEYS, "accepted keys are args, item, index")
      args = opts.args
      item = opts.item
      index = opts.index
    elseif opts ~= nil then
      raise("lua", { message = "tasks.spawn opts must be a table, got " .. engine_type(opts) })
    end
    local ok, result = yield({
      op = "spawn",
      target = target,
      args = args,
      item = item,
      index = index,
      var = var_snapshot(),
      from = from,
    })
    if not ok then fail(result) end
    return { task = result }
  end
end

local tasks_spawn = spawn_from(nil)

-- Resolves a tasks.* argument to its bare id: a Task handle (any table
-- with a string `task` field) or the id string itself. Anything else is
-- the call's argument error.
local function task_id(value, call)
  if type(value) == "table" then
    value = value.task
  end
  if type(value) ~= "string" then
    raise("lua", { message = call .. " expects a Task handle or task id, got " .. engine_type(value) })
  end
  return value
end

-- Resolves a wait's set argument to a non-empty sequence of bare ids.
-- The members are those `ipairs` gives: `set[1]`, `set[2]`, and so on to
-- the first that is nil, each read as Lua reads a field.
local function task_set(set, call)
  if type(set) ~= "table" then
    raise("lua", { message = call .. " expects a set of tasks, got " .. engine_type(set) })
  end
  local ids = {}
  local index = 1
  while true do
    local member = set[index]
    if member == nil then break end
    ids[index] = task_id(member, call)
    index = index + 1
  end
  if #ids == 0 then
    raise("lua", { message = call .. " requires at least one task" })
  end
  return ids
end

-- Resolves a wait's opts argument to its timeout in seconds, or nil when
-- no timeout was given. The domain check (non-negative, finite) is the
-- Engine's at the timer yield; the shape check is here so the message names
-- the call. `timeout` is the one key a wait takes.
local function wait_timeout(opts, call)
  if opts == nil then return nil end
  if type(opts) ~= "table" then
    raise("lua", { message = call .. " opts must be a table, got " .. engine_type(opts) })
  end
  check_keys(opts, call, WAIT_KEYS, "the accepted key is timeout")
  local timeout = opts.timeout
  if timeout ~= nil and type(timeout) ~= "number" then
    raise("lua", { message = call .. " timeout must be a number, got " .. engine_type(timeout) })
  end
  return timeout
end

-- Starts the internal timer behind a timed wait and returns its id. The
-- timer is an effect-backed task the caller owns and never sees: the wait
-- lists it beside the members and cancels it when a member wins. A
-- rejected timeout raises here, before any wait, with no timer started.
local function start_timer(seconds)
  local ok, result = yield({ op = "timer", seconds = seconds })
  if not ok then fail(result) end
  return result
end

-- Ends a timed wait's timer. Idempotent through the cancel_timer arm: a
-- timer that already fired and was delivered is left as it is.
local function stop_timer(timer)
  local ok, result = yield({ op = "cancel_timer", task = timer })
  if not ok then fail(result) end
end

-- One join_any round over `ids` with an optional live timer passed apart
-- from the author's members, so a finished member wins over a fired timer
-- and author-supplied ids can never wait on a timer. Returns the delivered
-- id (or the timer's), ok, and result; a refused wait stops the timer
-- before it raises, so no timer outlives its wait.
local function wait_round(ids, timer)
  local ok, task, task_ok, result = yield({ op = "join_any", tasks = ids, timer = timer })
  if not ok then
    if timer ~= nil then stop_timer(timer) end
    fail(task)
  end
  return task, task_ok, result
end

-- tasks.join_any(set, opts?) -> Task, ok, result: park until the first
-- member of `set` ends or replies (or return at once when one already
-- has) and return which one, whether it succeeded, and its final text,
-- reply, or error value. The one scheduler wait primitive; the error value
-- is returned, never raised, so the caller decides. A member the caller
-- does not own raises task_not_owned; a member already delivered raises
-- task_consumed.
-- The delivery is a join: everything the returned task did happens
-- before the caller's next step, so its store writes are visible from
-- the very next operation. `opts.timeout` (seconds) returns nil when
-- nothing finished in time; the members keep running, and a later wait
-- joins them. When a member wins, the timer is canceled.
local function tasks_join_any(set, opts)
  local ids = task_set(set, "tasks.join_any")
  local timeout = wait_timeout(opts, "tasks.join_any")
  local timer
  if timeout ~= nil then timer = start_timer(timeout) end
  local task, task_ok, result = wait_round(ids, timer)
  if timer ~= nil then
    if task == timer then
      if not task_ok then fail(result) end
      return nil
    end
    stop_timer(timer)
  end
  return { task = task }, task_ok, result
end

-- A delivery spells each decimal component without leading zeroes. Keep
-- the original spelling for Engine validation and its diagnostics, but
-- match positions by the delivered spelling. Avoid copying ordinary ids.
local function join_key(id)
  if find(id, "^0[0-9]") then id = gsub(id, "^0+([0-9])", "%1") end
  if find(id, "%.0[0-9]") then id = gsub(id, "%.0+([0-9])", ".%1") end
  return id
end

-- tasks.join(set, opts?) -> results, timed_out: Lua over join_any.
-- Waits for every member and returns `{ task, ok, result }` per member in
-- input order; each entry is itself a Task handle. It never raises
-- because a member failed - the failed member's entry holds `ok = false`
-- and the error value - so no caller is forced into a cancel-or-leak
-- choice for the members still running. Every delivery is a join, so all
-- of the members' store writes are visible after the wait. A member
-- named twice is waited on once and fills every position it was named
-- at, so the result
-- sequence has no holes and `#results` is the input's length. With
-- `opts.timeout` (seconds), one timer spans every round: when it fires,
-- `timed_out` is true and the unfinished members' entries are absent
-- (a later wait joins them); when every member finishes first, the timer
-- is canceled.
local function tasks_join(set, opts)
  local ids = task_set(set, "tasks.join")
  local timeout = wait_timeout(opts, "tasks.join")
  local remaining, original = {}, {}
  for index, id in ipairs(ids) do
    local key = join_key(id)
    ids[index] = key
    if not original[key] then
      original[key] = id
      remaining[#remaining + 1] = id
    end
  end
  local timer
  if timeout ~= nil then
    for _, id in ipairs(remaining) do
      local ok, err = yield({ op = "ready", task = id })
      if not ok then fail(err) end
    end
    timer = start_timer(timeout)
  end
  local results, timed_out = new_array(), false
  while #remaining > 0 do
    local task, ok, result = wait_round(remaining, timer)
    if task == timer then
      if not ok then fail(result) end
      timed_out = true
      break
    end
    for index, id in ipairs(ids) do
      if id == task then
        results[index] = { task = id, ok = ok, result = result }
      end
    end
    -- Only the first spelling was queued. Preserve order for the next tie.
    local delivered = original[task]
    for position, id in ipairs(remaining) do
      if id == delivered then
        remove(remaining, position)
        break
      end
    end
  end
  if timer ~= nil and not timed_out then stop_timer(timer) end
  return results, timed_out
end

-- tasks.ready(task) -> boolean: whether the task has ended, or holds a
-- reply no wait has taken, without waiting.
local function tasks_ready(task)
  local ok, result = yield({ op = "ready", task = task_id(task, "tasks.ready") })
  if not ok then fail(result) end
  return result
end

-- tasks.status(task) -> table: the task's status. The caller may inspect a
-- task it owns or the task it runs inside (`sys.taskid`).
local function tasks_status(task)
  local ok, result = yield({ op = "status", task = task_id(task, "tasks.status") })
  if not ok then fail(result) end
  return result
end

-- tasks.pending() -> { Task, ... }: the caller's live tasks in spawn order.
-- A non-nil argument at any position is refused, naming its type.
local function tasks_pending(...)
  for index = 1, select("#", ...) do
    local argument = select(index, ...)
    if argument ~= nil then
      raise("lua", { message = "tasks.pending takes no arguments, got " .. engine_type(argument) })
    end
  end
  local ok, result = yield({ op = "pending" })
  if not ok then fail(result) end
  local handles = new_array()
  for index, id in ipairs(result) do
    handles[index] = { task = id }
  end
  return handles
end

-- tasks.note(text): publish the caller's own task's latest progress note,
-- visible through tasks.status.
local function tasks_note(text)
  if type(text) ~= "string" then
    raise("lua", { message = "tasks.note text must be a string, got " .. engine_type(text) })
  end
  local ok, result = yield({ op = "note", text = text })
  if not ok then fail(result) end
end

-- tasks.receive() -> text: wait for the calling chain's next inbox message
-- and return its text as sent; queued messages return at once, oldest
-- first. The main chain's messages are the operator's, and a `call` child
-- reads its caller's inbox. Any argument, nil included, is refused.
local function read_inbox(op, ...)
  if select("#", ...) > 0 then
    raise("lua", { message = "tasks." .. op .. " takes no arguments, got " .. engine_type((...)) })
  end
  local ok, result = yield({ op = op })
  if not ok then fail(result) end
  return result
end

-- tasks.send(task, text) -> boolean: queue `text` in the inbox of `task`,
-- a Task handle or id the caller owns, and return true, or return false,
-- dropping the text, once the task has ended. A text that is not a string
-- raises a `lua` error, and a task the caller does not own raises
-- task_not_owned.
local function tasks_send(task, text)
  local id = task_id(task, "tasks.send")
  if type(text) ~= "string" then
    raise("lua", { message = "tasks.send text must be a string, got " .. engine_type(text) })
  end
  local ok, result = yield({ op = "send", task = id, text = text })
  if not ok then fail(result) end
  return result
end

-- tasks.reply(value) -> text: hand `value` to the task's owner as its
-- latest result, as a section's return value would be, with nil handed
-- over as "", then wait for the next inbox message and return its text.
-- A `call` child replies for its caller's task. Raises on the main chain.
local function tasks_reply(value)
  local ok, result = yield({ op = "reply", value = value })
  if not ok then fail(result) end
  return result
end

-- tasks.concurrency(limit?): set the chain's admission limit for the
-- tasks it spawns from here on (clamped to the parent chain's limit, or
-- the run's concurrency ceiling for the main walk), or read the effective limit
-- back with no argument. Never preempts a running task: the limit gates
-- future admissions only. The argument must be a positive whole number.
local function tasks_concurrency(limit)
  if limit ~= nil then
    if type(limit) ~= "number" or limit % 1 ~= 0 or limit < 1 then
      raise("lua", { message = "tasks.concurrency limit must be a positive whole number, got " .. engine_type(limit) })
    end
    local ok, result = yield({ op = "concurrency", limit = limit })
    if not ok then fail(result) end
    return result
  end
  local ok, result = yield({ op = "concurrency" })
  if not ok then fail(result) end
  return result
end

-- tasks.cancel(task): end a task the caller owns. Idempotent: canceling
-- a task that already ended does nothing.
local function tasks_cancel(task)
  local ok, result = yield({ op = "cancel", task = task_id(task, "tasks.cancel") })
  if not ok then fail(result) end
end

return {
  spawn = tasks_spawn,
  join_any = tasks_join_any,
  join = tasks_join,
  ready = tasks_ready,
  status = tasks_status,
  pending = tasks_pending,
  note = tasks_note,
  receive = function(...) return read_inbox("receive", ...) end,
  try_receive = function(...) return read_inbox("try_receive", ...) end,
  send = tasks_send,
  reply = tasks_reply,
  cancel = tasks_cancel,
  concurrency = tasks_concurrency,
}, spawn_from
