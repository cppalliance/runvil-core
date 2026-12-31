-- The `_G` guard for a section VM, and the `setmetatable`, `getmetatable`,
-- and `rawset` replacements that keep `_G` guarded and block `__gc` and
-- `__mode` for the whole lifetime of every attached metatable.
--
-- The Engine runs this chunk first at VM construction, before hardening
-- strips the raw functions it captures and before any other chunk
-- captures `setmetatable` or `getmetatable`. The chunk arguments are
-- privileged captures, never globals: `globals` is the VM's globals table,
-- `state` is the Engine's slot table (`args` once injection installs the
-- read-only table of the chain's arguments, `item` once a spawned task
-- chain installs its read-only item, `prose` once a block installs its
-- render, `context` once injection installs the section's list, `author`
-- for the metatable author code set on `_G`, plus `counts`, `authors`,
-- `mguards`, and `dependents` tracking attached metatables), `refuse_args()`,
-- `refuse_item()`, `refuse_prose()`, and `refuse_context()` raise the
-- Engine's assignment refusals, `argument_error(level, function, argument,
-- reason)` returns the text stock Lua refuses an argument with,
-- `ud_type_name` names protected Pack userdata, and `change_metatable`
-- and `current_metatable` maintain the attached-metatable guards.
--
-- The Engine compiles this chunk with no debug info. Lua names the
-- variable that holds a value it cannot index, and with no debug info a
-- handler of the author's that it cannot index fails in Lua's words
-- alone, `attempt to index a number value`, with no variable of this
-- chunk after them.
local globals, state, refuse_args, refuse_item, refuse_prose, refuse_context,
  argument_error, ud_type_name, change_metatable, current_metatable = ...

local base_setmetatable, base_getmetatable = setmetatable, getmetatable
local rawequal, rawget, base_rawset = rawequal, rawget, rawset
local error, base_next, pcall, select, type = error, next, pcall, select, type
local tointeger = math.tointeger
local match = string.match

local counts = state.counts
local authors = state.authors
local dependents = state.dependents

local own = { __index = true, __newindex = true, __metatable = true }

local function forward_fields(target_guard, author)
  for key in base_next, target_guard do
    if not own[key] then
      base_rawset(target_guard, key, nil)
    end
  end
  if author == nil then return end
  for key, value in base_next, author do
    if not own[key] then
      base_rawset(target_guard, key, value)
    end
  end
end

local function propagate_field(author, key, value)
  if own[key] then return end
  local guards = dependents[author]
  if guards == nil then return end
  for mg in base_next, guards do
    base_rawset(mg, key, value)
  end
end

local function check_metatable_write(key, value)
  if value ~= nil then
    if key == "__gc" then
      error("finalizers (__gc) are not available in the sandbox", 3)
    end
    if key == "__mode" then
      error("weak tables (__mode) are not available in the sandbox", 3)
    end
  end
end

local function raw_assign(t, key, value)
  if key == nil then
    error("table index is nil", 3)
  end
  if key ~= key then
    error("table index is NaN", 3)
  end
  base_rawset(t, key, value)
  propagate_field(t, key, value)
end

-- The guard is `_G`'s only metatable, and nothing hands it out: the base
-- `setmetatable` refuses to replace it, and the replacements below answer
-- for the author's metatable instead.
local guard = { __metatable = "_G is guarded" }

-- `args`, `item`, `prose`, and `context` never reach the author: `args`
-- always serves the table injection installed, `item` serves a spawned
-- task chain's item (or nil when none is seeded), and `context` always
-- serves the section's one list. Every other key goes to the author's
-- handler, read raw from the author's metatable on each access the way
-- Lua reads a metamethod, and tail-called so the handler's error levels
-- and yields behave as if it were the metamethod.
function guard.__index(t, key)
  if key == "args" then
    return state.args
  end
  if key == "item" then
    return state.item
  end
  if key == "prose" then
    local render = state.prose
    if render == nil then return nil end
    return render()
  end
  if key == "context" then
    return state.context
  end
  local author = state.author
  local handler = author and rawget(author, "__index")
  if handler == nil then return nil end
  if type(handler) == "function" then return handler(t, key) end
  return handler[key]
end

function guard.__newindex(t, key, value)
  if key == "args" then
    return refuse_args()
  end
  if key == "item" then
    return refuse_item()
  end
  if key == "prose" then
    return refuse_prose()
  end
  if key == "context" then
    return refuse_context()
  end
  if counts[globals] ~= nil then
    check_metatable_write(key, value)
  end
  local author = state.author
  local handler = author and rawget(author, "__newindex")
  if handler == nil then
    raw_assign(t, key, value)
  elseif type(handler) == "function" then
    return handler(t, key, value)
  else
    handler[key] = value
  end
end

-- Shared metatable for attached metatables whose own author metatable is nil.
local plain_guard = {
  __newindex = function(t, key, value)
    check_metatable_write(key, value)
    raw_assign(t, key, value)
  end,
}

-- Shared handlers for attached metatables that also hold an author metatable.
local function mguard_index(t, key)
  local author = authors[t]
  local handler = author and rawget(author, "__index")
  if handler == nil then return nil end
  if type(handler) == "function" then return handler(t, key) end
  return handler[key]
end

local function mguard_newindex(t, key, value)
  check_metatable_write(key, value)
  local author = authors[t]
  local handler = author and rawget(author, "__newindex")
  if handler == nil then
    raw_assign(t, key, value)
  elseif type(handler) == "function" then
    return handler(t, key, value)
  else
    handler[key] = value
  end
end

local function array_newindex(t, key, value)
  if counts[t] ~= nil then
    check_metatable_write(key, value)
  end
  raw_assign(t, key, value)
end

-- A base function called through `pcall` cannot see the name it was
-- called by, so its argument error names it '?'. The error is made again
-- for the replacement `name`, with the name the author's call of it is
-- written with. Call it from the replacement itself.
local function named(message, name)
  local number, reason = match(message, "^bad argument #(%d+) to '%?' %((.*)%)$")
  if number == nil then return message end
  return argument_error(2, name, tointeger(number), reason)
end

-- Re-raising at level 2 puts the caller's position on the message, where
-- the base function's own error would have put it. Lua's collector reads
-- `__mode` from an attached metatable on every cycle, so `change_metatable`
-- guards attached metatables against later `__gc` and `__mode` writes too.
local function replace_metatable(...)
  local target, metatable = ...
  if type(target) ~= "table" then
    local _, message = pcall(base_setmetatable, ...)
    error(named(message, "setmetatable"), 2)
  end
  if select("#", ...) < 2 or (metatable ~= nil and type(metatable) ~= "table") then
    local _, message = pcall(base_setmetatable, {}, select(2, ...))
    error(named(message, "setmetatable"), 2)
  end
  if metatable ~= nil then
    if rawget(metatable, "__gc") ~= nil then
      error("setmetatable: finalizers (__gc) are not available in the sandbox", 2)
    end
    if rawget(metatable, "__mode") ~= nil then
      error("setmetatable: weak tables (__mode) are not available in the sandbox", 2)
    end
  end
  local refusal = change_metatable(target, metatable)
  if refusal ~= nil then
    error(refusal, 2)
  end
  return target
end

local function read_metatable(...)
  local value = ...
  if type(value) == "table" then
    local mt = current_metatable(value)
    if mt == nil then return nil end
    local protected = rawget(mt, "__metatable")
    if protected ~= nil then return protected end
    return mt
  end
  if select("#", ...) >= 1 then
    local name = ud_type_name(value)
    if name ~= nil then return name end
  end
  local ok, result = pcall(base_getmetatable, ...)
  if not ok then error(named(result, "getmetatable"), 2) end
  return result
end

local function guarded_rawset(...)
  local t, key, value = ...
  if type(t) == "table" and counts[t] ~= nil then
    check_metatable_write(key, value)
  end
  local ok, result = pcall(base_rawset, ...)
  if not ok then error(named(result, "rawset"), 2) end
  if type(t) == "table" and key ~= nil then
    propagate_field(t, key, value)
  end
  return result
end

state.plain_guard = plain_guard
state.mguard_index = mguard_index
state.mguard_newindex = mguard_newindex
state.forward_fields = forward_fields

return guard, replace_metatable, read_metatable, guarded_rawset, array_newindex
