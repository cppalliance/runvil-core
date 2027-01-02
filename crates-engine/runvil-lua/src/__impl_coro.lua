-- Coroutine-protocol shim chunk for a section VM.
--
-- The Engine installs this after the Engine globals exist and before the
-- Pack preludes. The chunk arguments are privileged captures, never
-- globals: `yield` wraps coroutine.yield (the coroutine global is stripped
-- after install, so author code cannot yield directly), `var_snapshot` is
-- the Engine helper returning the hidden `var` data table as a plain deep
-- copy, `models`/`tools` are the section's namespace tables, passed in so
-- the chunk reads neither as a global, `error_value` builds the structured
-- error table (`{ kind, message, ... }` under the Engine's shared
-- metatable, whose `__tostring` is `message`), `stash_failure` records a
-- block's raised value for the Engine before the guard re-raises it, and
-- `normalize_failure` turns a Rust callback's raised failure (mlua's
-- opaque userdata) into the error table and cuts the position of an
-- Engine chunk off a string, passing every other value through
-- unchanged, `enter_adhoc_handler()` and `leave_adhoc_handler()`
-- step the counter the Engine's `jump` reads, so `jump` refuses while an
-- adhoc tool's handler runs, and `cancel_requested()` reports whether the
-- run's cancel flag is set: a failure caught under cancellation is the
-- instruction hook's abort, which must unwind to the block guard, so every
-- protected call below raises it again instead of returning it,
-- `is_model_handle(value)` reports whether a value is a model handle, so
-- the `infer` and `loop` entries can read a leading model handle before
-- any yield, `loop_begin(...)` starts one `models.loop` call in Rust over
-- the run's round cap and section context, returning the step function
-- and its first action, and
-- `mistyped(value, expected)` gives the name stock Lua has for the type of
-- an argument it refuses, or nil for a value of the type `expected`, and
-- `argument_error(level, function, argument, reason)` gives the text
-- stock Lua refuses an argument with, with the name that the author's
-- call of the function at `level` is written with. The
-- `tasks` namespace and
-- the `fanout` shim live in their own chunks (`__impl_tasks.lua`,
-- `__impl_fanout.lua`), installed by the Engine right after this one over
-- the failure helpers this chunk returns.
local yield, var_snapshot, models, tools, error_value, stash_failure,
  normalize_failure, enter_adhoc_handler, leave_adhoc_handler,
  cancel_requested, is_model_handle, loop_begin, mistyped,
  argument_error = ...

-- The base library's pcall and xpcall, captured before the replacements
-- below are installed over the globals: the block guard needs the raw
-- failure value so the Engine's runtime-error mapping keeps its source.
local raw_pcall, raw_xpcall = pcall, xpcall

-- error, captured so author code that rebinds `error` cannot move a raise.
local error = error

-- Captured for the same reason: a global of these names that a block
-- replaces runs none of the author's code inside a function of this chunk,
-- or inside a `tasks` function that calls one of its helpers.
local select, tostring, type = select, tostring, type

-- math.type, captured at install for the same reason: the shim's type
-- names must not move when author code rebinds `math`.
local math_type = math.type

-- The Engine's name for a value's type: Lua's `type()`, except that an
-- integer is "integer", as the protocol parse names it. The parse names a
-- light userdata such as `json.null` "lightuserdata", which `type()` cannot
-- tell from a full userdata, so a shim-raised error names it "userdata".
local function engine_type(value)
  if math_type(value) == "integer" then return "integer" end
  return type(value)
end

-- Every failure that reaches author code is one error table: `tostring`
-- gives exactly the message, and a caller that branches reads `kind` and
-- the kind's fields. Level 0 suppresses the position prefix (a table never
-- gets one, but a string fallback would), so a shim-raised error shows
-- exactly the Engine's message.
local function raise(_, fields)
  error(error_value(fields.message), 0)
end

-- The (ok, result) envelope's failure path. The Engine renders its typed
-- error as the table already; a bare string (a hand-built envelope) is
-- normalized to a `lua`-kind table so the shape holds without exception.
local function fail(result)
  if type(result) == "table" then error(result, 0) end
  raise("lua", { message = tostring(result) })
end

-- pcall and xpcall, replacing the base library's over the globals so a
-- Engine function that fails directly from Rust (`tools.offer`, `models.get`,
-- a `sys` or `var` guard) reaches author code as the same error table a
-- shim raise does, instead of mlua's opaque userdata that `err.kind`
-- cannot index. Only a Rust-raised failure is rewritten; a string loses
-- the position of an Engine chunk in front of it and nothing else, and
-- an author's own table and an error table already built pass through
-- untouched. The raw pcall is yieldable, and so is this Lua frame, so a
-- shim yield inside the protected function still suspends the block.
-- Under cancellation the raw failure is raised again, so an author loop
-- around pcall cannot outlive the run.
local function pcall_outcome(ok, ...)
  if ok then return true, ... end
  if cancel_requested() then error((...), 0) end
  return false, normalize_failure((...))
end

-- The two refuse their arguments as the stock functions do, in stock Lua's
-- words, under the name the author's call is written with, and on the
-- line of that call. The raw function would put the refusal on a line of
-- this chunk, and would name itself by the variable of this chunk that it
-- is called through.
local function protected_call(...)
  local f = ...
  if f == nil and select("#", ...) == 0 then
    error(argument_error(1, "pcall", 1, "value expected"), 2)
  end
  return pcall_outcome(raw_pcall(...))
end

-- The message handler sees the normalized failure. Under cancellation the
-- author's handler never runs and the raw failure is raised again: the
-- hook's abort calls the message handler while hooks are off, so a looping
-- handler could not be aborted.
local function xpcall_outcome(ok, ...)
  if not ok and cancel_requested() then error((...), 0) end
  return ok, ...
end

local function protected_xcall(...)
  local f, handler = ...
  if type(handler) ~= "function" then
    local got = select("#", ...) < 2 and "no value" or mistyped(handler, "function")
    error(argument_error(1, "xpcall", 2, "function expected, got " .. got), 2)
  end
  return xpcall_outcome(raw_xpcall(f, function(failure)
    if cancel_requested() then return failure end
    -- Stock Lua calls the handler from C, with no name. A handler that
    -- is a C function would name itself in a refusal by the variable of
    -- this chunk that it is called through, so the call is of a value
    -- that the code has no name for.
    return (select(1, handler))(normalize_failure(failure))
  end, select(3, ...)))
end

-- One infer round: on the handle's frozen binding when there is one, and
-- otherwise on the section's current model, which the driver resolves.
local function run_infer(handle, prompt)
  local ok, result = yield({ op = "infer", prompt = prompt, handle = handle })
  if not ok then fail(result) end
  return result
end

local function models_available(...)
  local ok, result = yield({ op = "model_available", kind = (...), argc = select('#', ...) })
  if not ok then fail(result) end
  return result
end

local function models_get_all(...)
  local ok, result = yield({ op = "model_get_all", name = (...), argc = select('#', ...) })
  if not ok then fail(result) end
  return result
end

local function models_get(...)
  local target, options = ...
  local ok, result = yield({ op = "model_get", target = target, options = options, argc = select('#', ...) })
  if not ok then fail(result) end
  return result
end

local function models_use(...)
  local target, options = ...
  local ok, result = yield({ op = "model_use", target = target, options = options, argc = select('#', ...) })
  if not ok then fail(result) end
  return result
end

local function models_current(...)
  local ok, result = yield({ op = "model_current", argc = select('#', ...) })
  if not ok then fail(result) end
  return result
end

-- models.infer(prompt) runs on the section's current model, and
-- models.infer(model, prompt) runs on the model handle's frozen binding.
-- The leading handle is checked first, then the arity for that shape is
-- counted with trailing nils, before any yield.
local function infer(...)
  if type((...)) == "table" and select('#', ...) > 1 then
    raise("lua", { message = "models.infer expects one handle; select a member such as clerks[1]" })
  end
  if is_model_handle((...)) then
    if select('#', ...) > 2 then
      raise("lua", { message = "models.infer takes (prompt) or (model, prompt)" })
    end
    local handle, prompt = ...
    return run_infer(handle, prompt)
  end
  if select('#', ...) > 1 then
    raise("lua", { message = "models.infer takes (prompt) or (model, prompt)" })
  end
  return run_infer(nil, (...))
end

-- `call` for the code it is installed for. `from` is nil for a section's
-- own code and a library's identity for that library's code; the request
-- carries it, and the driver resolves the target's path from there.
-- `args` is the called chain's arguments, a table of named fields or a
-- string, and with none the chain reads the caller's `args`. The
-- driver resumes it with the called chain's final text, or with nil for a
-- chain that ended with no text, and that is the call's value.
local function call_from(from)
  return function(target, args)
    local ok, result = yield({
      op = "call",
      target = target,
      args = args,
      var = var_snapshot(),
      from = from,
    })
    if not ok then fail(result) end
    return result
  end
end

local call_section = call_from(nil)

-- `execute(name, args)` runs another prompt as a chain the caller waits
-- for. `name` is one of the names the calling prompt lists under
-- `prompts:`, and `args` is the executed prompt's arguments, a table of
-- named fields or a string, checked against that prompt's `args`
-- declaration before its chain starts; with none it gets the empty
-- object. The request holds no `var` and no `from`: the executed prompt
-- starts on a `var` of its own, and the name is looked up in the list of
-- the prompt the calling chain runs, whichever code makes the call. The
-- driver resumes the call with the executed chain's final text, or with
-- nil for a chain that ended with no text, and that is the call's value.
local function execute(name, args)
  local ok, result = yield({ op = "execute", name = name, args = args })
  if not ok then fail(result) end
  return result
end

-- Packs a raw_pcall outcome into `(ok, first, argc, second)` without
-- allocating a table, so `stop = true` handlers can distinguish a bare
-- `return` / `return nil` from `(nil, reason)` and `(false, reason)`.
local function pack_call(ok, ...)
  local first, second = ...
  return ok, first, select("#", ...), second
end

local function call_handler(handler, args)
  enter_adhoc_handler()
  local ok, value, argc, reason = pack_call(raw_pcall(handler, args))
  leave_adhoc_handler()
  return ok, value, argc, reason
end

-- Runs an adhoc tool's handler inside this block coroutine, so every
-- suspending call the handler makes is an ordinary yield of the chain.
-- `jump` refuses while the handler runs; the raw pcall catches every
-- failure, so the leave always follows the enter, and it keeps a Rust
-- callback's failure in mlua's own form.
-- The `adhoc_tool_done` yield carries the handler's return value (or, on a
-- `stop = true` rejection returning `(nil, reason)` or `(false, reason)`,
-- `rejected = true` and `reason`) for the driver to report; afterward the
-- handler's own failure is raised again unchanged, a rejected return shape
-- raises the driver's error, and a returned value resumes as its text (or
-- `(nil|false, text)` on a script-called `stop = true` rejection).
-- A failure under cancellation is raised at once, with no yield.
local function run_adhoc_tool(handler, args, stop, is_model)
  local ok, value, argc, reason = call_handler(handler, args)
  if not ok and cancel_requested() then error(value, 0) end
  local rejected = ok and stop and (value == false or (value == nil and argc >= 2))
  local done = { op = "adhoc_tool_done", ok = ok }
  if ok then
    if rejected then
      done.rejected = true
      done.value = reason
    else
      done.value = value
    end
  end
  local answered, result = yield(done)
  if not ok then error(value, 0) end
  if not answered then fail(result) end
  if rejected and not is_model then return value, result end
  return result
end

-- One `tool_call` yield and its resume. A bound tool resumes as
-- `(ok, result)`; an adhoc tool resumes as `(true, nil, handler, args, stop)`,
-- and the handler runs here.
local function dispatch_tool(request)
  local is_model = request.call_id ~= nil
  local ok, result, handler, args, stop = yield(request)
  if not ok then fail(result) end
  if handler ~= nil then return run_adhoc_tool(handler, args, stop, is_model) end
  return result
end

-- Suspending dispatch of a tool. The first argument is a tool id or a tool
-- object; the polymorphism decodes once, in the protocol parse. The driver
-- resumes a bound tool's result by the binding's declared output kind:
-- plain text as a string, structured JSON as its decoded Lua value.
local function tools_call(id_or_tool, args)
  return dispatch_tool({ op = "tool_call", alias = id_or_tool, args = args })
end

-- The model-issued form of the same dispatch: `call_id` is the id the model
-- attached to its tool call, and `turn` the turn of the round that
-- requested it, both required, since the live turn counter lives in the
-- Engine rather than in Lua. The driver always resumes a bound tool with
-- content (a tool's own failure becomes untrusted failure text) and fires
-- ToolResult under the id and that turn, however far an adhoc handler
-- earlier in the batch moved the counter. Only the test-only
-- `tools.call_as_model` hook calls it, because the loop builds its
-- `tool_call` requests in Rust; authors never see it, and a hand-built
-- yield including `call_id` or `turn` is refused as a malformed request
-- when its shape is wrong.
local function tools_call_as_model(call_id, alias_or_tool, args, turn)
  return dispatch_tool({
    op = "tool_call",
    alias = alias_or_tool,
    args = args,
    call_id = call_id,
    turn = turn,
  })
end

-- The loop's rules run in Rust, behind `loop_begin` and the step function
-- each call of it returns; this function only performs the action each
-- step returns. A Rust function called from Lua cannot yield, and cannot
-- call a Lua function that may yield, so the step hands back what to do
-- next instead of doing it: yield a request and pass every resume value
-- back; run an adhoc tool's handler between the depth captures under the
-- raw pcall and pass `(ok, first, argc, second)` back; raise a value at
-- level 0; or return `a` (`nil`, or the accepted value of a `stop = true`
-- adhoc tool). The raw pcall keeps a Rust callback's failure in mlua's own
-- form for the step to judge.
local function drive(guard, step, action, a, b)
  local _ <close> = guard
  while true do
    if action == "yield" then
      action, a, b = step(yield(a))
    elseif action == "handler" then
      action, a, b = step(call_handler(a, b))
    elseif action == "raise" then
      error(a, 0)
    else
      return a
    end
  end
end

-- models.loop() runs the section's conversation on the section's
-- current model, and models.loop(model) runs every round on the model
-- handle's frozen binding. The Engine installs this as models.loop.
local function models_loop(...)
  return drive(loop_begin(...))
end

-- store.*: every store operation is a leaf yield, answered by the driver
-- against the calling chain's store, with no inline fast path. The Engine
-- installs the table of them as the `store` global of every section VM
-- with the other shims, ahead of the Pack preludes, so a store function
-- only ever runs inside a block. `end` is a keyword, so the read bounds
-- travel under bracket keys.
local function store_request(store_op, fields)
  fields.op = "store"
  fields.store_op = store_op
  local ok, result = yield(fields)
  if not ok then fail(result) end
  return result
end

-- The block guard: the Engine runs every block coroutine through it so a
-- raised value is seen before mlua stringifies it. The Engine resumes it
-- with the block and the marker a block returns when it runs off its end,
-- and the guard calls the block with that marker. The raw `xpcall` is
-- yieldable, so the block's shim yields pass straight through; a return
-- passes through unchanged; a failure is stashed for the Engine (which reads
-- it back as the structured error when it is one of our tables) and
-- re-raised as the same value, so mlua's rendering, the retained-error
-- substitution, and the jump transfer marker all behave exactly as without
-- the guard. The stash happens in the message handler, which runs at the
-- raise point with the failing frames still on the stack, so the Engine can
-- record the real traceback there; by the time the guard re-raises, the
-- block's frames are unwound and mlua would see only the guard's own. The
-- guard deliberately bypasses the normalizing `pcall`: a Rust callback's
-- failure must reach the Engine as mlua's own error so the runtime-error
-- mapping keeps its source.
local function guard_handler(failure)
  local ok, err = raw_pcall(stash_failure, failure)
  if not ok then return err end
  return failure
end

local function guard_outcome(ok, ...)
  if ok then return ... end
  error((...), 0)
end

local function guard(block, ...)
  return guard_outcome(raw_xpcall(block, guard_handler, ...))
end

local function store_write(path, contents)
  return store_request("write", { path = path, contents = contents })
end

local function store_append(path, contents)
  return store_request("append", { path = path, contents = contents })
end

local function store_read(path, start, finish)
  return store_request("read", { path = path, start = start, ["end"] = finish })
end

local function store_read_numbered(path, start, finish)
  return store_request("read_numbered", { path = path, start = start, ["end"] = finish })
end

local function store_str_replace(path, old, new)
  return store_request("str_replace", { path = path, old = old, new = new })
end

local function store_delete(path)
  return store_request("delete", { path = path })
end

local function store_glob(pattern)
  return store_request("glob", { pattern = pattern })
end

local function store_exists(path)
  return store_request("exists", { path = path })
end

-- The install passes the VM's `models` and `tools` tables.
models.available = models_available
models.get = models_get
models.get_all = models_get_all
models.use = models_use
models.current = models_current
models.infer = infer
tools.call = tools_call

return {
  call = call_section,
  -- The factory `require` makes a library's own `call` with.
  call_from = call_from,
  execute = execute,
  -- The failure helpers, handed to the `tasks` and `fanout` chunks
  -- (`__impl_tasks.lua`, `__impl_fanout.lua`) so their shims raise the one
  -- error shape this chunk defines.
  helpers = { raise = raise, fail = fail, engine_type = engine_type },
  loop = models_loop,
  model_tool_call = tools_call_as_model,
  guard = guard,
  pcall = protected_call,
  xpcall = protected_xcall,
  store = {
    write = store_write,
    append = store_append,
    read = store_read,
    read_numbered = store_read_numbered,
    str_replace = store_str_replace,
    delete = store_delete,
    glob = store_glob,
    exists = store_exists,
  },
}
